//! What the three-pane window lists (#13): a mailbox's threads, newest first, and unread counts.

mod common;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::{Fixture, mailbox, message, open};
use engine::{AccountId, Flags, MessageId, MessageSummary, ThreadId, Uid};
use mail_store::ThreadRow;

fn at(uid: u32, subject: &str, seconds: u64) -> MessageSummary {
    let mut m = message(uid, subject);
    m.envelope.date = Some(UNIX_EPOCH + Duration::from_secs(seconds));
    m
}

fn reply(uid: u32, seconds: u64, parent: u32) -> MessageSummary {
    let mut m = at(uid, "Re: Lunch", seconds);
    m.envelope.in_reply_to = Some(format!("{parent}@example.com"));
    m
}

fn add(fixture: &mut Fixture, messages: &[MessageSummary]) -> Vec<MessageId> {
    fixture.store.add_messages(fixture.inbox, messages).unwrap()
}

fn thread_of(fixture: &Fixture, id: MessageId) -> ThreadId {
    fixture.store.message(id).unwrap().unwrap().thread
}

fn rows(fixture: &Fixture) -> Vec<ThreadRow> {
    let threads = fixture.store.threads(fixture.inbox).unwrap();
    fixture.store.thread_rows(fixture.inbox, &threads).unwrap()
}

fn uid(n: u32) -> Uid {
    Uid::new(n).unwrap()
}

#[test]
fn threads_are_listed_newest_first() {
    let mut fixture = open();
    let ids = add(
        &mut fixture,
        &[at(1, "Old", 100), at(2, "New", 300), at(3, "Middle", 200)],
    );
    let expected: Vec<ThreadId> = [ids[1], ids[2], ids[0]]
        .iter()
        .map(|&id| thread_of(&fixture, id))
        .collect();
    assert_eq!(fixture.store.threads(fixture.inbox).unwrap(), expected);
}

#[test]
fn a_thread_is_listed_once_by_its_newest_message() {
    let mut fixture = open();
    let ids = add(&mut fixture, &[at(1, "Lunch", 100), reply(2, 200, 1)]);
    let rows = rows(&fixture);
    assert_eq!(
        rows.iter()
            .map(|row| (row.message, row.uid, row.count))
            .collect::<Vec<_>>(),
        [(ids[1], Some(uid(2)), 2)]
    );
}

#[test]
fn a_row_shows_the_newest_messages_sender_subject_and_date() {
    let mut fixture = open();
    let mut answer = reply(2, 200, 1);
    answer.envelope.from[0].email = "carol@example.com".into();
    add(&mut fixture, &[at(1, "Lunch", 100), answer]);
    let row = rows(&fixture).remove(0);
    assert_eq!(
        (row.from[0].email.as_str(), row.subject.as_deref(), row.date),
        (
            "carol@example.com",
            Some("Re: Lunch"),
            Some(UNIX_EPOCH + Duration::from_secs(200))
        )
    );
}

#[test]
fn a_thread_is_unread_and_flagged_when_any_of_its_messages_is() {
    let mut fixture = open();
    let mut first = at(1, "Lunch", 100);
    first.flags.flagged = true;
    let mut second = reply(2, 200, 1);
    second.flags.seen = true;
    add(&mut fixture, &[first, second]);
    let row = rows(&fixture).remove(0);
    assert_eq!((row.unread, row.flagged), (true, true));
}

#[test]
fn a_read_unflagged_thread_says_so() {
    let mut fixture = open();
    let mut seen = at(1, "Lunch", 100);
    seen.flags.seen = true;
    add(&mut fixture, &[seen]);
    let row = rows(&fixture).remove(0);
    assert_eq!((row.unread, row.flagged), (false, false));
}

#[test]
fn rows_come_back_in_the_order_asked_for() {
    let mut fixture = open();
    let ids = add(&mut fixture, &[at(1, "A", 100), at(2, "B", 200), at(3, "C", 300)]);
    let asked: Vec<ThreadId> = [ids[0], ids[2], ids[1]]
        .iter()
        .map(|&id| thread_of(&fixture, id))
        .collect();
    let rows = fixture.store.thread_rows(fixture.inbox, &asked).unwrap();
    assert_eq!(rows.iter().map(|row| row.thread).collect::<Vec<_>>(), asked);
}

#[test]
fn a_thread_counts_only_its_messages_in_the_mailbox() {
    let mut fixture = open();
    let ids = add(&mut fixture, &[at(1, "Lunch", 100)]);
    let sent = fixture
        .store
        .save_mailbox(AccountId(1), &mailbox("Sent"))
        .unwrap();
    fixture.store.add_messages(sent, &[reply(7, 200, 1)]).unwrap();
    let row = rows(&fixture).remove(0);
    assert_eq!((row.message, row.count), (ids[0], 1));
}

#[test]
fn a_thread_in_another_mailbox_only_is_not_listed() {
    let mut fixture = open();
    let sent = fixture
        .store
        .save_mailbox(AccountId(1), &mailbox("Sent"))
        .unwrap();
    fixture.store.add_messages(sent, &[at(7, "Hello", 100)]).unwrap();
    assert_eq!(fixture.store.threads(fixture.inbox).unwrap(), []);
}

#[test]
fn messages_without_a_date_are_listed_last() {
    let mut fixture = open();
    let ids = add(&mut fixture, &[message(1, "Undated"), at(2, "Dated", 100)]);
    let threads = fixture.store.threads(fixture.inbox).unwrap();
    assert_eq!(threads.last(), Some(&thread_of(&fixture, ids[0])));
}

#[test]
fn a_threads_messages_in_the_mailbox_come_oldest_first_with_their_copy_there() {
    let mut fixture = open();
    let ids = add(
        &mut fixture,
        &[at(1, "Lunch", 100), at(2, "Other", 150), reply(3, 200, 1)],
    );
    let sent = fixture
        .store
        .save_mailbox(AccountId(1), &mailbox("Sent"))
        .unwrap();
    fixture.store.add_messages(sent, &[reply(7, 300, 1)]).unwrap();
    let thread = thread_of(&fixture, ids[0]);
    let found: Vec<_> = fixture
        .store
        .thread_messages(fixture.inbox, thread)
        .unwrap()
        .into_iter()
        .map(|message| (message.id, message.mailbox, message.uid))
        .collect();
    assert_eq!(
        found,
        [
            (ids[0], fixture.inbox, Some(uid(1))),
            (ids[2], fixture.inbox, Some(uid(3)))
        ]
    );
}

#[test]
fn each_mailbox_comes_with_its_unseen_messages_counted() {
    let mut fixture = open();
    let mut seen = at(2, "Seen", 200);
    seen.flags = Flags {
        seen: true,
        ..Flags::default()
    };
    add(
        &mut fixture,
        &[at(1, "Unseen", 100), seen, at(3, "Also unseen", 300)],
    );
    let sent = fixture
        .store
        .save_mailbox(AccountId(1), &mailbox("Sent"))
        .unwrap();
    let counts: Vec<_> = fixture
        .store
        .mailboxes_with_unread(AccountId(1))
        .unwrap()
        .into_iter()
        .map(|(id, mailbox, unread)| (id, mailbox.name, unread))
        .collect();
    assert_eq!(
        counts,
        [(fixture.inbox, "INBOX".into(), 2), (sent, "Sent".into(), 0)]
    );
}

#[test]
fn lists_and_pages_ten_thousand_messages_quickly() {
    let mut fixture = open();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let messages: Vec<MessageSummary> = (1..=10_000)
        .map(|n| at(n, &format!("Subject {n}"), now - u64::from(n) * 60))
        .collect();
    add(&mut fixture, &messages);
    fixture.store.threads(fixture.inbox).unwrap();
    let start = Instant::now();
    let threads = fixture.store.threads(fixture.inbox).unwrap();
    let listed = start.elapsed();
    let start = Instant::now();
    let page = fixture
        .store
        .thread_rows(fixture.inbox, &threads[5_000..5_064])
        .unwrap();
    let paged = start.elapsed();
    let frame = Duration::from_millis(16);
    assert_eq!(
        (
            threads.len(),
            page.len(),
            listed < Duration::from_millis(50),
            paged < frame
        ),
        (10_000, 64, true, true),
        "listing took {listed:?}, a page {paged:?}"
    );
}
