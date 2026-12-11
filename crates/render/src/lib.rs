//! HTML email shown without a webview (ADR-0004). Blitz lays out sanitised HTML with Stylo,
//! Taffy and Parley, and vello_cpu rasterises it into bands of pixels the UI shows as images.
//! [`to_markdown`] is the fallback for when that fails or is turned off.
//!
//! The approach follows Aviary's reader (Apache-2.0, see `THIRD_PARTY_NOTICES.md`).

mod markdown;
mod net;

use std::any::Any;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyrender::{AntiAliasing, PaintScene as _, render_to_buffer};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::util::Color;
use blitz_dom::{DocumentConfig, FontContext, UserAgentStylesheet, local_name};
use blitz_html::HtmlDocument;
use blitz_paint::paint_scene;
use blitz_traits::net::{AbortController, AbortSignal};
use blitz_traits::shell::{ColorScheme, Viewport};
use mail_mime::SanitizedHtml;
use parley::fontique::{Blob, Collection, CollectionOptions, SourceCache};
use peniko::Fill;
use peniko::kurbo::Rect as KurboRect;

pub use markdown::to_markdown;

/// Physical pixel rows per band. GPU textures are bounded (often to 8192 rows); 2048 fits all.
pub const BAND_ROWS: u32 = 2048;
/// Bytes of pixels a page may hold. Longer pages are cut off, so a hostile message can't
/// allocate without bound at any width or scale factor.
const MAX_PAGE_BYTES: u64 = 64 << 20;
/// Height of the viewport CSS `vh` units and `height: 100%` resolve against.
const VIEWPORT_HEIGHT: f32 = 800.;
/// How long remote resources may take, all together, before the page is painted without them.
const REMOTE_TIMEOUT: Duration = Duration::from_secs(10);
/// Email is written for a white page; dark themes show it on white too.
const PAPER: Color = Color::WHITE;
/// Blitz recurses per element level. The sanitiser caps nesting, but at that cap a debug
/// build overflows a 2 MiB thread stack, so pages lay out on their own thread. Untouched
/// pages of the stack are never committed, so this costs address space, not memory.
const RENDER_STACK_BYTES: usize = 64 << 20;
/// Defaults for email on top of the browser's, from Aviary's `MAIL_UA_CSS`: the sanitiser drops
/// `<body>` and its style, the reader pane has its own margin, and 600 px newsletters must fit
/// a narrower pane. Blitz lays tables out as grids, where a cell's minimum width would be its
/// content's, so a 600 px table inside a padded cell would never shrink. Browsers centre
/// `<table align="center">` (HTML Standard, Rendering, Tables); Blitz has no margins for it.
const MAIL_CSS: &str = "body { margin: 0; font-family: sans-serif; } \
    table { max-width: 100%; } td, th { min-width: 0; } \
    table[align=\"center\" i] { margin-left: auto; margin-right: auto; }";
static MAIL_SHEET: LazyLock<UserAgentStylesheet> = LazyLock::new(|| UserAgentStylesheet::parse(MAIL_CSS));
/// Blitz scans the system fonts for every document unless given fonts; clones of one
/// collection share the scan. Unshared, so web fonts a message loads stay in its own clone.
/// Registers Blitz's bullet font as its own default does.
static FONTS: LazyLock<Mutex<FontContext>> = LazyLock::new(|| {
    let mut fonts = FontContext {
        collection: Collection::new(CollectionOptions {
            shared: false,
            system_fonts: true,
        }),
        source_cache: SourceCache::new_shared(),
    };
    fonts
        .collection
        .register_fonts(Blob::new(Arc::new(blitz_dom::BULLET_FONT) as _), None);
    Mutex::new(fonts)
});

/// Whether remote images, stylesheets and fonts are fetched (SPEC §3.3: blocked by default).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remote {
    Blocked,
    Allowed,
}

/// A rendered message body.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    /// Logical pixels.
    pub width: f32,
    /// Logical pixels.
    pub height: f32,
    /// The page from top to bottom.
    pub bands: Vec<Band>,
    /// The message runs on past the last band: the page hit its pixel cap.
    pub truncated: bool,
    /// Links to web pages and mail addresses, in document order.
    pub links: Vec<Link>,
    /// Remote resources that did not load.
    pub failed_remote: FailedRemote,
}

/// Remote resources a page could not load, by why.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FailedRemote {
    /// The network failed or was still unfinished at the timeout: often the user is offline.
    pub unreachable: usize,
    /// The server answered with an error status.
    pub refused: usize,
    /// Over the message's caps on requests, bytes or decoded image size; retrying won't help.
    pub over_limit: usize,
}

impl FailedRemote {
    pub fn total(&self) -> usize {
        self.unreachable + self.refused + self.over_limit
    }
}

/// A horizontal strip of the page in physical pixels: opaque RGBA, 4 bytes per pixel.
#[derive(Clone, PartialEq, Eq)]
pub struct Band {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl std::fmt::Debug for Band {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Band({}x{})", self.width, self.height)
    }
}

/// A link and the boxes it covers: one per line for a link that wraps.
#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub href: String,
    /// The link's text, whitespace collapsed; empty for an image link without one.
    pub text: String,
    pub rects: Vec<Rect>,
}

/// Logical pixels from the top left of the page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// The renders of one message. [Cancelling](Self::cancel) it stops them while they wait on the
/// network and between paint bands. While remote content is allowed they share what they fetch,
/// so laying the message out again at another width fetches nothing new, and its cap on
/// requests and bytes holds across them.
#[derive(Clone, Default)]
pub struct Session {
    cancelled: Arc<AtomicBool>,
    fetched: Arc<net::Fetched>,
}

impl Session {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Blitz could not render the message: it panicked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the HTML renderer failed: {}", self.0)
    }
}

impl std::error::Error for Error {}

/// Lays out and paints `html` `width` logical pixels wide at `scale` physical pixels per
/// logical one, or `None` once `session` is cancelled. Blocking and CPU-bound, and with
/// [`Remote::Allowed`] it waits on the network: call it off the UI thread. Fetches still
/// waiting when it returns are dropped.
pub fn render(
    html: &SanitizedHtml,
    width: f32,
    scale: f32,
    remote: Remote,
    session: &Session,
) -> Result<Option<Page>, Error> {
    let fetches = AbortController::default();
    let page = on_render_thread(|| render_page(html, width, scale, remote, session, &fetches.signal));
    fetches.abort();
    page
}

fn on_render_thread<T: Send>(f: impl FnOnce() -> T + Send) -> Result<T, Error> {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("mail-render".into())
            .stack_size(RENDER_STACK_BYTES)
            .spawn_scoped(scope, f)
            .map_err(|error| Error(error.to_string()))?
            .join()
            .map_err(|panic| Error(panic_message(panic.as_ref())))
    })
}

fn render_page(
    html: &SanitizedHtml,
    width: f32,
    scale: f32,
    remote: Remote,
    session: &Session,
    fetches: &AbortSignal,
) -> Option<Page> {
    let width_px = (width * scale).ceil().max(1.) as u32;
    let net = (remote == Remote::Allowed).then(|| {
        Arc::new(net::RemoteNet::new(
            &html.remote_resources,
            Arc::clone(&session.fetched),
            fetches.clone(),
        ))
    });
    let mut doc = {
        let _styles = net.as_deref().map(net::RemoteNet::styles);
        document(&html.html, width_px, scale, net.clone())
    };
    if let Some(net) = &net {
        let started = Instant::now();
        while (net.in_flight() > 0 || doc.has_pending_critical_resources())
            && started.elapsed() < REMOTE_TIMEOUT
            && !session.cancelled()
        {
            std::thread::sleep(Duration::from_millis(10));
            let _styles = net.styles();
            doc.resolve_at_time_origin();
        }
        let _styles = net.styles();
        doc.resolve_at_time_origin();
    }
    if session.cancelled() {
        return None;
    }

    let root = doc.root_element();
    let max_rows = (MAX_PAGE_BYTES / (u64::from(width_px) * 4)) as u32;
    // Newsletters often set `html, body { height: 100% }`, which keeps the root one viewport
    // tall while the content runs on below; the overflow (physical pixels) has the real extent.
    let full_height = (root.final_layout().size.height)
        .max((root.scrollable_overflow().y1 / f64::from(scale)) as f32)
        .max(1.);
    let truncated = (full_height * scale).ceil() as u64 > u64::from(max_rows);
    let height = full_height.min(max_rows as f32 / scale);
    let height_px = ((height * scale).ceil() as u32).min(max_rows);
    let links = links(&doc);
    let failed_remote = net.as_ref().map(|net| net.failed()).unwrap_or_default();
    let bands = paint_bands(&mut doc, scale, width_px, height_px, || session.cancelled())?;
    Some(Page {
        width,
        height,
        bands,
        truncated,
        links,
        failed_remote,
    })
}

fn document(html: &str, width_px: u32, scale: f32, net: Option<Arc<net::RemoteNet>>) -> HtmlDocument {
    let mut doc = HtmlDocument::from_html(
        html,
        DocumentConfig {
            viewport: Some(Viewport::new(
                width_px,
                (VIEWPORT_HEIGHT * scale) as u32,
                scale,
                ColorScheme::Light,
            )),
            net_provider: net.map(|net| net as _),
            font_ctx: Some(FONTS.lock().unwrap_or_else(PoisonError::into_inner).clone()),
            ua_stylesheets: vec![UserAgentStylesheet::default_sheet(), MAIL_SHEET.clone()],
            ..Default::default()
        },
    );
    doc.resolve_at_time_origin();
    doc
}

/// Paints `height_px` rows band by band, or `None` once `cancelled` says so before a band.
fn paint_bands(
    doc: &mut HtmlDocument,
    scale: f32,
    width_px: u32,
    height_px: u32,
    cancelled: impl Fn() -> bool,
) -> Option<Vec<Band>> {
    (0..height_px)
        .step_by(BAND_ROWS as usize)
        .map(|top| {
            (!cancelled()).then(|| paint_band(doc, scale, width_px, top, BAND_ROWS.min(height_px - top)))
        })
        .collect()
}

fn paint_band(doc: &mut HtmlDocument, scale: f32, width: u32, top: u32, rows: u32) -> Band {
    doc.set_viewport_scroll(blitz_dom::Point {
        x: 0.,
        y: f64::from(top) / f64::from(scale),
    });
    let rgba = render_to_buffer::<VelloCpuImageRenderer, _>(
        |scene| {
            scene.fill(
                Fill::NonZero,
                Default::default(),
                PAPER,
                None,
                &KurboRect::new(0., 0., f64::from(width), f64::from(rows)),
                AntiAliasing::Enabled,
            );
            paint_scene(scene, doc, f64::from(scale), width, rows, 0, 0);
        },
        width,
        rows,
    );
    doc.set_viewport_scroll(blitz_dom::Point::ZERO);
    Band {
        width,
        height: rows,
        rgba,
    }
}

/// Whether a link in a message may be opened: http, https and mailto go to the system's
/// browser and mail composer, anything else (`ssh:`, `tel:`, `magnet:`, …) stays text (ADR-0004).
pub fn opens_externally(href: &str) -> bool {
    href.split_once(':').is_some_and(|(scheme, _)| {
        ["http", "https", "mailto"]
            .iter()
            .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
    })
}

fn links(doc: &HtmlDocument) -> Vec<Link> {
    let Ok(anchors) = doc.query_selector_all("a[href]") else {
        return Vec::new();
    };
    anchors
        .into_iter()
        .filter_map(|id| {
            let node = doc.get_node(id)?;
            let href = node.attr(local_name!("href"))?;
            if !opens_externally(href) {
                return None;
            }
            let rects: Vec<_> = doc
                .node_client_rects(id)
                .into_iter()
                .filter(|rect| rect.width > 0. && rect.height > 0.)
                .map(|rect| Rect {
                    x: rect.x as f32,
                    y: rect.y as f32,
                    width: rect.width as f32,
                    height: rect.height as f32,
                })
                .collect();
            (!rects.is_empty()).then(|| Link {
                href: href.to_owned(),
                text: node
                    .text_content()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
                rects,
            })
        })
        .collect()
}

fn panic_message(panic: &(dyn Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panicked".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(html: &str, width: f32, scale: f32) -> Page {
        let html = SanitizedHtml {
            html: html.to_owned(),
            remote_resources: Vec::new(),
        };
        render(&html, width, scale, Remote::Blocked, &Session::default())
            .expect("renders")
            .expect("not cancelled")
    }

    /// RGB of the physical pixel at (x, y), counted from the top of the page.
    pub(crate) fn pixel(page: &Page, x: u32, y: u32) -> [u8; 3] {
        let band = &page.bands[(y / BAND_ROWS) as usize];
        let at = (((y % BAND_ROWS) * band.width + x) * 4) as usize;
        [band.rgba[at], band.rgba[at + 1], band.rgba[at + 2]]
    }

    #[test]
    fn deeply_nested_sanitised_html_renders() {
        let depth = 10_000;
        let body = format!("{}deep{}", "<div>".repeat(depth), "</div>".repeat(depth));
        let html = mail_mime::sanitize_html(&body, &[]);
        let page = render(&html, 320., 1., Remote::Blocked, &Session::default())
            .expect("renders")
            .expect("not cancelled");
        assert!(!page.bands.is_empty());
    }

    #[test]
    fn page_has_the_requested_width() {
        let page = page("<p>Hello</p>", 320., 1.);
        assert_eq!((page.width, page.bands[0].width), (320., 320));
    }

    #[test]
    fn bands_are_in_physical_pixels() {
        let page = page(r#"<div style="height:100px"></div>"#, 320., 2.);
        assert_eq!(
            (
                page.bands[0].width,
                page.bands.iter().map(|b| b.height).sum::<u32>()
            ),
            (640, (page.height * 2.).ceil() as u32)
        );
    }

    #[test]
    fn paints_backgrounds() {
        let page = page(
            r#"<div style="margin:0;height:50px;background:#ff0000"></div>"#,
            100.,
            1.,
        );
        assert_eq!(pixel(&page, 50, 20), [255, 0, 0]);
    }

    #[test]
    fn the_body_has_no_margin() {
        let page = page(r#"<div style="height:20px;background:#ff0000"></div>"#, 100., 1.);
        assert_eq!(pixel(&page, 0, 0), [255, 0, 0]);
    }

    #[test]
    fn wide_layout_tables_shrink_to_the_page() {
        let page = page(
            r#"<table width="600"><tr><td><a href="https://example.com/" style="display:block">x</a></td></tr></table>"#,
            300.,
            1.,
        );
        let link = page.links[0].rects[0];
        assert!(link.x + link.width <= 300., "{link:?}");
    }

    #[test]
    fn wide_tables_nested_in_padded_cells_shrink_to_the_page() {
        let page = page(
            r#"<table width="100%"><tr><td style="padding:24px 12px">
            <table width="600"><tr><td style="padding:0 32px">
            <a href="https://example.com/" style="display:block">x</a>
            </td></tr></table></td></tr></table>"#,
            300.,
            1.,
        );
        let link = page.links[0].rects[0];
        assert!(link.x + link.width <= 300. - 12. - 32., "{link:?}");
    }

    #[test]
    fn centred_tables_sit_in_the_middle() {
        let page = page(
            r#"<table align="center" width="100"><tr><td><a href="https://example.com/" style="display:block">x</a></td></tr></table>"#,
            300.,
            1.,
        );
        assert!(page.links[0].rects[0].x > 90., "{:?}", page.links[0].rects[0]);
    }

    #[test]
    fn paints_the_page_white_where_the_message_does_not() {
        let page = page(r#"<div style="height:50px"></div>"#, 100., 1.);
        assert_eq!(pixel(&page, 50, 20), [255, 255, 255]);
    }

    #[test]
    fn paints_text() {
        let page = page(
            r#"<p style="margin:0;font-size:40px;color:#000">MMMM</p>"#,
            200.,
            1.,
        );
        let dark = (0..40).flat_map(|y| (0..100).map(move |x| (x, y)));
        assert!(dark.into_iter().any(|(x, y)| pixel(&page, x, y)[0] < 100));
    }

    #[test]
    fn tall_pages_are_split_into_bands() {
        let page = page(r#"<div style="height:5000px"></div>"#, 100., 1.);
        let heights: Vec<_> = page.bands.iter().map(|band| band.height).collect();
        assert_eq!(heights, [2048, 2048, page.height.ceil() as u32 - 4096]);
    }

    #[test]
    fn later_bands_paint_their_own_rows() {
        let page = page(
            r#"<body style="margin:0"><div style="height:3000px"></div><div style="height:100px;background:#0000ff"></div></body>"#,
            100.,
            1.,
        );
        assert_eq!(pixel(&page, 50, 3050), [0, 0, 255]);
    }

    #[test]
    fn root_height_100_percent_does_not_cut_the_page() {
        let page = page(
            r#"<html style="height:100%"><body style="height:100%;margin:0"><div style="height:3000px"></div></body></html>"#,
            100.,
            1.,
        );
        assert!(page.height >= 3000., "{}", page.height);
    }

    #[test]
    fn huge_pages_are_cut_off_at_the_same_number_of_bytes_at_any_scale() {
        let cut = |scale: f32| {
            let page = page(r#"<div style="height:90000px"></div>"#, 300., scale);
            let rows: u32 = page.bands.iter().map(|band| band.height).sum();
            let bytes: u64 = page.bands.iter().map(|band| band.rgba.len() as u64).sum();
            let row_bytes = u64::from(page.bands[0].width) * 4;
            (
                bytes <= MAX_PAGE_BYTES && bytes + row_bytes > MAX_PAGE_BYTES,
                rows == (page.height * scale).ceil() as u32,
            )
        };
        assert_eq!((cut(1.), cut(2.)), ((true, true), (true, true)));
    }

    #[test]
    fn pages_cut_by_the_cap_are_marked_truncated_at_any_scale() {
        let truncated = |scale: f32| {
            let long = page(r#"<div style="height:90000px"></div>"#, 300., scale).truncated;
            let short = page(r#"<div style="height:900px"></div>"#, 300., scale).truncated;
            (long, short)
        };
        assert_eq!((truncated(1.), truncated(2.)), ((true, false), (true, false)));
    }

    #[test]
    fn content_wider_than_the_page_is_clipped_not_scrolled() {
        let page = page(
            r#"<div style="width:900px;height:20px;background:#ff0000"></div>"#,
            300.,
            1.,
        );
        assert_eq!(
            (page.width, page.bands[0].width, pixel(&page, 299, 10)),
            (300., 300, [255, 0, 0])
        );
    }

    #[test]
    fn collects_links_with_their_text_and_box() {
        let page = page(
            r#"<body style="margin:0"><p style="margin:0">Go to <a href="https://example.com/a">the  site</a></p></body>"#,
            400.,
            1.,
        );
        let link = &page.links[0];
        assert_eq!(
            (link.href.as_str(), link.text.as_str(), link.rects.len()),
            ("https://example.com/a", "the site", 1)
        );
        assert!(link.rects[0].x > 0. && link.rects[0].width > 0.);
    }

    #[test]
    fn a_wrapped_link_has_a_box_per_line() {
        let page = page(
            r#"<p><a href="https://example.com/">one two three four five six seven eight</a></p>"#,
            60.,
            1.,
        );
        assert!(page.links[0].rects.len() > 1, "{:?}", page.links);
    }

    #[test]
    fn link_boxes_are_in_logical_pixels() {
        let at = |scale| {
            page(
                r#"<body style="margin:0"><div style="height:500px"></div><a href="https://example.com/">x</a></body>"#,
                200.,
                scale,
            )
            .links[0]
                .rects[0]
                .y
        };
        assert_eq!(at(1.), at(2.));
    }

    #[test]
    fn links_to_other_schemes_are_left_out() {
        let page = page(
            r#"<a href="mailto:a@example.org">a</a><a href="ssh://example.org">b</a><a href="tel:123">c</a>"#,
            200.,
            1.,
        );
        let hrefs: Vec<_> = page.links.iter().map(|link| link.href.as_str()).collect();
        assert_eq!(hrefs, ["mailto:a@example.org"]);
    }

    #[test]
    fn only_web_and_mail_links_open() {
        let opens: Vec<_> = [
            "https://example.org/",
            "HTTP://example.org/",
            "mailto:a@example.org",
            "ssh://attacker.example",
            "tel:123",
            "magnet:?xt=urn:btih:0",
            "relative/path",
        ]
        .map(opens_externally)
        .into();
        assert_eq!(opens, [true, true, true, false, false, false, false]);
    }

    #[test]
    fn a_cancelled_session_renders_nothing() {
        let session = Session::default();
        session.cancel();
        let html = SanitizedHtml {
            html: "<p>Hello</p>".to_owned(),
            remote_resources: Vec::new(),
        };
        assert_eq!(render(&html, 100., 1., Remote::Blocked, &session), Ok(None));
    }

    #[test]
    fn cancelling_stops_painting_before_the_next_band() {
        let mut doc = document(r#"<div style="height:20000px"></div>"#, 100, 1., None);
        let checks = std::cell::Cell::new(0);
        let cancelled_after_two_bands = || {
            checks.set(checks.get() + 1);
            checks.get() > 2
        };
        let bands = paint_bands(&mut doc, 1., 100, 20_000, cancelled_after_two_bands);
        assert_eq!((bands, checks.get()), (None, 3));
    }

    #[test]
    fn panics_become_errors() {
        assert_eq!(
            on_render_thread::<()>(|| panic!("boom")),
            Err(Error("boom".to_owned()))
        );
    }
}
