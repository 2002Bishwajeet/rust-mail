use engine::Address;

pub(crate) fn sender(from: Option<&Address>) -> String {
    from.map_or_else(
        || "(no sender)".to_owned(),
        |from| {
            from.name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| from.email.clone())
        },
    )
}

pub(crate) fn subject(subject: Option<&str>) -> String {
    subject
        .filter(|subject| !subject.trim().is_empty())
        .unwrap_or("(no subject)")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ada(name: Option<&str>) -> Address {
        Address {
            name: name.map(Into::into),
            email: "ada@example.org".into(),
        }
    }

    #[test]
    fn a_sender_is_their_name_or_else_their_address() {
        assert_eq!(
            [
                sender(Some(&ada(Some("Ada Lovelace")))),
                sender(Some(&ada(None))),
                sender(Some(&ada(Some("  ")))),
            ],
            ["Ada Lovelace", "ada@example.org", "ada@example.org"]
        );
    }

    #[test]
    fn missing_senders_and_blank_subjects_say_so() {
        assert_eq!(
            (sender(None), subject(None), subject(Some(" \t"))),
            ("(no sender)".into(), "(no subject)".into(), "(no subject)".into())
        );
    }
}
