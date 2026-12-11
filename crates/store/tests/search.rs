mod common;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::{Fixture, address, mailbox, message, open, search};
use engine::{
    AccountId, Day, Flags, MessageId, MessageSummary, Query, ServerHit, SyncState, Uid, UidValidity,
};
use mail_store::{Found, Order};

fn add(fixture: &mut Fixture, messages: &[MessageSummary]) -> Vec<MessageId> {
    fixture.store.add_messages(fixture.inbox, messages).unwrap()
}

fn found(fixture: &Fixture, query: &str) -> Vec<MessageId> {
    id_list(&search(&fixture.store, query, 50))
}

fn id_list(messages: &[mail_store::StoredMessage]) -> Vec<MessageId> {
    messages.iter().map(|m| m.id).collect()
}

fn find(fixture: &Fixture, query: &str, order: Order) -> Found {
    fixture.store.search(&Query::parse(query), order, 50).unwrap()
}

fn on(year: i16, month: i8, day: i8) -> SystemTime {
    let seconds = Day::new(year, month, day).unwrap().unix_seconds();
    UNIX_EPOCH + Duration::from_secs(u64::try_from(seconds).unwrap() + 12 * 3600)
}

fn dated(uid: u32, subject: &str, date: SystemTime) -> MessageSummary {
    let mut m = message(uid, subject);
    m.envelope.date = Some(date);
    m
}

fn with_flags(uid: u32, subject: &str, flags: Flags) -> MessageSummary {
    MessageSummary {
        flags,
        ..message(uid, subject)
    }
}

const ATTACHED: &[u8] = b"From: bob@example.com\r\nSubject: Report\r\nMIME-Version: 1.0\r\n\
    Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\n\
    Figures attached.\r\n--b\r\nContent-Type: application/pdf\r\n\
    Content-Disposition: attachment; filename=q3.pdf\r\n\r\nPDF\r\n--b--\r\n";

#[test]
fn finds_by_subject() {
    let mut fixture = open();
    let ids = add(
        &mut fixture,
        &[message(1, "Invoice for March"), message(2, "Lunch")],
    );
    assert_eq!(found(&fixture, "invoice"), [ids[0]]);
}

#[test]
fn finds_by_sender_name_and_address() {
    let mut fixture = open();
    let mut from_carol = message(2, "Hi");
    from_carol.envelope.from[0].name = Some("Carol Jones".into());
    from_carol.envelope.from[0].email = "carol@corp.example".into();
    let ids = add(&mut fixture, &[message(1, "Hi"), from_carol]);
    assert_eq!(
        (found(&fixture, "jones"), found(&fixture, "carol@corp")),
        (vec![ids[1]], vec![ids[1]])
    );
}

#[test]
fn finds_by_cc_recipient() {
    let mut fixture = open();
    let mut copied = message(2, "Hi");
    copied.envelope.cc = vec![address("erin@example.org")];
    let ids = add(&mut fixture, &[message(1, "Hi"), copied]);
    assert_eq!(found(&fixture, "erin"), [ids[1]]);
}

#[test]
fn finds_by_body_once_fetched() {
    let mut fixture = open();
    let id = add(&mut fixture, &[message(1, "Hi")])[0];
    fixture
        .store
        .set_body(id, b"raw", "the pelican lands at noon")
        .unwrap();
    assert_eq!(found(&fixture, "pelican"), [id]);
}

#[test]
fn body_text_keeps_the_envelope_searchable() {
    let mut fixture = open();
    let id = add(&mut fixture, &[message(1, "Invoice")])[0];
    fixture.store.set_body(id, b"raw", "see attached").unwrap();
    assert_eq!(found(&fixture, "invoice"), [id]);
}

#[test]
fn last_word_matches_as_a_prefix() {
    let mut fixture = open();
    let ids = add(&mut fixture, &[message(1, "Quarterly results")]);
    assert_eq!(found(&fixture, "quarterly res"), ids);
}

#[test]
fn single_letter_matches_only_a_whole_word() {
    let mut fixture = open();
    let ids = add(&mut fixture, &[message(1, "Plan B"), message(2, "Budget")]);
    assert_eq!(found(&fixture, "b"), [ids[0]]);
}

#[test]
fn every_word_must_match() {
    let mut fixture = open();
    let ids = add(
        &mut fixture,
        &[message(1, "Quarterly results"), message(2, "Quarterly lunch")],
    );
    assert_eq!(found(&fixture, "quarterly lunch"), [ids[1]]);
}

#[test]
fn search_ignores_case_and_accents() {
    let mut fixture = open();
    let ids = add(&mut fixture, &[message(1, "Café meeting")]);
    assert_eq!(found(&fixture, "CAFE"), ids);
}

#[test]
fn better_match_ranks_first() {
    let mut fixture = open();
    let ids = add(
        &mut fixture,
        &[message(1, "Notes from the long offsite"), message(2, "Invoice")],
    );
    fixture
        .store
        .set_body(
            ids[0],
            b"raw",
            "agenda travel budget venue catering schedule invoice speakers parking wifi",
        )
        .unwrap();
    fixture
        .store
        .set_body(ids[1], b"raw", "invoice attached, invoice due")
        .unwrap();
    assert_eq!(found(&fixture, "invoice"), [ids[1], ids[0]]);
}

#[test]
fn fts_syntax_in_the_query_is_plain_text() {
    let mut fixture = open();
    let ids = add(&mut fixture, &[message(1, "NOT \"this\" (or) that*")]);
    assert_eq!(found(&fixture, "NOT \"this (or) that* -"), ids);
}

#[test]
fn blank_query_lists_the_newest_mail() {
    let mut fixture = open();
    let ids = add(
        &mut fixture,
        &[dated(1, "Old", on(2026, 1, 1)), dated(2, "New", on(2026, 2, 1))],
    );
    assert_eq!(found(&fixture, "  - "), [ids[1], ids[0]]);
}

#[test]
fn from_matches_only_the_sender() {
    let mut fixture = open();
    let mut from_carol = message(2, "Hi bob");
    from_carol.envelope.from[0].email = "carol@corp.example".into();
    let ids = add(&mut fixture, &[message(1, "Hi carol"), from_carol]);
    assert_eq!(found(&fixture, "from:carol"), [ids[1]]);
}

#[test]
fn to_matches_to_and_cc_recipients() {
    let mut fixture = open();
    let mut copied = message(2, "Hi");
    copied.envelope.cc = vec![address("erin@example.org")];
    let mut sent = message(3, "Hi");
    sent.envelope.to = vec![address("erin@example.org")];
    let mut from_erin = message(4, "Hi");
    from_erin.envelope.from = vec![address("erin@example.org")];
    let ids = add(&mut fixture, &[message(1, "Hi"), copied, sent, from_erin]);
    let mut hits = found(&fixture, "to:erin");
    hits.sort();
    assert_eq!(hits, [ids[1], ids[2]]);
}

#[test]
fn subject_matches_a_phrase_in_the_subject_only() {
    let mut fixture = open();
    let ids = add(
        &mut fixture,
        &[
            message(1, "Notes on the budget review"),
            message(2, "Review the budget"),
        ],
    );
    fixture
        .store
        .set_body(ids[1], b"raw", "the budget review is Friday")
        .unwrap();
    assert_eq!(found(&fixture, "subject:\"budget review\""), [ids[0]]);
}

#[test]
fn body_matches_the_body_only() {
    let mut fixture = open();
    let ids = add(&mut fixture, &[message(1, "Pelican"), message(2, "Hi")]);
    fixture
        .store
        .set_body(ids[1], b"raw", "the pelican lands")
        .unwrap();
    assert_eq!(found(&fixture, "body:pelican"), [ids[1]]);
}

#[test]
fn has_attachment_finds_messages_whose_body_lists_one() {
    let mut fixture = open();
    let ids = add(&mut fixture, &[message(1, "Report"), message(2, "Report")]);
    fixture.store.save_body(ids[0], ATTACHED).unwrap();
    fixture
        .store
        .save_body(ids[1], b"Subject: Report\r\n\r\nNo figures.\r\n")
        .unwrap();
    assert_eq!(found(&fixture, "has:attachment report"), [ids[0]]);
}

#[test]
fn has_attachment_finds_a_message_stored_without_its_attachments() {
    let mut fixture = open();
    let ids = add(&mut fixture, &[message(1, "Report")]);
    let readable = String::from_utf8_lossy(ATTACHED).replace("PDF\r\n", "");
    fixture
        .store
        .save_text_parts(ids[0], readable.as_bytes())
        .unwrap();
    assert_eq!(found(&fixture, "has:attachment"), [ids[0]]);
}

#[test]
fn is_filters_by_read_and_starred_state() {
    let mut fixture = open();
    let read = Flags {
        seen: true,
        ..Flags::default()
    };
    let starred = Flags {
        flagged: true,
        ..Flags::default()
    };
    let ids = add(
        &mut fixture,
        &[
            with_flags(1, "Hi", Flags::default()),
            with_flags(2, "Hi", read),
            with_flags(3, "Hi", starred),
        ],
    );
    let mut unread = found(&fixture, "is:unread");
    unread.sort();
    assert_eq!(
        (
            unread,
            found(&fixture, "is:read hi"),
            found(&fixture, "is:starred")
        ),
        (vec![ids[0], ids[2]], vec![ids[1]], vec![ids[2]])
    );
}

#[test]
fn before_and_after_bound_the_date() {
    let mut fixture = open();
    let ids = add(
        &mut fixture,
        &[
            dated(1, "Hi", on(2026, 3, 1)),
            dated(2, "Hi", on(2026, 3, 15)),
            dated(3, "Hi", on(2026, 4, 1)),
            message(4, "Hi"),
        ],
    );
    assert_eq!(found(&fixture, "after:2026-03-15 before:2026/4/1"), [ids[1]]);
}

#[test]
fn or_matches_either_side() {
    let mut fixture = open();
    let ids = add(
        &mut fixture,
        &[message(1, "Invoice"), message(2, "Receipt"), message(3, "Lunch")],
    );
    let mut hits = found(&fixture, "invoice OR receipt");
    hits.sort();
    assert_eq!(hits, [ids[0], ids[1]]);
}

#[test]
fn or_mixes_words_and_filters() {
    let mut fixture = open();
    let starred = Flags {
        flagged: true,
        ..Flags::default()
    };
    let ids = add(
        &mut fixture,
        &[
            message(1, "Invoice"),
            with_flags(2, "Lunch", starred),
            message(3, "Lunch"),
        ],
    );
    let mut hits = found(&fixture, "invoice OR is:starred");
    hits.sort();
    assert_eq!(hits, [ids[0], ids[1]]);
}

#[test]
fn parentheses_group_alternatives() {
    let mut fixture = open();
    let ids = add(
        &mut fixture,
        &[
            message(1, "March invoice"),
            message(2, "March receipt"),
            message(3, "April invoice"),
        ],
    );
    let mut hits = found(&fixture, "march (invoice OR receipt)");
    hits.sort();
    assert_eq!(hits, [ids[0], ids[1]]);
}

#[test]
fn minus_excludes_a_word() {
    let mut fixture = open();
    let ids = add(
        &mut fixture,
        &[message(1, "Invoice draft"), message(2, "Invoice final")],
    );
    assert_eq!(found(&fixture, "invoice -draft"), [ids[1]]);
}

#[test]
fn minus_alone_excludes_from_everything() {
    let mut fixture = open();
    let ids = add(&mut fixture, &[message(1, "Spam offer"), message(2, "Lunch")]);
    assert_eq!(found(&fixture, "-spam"), [ids[1]]);
}

#[test]
fn minus_excludes_a_filter_or_a_group() {
    let mut fixture = open();
    let read = Flags {
        seen: true,
        ..Flags::default()
    };
    let ids = add(
        &mut fixture,
        &[
            with_flags(1, "Invoice", read),
            message(2, "Invoice"),
            message(3, "Invoice receipt"),
        ],
    );
    assert_eq!(found(&fixture, "invoice -is:read -(receipt OR lunch)"), [ids[1]]);
}

#[test]
fn newest_order_sorts_by_date() {
    let mut fixture = open();
    let ids = add(
        &mut fixture,
        &[
            dated(1, "Invoice invoice invoice", on(2026, 1, 1)),
            dated(2, "Invoice and more words", on(2026, 2, 1)),
        ],
    );
    let found = find(&fixture, "invoice", Order::Newest);
    assert_eq!(id_list(&found.messages), [ids[1], ids[0]]);
}

#[test]
fn no_message_with_every_word_falls_back_to_any_word_best_first() {
    let mut fixture = open();
    let mut messages = vec![
        message(1, "Quarterly report"),
        message(2, "Lunch with the team on Friday"),
        message(3, "Quarterly results report"),
    ];
    messages.extend((4..=10).map(|uid| message(uid, "Notes")));
    let ids = add(&mut fixture, &messages);
    let found = find(&fixture, "quarterly results lunch", Order::Relevance);
    assert_eq!(
        (found.any_word, id_list(&found.messages)[0], found.messages.len()),
        (true, ids[2], 3)
    );
}

#[test]
fn any_word_fallback_keeps_the_operators() {
    let mut fixture = open();
    let mut from_carol = message(2, "Quarterly");
    from_carol.envelope.from[0].email = "carol@example.com".into();
    let ids = add(&mut fixture, &[message(1, "Quarterly"), from_carol]);
    let found = find(&fixture, "from:carol quarterly lunch", Order::Relevance);
    assert_eq!((found.any_word, id_list(&found.messages)), (true, vec![ids[1]]));
}

#[test]
fn a_match_on_every_word_is_not_a_fallback() {
    let mut fixture = open();
    add(&mut fixture, &[message(1, "Quarterly lunch")]);
    assert!(!find(&fixture, "quarterly lunch", Order::Relevance).any_word);
}

#[test]
fn a_fallback_that_finds_nothing_is_not_reported() {
    let mut fixture = open();
    add(&mut fixture, &[message(1, "Quarterly report")]);
    let found = find(&fixture, "zebra quokka", Order::Relevance);
    assert_eq!((found.any_word, found.messages.len()), (false, 0));
}

fn hit(mailbox: &str, uid: u32, subject: &str) -> ServerHit {
    ServerHit {
        account: AccountId(1),
        mailbox: mailbox.into(),
        uid_validity: UidValidity::new(1).unwrap(),
        summary: message(uid, subject),
    }
}

/// A store whose INBOX was last synced under UIDVALIDITY 1.
fn synced() -> Fixture {
    let mut fixture = open();
    let mut inbox = mailbox("INBOX");
    inbox.sync = Some(SyncState {
        uid_validity: UidValidity::new(1).unwrap(),
        uid_next: Uid::new(10).unwrap(),
        message_count: 3,
        highest_modseq: None,
    });
    fixture.store.save_mailbox(AccountId(1), &inbox).unwrap();
    fixture
}

#[test]
fn widening_adds_what_only_the_server_found_after_the_local_results() {
    let mut fixture = synced();
    let ids = add(
        &mut fixture,
        &[message(1, "Invoice"), message(2, "Lunch"), message(3, "Notes")],
    );
    let mut found = find(&fixture, "invoice", Order::Relevance);
    let hits = vec![
        hit("INBOX", 1, "Invoice"),
        hit("INBOX", 2, "Lunch"),
        hit("INBOX", 9, "Invoice from the server"),
    ];
    let query = Query::parse("invoice");
    fixture.store.widen(&query, &mut found, hits.clone()).unwrap();
    fixture.store.widen(&query, &mut found, hits).unwrap();
    assert_eq!(
        (id_list(&found.messages), found.server.len()),
        (vec![ids[0], ids[1]], 1)
    );
}

#[test]
fn a_server_hit_in_an_unknown_mailbox_is_kept_as_it_came() {
    let mut fixture = synced();
    add(&mut fixture, &[message(1, "Invoice")]);
    let mut found = find(&fixture, "invoice", Order::Relevance);
    let other = hit("Lists/rust", 1, "Invoice");
    widen(&fixture, "invoice", &mut found, vec![other.clone()]);
    assert_eq!(found.server, [other]);
}

#[test]
fn a_server_hit_under_another_uid_validity_is_kept_as_it_came() {
    let mut fixture = synced();
    add(&mut fixture, &[message(1, "Invoice"), message(5, "Lunch")]);
    let mut found = find(&fixture, "invoice", Order::Relevance);
    let local = id_list(&found.messages);
    let renumbered = ServerHit {
        uid_validity: UidValidity::new(2).unwrap(),
        ..hit("INBOX", 5, "Invoice, renumbered")
    };
    widen(&fixture, "invoice", &mut found, vec![renumbered.clone()]);
    assert_eq!(
        (id_list(&found.messages), found.server),
        (local, vec![renumbered])
    );
}

fn widen(fixture: &Fixture, query: &str, found: &mut Found, hits: Vec<ServerHit>) {
    fixture.store.widen(&Query::parse(query), found, hits).unwrap();
}

#[test]
fn widening_leaves_out_a_stored_hit_that_a_negated_word_excludes() {
    let mut fixture = synced();
    add(&mut fixture, &[message(1, "Invoice draft")]);
    let mut found = find(&fixture, "invoice -draft", Order::Relevance);
    widen(
        &fixture,
        "invoice -draft",
        &mut found,
        vec![hit("INBOX", 1, "Invoice draft")],
    );
    assert_eq!((found.messages.len(), found.server.len()), (0, 0));
}

#[test]
fn widening_leaves_out_a_stored_hit_whose_fetched_body_rules_it_out() {
    let mut fixture = synced();
    let ids = add(
        &mut fixture,
        &[message(1, "Invoice"), message(2, "Lunch"), message(3, "Notes")],
    );
    fixture.store.set_body(ids[0], b"raw", "Paid in full.").unwrap();
    fixture
        .store
        .set_body(ids[1], b"raw", "Noon at the usual place.")
        .unwrap();
    let mut found = find(&fixture, "has:attachment OR budget", Order::Relevance);
    let hits = vec![
        hit("INBOX", 1, "Invoice"),
        hit("INBOX", 2, "Lunch"),
        hit("INBOX", 3, "Notes"),
    ];
    widen(&fixture, "has:attachment OR budget", &mut found, hits);
    assert_eq!(id_list(&found.messages), [ids[2]]);
}

#[test]
fn removed_message_leaves_the_index() {
    let mut fixture = open();
    let id = add(&mut fixture, &[message(1, "Invoice")])[0];
    fixture.store.remove_message(id).unwrap();
    assert_eq!(found(&fixture, "invoice"), []);
}

#[test]
fn message_in_two_mailboxes_is_one_hit() {
    let mut fixture = open();
    let id = add(&mut fixture, &[message(1, "Invoice")])[0];
    let archive = fixture
        .store
        .save_mailbox(AccountId(1), &mailbox("Archive"))
        .unwrap();
    let copy = fixture
        .store
        .add_messages(archive, &[message(1, "Invoice")])
        .unwrap()[0];
    assert_eq!((copy, found(&fixture, "invoice")), (id, vec![id]));
}

#[test]
fn limit_caps_the_results() {
    let mut fixture = open();
    let messages: Vec<_> = (1..=5).map(|uid| message(uid, "Invoice")).collect();
    add(&mut fixture, &messages);
    assert_eq!(search(&fixture.store, "invoice", 3).len(), 3);
}

/// Deterministic xorshift so the corpus is the same on every run.
fn next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn words(state: &mut u64, vocabulary: &[String], count: usize) -> String {
    let picked: Vec<&str> = (0..count)
        .map(|_| vocabulary[next(state) as usize % vocabulary.len()].as_str())
        .collect();
    picked.join(" ")
}

#[test]
fn searches_ten_thousand_messages_in_under_50_ms() {
    let mut fixture = open();
    let vocabulary: Vec<String> = (0..5000).map(|i| format!("w{i:x}ord")).collect();
    let mut state = 0x2545_f491_4f6c_dd1d;
    let messages: Vec<MessageSummary> = (1..=10_000)
        .map(|uid| {
            let mut m = message(uid, &words(&mut state, &vocabulary, 6));
            m.envelope.from[0].email = format!("sender{}@example.com", uid % 300);
            m
        })
        .collect();
    let ids = add(&mut fixture, &messages);
    for id in ids {
        let body = words(&mut state, &vocabulary, 150);
        fixture.store.set_body(id, body.as_bytes(), &body).unwrap();
    }
    let queries = [
        "w1ord",
        "sender42",
        "w2a w3",
        "w10ord w20ord",
        "example",
        "w3",
        "wf",
        "is:unread",
        "-w1ord",
        "from:sender42 (w2a OR w3) -is:starred",
        "w10ord w20ord w30ord",
    ];
    search(&fixture.store, queries[0], 50);
    let slowest = queries
        .iter()
        .map(|query| {
            let start = Instant::now();
            let results = search(&fixture.store, query, 50);
            assert!(!results.is_empty(), "{query}");
            start.elapsed()
        })
        .max()
        .unwrap();
    assert!(
        slowest < Duration::from_millis(50),
        "slowest search took {slowest:?}"
    );
}
