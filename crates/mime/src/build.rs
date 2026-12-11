use engine::{Address, Envelope, Identities, Identity};
use mail_builder::MessageBuilder;
use mail_builder::headers::address::Address as BuilderAddress;
use mail_builder::headers::content_type::ContentType;
use mail_builder::headers::message_id::MessageId;
use mail_builder::mime::{MimePart, make_boundary};

use crate::ParsedMessage;
use crate::parse::rfc822_date;

/// An outgoing plain-text message. Bcc recipients are not part of the message; the SMTP
/// envelope carries them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub from: Address,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub subject: String,
    /// The user's own words.
    pub text: String,
    /// Plain signature of the sending identity, without the `-- ` separator.
    pub signature: String,
    /// The quoted original or forwarded message, placed below the signature.
    pub quoted: String,
    /// Message-ID being replied to, without angle brackets.
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub reply_to: Option<Address>,
    pub attachments: Vec<NewAttachment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAttachment {
    pub name: String,
    pub content_type: String,
    pub data: Vec<u8>,
}

impl Draft {
    /// A reply to `original` sent as the identity it was addressed to (or the default):
    /// threading headers, `Re:` subject and the quoted body. `all` also addresses the
    /// original's other recipients. None of `identities` is ever a recipient.
    pub fn reply(original: &ParsedMessage, identities: &Identities, all: bool) -> Draft {
        let identity = identities.for_reply(&original.envelope);
        let ours: Vec<Address> = identities.all().iter().map(Identity::address).collect();
        let envelope = &original.envelope;
        let mut to = if original.reply_to.is_empty() {
            envelope.from.clone()
        } else {
            original.reply_to.clone()
        };
        let mut cc = Vec::new();
        if all {
            to.extend(envelope.to.iter().cloned());
            cc = envelope.cc.clone();
        }
        to = distinct(to, &ours);
        if to.is_empty() {
            to = distinct(envelope.to.clone(), &ours);
        }
        let cc = distinct(cc, &[ours.as_slice(), &to].concat());
        let sender = envelope.from.first().map_or_else(String::new, display_address);
        let attribution = match envelope.date {
            Some(date) => format!("On {}, {sender} wrote:", rfc822_date(date)),
            None => format!("{sender} wrote:"),
        };
        Draft {
            to,
            cc,
            subject: prefixed("Re", &["re"], envelope.subject.as_deref()),
            quoted: format!("\n\n{attribution}\n{}", quote(&original.plain_text())),
            in_reply_to: envelope.message_id.clone(),
            references: references(envelope),
            ..Draft::new(&identity)
        }
    }

    /// A forward of `original` from `identity`, with its headers and text inline. Recipients are
    /// left to the user; the original's attachments are not carried over.
    pub fn forward(original: &ParsedMessage, identity: &Identity) -> Draft {
        let envelope = &original.envelope;
        let list = |addresses: &[Address]| {
            addresses
                .iter()
                .map(display_address)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut header = format!(
            "---------- Forwarded message ----------\nFrom: {}\n",
            list(&envelope.from)
        );
        if let Some(date) = envelope.date {
            header.push_str(&format!("Date: {}\n", rfc822_date(date)));
        }
        header.push_str(&format!(
            "Subject: {}\nTo: {}\n",
            envelope.subject.as_deref().unwrap_or_default(),
            list(&envelope.to)
        ));
        if !envelope.cc.is_empty() {
            header.push_str(&format!("Cc: {}\n", list(&envelope.cc)));
        }
        Draft {
            subject: prefixed("Fwd", &["fwd", "fw"], envelope.subject.as_deref()),
            quoted: format!("\n\n{header}\n{}", original.plain_text()),
            references: envelope.message_id.iter().cloned().collect(),
            ..Draft::new(identity)
        }
    }

    /// An empty draft from `identity`.
    pub fn new(identity: &Identity) -> Draft {
        Draft {
            from: identity.address(),
            to: Vec::new(),
            cc: Vec::new(),
            subject: String::new(),
            text: String::new(),
            signature: identity.signature.trim_end().to_owned(),
            quoted: String::new(),
            in_reply_to: None,
            references: Vec::new(),
            reply_to: identity.reply_to.clone(),
            attachments: Vec::new(),
        }
    }

    /// Switches the sender to `identity`: its address, Reply-To and signature. The signature
    /// is replaced, never added to, so switching repeatedly leaves one.
    pub fn as_identity(mut self, identity: &Identity) -> Draft {
        self.from = identity.address();
        self.reply_to = identity.reply_to.clone();
        self.signature = identity.signature.trim_end().to_owned();
        self
    }

    /// The message body: the user's text, then the signature after a `-- ` separator
    /// (RFC 3676 §4.3), then the quoted original.
    pub fn body(&self) -> String {
        let mut body = self.text.clone();
        if !self.signature.is_empty() {
            body.push_str("\n-- \n");
            body.push_str(&self.signature);
        }
        body.push_str(&self.quoted);
        body
    }
}

/// Serialises a draft to RFC 5322 bytes, ready for SMTP or an IMAP APPEND.
pub fn build_message(draft: &Draft) -> Vec<u8> {
    serialize(with_content(headers(draft), draft))
}

/// The draft's content (text and attachments) as one MIME entity without message headers, with
/// CRLF line ends: what OpenPGP signs or encrypts (RFC 3156 §3).
pub fn build_body(draft: &Draft) -> Vec<u8> {
    let mut out = Vec::new();
    with_content(MessageBuilder::new(), draft).serialize_body(&mut out);
    out
}

/// A `multipart/signed` message (RFC 3156 §5): `entity` from [`build_body`], byte for byte, and
/// the armored detached signature over it, made with SHA-256.
pub fn build_signed(draft: &Draft, entity: &[u8], signature: &str) -> Vec<u8> {
    let content_type = ContentType::new("multipart/signed")
        .attribute("micalg", "pgp-sha256")
        .attribute("protocol", "application/pgp-signature");
    let parts = vec![
        MimePart::raw(entity),
        MimePart::new("application/pgp-signature", signature.as_bytes()).attachment("signature.asc"),
    ];
    serialize(headers(draft).body(MimePart::new(content_type, parts)))
}

/// A `multipart/encrypted` message (RFC 3156 §4) carrying the armored OpenPGP message.
pub fn build_encrypted(draft: &Draft, armored: &str) -> Vec<u8> {
    let content_type =
        ContentType::new("multipart/encrypted").attribute("protocol", "application/pgp-encrypted");
    let parts = vec![
        MimePart::new("application/pgp-encrypted", b"Version: 1\r\n".as_slice()),
        MimePart::new("application/octet-stream", armored.as_bytes()).attachment("encrypted.asc"),
    ];
    serialize(headers(draft).body(MimePart::new(content_type, parts)))
}

fn headers(draft: &Draft) -> MessageBuilder<'_> {
    let domain = draft
        .from
        .email
        .rsplit_once('@')
        .map_or("localhost", |(_, domain)| domain);
    let mut builder = MessageBuilder::new()
        .message_id(format!("{}@{domain}", make_boundary(".")))
        .from(builder_address(&draft.from))
        .subject(draft.subject.as_str());
    if !draft.to.is_empty() {
        builder = builder.to(builder_addresses(&draft.to));
    }
    if !draft.cc.is_empty() {
        builder = builder.cc(builder_addresses(&draft.cc));
    }
    if let Some(reply_to) = &draft.reply_to {
        builder = builder.reply_to(builder_address(reply_to));
    }
    if let Some(id) = &draft.in_reply_to {
        builder = builder.in_reply_to(id.as_str());
    }
    if !draft.references.is_empty() {
        builder = builder.references(MessageId::new_list(draft.references.iter().map(String::as_str)));
    }
    builder
}

fn with_content<'d>(builder: MessageBuilder<'d>, draft: &'d Draft) -> MessageBuilder<'d> {
    let mut builder = builder.text_body(draft.body());
    for attachment in &draft.attachments {
        builder = builder.attachment(
            attachment.content_type.as_str(),
            attachment.name.as_str(),
            attachment.data.as_slice(),
        );
    }
    builder
}

fn serialize(builder: MessageBuilder<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    builder.serialize(&mut out);
    out
}

fn builder_address(address: &Address) -> BuilderAddress<'_> {
    BuilderAddress::new_address(address.name.as_deref(), address.email.as_str())
}

fn builder_addresses(addresses: &[Address]) -> BuilderAddress<'_> {
    BuilderAddress::new_list(addresses.iter().map(builder_address).collect())
}

/// `Name <email>`, or just the email without a name.
pub fn display_address(address: &Address) -> String {
    match &address.name {
        Some(name) => format!("{name} <{}>", address.email),
        None => address.email.clone(),
    }
}

/// `addresses` without duplicates and without any in `exclude`, compared by email.
fn distinct(addresses: Vec<Address>, exclude: &[Address]) -> Vec<Address> {
    let mut seen: Vec<String> = exclude.iter().map(|a| a.email.to_lowercase()).collect();
    addresses
        .into_iter()
        .filter(|address| {
            let email = address.email.to_lowercase();
            let new = !seen.contains(&email);
            seen.push(email);
            new
        })
        .collect()
}

fn prefixed(prefix: &str, existing: &[&str], subject: Option<&str>) -> String {
    let subject = subject.unwrap_or_default().trim();
    let lower = subject.to_lowercase();
    if existing.iter().any(|p| lower.starts_with(&format!("{p}:"))) {
        subject.to_owned()
    } else {
        format!("{prefix}: {subject}")
    }
}

/// `text` quoted for a reply, without its signature (RFC 3676 §4.3).
fn quote(text: &str) -> String {
    let unsigned: Vec<&str> = text.lines().take_while(|line| *line != "-- ").collect();
    unsigned
        .join("\n")
        .trim_end()
        .lines()
        .map(|line| match line {
            "" => ">".to_owned(),
            quoted if quoted.starts_with('>') => format!(">{quoted}"),
            line => format!("> {line}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// RFC 5322 §3.6.4: the parent's References, or its In-Reply-To when it has none, then its
/// Message-ID.
pub fn references(envelope: &Envelope) -> Vec<String> {
    let mut references = if envelope.references.is_empty() {
        envelope.in_reply_to.iter().cloned().collect()
    } else {
        envelope.references.clone()
    };
    references.extend(envelope.message_id.iter().cloned());
    references
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;
    use crate::parse;

    fn addr(name: Option<&str>, email: &str) -> Address {
        Address {
            name: name.map(str::to_owned),
            email: email.to_owned(),
        }
    }

    fn me() -> Address {
        addr(Some("Me"), "me@example.com")
    }

    fn identity(email: &str, signature: &str) -> Identity {
        Identity {
            name: None,
            email: email.into(),
            reply_to: None,
            signature: signature.into(),
        }
    }

    fn me_identity() -> Identity {
        Identity {
            name: Some("Me".into()),
            ..identity("me@example.com", "")
        }
    }

    fn mine() -> Identities {
        Identities::new(me_identity())
    }

    fn original() -> ParsedMessage {
        ParsedMessage {
            envelope: Envelope {
                from: vec![addr(Some("Ann"), "ann@example.com")],
                to: vec![me(), addr(None, "bob@example.com")],
                cc: vec![addr(None, "cy@example.com"), addr(None, "ANN@example.com")],
                subject: Some("Plans".into()),
                date: Some(UNIX_EPOCH + Duration::from_secs(1_637_446_921)),
                message_id: Some("m2@example.com".into()),
                in_reply_to: Some("m1@example.com".into()),
                references: vec!["m1@example.com".into()],
                ..Envelope::default()
            },
            text: Some("Lunch?\n\n> earlier\n".into()),
            ..ParsedMessage::default()
        }
    }

    #[test]
    fn reply_threads_onto_original() {
        let draft = Draft::reply(&original(), &mine(), false);
        assert_eq!(
            (draft.in_reply_to.as_deref(), draft.references),
            (
                Some("m2@example.com"),
                vec!["m1@example.com".to_owned(), "m2@example.com".to_owned()]
            )
        );
    }

    #[test]
    fn reply_threads_from_in_reply_to_when_parent_has_no_references() {
        let mut parent = original();
        parent.envelope.references.clear();
        let draft = Draft::reply(&parent, &mine(), false);
        assert_eq!(
            draft.references,
            vec!["m1@example.com".to_owned(), "m2@example.com".to_owned()]
        );
    }

    #[test]
    fn reply_quotes_body_under_attribution() {
        let draft = Draft::reply(&original(), &mine(), false);
        assert_eq!(
            draft.quoted,
            "\n\nOn Sat, 20 Nov 2021 22:22:01 +0000, Ann <ann@example.com> wrote:\n> Lunch?\n>\n>> earlier"
        );
    }

    #[test]
    fn reply_leaves_the_original_signature_out_of_the_quote() {
        let mut original = original();
        original.text = Some("Lunch?\r\n-- \r\nAnn\r\nSent from my phone\r\n".into());
        let draft = Draft::reply(&original, &mine(), false);
        assert!(draft.quoted.ends_with("wrote:\n> Lunch?"), "{}", draft.quoted);
    }

    #[test]
    fn reply_addresses_sender_only() {
        let draft = Draft::reply(&original(), &mine(), false);
        assert_eq!(
            (draft.to, draft.cc),
            (vec![addr(Some("Ann"), "ann@example.com")], vec![])
        );
    }

    #[test]
    fn reply_prefers_reply_to() {
        let mut msg = original();
        msg.reply_to = vec![addr(None, "list@example.com")];
        assert_eq!(
            Draft::reply(&msg, &mine(), false).to,
            vec![addr(None, "list@example.com")]
        );
    }

    #[test]
    fn reply_all_adds_recipients_without_me_or_duplicates() {
        let draft = Draft::reply(&original(), &mine(), true);
        assert_eq!(
            (draft.to, draft.cc),
            (
                vec![
                    addr(Some("Ann"), "ann@example.com"),
                    addr(None, "bob@example.com")
                ],
                vec![addr(None, "cy@example.com")]
            )
        );
    }

    #[test]
    fn reply_to_own_message_goes_to_its_recipients() {
        let mut msg = original();
        msg.envelope.from = vec![me()];
        assert_eq!(
            Draft::reply(&msg, &mine(), false).to,
            vec![addr(None, "bob@example.com")]
        );
    }

    #[test]
    fn reply_keeps_existing_re_prefix() {
        let mut msg = original();
        msg.envelope.subject = Some("RE: Plans".into());
        assert_eq!(Draft::reply(&msg, &mine(), false).subject, "RE: Plans");
    }

    #[test]
    fn reply_adds_re_prefix() {
        assert_eq!(Draft::reply(&original(), &mine(), false).subject, "Re: Plans");
    }

    #[test]
    fn forward_includes_original_headers_and_text() {
        let draft = Draft::forward(&original(), &me_identity());
        let expected = concat!(
            "\n\n---------- Forwarded message ----------\n",
            "From: Ann <ann@example.com>\n",
            "Date: Sat, 20 Nov 2021 22:22:01 +0000\n",
            "Subject: Plans\n",
            "To: Me <me@example.com>, bob@example.com\n",
            "Cc: cy@example.com, ANN@example.com\n",
            "\nLunch?\n\n> earlier\n",
        );
        assert_eq!(
            (draft.subject.as_str(), draft.body().as_str()),
            ("Fwd: Plans", expected)
        );
    }

    #[test]
    fn reply_is_sent_as_the_identity_it_was_addressed_to() {
        let mut identities = mine();
        identities.add(Identity {
            name: Some("Ada".into()),
            reply_to: Some(addr(None, "desk@example.com")),
            ..identity("bob@example.com", "Ada\nExample Ltd\n")
        });
        let draft = Draft::reply(&original(), &identities, false);
        assert_eq!(me_identity().address(), draft.from);
        let mut msg = original();
        msg.envelope.to = vec![addr(None, "bob@example.com")];
        let draft = Draft::reply(&msg, &identities, false);
        let parsed = parse(&build_message(&draft));
        assert_eq!(
            (draft.from.email.as_str(), parsed.reply_to[0].email.as_str()),
            ("bob@example.com", "desk@example.com")
        );
    }

    #[test]
    fn signature_sits_between_the_users_text_and_the_quote() {
        let mut identities = mine();
        identities.add(identity("bob@example.com", "Ada"));
        let mut msg = original();
        msg.envelope.to = vec![addr(None, "bob@example.com")];
        let mut draft = Draft::reply(&msg, &identities, false);
        draft.text = "Hi Ann".into();
        assert_eq!(
            draft.body(),
            "Hi Ann\n-- \nAda\n\nOn Sat, 20 Nov 2021 22:22:01 +0000, Ann <ann@example.com> wrote:\n> Lunch?\n>\n>> earlier"
        );
    }

    #[test]
    fn switching_identity_replaces_the_signature() {
        let mut draft = Draft::forward(&original(), &identity("me@example.com", "Ada"));
        draft.text = "FYI".into();
        let draft = draft.as_identity(&identity("work@example.com", "Bob"));
        let body = draft.body();
        assert_eq!(
            (
                body.matches("\n-- \n").count(),
                body.contains("Ada"),
                body.starts_with("FYI\n-- \nBob\n")
            ),
            (1, false, true)
        );
    }

    #[test]
    fn empty_signature_adds_no_separator() {
        let mut draft = Draft::new(&me_identity());
        draft.text = "Hi".into();
        assert_eq!(draft.body(), "Hi");
    }

    #[test]
    fn reply_all_drops_every_one_of_our_identities() {
        let mut identities = mine();
        identities.add(identity("work@example.com", ""));
        let mut msg = original();
        msg.envelope.to = vec![addr(None, "work@example.com"), addr(None, "bob@example.com")];
        msg.envelope.cc = vec![me(), addr(None, "cy@example.com")];
        let draft = Draft::reply(&msg, &identities, true);
        assert_eq!(
            (draft.from.email.as_str(), draft.to, draft.cc),
            (
                "work@example.com",
                vec![
                    addr(Some("Ann"), "ann@example.com"),
                    addr(None, "bob@example.com")
                ],
                vec![addr(None, "cy@example.com")]
            )
        );
    }

    #[test]
    fn built_message_parses_back() {
        let draft = Draft {
            from: me(),
            to: vec![addr(Some("Zoë"), "zoe@example.com")],
            cc: vec![addr(None, "cy@example.com")],
            subject: "Grüße".into(),
            text: "Hallo Zoë\n".into(),
            signature: String::new(),
            quoted: String::new(),
            in_reply_to: Some("m2@example.com".into()),
            references: vec!["m1@example.com".into(), "m2@example.com".into()],
            reply_to: None,
            attachments: vec![NewAttachment {
                name: "notes.txt".into(),
                content_type: "text/plain".into(),
                data: b"remember".to_vec(),
            }],
        };
        let parsed = parse(&build_message(&draft));
        let envelope = &parsed.envelope;
        assert_eq!(
            (
                &envelope.from,
                &envelope.to,
                &envelope.cc,
                envelope.subject.as_deref(),
                envelope.in_reply_to.as_deref(),
                &envelope.references,
                parsed.text.as_deref(),
                parsed.attachments.len(),
                parsed.attachments[0].name.as_deref(),
            ),
            (
                &vec![me()],
                &draft.to,
                &draft.cc,
                Some("Grüße"),
                Some("m2@example.com"),
                &draft.references,
                Some("Hallo Zoë\r\n"),
                1,
                Some("notes.txt"),
            )
        );
    }

    #[test]
    fn built_message_id_uses_sender_domain() {
        let draft = Draft::forward(&original(), &me_identity());
        let id = parse(&build_message(&draft))
            .envelope
            .message_id
            .unwrap_or_default();
        assert!(id.ends_with("@example.com"), "{id}");
    }

    #[test]
    fn built_message_has_date() {
        let parsed = parse(&build_message(&Draft::forward(&original(), &me_identity())));
        assert!(parsed.envelope.date.is_some());
    }

    fn draft_with_attachment() -> Draft {
        Draft {
            text: "line one\nline two\n".into(),
            attachments: vec![NewAttachment {
                name: "notes.txt".into(),
                content_type: "text/plain".into(),
                data: b"remember".to_vec(),
            }],
            quoted: String::new(),
            signature: String::new(),
            ..Draft::forward(&original(), &me_identity())
        }
    }

    #[test]
    fn body_has_no_bare_line_feeds() {
        let body = build_body(&draft_with_attachment());
        let bare = body
            .iter()
            .enumerate()
            .any(|(i, &b)| b == b'\n' && (i == 0 || body[i - 1] != b'\r'));
        assert!(!bare, "{}", String::from_utf8_lossy(&body));
    }

    #[test]
    fn body_parses_as_the_draft_content() {
        let parsed = parse(&build_body(&draft_with_attachment()));
        assert_eq!(
            (parsed.text.as_deref(), parsed.attachments.len()),
            (Some("line one\r\nline two\r\n"), 1)
        );
    }

    #[test]
    fn signed_message_carries_entity_byte_for_byte() {
        let draft = draft_with_attachment();
        let entity = build_body(&draft);
        let raw = build_signed(&draft, &entity, "-----BEGIN PGP SIGNATURE-----\r\n");
        assert_eq!(
            (parse(&raw).pgp, crate::pgp_payload(&raw)),
            (
                Some(crate::Pgp::MimeSigned),
                Some(crate::PgpPayload::Signed {
                    content: entity,
                    signature: b"-----BEGIN PGP SIGNATURE-----\r\n".to_vec()
                })
            )
        );
    }

    #[test]
    fn signed_message_keeps_headers() {
        let draft = draft_with_attachment();
        let parsed = parse(&build_signed(&draft, &build_body(&draft), "sig"));
        assert_eq!(parsed.envelope.subject.as_deref(), Some("Fwd: Plans"));
    }

    #[test]
    fn encrypted_message_carries_armored_payload() {
        let armored = "-----BEGIN PGP MESSAGE-----\r\n\r\nabc\r\n-----END PGP MESSAGE-----\r\n";
        let raw = build_encrypted(&draft_with_attachment(), armored);
        assert_eq!(
            (parse(&raw).pgp, crate::pgp_payload(&raw)),
            (
                Some(crate::Pgp::MimeEncrypted),
                Some(crate::PgpPayload::Encrypted(armored.as_bytes().to_vec()))
            )
        );
    }
}
