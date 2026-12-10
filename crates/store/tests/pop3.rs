//! POP3 accounts in the store: downloads into the local Inbox, their records, and local
//! mailboxes whose actions never reach a server (SPEC §3.2a).

mod common;

use common::{account, key};
use engine::{
    Account, AccountId, Action, Flags, Listed, MailboxId, MailboxRole, Messages, Protocol, StoreMode, Uid,
    UidValidity,
};
use mail_store::Store;
use tempfile::TempDir;

const ACCOUNT: AccountId = AccountId(1);

fn pop3_account(delete_after_days: Option<u32>) -> Account {
    Account {
        protocol: Protocol::Pop3 { delete_after_days },
        ..account(1)
    }
}

fn open() -> (TempDir, Store) {
    let dir = TempDir::new().unwrap();
    let mut store = Store::open(&dir.path().join("mail.db"), &key()).unwrap();
    store.save_account(&pop3_account(None)).unwrap();
    (dir, store)
}

fn listed(uidl: &str) -> Listed {
    Listed {
        number: 1,
        uidl: uidl.into(),
        size: 100,
    }
}

fn raw(subject: &str) -> Vec<u8> {
    format!(
        "From: Bob <bob@example.com>\r\nTo: Alice <alice1@example.com>\r\nSubject: {subject}\r\n\
         Message-ID: <{subject}@example.com>\r\n\r\nAbout the {subject} plan.\r\n"
    )
    .into_bytes()
}

fn download(store: &mut Store, subject: &str) {
    store
        .save_download(ACCOUNT, &listed(subject), &raw(subject))
        .unwrap();
}

fn mailbox(store: &Store, role: MailboxRole) -> MailboxId {
    let mailboxes = store.mailboxes(ACCOUNT).unwrap();
    mailboxes
        .into_iter()
        .find(|(_, m)| m.role == Some(role))
        .unwrap()
        .0
}

fn subjects(store: &Store, role: MailboxRole) -> Vec<String> {
    let mailbox = mailbox(store, role);
    let uids = store.uids(mailbox).unwrap();
    uids.into_iter()
        .map(|uid| {
            let message = store.message_at(mailbox, uid).unwrap().unwrap();
            message.envelope.subject.unwrap()
        })
        .collect()
}

fn uid(n: u32) -> Uid {
    Uid::new(n).unwrap()
}

fn in_mailbox(name: &str, uids: &[u32]) -> Messages {
    Messages {
        mailbox: name.into(),
        uid_validity: UidValidity::new(1).unwrap(),
        uids: uids.iter().copied().map(uid).collect(),
    }
}

#[test]
fn a_pop3_account_round_trips_with_its_rule() {
    let dir = TempDir::new().unwrap();
    let mut store = Store::open(&dir.path().join("mail.db"), &key()).unwrap();
    store.save_account(&pop3_account(Some(14))).unwrap();
    assert_eq!(store.accounts().unwrap(), [pop3_account(Some(14))]);
}

#[test]
fn a_pop3_account_has_a_local_inbox_sent_drafts_archive_and_trash() {
    let (_dir, store) = open();
    let mut roles: Vec<String> = store
        .mailboxes(ACCOUNT)
        .unwrap()
        .into_iter()
        .map(|(_, m)| format!("{} {:?}", m.name, m.role.unwrap()))
        .collect();
    roles.sort();
    assert_eq!(
        roles,
        [
            "Archive Archive",
            "Drafts Drafts",
            "INBOX Inbox",
            "Sent Sent",
            "Trash Trash"
        ]
    );
}

#[test]
fn saving_a_pop3_account_again_keeps_its_mail() {
    let (_dir, mut store) = open();
    download(&mut store, "lunch");
    store.save_account(&pop3_account(Some(7))).unwrap();
    assert_eq!(subjects(&store, MailboxRole::Inbox), ["lunch"]);
}

#[test]
fn a_download_lands_unread_in_the_local_inbox_with_its_body() {
    let (_dir, mut store) = open();
    download(&mut store, "lunch");
    let message = store
        .message_at(mailbox(&store, MailboxRole::Inbox), uid(1))
        .unwrap()
        .unwrap();
    let body = store.body(message.id).unwrap();
    assert_eq!(
        (message.envelope.subject.as_deref(), message.flags.seen, body),
        (Some("lunch"), false, Some(raw("lunch")))
    );
}

#[test]
fn downloads_take_the_next_local_uids() {
    let (_dir, mut store) = open();
    download(&mut store, "lunch");
    download(&mut store, "dinner");
    let uids = store.uids(mailbox(&store, MailboxRole::Inbox)).unwrap();
    assert_eq!(uids, [uid(1), uid(2)]);
}

#[test]
fn a_downloaded_body_is_searchable() {
    let (_dir, mut store) = open();
    download(&mut store, "lunch");
    let found = store.search("plan", 10).unwrap();
    assert_eq!(found.len(), 1);
}

#[test]
fn downloads_are_recorded_by_uidl_and_listed_size() {
    let (_dir, mut store) = open();
    download(&mut store, "lunch");
    let recorded: Vec<(String, u64)> = store
        .downloads(ACCOUNT)
        .unwrap()
        .into_iter()
        .map(|d| (d.uidl, d.size))
        .collect();
    assert_eq!(recorded, [("lunch".to_owned(), 100)]);
}

#[test]
fn forgotten_downloads_are_no_longer_recorded() {
    let (_dir, mut store) = open();
    download(&mut store, "lunch");
    download(&mut store, "dinner");
    store.forget_downloads(ACCOUNT, &["lunch".into()]).unwrap();
    let left: Vec<String> = store
        .downloads(ACCOUNT)
        .unwrap()
        .into_iter()
        .map(|d| d.uidl)
        .collect();
    assert_eq!(left, ["dinner"]);
}

#[test]
fn a_flag_change_on_a_pop3_account_is_made_locally_and_not_queued() {
    let (_dir, mut store) = open();
    download(&mut store, "lunch");
    let seen = Flags {
        seen: true,
        ..Flags::default()
    };
    let flag = Action::Flag {
        messages: in_mailbox("INBOX", &[1]),
        mode: StoreMode::Add,
        flags: seen,
    };
    store.queue(ACCOUNT, &flag).unwrap();
    let message = store
        .message_at(mailbox(&store, MailboxRole::Inbox), uid(1))
        .unwrap()
        .unwrap();
    assert_eq!(
        (message.flags.seen, store.next_action(ACCOUNT).unwrap()),
        (true, None)
    );
}

#[test]
fn a_move_on_a_pop3_account_gives_the_message_a_uid_in_its_new_mailbox() {
    let (_dir, mut store) = open();
    download(&mut store, "lunch");
    download(&mut store, "dinner");
    let archive = |uids| Action::Move {
        messages: in_mailbox("INBOX", uids),
        to: "Archive".into(),
    };
    store.queue(ACCOUNT, &archive(&[2])).unwrap();
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    let archived = store.uids(mailbox(&store, MailboxRole::Archive)).unwrap();
    assert_eq!(
        (
            subjects(&store, MailboxRole::Inbox),
            subjects(&store, MailboxRole::Archive),
            archived,
            store.next_action(ACCOUNT).unwrap()
        ),
        (
            vec![],
            vec!["dinner".to_owned(), "lunch".to_owned()],
            vec![uid(1), uid(2)],
            None
        )
    );
}

#[test]
fn a_delete_on_a_pop3_account_keeps_the_download_record() {
    let (_dir, mut store) = open();
    download(&mut store, "lunch");
    let delete = Action::Delete {
        messages: in_mailbox("INBOX", &[1]),
    };
    store.queue(ACCOUNT, &delete).unwrap();
    assert_eq!(
        (
            subjects(&store, MailboxRole::Inbox).len(),
            store.downloads(ACCOUNT).unwrap().len(),
            store.next_action(ACCOUNT).unwrap()
        ),
        (0, 1, None)
    );
}

#[test]
fn a_draft_of_a_pop3_account_is_saved_locally_in_place_of_its_last_version() {
    let (_dir, mut store) = open();
    let save = |subject: &str| Action::AppendDraft {
        draft: 7,
        message: raw(subject),
        replaces: Vec::new(),
    };
    store.queue(ACCOUNT, &save("first")).unwrap();
    store.queue(ACCOUNT, &save("second")).unwrap();
    assert_eq!(
        (
            subjects(&store, MailboxRole::Drafts),
            store.next_action(ACCOUNT).unwrap()
        ),
        (vec!["second".to_owned()], None)
    );
}

#[test]
fn imap_accounts_still_queue_their_actions() {
    let (_dir, mut store) = open();
    store.save_account(&account(2)).unwrap();
    let inbox = engine::Mailbox {
        name: "INBOX".into(),
        delimiter: None,
        role: Some(MailboxRole::Inbox),
        sync: Some(engine::SyncState {
            uid_validity: UidValidity::new(1).unwrap(),
            uid_next: uid(1),
            message_count: 0,
            highest_modseq: None,
        }),
    };
    store.save_mailbox(AccountId(2), &inbox).unwrap();
    let delete = Action::Delete {
        messages: in_mailbox("INBOX", &[1]),
    };
    store.queue(AccountId(2), &delete).unwrap();
    assert_eq!(
        store.next_action(AccountId(2)).unwrap().map(|(_, a)| a),
        Some(delete)
    );
}
