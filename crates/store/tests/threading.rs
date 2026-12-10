mod common;

use common::{Fixture, account, mailbox, message, open};
use engine::{AccountId, MessageId, MessageSummary, ThreadId};

fn add(fixture: &mut Fixture, messages: &[MessageSummary]) -> Vec<MessageId> {
    fixture.store.add_messages(fixture.inbox, messages).unwrap()
}

fn thread_of(fixture: &Fixture, id: MessageId) -> ThreadId {
    fixture.store.message(id).unwrap().unwrap().thread
}

fn reply(uid: u32, subject: &str, parent: &str) -> MessageSummary {
    let mut m = message(uid, subject);
    m.envelope.in_reply_to = Some(parent.into());
    m.envelope.references = vec![parent.into()];
    m
}

#[test]
fn reply_joins_its_parent_by_in_reply_to() {
    let mut fixture = open();
    let mut answer = message(2, "Something else entirely");
    answer.envelope.in_reply_to = Some("1@example.com".into());
    let ids = add(&mut fixture, &[message(1, "Lunch?"), answer]);
    assert_eq!(thread_of(&fixture, ids[1]), thread_of(&fixture, ids[0]));
}

#[test]
fn reply_joins_its_root_by_references() {
    let mut fixture = open();
    let mut answer = message(3, "Lunch?");
    answer.envelope.references = vec!["1@example.com".into(), "missing@example.com".into()];
    let ids = add(&mut fixture, &[message(1, "Lunch?"), answer]);
    assert_eq!(thread_of(&fixture, ids[1]), thread_of(&fixture, ids[0]));
}

#[test]
fn parent_arriving_after_its_reply_joins_the_reply() {
    let mut fixture = open();
    let ids = add(
        &mut fixture,
        &[reply(2, "Totally new", "1@example.com"), message(1, "Original")],
    );
    assert_eq!(thread_of(&fixture, ids[1]), thread_of(&fixture, ids[0]));
}

#[test]
fn message_linking_two_threads_merges_them() {
    let mut fixture = open();
    let mut bridge = message(3, "Both");
    bridge.envelope.references = vec!["1@example.com".into(), "2@example.com".into()];
    let ids = add(&mut fixture, &[message(1, "One"), message(2, "Two"), bridge]);
    let threads: Vec<ThreadId> = ids.iter().map(|&id| thread_of(&fixture, id)).collect();
    assert_eq!(threads, [threads[0]; 3]);
}

#[test]
fn reply_without_stored_parent_falls_back_to_the_subject() {
    let mut fixture = open();
    let ids = add(
        &mut fixture,
        &[message(1, "Lunch plans"), message(2, "RE:  lunch  Plans")],
    );
    assert_eq!(thread_of(&fixture, ids[1]), thread_of(&fixture, ids[0]));
}

#[test]
fn same_subject_without_reply_marker_starts_a_new_thread() {
    let mut fixture = open();
    let ids = add(
        &mut fixture,
        &[message(1, "Weekly report"), message(2, "Weekly report")],
    );
    assert_ne!(thread_of(&fixture, ids[1]), thread_of(&fixture, ids[0]));
}

#[test]
fn replies_with_an_empty_subject_are_not_grouped_by_subject() {
    let mut fixture = open();
    let ids = add(&mut fixture, &[message(1, "Re:"), message(2, "Re:")]);
    assert_ne!(thread_of(&fixture, ids[1]), thread_of(&fixture, ids[0]));
}

#[test]
fn copy_in_another_mailbox_is_one_thread_entry() {
    let mut fixture = open();
    let original = add(&mut fixture, &[message(1, "Hello")])[0];
    let archive = fixture
        .store
        .save_mailbox(AccountId(1), &mailbox("Archive"))
        .unwrap();
    let copy = fixture
        .store
        .add_messages(archive, &[message(1, "Hello")])
        .unwrap()[0];
    let listed: Vec<MessageId> = fixture
        .store
        .thread(thread_of(&fixture, original))
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    assert_eq!((copy, listed), (original, vec![original]));
}

#[test]
fn threads_do_not_cross_accounts() {
    let mut fixture = open();
    let first = add(&mut fixture, &[message(1, "Hello")])[0];
    fixture.store.save_account(&account(2)).unwrap();
    let other_inbox = fixture
        .store
        .save_mailbox(AccountId(2), &mailbox("INBOX"))
        .unwrap();
    let other = fixture
        .store
        .add_messages(other_inbox, &[reply(2, "Re: Hello", "1@example.com")])
        .unwrap()[0];
    assert_ne!(thread_of(&fixture, other), thread_of(&fixture, first));
}

#[test]
fn thread_lists_its_messages_oldest_first() {
    let mut fixture = open();
    let mut later = reply(2, "Re: Lunch", "1@example.com");
    later.envelope.date = Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(200));
    let mut earlier = message(1, "Lunch");
    earlier.envelope.date = Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(100));
    let ids = add(&mut fixture, &[later, earlier, message(3, "Unrelated")]);
    let thread = thread_of(&fixture, ids[0]);
    let listed: Vec<MessageId> = fixture
        .store
        .thread(thread)
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(listed, [ids[1], ids[0]]);
}
