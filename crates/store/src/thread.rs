use engine::{AccountId, Envelope};
use rusqlite::{OptionalExtension, Transaction, params};

const REPLY_PREFIXES: [&str; 6] = ["re", "aw", "sv", "fw", "fwd", "wg"];

/// The subject with reply and forward prefixes (`Re:`, `Fwd:`, `Re[2]:`, …) removed, whitespace
/// collapsed and lowercased, and whether any prefix was there.
pub(crate) fn base_subject(subject: &str) -> (String, bool) {
    let mut rest = subject.trim();
    let mut prefixed = false;
    while let Some((prefix, tail)) = rest.split_once(':') {
        let word = prefix
            .trim()
            .trim_end_matches(|c: char| c == ']' || c == '[' || c.is_ascii_digit());
        if !REPLY_PREFIXES.iter().any(|p| word.eq_ignore_ascii_case(p)) {
            break;
        }
        prefixed = true;
        rest = tail;
    }
    let words: Vec<&str> = rest.split_whitespace().collect();
    (words.join(" ").to_lowercase(), prefixed)
}

/// Puts the just-inserted message `id` into a thread: the threads of the messages it names in
/// In-Reply-To/References, of the messages that name it, and of copies with the same Message-ID,
/// merged into one. A reply that links to nothing stored joins the latest thread with the same
/// base subject; anything else starts its own thread.
pub(crate) fn assign(
    tx: &Transaction,
    account: AccountId,
    id: u64,
    envelope: &Envelope,
) -> rusqlite::Result<()> {
    let (subject, prefixed) = base_subject(envelope.subject.as_deref().unwrap_or(""));
    let mut threads: Vec<u64> = Vec::new();
    let mut by_message_id = tx.prepare_cached(
        "SELECT thread_id FROM messages WHERE account_id = ?1 AND message_id = ?2 AND id != ?3",
    )?;
    let named = envelope
        .message_id
        .iter()
        .chain(&envelope.in_reply_to)
        .chain(&envelope.references);
    for message_id in named {
        for thread in by_message_id.query_map(params![account.0, message_id, id], |r| r.get(0))? {
            threads.push(thread?);
        }
    }
    if let Some(own) = &envelope.message_id {
        let mut naming_us = tx.prepare_cached(
            "SELECT m.thread_id FROM message_refs r JOIN messages m ON m.id = r.message_id
             WHERE r.ref = ?2 AND m.account_id = ?1",
        )?;
        for thread in naming_us.query_map(params![account.0, own], |r| r.get(0))? {
            threads.push(thread?);
        }
    }
    let is_reply = prefixed || envelope.in_reply_to.is_some() || !envelope.references.is_empty();
    if threads.is_empty() && is_reply && !subject.is_empty() {
        let latest: Option<u64> = tx
            .query_row(
                "SELECT thread_id FROM messages WHERE account_id = ?1 AND thread_subject = ?2
                 AND id != ?3 ORDER BY date DESC, id DESC LIMIT 1",
                params![account.0, subject, id],
                |r| r.get(0),
            )
            .optional()?;
        threads.extend(latest);
    }
    let thread = threads.iter().copied().min().unwrap_or(id);
    for other in threads.iter().filter(|&&t| t != thread) {
        tx.execute(
            "UPDATE messages SET thread_id = ?1 WHERE thread_id = ?2",
            params![thread, other],
        )?;
    }
    tx.execute(
        "UPDATE messages SET thread_id = ?1, thread_subject = ?2 WHERE id = ?3",
        params![thread, subject, id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::base_subject;

    #[test]
    fn strips_stacked_reply_and_forward_prefixes() {
        assert_eq!(
            base_subject("Re: FWD:  re[2]: Lunch  plans"),
            ("lunch plans".into(), true)
        );
    }

    #[test]
    fn plain_subject_is_not_a_reply() {
        assert_eq!(base_subject("Lunch plans"), ("lunch plans".into(), false));
    }

    #[test]
    fn colon_inside_a_subject_is_kept() {
        assert_eq!(base_subject("Agenda: Monday"), ("agenda: monday".into(), false));
    }

    #[test]
    fn word_that_starts_like_a_prefix_is_kept() {
        assert_eq!(base_subject("Release: 1.0"), ("release: 1.0".into(), false));
    }
}
