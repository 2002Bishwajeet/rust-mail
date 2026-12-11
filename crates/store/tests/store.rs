mod common;

use std::fs;
use std::sync::{Barrier, Mutex};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use common::{account, address, mailbox, message, open, search, summary};
use engine::{AccountId, Address, Flags, Identity, MessageId, ModSeq, SyncState, ThreadId, Uid, UidValidity};
use mail_store::{Error, Key, KeySource, Store};
use tempfile::TempDir;

#[test]
fn account_round_trips_with_its_identities() {
    let mut fixture = open();
    let mut saved = account(2);
    saved.identities.add(Identity {
        name: None,
        email: "work@example.com".into(),
        reply_to: Some(Address {
            name: Some("Team".into()),
            email: "team@example.com".into(),
        }),
        signature: "Alice\nExample Ltd \u{2014} s\u{fc}\u{df}".into(),
    });
    saved.identities.set_default("work@example.com");
    fixture.store.save_account(&saved).unwrap();
    let accounts = fixture.store.accounts().unwrap();
    assert_eq!(accounts, [account(1), saved.clone()]);

    let reopened = Store::open(&fixture.path, &common::key()).unwrap();
    assert_eq!(reopened.accounts().unwrap(), [account(1), saved]);
}

#[test]
fn saving_an_account_again_drops_removed_identities() {
    let mut fixture = open();
    let mut saved = account(1);
    saved.identities.add(Identity {
        name: None,
        email: "work@example.com".into(),
        reply_to: None,
        signature: String::new(),
    });
    fixture.store.save_account(&saved).unwrap();
    saved.identities.set_default("work@example.com");
    saved.identities.remove("alice1@example.com");
    fixture.store.save_account(&saved).unwrap();
    assert_eq!(fixture.store.accounts().unwrap(), [saved]);
}

#[test]
fn saving_an_account_again_replaces_it() {
    let mut fixture = open();
    let mut changed = account(1);
    changed.host = "imap.example.com".into();
    fixture.store.save_account(&changed).unwrap();
    assert_eq!(fixture.store.accounts().unwrap(), [changed]);
}

#[test]
fn mailbox_keeps_its_sync_state() {
    let mut fixture = open();
    let mut sent = mailbox("Sent");
    sent.sync = Some(SyncState {
        uid_validity: UidValidity::new(7).unwrap(),
        uid_next: Uid::new(42).unwrap(),
        message_count: 40,
        highest_modseq: ModSeq::new(1 << 40),
    });
    let id = fixture.store.save_mailbox(AccountId(1), &sent).unwrap();
    let mailboxes = fixture.store.mailboxes(AccountId(1)).unwrap();
    assert_eq!(mailboxes, [(fixture.inbox, mailbox("INBOX")), (id, sent)]);
}

#[test]
fn saving_a_mailbox_again_updates_it_in_place() {
    let mut fixture = open();
    let mut inbox = mailbox("INBOX");
    inbox.sync = Some(SyncState {
        uid_validity: UidValidity::new(1).unwrap(),
        uid_next: Uid::new(2).unwrap(),
        message_count: 1,
        highest_modseq: None,
    });
    let id = fixture.store.save_mailbox(AccountId(1), &inbox).unwrap();
    assert_eq!(
        fixture.store.mailboxes(AccountId(1)).unwrap(),
        [(fixture.inbox, inbox)]
    );
    assert_eq!(id, fixture.inbox);
}

fn inbox_at(validity: u32) -> engine::Mailbox {
    let mut inbox = mailbox("INBOX");
    inbox.sync = Some(SyncState {
        uid_validity: UidValidity::new(validity).unwrap(),
        uid_next: Uid::new(10).unwrap(),
        message_count: 1,
        highest_modseq: None,
    });
    inbox
}

#[test]
fn new_uid_validity_drops_the_old_copies() {
    let mut fixture = open();
    fixture.store.save_mailbox(AccountId(1), &inbox_at(1)).unwrap();
    fixture
        .store
        .add_messages(fixture.inbox, &[message(5, "Old")])
        .unwrap();
    fixture.store.save_mailbox(AccountId(1), &inbox_at(2)).unwrap();
    let mut replacement = message(5, "New");
    replacement.envelope.message_id = Some("new@example.com".into());
    let new = fixture
        .store
        .add_messages(fixture.inbox, &[replacement.clone()])
        .unwrap()[0];
    assert!(search(&fixture.store, "old", 10).is_empty());
    assert_eq!(
        summary(&fixture.store.message(new).unwrap().unwrap()),
        replacement
    );
}

#[test]
fn listing_a_mailbox_between_selects_keeps_its_uid_validity() {
    let mut fixture = open();
    fixture.store.save_mailbox(AccountId(1), &inbox_at(1)).unwrap();
    fixture
        .store
        .add_messages(fixture.inbox, &[message(5, "Old")])
        .unwrap();
    fixture
        .store
        .save_mailbox(AccountId(1), &mailbox("INBOX"))
        .unwrap();
    assert_eq!(fixture.store.mailboxes(AccountId(1)).unwrap()[0].1, inbox_at(1));
    fixture.store.save_mailbox(AccountId(1), &inbox_at(2)).unwrap();
    let mut replacement = message(5, "New");
    replacement.envelope.message_id = Some("new@example.com".into());
    fixture.store.add_messages(fixture.inbox, &[replacement]).unwrap();
    assert!(search(&fixture.store, "old", 10).is_empty());
}

#[test]
fn new_uid_validity_keeps_copies_in_other_mailboxes() {
    let mut fixture = open();
    let archive = fixture
        .store
        .save_mailbox(AccountId(1), &mailbox("Archive"))
        .unwrap();
    fixture.store.save_mailbox(AccountId(1), &inbox_at(1)).unwrap();
    let id = fixture
        .store
        .add_messages(fixture.inbox, &[message(5, "Kept")])
        .unwrap()[0];
    fixture
        .store
        .add_messages(archive, &[message(5, "Kept")])
        .unwrap();
    fixture.store.save_mailbox(AccountId(1), &inbox_at(2)).unwrap();
    let stored = fixture.store.message(id).unwrap().unwrap();
    assert_eq!(stored.mailbox, archive);
}

#[test]
fn same_uid_validity_keeps_the_copies() {
    let mut fixture = open();
    fixture.store.save_mailbox(AccountId(1), &inbox_at(1)).unwrap();
    let id = fixture
        .store
        .add_messages(fixture.inbox, &[message(5, "Kept")])
        .unwrap()[0];
    fixture.store.save_mailbox(AccountId(1), &inbox_at(1)).unwrap();
    assert_eq!(fixture.store.message(id).unwrap().unwrap().mailbox, fixture.inbox);
}

#[test]
fn message_round_trips() {
    let mut fixture = open();
    let mut original = message(5, "Quarterly report");
    original.flags = Flags {
        seen: true,
        flagged: true,
        keywords: vec!["$Work".into()],
        ..Flags::default()
    };
    original.modseq = ModSeq::new(9);
    original.envelope.cc = vec![
        Address {
            name: Some("Carol C.".into()),
            email: "carol@example.com".into(),
        },
        address("dave@example.com"),
    ];
    original.envelope.date = Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    original.envelope.in_reply_to = Some("4@example.com".into());
    original.envelope.references = vec!["3@example.com".into(), "4@example.com".into()];
    let ids = fixture
        .store
        .add_messages(fixture.inbox, std::slice::from_ref(&original))
        .unwrap();
    let stored = fixture.store.message(ids[0]).unwrap().unwrap();
    assert_eq!(
        (stored.mailbox, stored.body_fetched, summary(&stored)),
        (fixture.inbox, false, original)
    );
}

#[test]
fn unknown_message_is_none() {
    let fixture = open();
    assert_eq!(fixture.store.message(MessageId(99)).unwrap(), None);
}

#[test]
fn body_round_trips_and_marks_the_message_fetched() {
    let mut fixture = open();
    let id = fixture
        .store
        .add_messages(fixture.inbox, &[message(1, "Hi")])
        .unwrap()[0];
    let raw = b"Subject: Hi\r\n\r\nHello there\r\n".repeat(50);
    fixture.store.set_body(id, &raw, "Hello there").unwrap();
    let fetched = fixture.store.message(id).unwrap().unwrap().body_fetched;
    assert_eq!((fixture.store.body(id).unwrap(), fetched), (Some(raw), true));
}

#[test]
fn body_of_unfetched_message_is_none() {
    let mut fixture = open();
    let id = fixture
        .store
        .add_messages(fixture.inbox, &[message(1, "Hi")])
        .unwrap()[0];
    assert_eq!(fixture.store.body(id).unwrap(), None);
}

#[test]
fn setting_the_body_of_a_missing_message_fails() {
    let mut fixture = open();
    let result = fixture.store.set_body(MessageId(99), b"x", "x");
    assert_eq!(result, Err(Error::NoSuchMessage(99)));
}

#[test]
fn removed_message_is_gone_with_its_body() {
    let mut fixture = open();
    let id = fixture
        .store
        .add_messages(fixture.inbox, &[message(1, "Hi")])
        .unwrap()[0];
    fixture.store.set_body(id, b"raw", "text").unwrap();
    fixture.store.remove_message(id).unwrap();
    assert_eq!(
        (
            fixture.store.message(id).unwrap(),
            fixture.store.body(id).unwrap()
        ),
        (None, None)
    );
}

#[test]
fn adding_a_uid_the_mailbox_has_keeps_the_first_copy() {
    let mut fixture = open();
    let first = fixture
        .store
        .add_messages(fixture.inbox, &[message(1, "a")])
        .unwrap();
    let again = fixture
        .store
        .add_messages(fixture.inbox, &[message(1, "a"), message(2, "b")])
        .unwrap();
    assert_eq!(again[0], first[0]);
    assert_eq!(fixture.store.uids(fixture.inbox).unwrap().len(), 2);
}

#[test]
fn nothing_readable_reaches_the_disk() {
    let mut fixture = open();
    let marker = "zebra-crossing-marker";
    let id = fixture
        .store
        .add_messages(fixture.inbox, &[message(1, marker)])
        .unwrap()[0];
    fixture.store.set_body(id, marker.as_bytes(), marker).unwrap();
    let files: Vec<_> = fs::read_dir(fixture.dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let leaks: Vec<_> = files
        .iter()
        .filter(|path| {
            let bytes = fs::read(path).unwrap();
            bytes.windows(marker.len()).any(|w| w == marker.as_bytes())
        })
        .collect();
    assert!(leaks.is_empty(), "{leaks:?} of {files:?}");
}

#[test]
fn data_survives_reopening() {
    let mut fixture = open();
    let id = fixture
        .store
        .add_messages(fixture.inbox, &[message(1, "Kept")])
        .unwrap()[0];
    let common::Fixture { dir, path, store, .. } = fixture;
    drop(store);
    let reopened = Store::open(&path, &common::key()).unwrap();
    let subject = reopened.message(id).unwrap().unwrap().envelope.subject;
    assert_eq!(subject.as_deref(), Some("Kept"));
    drop(dir);
}

#[test]
fn new_message_starts_its_own_thread() {
    let mut fixture = open();
    let id = fixture
        .store
        .add_messages(fixture.inbox, &[message(1, "Hi")])
        .unwrap()[0];
    let thread = fixture.store.message(id).unwrap().unwrap().thread;
    assert_eq!(thread, ThreadId(id.0));
}

#[test]
fn message_reports_its_first_stored_copy() {
    let mut fixture = open();
    let archive = fixture
        .store
        .save_mailbox(AccountId(1), &mailbox("Archive"))
        .unwrap();
    let id = fixture
        .store
        .add_messages(fixture.inbox, &[message(1, "Hi")])
        .unwrap()[0];
    let mut copy = message(1, "Hi");
    copy.uid = Uid::new(9).unwrap();
    copy.flags.seen = true;
    fixture.store.add_messages(archive, &[copy]).unwrap();
    let stored = fixture.store.message(id).unwrap().unwrap();
    assert_eq!(
        (stored.mailbox, summary(&stored)),
        (fixture.inbox, message(1, "Hi"))
    );
}

#[test]
fn messages_without_a_message_id_are_never_merged() {
    let mut fixture = open();
    let mut first = message(1, "Hi");
    first.envelope.message_id = None;
    let mut second = message(2, "Hi");
    second.envelope.message_id = None;
    let ids = fixture
        .store
        .add_messages(fixture.inbox, &[first, second])
        .unwrap();
    assert_ne!(ids[0], ids[1]);
}

#[test]
fn two_stores_on_one_new_file_write_at_once() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("mail.db");
    let start = Barrier::new(2);
    thread::scope(|scope| {
        for name in ["INBOX", "Archive"] {
            let (path, start) = (&path, &start);
            scope.spawn(move || {
                start.wait();
                let mut store = Store::open(path, &common::key()).unwrap();
                store.save_account(&account(1)).unwrap();
                let folder = store.save_mailbox(AccountId(1), &mailbox(name)).unwrap();
                for uid in 1..=50 {
                    let id = store.add_messages(folder, &[message(uid, "Shared")]).unwrap()[0];
                    store.set_body(id, b"raw", "shared text").unwrap();
                }
            });
        }
    });
    let store = Store::open(&path, &common::key()).unwrap();
    assert_eq!(search(&store, "shared", 100).len(), 50);
}

/// Creates its key on first use with a gap between the check and the write, as the keyring does.
struct CreatedOnFirstUse(Mutex<Option<Key>>);

impl KeySource for CreatedOnFirstUse {
    fn key(&self) -> mail_store::Result<Key> {
        if let Some(key) = self.0.lock().unwrap().clone() {
            return Ok(key);
        }
        thread::sleep(Duration::from_millis(50));
        let key = Key::generate()?;
        *self.0.lock().unwrap() = Some(key.clone());
        Ok(key)
    }
}

#[test]
fn first_opens_at_once_agree_on_the_key() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("mail.db");
    let keys = CreatedOnFirstUse(Mutex::new(None));
    let start = Barrier::new(2);
    thread::scope(|scope| {
        for _ in 0..2 {
            let (path, keys, start) = (&path, &keys, &start);
            scope.spawn(move || {
                start.wait();
                Store::open_with(path, keys).unwrap();
            });
        }
    });
    let stored = keys.0.lock().unwrap().clone().unwrap();
    assert!(Store::open(&path, &stored).is_ok());
}

#[test]
fn agent_log_shows_the_newest_calls_first() {
    let mut fixture = open();
    fixture
        .store
        .log_agent_call("search", r#"{"query":"x"}"#, "ok")
        .unwrap();
    fixture
        .store
        .log_agent_call("read_message", r#"{"id":1}"#, "not found")
        .unwrap();
    let log: Vec<(String, String, String)> = fixture
        .store
        .agent_log(10)
        .unwrap()
        .into_iter()
        .map(|call| (call.tool, call.arguments, call.outcome))
        .collect();
    assert_eq!(
        log,
        [
            ("read_message".into(), r#"{"id":1}"#.into(), "not found".into()),
            ("search".into(), r#"{"query":"x"}"#.into(), "ok".into()),
        ]
    );
}

#[test]
fn agent_log_returns_at_most_the_limit() {
    let mut fixture = open();
    for id in 0..3 {
        fixture
            .store
            .log_agent_call("read_message", &format!(r#"{{"id":{id}}}"#), "ok")
            .unwrap();
    }
    let log: Vec<String> = fixture
        .store
        .agent_log(2)
        .unwrap()
        .into_iter()
        .map(|call| call.arguments)
        .collect();
    assert_eq!(log, [r#"{"id":2}"#, r#"{"id":1}"#]);
}

#[test]
fn agent_call_records_when_it_happened() {
    let mut fixture = open();
    let before = std::time::SystemTime::now() - Duration::from_secs(1);
    fixture.store.log_agent_call("search", "{}", "ok").unwrap();
    assert!(fixture.store.agent_log(1).unwrap()[0].at >= before);
}

#[test]
fn a_setting_is_absent_until_set_and_then_replaced() {
    let mut fixture = open();
    let absent = fixture.store.setting("mcp_decrypt_accounts").unwrap();
    fixture.store.set_setting("mcp_decrypt_accounts", "1").unwrap();
    fixture.store.set_setting("mcp_decrypt_accounts", "1,2").unwrap();
    assert_eq!(
        (absent, fixture.store.setting("mcp_decrypt_accounts").unwrap()),
        (None, Some("1,2".into()))
    );
}

#[test]
fn a_secret_key_saved_twice_is_kept_once() {
    let mut fixture = open();
    fixture.store.save_secret_key("AB12", b"first").unwrap();
    fixture.store.save_secret_key("AB12", b"second").unwrap();
    assert_eq!(fixture.store.secret_keys().unwrap(), [b"second".to_vec()]);
}
