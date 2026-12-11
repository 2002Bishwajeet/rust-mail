#![allow(dead_code)] // guard: each test binary uses a different subset of these helpers

use std::path::PathBuf;

use engine::{
    Account, AccountId, Address, Envelope, Flags, Identities, Identity, Mailbox, MailboxId, MailboxRole,
    MessageSummary, Query, TlsMode, Uid,
};
use mail_store::{Key, Order, Store, StoredMessage};
use tempfile::TempDir;

pub struct Fixture {
    pub dir: TempDir,
    pub path: PathBuf,
    pub store: Store,
    pub inbox: MailboxId,
}

pub fn key() -> Key {
    Key::from_bytes([0x11; 32])
}

pub fn account(id: u64) -> Account {
    Account {
        id: AccountId(id),
        host: "127.0.0.1".into(),
        port: 3143,
        tls: TlsMode::Plain,
        username: format!("user{id}"),
        identities: Identities::new(Identity {
            name: Some("Alice".into()),
            email: format!("alice{id}@example.com"),
            reply_to: None,
            signature: String::new(),
        }),
    }
}

pub fn mailbox(name: &str) -> Mailbox {
    Mailbox {
        name: name.into(),
        delimiter: Some('/'),
        role: (name == "INBOX").then_some(MailboxRole::Inbox),
        sync: None,
    }
}

/// A store with account 1 and its INBOX.
pub fn open() -> Fixture {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("mail.db");
    let mut store = Store::open(&path, &key()).unwrap();
    store.save_account(&account(1)).unwrap();
    let inbox = store.save_mailbox(AccountId(1), &mailbox("INBOX")).unwrap();
    Fixture {
        dir,
        path,
        store,
        inbox,
    }
}

pub fn address(email: &str) -> Address {
    Address {
        name: None,
        email: email.into(),
    }
}

pub fn message(uid: u32, subject: &str) -> MessageSummary {
    MessageSummary {
        uid: Uid::new(uid).unwrap(),
        flags: Flags::default(),
        envelope: Envelope {
            from: vec![address("bob@example.com")],
            to: vec![address("alice1@example.com")],
            subject: Some(subject.into()),
            message_id: Some(format!("{uid}@example.com")),
            ..Envelope::default()
        },
        modseq: None,
    }
}

/// The messages `query` finds, best match first.
pub fn search(store: &Store, query: &str, limit: usize) -> Vec<StoredMessage> {
    store
        .search(&Query::parse(query), Order::Relevance, limit)
        .unwrap()
        .messages
}

/// The stored copy as the server reported it.
pub fn summary(stored: &StoredMessage) -> MessageSummary {
    MessageSummary {
        uid: stored.uid.unwrap(),
        flags: stored.flags.clone(),
        envelope: stored.envelope.clone(),
        modseq: stored.modseq,
    }
}
