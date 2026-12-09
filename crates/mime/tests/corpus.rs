//! Snapshot of everything the reader sees for each message in `tests/corpus/`.

use std::fmt::Write;
use std::time::UNIX_EPOCH;

use engine::Address;
use mail_mime::{ParsedMessage, html_to_text, parse, sanitize_html};

#[test]
fn corpus() {
    insta::glob!("corpus/*.eml", |path| {
        let raw = std::fs::read(path).expect("corpus file is readable");
        insta::assert_snapshot!(render(&parse(&raw)));
    });
}

fn render(msg: &ParsedMessage) -> String {
    let envelope = &msg.envelope;
    let mut out = String::new();
    let field = |out: &mut String, name: &str, value: &str| writeln!(out, "{name}: {value}").unwrap();
    field(&mut out, "from", &addresses(&envelope.from));
    field(&mut out, "to", &addresses(&envelope.to));
    field(&mut out, "cc", &addresses(&envelope.cc));
    field(&mut out, "reply-to", &addresses(&msg.reply_to));
    field(&mut out, "subject", envelope.subject.as_deref().unwrap_or("-"));
    let date = envelope
        .date
        .map(|d| d.duration_since(UNIX_EPOCH).unwrap().as_secs().to_string());
    field(&mut out, "date", date.as_deref().unwrap_or("-"));
    field(
        &mut out,
        "message-id",
        envelope.message_id.as_deref().unwrap_or("-"),
    );
    field(
        &mut out,
        "in-reply-to",
        envelope.in_reply_to.as_deref().unwrap_or("-"),
    );
    field(&mut out, "references", &envelope.references.join(" "));
    field(&mut out, "pgp", &format!("{:?}", msg.pgp));
    writeln!(out, "attachments:").unwrap();
    for a in &msg.attachments {
        writeln!(
            out,
            "  - {} | {} | {} bytes | cid {}",
            a.name.as_deref().unwrap_or("-"),
            a.content_type,
            a.size,
            a.content_id.as_deref().unwrap_or("-")
        )
        .unwrap();
    }
    if let Some(text) = &msg.text {
        writeln!(out, "--- text ---\n{text}").unwrap();
    }
    if let Some(html) = &msg.html {
        let clean = sanitize_html(html, &msg.attachments);
        writeln!(out, "--- sanitized html ---\n{}", clean.html).unwrap();
        writeln!(out, "--- remote resources ---").unwrap();
        for (i, url) in clean.remote_resources.iter().enumerate() {
            writeln!(out, "  remote:{i} = {url}").unwrap();
        }
        writeln!(out, "--- html as text ---\n{}", html_to_text(&clean.html)).unwrap();
    }
    out
}

fn addresses(list: &[Address]) -> String {
    list.iter()
        .map(|a| match &a.name {
            Some(name) => format!("{name} <{}>", a.email),
            None => a.email.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}
