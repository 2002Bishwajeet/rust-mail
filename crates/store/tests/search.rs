mod common;

use std::time::{Duration, Instant};

use common::{Fixture, address, mailbox, message, open};
use engine::{AccountId, MessageId, MessageSummary};

fn add(fixture: &mut Fixture, messages: &[MessageSummary]) -> Vec<MessageId> {
    fixture.store.add_messages(fixture.inbox, messages).unwrap()
}

fn found(fixture: &Fixture, query: &str) -> Vec<MessageId> {
    fixture
        .store
        .search(query, 50)
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect()
}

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
    add(&mut fixture, &[message(1, "Quarterly results")]);
    assert_eq!(found(&fixture, "quarterly lunch"), []);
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
fn blank_query_finds_nothing() {
    let mut fixture = open();
    add(&mut fixture, &[message(1, "Hi")]);
    assert_eq!(found(&fixture, "  - "), []);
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
    assert_eq!(fixture.store.search("invoice", 3).unwrap().len(), 3);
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
    ];
    fixture.store.search(queries[0], 50).unwrap();
    let slowest = queries
        .iter()
        .map(|query| {
            let start = Instant::now();
            let results = fixture.store.search(query, 50).unwrap();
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
