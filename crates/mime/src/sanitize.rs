use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use ammonia::{Builder, UrlRelative};
use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{
    BufferQueue, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};

use crate::Attachment;

/// HTML that is safe to render (ADR-0004): no scripts, forms, frames, event handlers or
/// `<style>` blocks, and nothing that loads from the network.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SanitizedHtml {
    /// Remote URLs are replaced by `remote:N`, an index into `remote_resources`, and `cid:`
    /// URLs by `attachment:N`, an index into the attachments passed to [`sanitize_html`].
    pub html: String,
    /// Blocked remote URLs (images, CSS `url()`, stylesheets), for "load remote content".
    pub remote_resources: Vec<String>,
}

/// The Markdown converter, html2text and Blitz recurse per level, so a hostile body could overflow the stack.
const MAX_DEPTH: usize = 256;

/// Longest HTML body converted to text or Markdown, which would otherwise take seconds.
pub const MAX_HTML_BYTES: usize = 2 << 20;

const VOID_ELEMENTS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track", "wbr",
];

const IMPLICITLY_CLOSED: &[&str] = &["p", "li", "dt", "dd", "tr", "td", "th", "option"];

/// Sanitises an HTML body. `attachments` are the message's, to resolve `cid:` images.
pub fn sanitize_html(html: &str, attachments: &[Attachment]) -> SanitizedHtml {
    let resolver = Arc::new(Resolver {
        content_ids: attachments.iter().map(|a| a.content_id.clone()).collect(),
        remote: Mutex::default(),
    });
    let filter = Arc::clone(&resolver);
    let html = Builder::default()
        .add_tags(&["font", "link", "tfoot", "caption"])
        .add_clean_content_tags(&["title", "iframe"])
        .add_generic_attributes(&[
            "style",
            "align",
            "valign",
            "bgcolor",
            "background",
            "width",
            "height",
            "border",
            "cellpadding",
            "cellspacing",
            "dir",
            "color",
            "face",
            "size",
        ])
        .add_tag_attributes("link", &["href", "rel", "media", "type"])
        .add_url_schemes(&["cid"])
        .url_relative(UrlRelative::Deny)
        .attribute_filter(move |element, attribute, value| filter.attribute(element, attribute, value))
        .clean(html)
        .to_string();
    let html = flatten_deep_nesting(&html);
    let mut remote: Vec<_> = std::mem::take(&mut *resolver.remote()).into_iter().collect();
    remote.sort_unstable_by_key(|&(_, index)| index);
    let remote_resources = remote.into_iter().map(|(url, _)| url).collect();
    SanitizedHtml {
        html,
        remote_resources,
    }
}

fn flatten_deep_nesting(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut kept = Vec::new();
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let tag_len = tag_len(&rest[start..]);
        let tag = &rest[start..start + tag_len];
        rest = &rest[start + tag_len..];
        let name = tag_name(tag.trim_start_matches(['<', '/']));
        if tag.starts_with("</") {
            if kept.pop().unwrap_or(true) {
                out.push_str(tag);
            }
        } else if VOID_ELEMENTS.iter().any(|void| name.eq_ignore_ascii_case(void)) {
            out.push_str(tag);
        } else {
            let keep = kept.len() < MAX_DEPTH;
            kept.push(keep);
            if keep {
                out.push_str(tag);
            }
        }
    }
    out.push_str(rest);
    out
}

fn may_nest_too_deep(html: &str) -> bool {
    let tokenizer = Tokenizer::new(DepthSink::default(), TokenizerOpts::default());
    let input = BufferQueue::default();
    input.push_back(StrTendril::from_slice(html));
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    tokenizer.sink.too_deep.get()
}

/// Tracks open elements from tokens alone. An end tag pops only the innermost open element of the
/// same name, never more, so stray or misplaced end tags cannot hide nesting the tree builder keeps.
#[derive(Default)]
struct DepthSink {
    open: RefCell<Vec<String>>,
    too_deep: Cell<bool>,
}

impl TokenSink for DepthSink {
    type Handle = ();

    fn process_token(&self, token: Token, _line_number: u64) -> TokenSinkResult<()> {
        let Token::TagToken(tag) = token else {
            return TokenSinkResult::Continue;
        };
        let name: &str = &tag.name;
        if VOID_ELEMENTS
            .iter()
            .chain(IMPLICITLY_CLOSED)
            .any(|flat| name == *flat)
        {
            return TokenSinkResult::Continue;
        }
        let mut open = self.open.borrow_mut();
        match tag.kind {
            TagKind::StartTag => {
                open.push(name.to_owned());
                if open.len() > MAX_DEPTH {
                    self.too_deep.set(true);
                }
            }
            TagKind::EndTag => {
                if open.last().is_some_and(|last| last == name) {
                    open.pop();
                }
            }
        }
        TokenSinkResult::Continue
    }
}

fn tag_name(tag: &str) -> &str {
    tag.split(['\t', '\n', '\x0c', '\r', ' ', '>', '/'])
        .next()
        .unwrap_or_default()
}

fn tag_len(html: &str) -> usize {
    let mut quoted = false;
    for (i, c) in html.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '>' if !quoted => return i + 1,
            _ => {}
        }
    }
    html.len()
}

/// Plain text of an HTML body, for previews, search and the fallback reader.
pub fn html_to_text(html: &str) -> String {
    let html = &html[..html.floor_char_boundary(MAX_HTML_BYTES)];
    let sanitised;
    let html = if may_nest_too_deep(html) {
        sanitised = sanitize_html(html, &[]).html;
        &sanitised
    } else {
        html
    };
    let text = html2text::config::plain_no_decorate()
        .raw_mode(true)
        .allow_width_overflow()
        .string_from_read(html.as_bytes(), 80)
        .unwrap_or_default();
    text.lines()
        .map(|line| line.trim_end().to_owned() + "\n")
        .collect()
}

struct Resolver {
    content_ids: Vec<Option<String>>,
    remote: Mutex<HashMap<String, usize>>,
}

impl Resolver {
    fn attribute<'v>(&self, element: &str, attribute: &str, value: &'v str) -> Option<Cow<'v, str>> {
        let loads_resource = matches!(
            (element, attribute),
            ("img", "src") | ("link", "href") | (_, "background")
        );
        if attribute == "style" {
            rewrite_css_urls(value, |url| self.resolve(url)).map(Cow::Owned)
        } else if loads_resource {
            self.resolve(value).map(Cow::Owned)
        } else {
            Some(Cow::Borrowed(value))
        }
    }

    /// The placeholder for a resource URL, or `None` to drop it.
    fn resolve(&self, url: &str) -> Option<String> {
        let url = url.trim();
        let lower = url.to_ascii_lowercase();
        if lower.starts_with("cid:") {
            let cid = &url["cid:".len()..];
            let index = self
                .content_ids
                .iter()
                .position(|id| id.as_deref() == Some(cid))?;
            return Some(format!("attachment:{index}"));
        }
        if !["http://", "https://", "//"].iter().any(|p| lower.starts_with(p)) {
            return None;
        }
        let mut remote = self.remote();
        let next = remote.len();
        let index = *remote.entry(url.to_owned()).or_insert(next);
        Some(format!("remote:{index}"))
    }

    fn remote(&self) -> std::sync::MutexGuard<'_, HashMap<String, usize>> {
        self.remote.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Replaces every `url(...)` in a CSS declaration list with `url(<resolve(url)>)`. Returns `None`,
/// dropping the whole attribute, for CSS this scanner cannot see through: escapes (`\75 rl(`)
/// and `image-set()`, which takes bare strings as URLs.
fn rewrite_css_urls(css: &str, resolve: impl Fn(&str) -> Option<String>) -> Option<String> {
    let lower = css.to_ascii_lowercase();
    if css.contains('\\') || lower.contains("image-set") {
        return None;
    }
    let mut out = String::with_capacity(css.len());
    let mut rest = 0;
    while let Some(found) = lower[rest..].find("url(") {
        let open = rest + found + "url(".len();
        let close = lower[open..].find(')').map_or(css.len(), |i| open + i);
        out.push_str(&css[rest..open]);
        let url = css[open..close].trim().trim_matches(['"', '\'']);
        out.push_str(&resolve(url).unwrap_or_default());
        out.push(')');
        rest = (close + 1).min(css.len());
    }
    out.push_str(&css[rest..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean(html: &str) -> SanitizedHtml {
        sanitize_html(html, &[])
    }

    #[test]
    fn deep_nesting_is_flattened() {
        let depth = 10_000;
        let body = format!("{}deep text{}", "<div>".repeat(depth), "</div>".repeat(depth));
        let html = clean(&body).html;
        assert!(html.contains("deep text"));
        assert!(html.matches("<div>").count() <= MAX_DEPTH);
    }

    #[test]
    fn deeply_nested_html_converts_to_text() {
        let depth = 10_000;
        let body = format!("{}deep text{}", "<div>".repeat(depth), "</div>".repeat(depth));
        assert_eq!(html_to_text(&body).trim(), "deep text");
    }

    #[test]
    fn hostile_nesting_shapes_convert_to_text() {
        for unit in [
            "<div/>",
            "<div></span>",
            "<div><br></span>",
            "<br\u{b}>",
            "<p\u{a0}>",
            "<div><table></div>",
            "<div a=\"</div>\">",
            "<div a=\">\" </div>",
        ] {
            let body = format!("{}deep text", unit.repeat(10_000));
            assert!(html_to_text(&body).contains("deep text"), "{unit}");
        }
    }

    #[test]
    fn stray_quotes_do_not_hide_deep_nesting() {
        for prefix in ["<!-- \" -->", "<div a=b\">", "<?pi \"?>"] {
            let body = format!("{prefix}{}deep text", "<div>".repeat(10_000));
            assert!(html_to_text(&body).contains("deep text"), "{prefix}");
        }
    }

    #[test]
    fn many_void_tags_keep_their_text() {
        let body = format!("{}<a href=\"https://x.test\">link</a>", "<br>".repeat(300));
        assert!(html_to_text(&body).contains("link"));
    }

    #[test]
    fn a_wide_shallow_body_keeps_the_text_of_the_direct_path() {
        let body = format!("{}<p>tail</p>", "<div><span>x</span></div>".repeat(300));
        assert!(!may_nest_too_deep(&body));
        let direct = html2text::config::plain_no_decorate()
            .raw_mode(true)
            .allow_width_overflow()
            .string_from_read(body.as_bytes(), 80)
            .unwrap();
        let direct: String = direct.lines().map(|l| l.trim_end().to_owned() + "\n").collect();
        assert_eq!(html_to_text(&body), direct);
    }

    #[test]
    fn a_long_body_is_cut_at_a_character_boundary() {
        let body = format!("<p>early</p>{}<p>late</p>", "日".repeat(MAX_HTML_BYTES / 3));
        assert!(!body.is_char_boundary(MAX_HTML_BYTES));
        let text = html_to_text(&body);
        assert!(text.contains("early") && !text.contains("late"));
    }

    fn image(content_id: &str) -> Attachment {
        Attachment {
            name: None,
            content_type: "image/png".into(),
            size: 1,
            content_id: Some(content_id.into()),
        }
    }

    #[test]
    fn removes_scripts_with_their_content() {
        assert_eq!(clean("<p>a<script>alert(1)</script></p>").html, "<p>a</p>");
    }

    #[test]
    fn removes_event_handlers() {
        assert_eq!(
            clean(r#"<p onclick="x()" onmouseover="y()">a</p>"#).html,
            "<p>a</p>"
        );
    }

    #[test]
    fn removes_forms_and_inputs() {
        assert_eq!(
            clean(r#"<form action="https://evil.example/"><input name="pw">a</form>"#).html,
            "a"
        );
    }

    #[test]
    fn removes_iframes_with_their_content() {
        assert_eq!(
            clean(r#"<iframe src="https://evil.example/">fallback</iframe>b"#).html,
            "b"
        );
    }

    #[test]
    fn removes_style_blocks_and_title() {
        assert_eq!(
            clean("<title>T</title><style>p{color:red}</style><p>a</p>").html,
            "<p>a</p>"
        );
    }

    #[test]
    fn removes_javascript_links() {
        assert_eq!(
            clean(r#"<a href="javascript:alert(1)">a</a>"#).html,
            r#"<a rel="noopener noreferrer">a</a>"#
        );
    }

    #[test]
    fn keeps_http_links() {
        assert_eq!(
            clean(r#"<a href="https://example.com/">a</a>"#).html,
            r#"<a href="https://example.com/" rel="noopener noreferrer">a</a>"#
        );
    }

    #[test]
    fn keeps_layout_attributes_and_inline_styles() {
        let html = r##"<table width="600" bgcolor="#fff"><tr><td style="padding:4px">a</td></tr></table>"##;
        assert_eq!(
            clean(html).html,
            r##"<table width="600" bgcolor="#fff"><tbody><tr><td style="padding:4px">a</td></tr></tbody></table>"##
        );
    }

    #[test]
    fn replaces_remote_image_with_placeholder() {
        let out = clean(r#"<img src="https://t.example/pixel.gif" alt="x">"#);
        assert_eq!(
            (out.html.as_str(), out.remote_resources),
            (
                r#"<img src="remote:0" alt="x">"#,
                vec!["https://t.example/pixel.gif".to_owned()]
            )
        );
    }

    #[test]
    fn collects_each_remote_url_once() {
        let out = clean(
            r#"<img src="http://a.example/1.png"><img src="http://b.example/2.png"><img src="http://a.example/1.png">"#,
        );
        assert_eq!(
            out.html,
            r#"<img src="remote:0"><img src="remote:1"><img src="remote:0">"#
        );
    }

    #[test]
    fn indexes_many_distinct_remote_urls_in_order() {
        let url = |i: usize| format!("https://t.example/p?id={i}");
        let html: String = (0..20_000)
            .map(|i| format!(r#"<img src="{}">"#, url(i)))
            .collect();
        let out = clean(&html);
        assert_eq!(
            (out.remote_resources.len(), &out.remote_resources[19_999]),
            (20_000, &url(19_999))
        );
        assert!(out.html.ends_with(r#"<img src="remote:19999">"#));
    }

    #[test]
    fn replaces_css_urls_in_style_attributes() {
        let out = clean(
            r#"<div style="background: URL( 'https://a.example/bg.png' ) no-repeat; color: red">a</div>"#,
        );
        assert_eq!(
            (out.html.as_str(), out.remote_resources.len()),
            (
                r#"<div style="background: URL(remote:0) no-repeat; color: red">a</div>"#,
                1
            )
        );
    }

    #[test]
    fn drops_non_remote_css_urls() {
        assert_eq!(
            clean(r#"<div style="background:url(javascript:x)">a</div>"#).html,
            r#"<div style="background:url()">a</div>"#
        );
    }

    #[test]
    fn drops_style_with_css_escapes() {
        assert_eq!(
            clean(r#"<div style="background:\75 rl(https://a.example/x)">a</div>"#).html,
            "<div>a</div>"
        );
    }

    #[test]
    fn replaces_background_attribute() {
        let out = clean(r#"<table background="https://a.example/bg.jpg"><tr><td>a</td></tr></table>"#);
        assert!(out.html.starts_with(r#"<table background="remote:0">"#));
    }

    #[test]
    fn replaces_stylesheet_links() {
        let out = clean(r#"<link rel="stylesheet" href="https://a.example/s.css"><p>a</p>"#);
        assert_eq!(
            (out.html.as_str(), out.remote_resources),
            (
                r#"<link rel="stylesheet" href="remote:0"><p>a</p>"#,
                vec!["https://a.example/s.css".to_owned()]
            )
        );
    }

    #[test]
    fn resolves_cid_images_to_attachments() {
        let out = sanitize_html(
            r#"<img src="cid:logo@x"><img src="cid:missing@x">"#,
            &[image("other@x"), image("logo@x")],
        );
        assert_eq!(out.html, r#"<img src="attachment:1"><img>"#);
    }

    #[test]
    fn drops_data_and_relative_image_sources() {
        assert_eq!(
            clean(r#"<img src="data:image/png;base64,AA=="><img src="/x.png">"#).html,
            "<img><img>"
        );
    }

    #[test]
    fn html_to_text_keeps_words_and_drops_markup() {
        let text = html_to_text("<h1>Title</h1><p>Hello <b>world</b></p><script>x()</script>");
        assert_eq!(text, "# Title\n\nHello world\n");
    }

    #[test]
    fn html_to_text_of_table_layout_has_no_borders_or_padding() {
        let text = html_to_text(
            r#"<table width="600"><tr><td>Weekly digest</td></tr><tr><td>Story one</td><td>Story two</td></tr></table>"#,
        );
        assert!(text.trim_start().starts_with("Weekly digest"), "{text:?}");
        assert!(!text.contains(['─', '│', '┬', '┴', '┼']), "{text:?}");
        assert!(text.lines().all(|line| line == line.trim_end()), "{text:?}");
    }
}
