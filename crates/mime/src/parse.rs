use std::time::{Duration, SystemTime, UNIX_EPOCH};

use engine::{Address, Envelope};
use mail_parser::{AddressList, Message, MessageParser, MessagePart, PartKind};

use crate::html_to_text;

/// A received message, decoded for the reader, search and the MCP server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedMessage {
    pub envelope: Envelope,
    pub reply_to: Vec<Address>,
    /// The `text/plain` body parts, joined; `None` when there are none.
    pub text: Option<String>,
    /// The `text/html` body parts, joined and unsanitised: pass them through
    /// [`crate::sanitize_html`] before display.
    pub html: Option<String>,
    pub attachments: Vec<Attachment>,
    pub pgp: Option<Pgp>,
}

impl ParsedMessage {
    /// The text body, or the HTML body converted to text when there is none.
    pub fn plain_text(&self) -> String {
        match (&self.text, &self.html) {
            (Some(text), _) => text.clone(),
            (None, Some(html)) => html_to_text(html),
            (None, None) => String::new(),
        }
    }
}

/// A non-body part, listed without its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub name: Option<String>,
    /// Lower-case MIME type, e.g. `image/png`.
    pub content_type: String,
    /// Decoded size in bytes. For a part stored without its content, as the engine stores the
    /// attachments of a large message until asked, the RFC 2183 `size` its Content-Disposition
    /// gives.
    pub size: usize,
    /// Content-ID without angle brackets: what `cid:` URLs point at.
    pub content_id: Option<String>,
}

/// How a message is protected with OpenPGP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pgp {
    /// `multipart/encrypted` (RFC 3156 §4).
    MimeEncrypted,
    /// `multipart/signed` (RFC 3156 §5).
    MimeSigned,
    /// An armored `PGP MESSAGE` block in the text body.
    InlineEncrypted,
    /// An armored `PGP SIGNED MESSAGE` block in the text body.
    InlineSigned,
}

/// Parses a raw RFC 5322 message. Never fails: broken MIME yields whatever could be recovered.
pub fn parse(raw: &[u8]) -> ParsedMessage {
    let Some(message) = MessageParser::new().parse(raw) else {
        return ParsedMessage::default();
    };
    let (unsplit, attachments): (Vec<_>, Vec<_>) = attachment_parts(&message)
        .into_iter()
        .partition(is_unsplit_multipart);
    let unsplit_text = unsplit
        .iter()
        .map(|part| String::from_utf8_lossy(&part.decoded()).into_owned());
    let text = merged_body(message.text_body(), false, html_to_text, unsplit_text);
    let html = merged_body(message.html_body(), true, escape_html, std::iter::empty());
    let pgp = pgp_mime(message.root_part())
        .map(|(kind, _)| kind)
        .or_else(|| text.as_deref().and_then(inline_pgp));
    ParsedMessage {
        envelope: Envelope {
            from: addresses(message.from()),
            to: addresses(message.to()),
            cc: addresses(message.cc()),
            subject: message.subject().map(str::to_owned),
            date: message
                .date()
                .filter(|date| date.is_valid())
                .and_then(|date| u64::try_from(date.to_timestamp()).ok())
                .map(|secs| UNIX_EPOCH + Duration::from_secs(secs)),
            message_id: message.message_id().map(str::to_owned),
            in_reply_to: message
                .in_reply_to()
                .and_then(|ids| ids.first())
                .map(str::to_owned),
            references: message
                .references()
                .map(|ids| ids.iter().map(str::to_owned).collect())
                .unwrap_or_default(),
        },
        reply_to: addresses(message.reply_to()),
        text,
        html,
        attachments: attachments.into_iter().map(attachment).collect(),
        pgp,
    }
}

/// The parts of one body list in document order, those not of the wanted kind converted with
/// `convert`. `None` unless a part of the wanted kind (or an `extra` one) is present, so an
/// HTML-only message has no text body and a plain one has no HTML body.
fn merged_body<'m>(
    parts: impl Iterator<Item = MessagePart<'m>>,
    html: bool,
    convert: impl Fn(&str) -> String,
    extra: impl Iterator<Item = String>,
) -> Option<String> {
    let mut has_wanted = false;
    let mut bodies: Vec<String> = parts
        .filter_map(|part| {
            let is_html = matches!(part.kind(), PartKind::Html);
            let text = part.text()?;
            has_wanted |= is_html == html;
            Some(if is_html == html {
                text.into_owned()
            } else {
                convert(&text)
            })
        })
        .collect();
    let extra: Vec<_> = extra.collect();
    has_wanted |= !extra.is_empty();
    bodies.extend(extra);
    has_wanted.then(|| bodies.join("\n"))
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Every leaf part that is not a text or HTML body part, in document order. mail-parser follows
/// RFC 8621 §4.1.4, which leaves inline media shown in both bodies out of `attachments`.
fn attachment_parts<'m>(message: &'m Message<'_>) -> Vec<MessagePart<'m>> {
    let inline_media = message
        .text_body()
        .chain(message.html_body())
        .filter(|part| !matches!(part.kind(), PartKind::Text | PartKind::Html));
    let mut parts: Vec<_> = message.attachments().chain(inline_media).collect();
    parts.sort_by_key(MessagePart::id);
    parts.dedup_by_key(|part| part.id());
    parts
}

/// A `multipart/*` part that could not be split, e.g. for want of a `boundary` parameter.
fn is_unsplit_multipart(part: &MessagePart<'_>) -> bool {
    !part.is_multipart()
        && part
            .content_type()
            .is_some_and(|ct| ct.ctype().eq_ignore_ascii_case("multipart"))
}

fn addresses(list: Option<AddressList<'_>>) -> Vec<Address> {
    let Some(list) = list else { return Vec::new() };
    list.mailboxes()
        .filter_map(|mailbox| {
            Some(Address {
                name: mailbox.name().map(str::to_owned),
                email: mailbox.address()?.to_owned(),
            })
        })
        .collect()
}

fn attachment(part: MessagePart<'_>) -> Attachment {
    let content_type = part
        .content_type()
        .map(|ct| match ct.subtype() {
            Some(subtype) => format!("{}/{subtype}", ct.ctype()),
            None => ct.ctype().to_owned(),
        })
        .unwrap_or_else(|| "application/octet-stream".to_owned())
        .to_ascii_lowercase();
    Attachment {
        name: part.attachment_name().map(str::to_owned),
        content_type,
        size: match part.decoded_len() {
            0 => announced_size(&part).unwrap_or(0),
            decoded => decoded,
        },
        content_id: part.content_id().map(str::to_owned),
    }
}

/// The RFC 2183 `size` parameter of the part's Content-Disposition.
fn announced_size(part: &MessagePart<'_>) -> Option<usize> {
    let size = part.content_disposition()?.attribute("size")?;
    size.trim().parse().ok()
}

/// What OpenPGP needs from a PGP/MIME message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PgpPayload {
    /// The OpenPGP message of a `multipart/encrypted` part (RFC 3156 §4).
    Encrypted(Vec<u8>),
    /// The first part of a `multipart/signed` part, headers included, exactly as sent, and the
    /// detached signature over it (RFC 3156 §5).
    Signed { content: Vec<u8>, signature: Vec<u8> },
}

/// The OpenPGP payload of the first PGP/MIME part of a raw message; `None` when there is none
/// or it lacks its two parts. Inline PGP lives in [`ParsedMessage::text`].
pub fn pgp_payload(raw: &[u8]) -> Option<PgpPayload> {
    let message = MessageParser::new().parse(raw)?;
    let (kind, part) = pgp_mime(message.root_part())?;
    let mut children = part.children();
    let (first, second) = (children.next()?, children.next()?);
    let payload = second.decoded().into_owned();
    Some(match kind {
        Pgp::MimeEncrypted => PgpPayload::Encrypted(payload),
        _ => PgpPayload::Signed {
            content: raw
                .get(first.offset_header() as usize..first.offset_end() as usize)?
                .to_vec(),
            signature: payload,
        },
    })
}

fn pgp_mime(part: MessagePart<'_>) -> Option<(Pgp, MessagePart<'_>)> {
    let protocol_is = |expected: &str| {
        part.content_type()
            .and_then(|ct| ct.attribute("protocol"))
            .is_some_and(|protocol| protocol.trim().eq_ignore_ascii_case(expected))
    };
    if part.is_content_type("multipart", "encrypted") && protocol_is("application/pgp-encrypted") {
        return Some((Pgp::MimeEncrypted, part));
    }
    if part.is_content_type("multipart", "signed") && protocol_is("application/pgp-signature") {
        return Some((Pgp::MimeSigned, part));
    }
    part.children().find_map(pgp_mime)
}

fn inline_pgp(text: &str) -> Option<Pgp> {
    text.lines().find_map(|line| match line.trim_end() {
        "-----BEGIN PGP MESSAGE-----" => Some(Pgp::InlineEncrypted),
        "-----BEGIN PGP SIGNED MESSAGE-----" => Some(Pgp::InlineSigned),
        _ => None,
    })
}

/// The `Date:` of `time` in RFC 5322 form, for attribution lines.
pub(crate) fn rfc822_date(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    mail_parser::DateTime::from_timestamp(i64::try_from(secs).unwrap_or(i64::MAX)).to_rfc822()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crlf(lines: &[&str]) -> Vec<u8> {
        lines.join("\r\n").into_bytes()
    }

    #[test]
    fn parse_reads_envelope_fields() {
        let msg = parse(&crlf(&[
            "From: Ann Example <ann@example.com>",
            "To: bob@example.org, \"Cy\" <cy@example.org>",
            "Cc: dee@example.net",
            "Reply-To: list@example.com",
            "Subject: =?utf-8?q?caf=C3=A9?=",
            "Date: Sat, 20 Nov 2021 14:22:01 -0800",
            "Message-ID: <m2@example.com>",
            "In-Reply-To: <m1@example.com>",
            "References: <m0@example.com> <m1@example.com>",
            "",
            "hi",
        ]));
        let expected = Envelope {
            from: vec![Address {
                name: Some("Ann Example".into()),
                email: "ann@example.com".into(),
            }],
            to: vec![
                Address {
                    name: None,
                    email: "bob@example.org".into(),
                },
                Address {
                    name: Some("Cy".into()),
                    email: "cy@example.org".into(),
                },
            ],
            cc: vec![Address {
                name: None,
                email: "dee@example.net".into(),
            }],
            subject: Some("café".into()),
            date: Some(UNIX_EPOCH + Duration::from_secs(1_637_446_921)),
            message_id: Some("m2@example.com".into()),
            in_reply_to: Some("m1@example.com".into()),
            references: vec!["m0@example.com".into(), "m1@example.com".into()],
        };
        assert_eq!(msg.envelope, expected);
        assert_eq!(msg.reply_to[0].email, "list@example.com");
    }

    #[test]
    fn parse_survives_hostile_html_nesting() {
        for unit in ["<div/>", "<div></span>"] {
            let raw = crlf(&[
                "Content-Type: text/html",
                "",
                &format!("{}deep text", unit.repeat(10_000)),
            ]);
            assert!(parse(&raw).plain_text().contains("deep text"), "{unit}");
        }
    }

    #[test]
    fn parse_of_empty_input_is_empty() {
        assert_eq!(parse(b""), ParsedMessage::default());
    }

    #[test]
    fn alternative_yields_both_bodies_without_copies() {
        let msg = parse(&crlf(&[
            "Content-Type: multipart/alternative; boundary=b",
            "",
            "--b",
            "Content-Type: text/plain",
            "",
            "plain",
            "--b",
            "Content-Type: text/html",
            "",
            "<p>rich</p>",
            "--b--",
        ]));
        assert_eq!(
            (msg.text.as_deref(), msg.html.as_deref()),
            (Some("plain"), Some("<p>rich</p>"))
        );
    }

    #[test]
    fn mixed_html_message_with_plain_footer_keeps_the_message_in_text() {
        let msg = parse(&crlf(&[
            "Content-Type: multipart/mixed; boundary=b",
            "",
            "--b",
            "Content-Type: text/html",
            "",
            "<p>The announcement</p>",
            "--b",
            "Content-Type: text/plain",
            "",
            "-- list footer",
            "--b--",
        ]));
        let text = msg.plain_text();
        assert!(
            text.contains("The announcement") && text.contains("-- list footer"),
            "{text:?}"
        );
    }

    #[test]
    fn mixed_plain_intro_with_html_keeps_the_intro_in_html() {
        let msg = parse(&crlf(&[
            "Content-Type: multipart/mixed; boundary=b",
            "",
            "--b",
            "Content-Type: text/plain",
            "",
            "Intro <here> & now",
            "--b",
            "Content-Type: text/html",
            "",
            "<p>Body</p>",
            "--b--",
        ]));
        let html = msg.html.unwrap_or_default();
        assert!(
            html.contains("Intro &lt;here&gt; &amp; now") && html.contains("<p>Body</p>"),
            "{html:?}"
        );
    }

    #[test]
    fn html_only_message_has_no_text_body() {
        let msg = parse(&crlf(&["Content-Type: text/html", "", "<b>x</b>"]));
        assert_eq!(msg.text, None);
    }

    #[test]
    fn plain_text_falls_back_to_converted_html() {
        let msg = parse(&crlf(&[
            "Content-Type: text/html",
            "",
            "<p>Hello <b>there</b></p>",
        ]));
        assert_eq!(msg.plain_text().trim(), "Hello there");
    }

    #[test]
    fn attachments_report_name_type_size_and_content_id() {
        let msg = parse(&crlf(&[
            "Content-Type: multipart/mixed; boundary=b",
            "",
            "--b",
            "Content-Type: text/plain",
            "",
            "see attached",
            "--b",
            "Content-Type: Image/PNG; name=\"dot.png\"",
            "Content-Transfer-Encoding: base64",
            "Content-ID: <dot@example>",
            "Content-Disposition: attachment",
            "",
            "AAECAwQF",
            "--b--",
        ]));
        let expected = vec![Attachment {
            name: Some("dot.png".into()),
            content_type: "image/png".into(),
            size: 6,
            content_id: Some("dot@example".into()),
        }];
        assert_eq!(msg.attachments, expected);
    }

    #[test]
    fn attachment_stored_without_content_reports_its_announced_size() {
        let msg = parse(&crlf(&[
            "Content-Type: multipart/mixed; boundary=b",
            "",
            "--b",
            "Content-Type: text/plain",
            "",
            "see attached",
            "--b",
            "Content-Type: application/pdf; name=\"report.pdf\"",
            "Content-Disposition: attachment; filename=\"report.pdf\";",
            " size=3145728",
            "Content-Transfer-Encoding: base64",
            "",
            "",
            "--b--",
        ]));
        let sizes: Vec<usize> = msg.attachments.iter().map(|a| a.size).collect();
        assert_eq!(sizes, [3_145_728]);
    }

    #[test]
    fn inline_image_between_text_parts_is_an_attachment() {
        let msg = parse(&crlf(&[
            "Content-Type: multipart/mixed; boundary=b",
            "",
            "--b",
            "Content-Type: text/plain",
            "",
            "before",
            "--b",
            "Content-Type: image/jpeg",
            "Content-Disposition: inline; filename=IMG_1234.jpg",
            "Content-Transfer-Encoding: base64",
            "Content-ID: <x>",
            "",
            "AAECAwQF",
            "--b",
            "Content-Type: text/plain",
            "",
            "after",
            "--b--",
        ]));
        let expected = vec![Attachment {
            name: Some("IMG_1234.jpg".into()),
            content_type: "image/jpeg".into(),
            size: 6,
            content_id: Some("x".into()),
        }];
        assert_eq!(
            (msg.text.as_deref(), msg.attachments),
            (Some("before\nafter"), expected)
        );
    }

    #[test]
    fn single_part_image_message_is_an_attachment() {
        let msg = parse(&crlf(&[
            "Content-Type: image/png; name=dot.png",
            "Content-Transfer-Encoding: base64",
            "",
            "AAECAwQF",
        ]));
        assert_eq!(
            (msg.attachments.len(), msg.attachments[0].name.as_deref()),
            (1, Some("dot.png"))
        );
    }

    #[test]
    fn multipart_without_boundary_keeps_its_body_as_text() {
        let msg = parse(&crlf(&[
            "Content-Type: multipart/mixed",
            "",
            "--lost",
            "Content-Type: text/plain",
            "",
            "Lost in the void.",
            "--lost--",
        ]));
        assert!(msg.attachments.is_empty(), "{:?}", msg.attachments);
        assert!(msg.text.is_some_and(|text| text.contains("Lost in the void.")));
    }

    #[test]
    fn detects_pgp_mime_encrypted() {
        let msg = parse(&crlf(&[
            "Content-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=b",
            "",
            "--b",
            "Content-Type: application/pgp-encrypted",
            "",
            "Version: 1",
            "--b",
            "Content-Type: application/octet-stream",
            "",
            "-----BEGIN PGP MESSAGE-----",
            "--b--",
        ]));
        assert_eq!(msg.pgp, Some(Pgp::MimeEncrypted));
    }

    #[test]
    fn detects_pgp_mime_signed_nested_in_mixed() {
        let msg = parse(&crlf(&[
            "Content-Type: multipart/mixed; boundary=outer",
            "",
            "--outer",
            "Content-Type: multipart/signed; micalg=pgp-sha256; protocol=\"application/pgp-signature\"; boundary=b",
            "",
            "--b",
            "Content-Type: text/plain",
            "",
            "signed text",
            "--b",
            "Content-Type: application/pgp-signature",
            "",
            "-----BEGIN PGP SIGNATURE-----",
            "--b--",
            "--outer--",
        ]));
        assert_eq!(msg.pgp, Some(Pgp::MimeSigned));
    }

    #[test]
    fn signed_payload_is_first_part_without_delimiter_line_break() {
        let payload = pgp_payload(&crlf(&[
            "Content-Type: multipart/signed; protocol=\"application/pgp-signature\"; boundary=b",
            "",
            "--b",
            "Content-Type: text/plain",
            "",
            "signed text",
            "--b",
            "Content-Type: application/pgp-signature",
            "",
            "SIG",
            "--b--",
        ]));
        assert_eq!(
            payload,
            Some(PgpPayload::Signed {
                content: b"Content-Type: text/plain\r\n\r\nsigned text".to_vec(),
                signature: b"SIG".to_vec()
            })
        );
    }

    #[test]
    fn plain_message_has_no_pgp_payload() {
        assert_eq!(pgp_payload(&crlf(&["Subject: hi", "", "hello"])), None);
    }

    #[test]
    fn smime_signed_is_not_pgp() {
        let msg = parse(&crlf(&[
            "Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=b",
            "",
            "--b",
            "Content-Type: text/plain",
            "",
            "hi",
            "--b--",
        ]));
        assert_eq!(msg.pgp, None);
    }

    #[test]
    fn detects_inline_pgp_signed() {
        let msg = parse(&crlf(&[
            "",
            "-----BEGIN PGP SIGNED MESSAGE-----",
            "Hash: SHA256",
            "",
            "hi",
        ]));
        assert_eq!(msg.pgp, Some(Pgp::InlineSigned));
    }

    #[test]
    fn quoted_inline_pgp_block_is_not_detected() {
        let msg = parse(&crlf(&["", "> -----BEGIN PGP MESSAGE-----"]));
        assert_eq!(msg.pgp, None);
    }

    #[test]
    fn rfc822_date_formats_utc() {
        let date = rfc822_date(UNIX_EPOCH + Duration::from_secs(1_637_446_921));
        assert_eq!(date, "Sat, 20 Nov 2021 22:22:01 +0000");
    }

    #[test]
    fn a_deeply_nested_html_only_message_parses_to_text() {
        let depth = 10_000;
        let raw = format!(
            "Content-Type: text/html\r\n\r\n{}deep{}",
            "<div>".repeat(depth),
            "</div>".repeat(depth)
        );
        let msg = parse(raw.as_bytes());
        assert_eq!((msg.text.as_deref(), msg.plain_text().trim()), (None, "deep"));
    }
}
