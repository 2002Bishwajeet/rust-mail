//! POP3 accounts end to end: the local Stalwart fixture's POP3 listener (scripts/fixture/),
//! through `mail_pop3::Session` and the engine's poll into a real store. Each test resets the
//! server, so nextest runs them one at a time (`.config/nextest.toml`).

mod common;

use std::collections::HashSet;
use std::time::Duration;

use common::{account, key};
use engine::{
    Account, AccountId, Flags, ImapSession, MailboxRole, Pop3Session, Protocol, Result, SyncEvent, TlsMode,
    poll_pop3, watch_pop3,
};
use fixture::ALICE;
use mail_pop3::Session;
use mail_store::Store;
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::sync::mpsc::unbounded_channel;

const ACCOUNT: AccountId = AccountId(1);

fn fresh_fixture() -> bool {
    if !fixture::start() {
        return false;
    }
    fixture::reset();
    true
}

fn pop3_account() -> Account {
    Account {
        protocol: Protocol::Pop3 {
            delete_after_days: None,
        },
        host: fixture::HOST.into(),
        port: fixture::POP3S_PORT,
        tls: TlsMode::Implicit,
        username: ALICE.email.into(),
        ..account(1)
    }
}

fn open() -> (TempDir, Store) {
    let dir = TempDir::new().unwrap();
    let mut store = Store::open(&dir.path().join("mail.db"), &key()).unwrap();
    store.save_account(&pop3_account()).unwrap();
    (dir, store)
}

async fn login() -> Result<Session> {
    mail_pop3::open(&pop3_account(), ALICE.password, fixture::tls_config()).await
}

async fn poll(store: &mut Store, delete_after_days: Option<u32>) -> Result<bool> {
    poll_pop3(&mut login().await?, store, ACCOUNT, delete_after_days, drop).await
}

async fn on_server() -> usize {
    login().await.unwrap().list().await.unwrap().len()
}

fn inbox_message_ids(store: &Store) -> Vec<String> {
    let mailboxes = store.mailboxes(ACCOUNT).unwrap();
    let (inbox, _) = mailboxes
        .into_iter()
        .find(|(_, m)| m.role == Some(MailboxRole::Inbox))
        .unwrap();
    let uids = store.uids(inbox).unwrap();
    uids.into_iter()
        .map(|uid| {
            let message = store.message_at(inbox, uid).unwrap().unwrap();
            message.envelope.message_id.unwrap()
        })
        .collect()
}

async fn deliver(n: usize) {
    let mut imap = imap::Session::connect(fixture::HOST, fixture::IMAPS_PORT, fixture::tls_config())
        .await
        .unwrap();
    imap.login(ALICE.email, ALICE.password).await.unwrap();
    let message = format!(
        "From: Bob <bob@rust-mail.test>\r\nTo: Alice <alice@rust-mail.test>\r\n\
         Subject: New {n}\r\nMessage-ID: <new-{n}@rust-mail.test>\r\n\r\nHello {n}\r\n"
    );
    imap.append("INBOX", message.as_bytes(), &Flags::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_poll_downloads_the_whole_inbox_and_leaves_it_on_the_server() {
    if !fresh_fixture() {
        return;
    }
    let (_dir, mut store) = open();
    poll(&mut store, None).await.unwrap();
    assert_eq!(
        (inbox_message_ids(&store).len(), on_server().await),
        (fixture::seeded("INBOX"), fixture::seeded("INBOX"))
    );
}

#[tokio::test]
async fn downloaded_mail_is_readable_and_searchable_offline() {
    if !fresh_fixture() {
        return;
    }
    let (_dir, mut store) = open();
    poll(&mut store, None).await.unwrap();
    fixture::stop();
    let found = store.search("Plain note", 50).unwrap();
    let body = store.body(found[0].id).unwrap();
    fixture::start();
    assert!(body.is_some());
}

#[tokio::test]
async fn a_second_poll_downloads_nothing_twice() {
    if !fresh_fixture() {
        return;
    }
    let (_dir, mut store) = open();
    poll(&mut store, None).await.unwrap();
    poll(&mut store, None).await.unwrap();
    assert_eq!(inbox_message_ids(&store).len(), fixture::seeded("INBOX"));
}

#[tokio::test]
async fn a_later_poll_downloads_only_the_new_mail() {
    if !fresh_fixture() {
        return;
    }
    let (_dir, mut store) = open();
    poll(&mut store, None).await.unwrap();
    deliver(1).await;
    let mut events = Vec::new();
    poll_pop3(&mut login().await.unwrap(), &mut store, ACCOUNT, None, |e| {
        events.push(e)
    })
    .await
    .unwrap();
    let newest = inbox_message_ids(&store).pop();
    assert_eq!(
        (events.len(), newest.as_deref()),
        (1, Some("new-1@rust-mail.test"))
    );
}

#[tokio::test]
async fn zero_days_deletes_from_the_server_once_stored() {
    if !fresh_fixture() {
        return;
    }
    let (_dir, mut store) = open();
    poll(&mut store, Some(0)).await.unwrap();
    assert_eq!(
        (inbox_message_ids(&store).len(), on_server().await),
        (fixture::seeded("INBOX"), 0)
    );
}

#[tokio::test]
async fn mail_younger_than_the_rule_stays_on_the_server() {
    if !fresh_fixture() {
        return;
    }
    let (_dir, mut store) = open();
    poll(&mut store, Some(7)).await.unwrap();
    poll(&mut store, Some(7)).await.unwrap();
    assert_eq!(on_server().await, fixture::seeded("INBOX"));
}

#[tokio::test]
async fn a_local_delete_never_reaches_the_server_and_is_not_downloaded_again() {
    if !fresh_fixture() {
        return;
    }
    let (_dir, mut store) = open();
    poll(&mut store, None).await.unwrap();
    let mailboxes = store.mailboxes(ACCOUNT).unwrap();
    let (inbox_id, mailbox) = mailboxes.into_iter().find(|(_, m)| m.name == "INBOX").unwrap();
    let delete = engine::Action::Delete {
        messages: engine::Messages {
            mailbox: "INBOX".into(),
            uid_validity: mailbox.sync.unwrap().uid_validity,
            uids: store.uids(inbox_id).unwrap(),
        },
    };
    store.queue(ACCOUNT, &delete).unwrap();
    poll(&mut store, None).await.unwrap();
    assert_eq!(
        (inbox_message_ids(&store).len(), on_server().await),
        (0, fixture::seeded("INBOX"))
    );
}

#[tokio::test]
async fn local_archive_trash_and_flags_never_reach_the_server_or_download_again() {
    if !fresh_fixture() {
        return;
    }
    let (_dir, mut store) = open();
    poll(&mut store, None).await.unwrap();
    let mailboxes = store.mailboxes(ACCOUNT).unwrap();
    let (inbox_id, inbox) = mailboxes.into_iter().find(|(_, m)| m.name == "INBOX").unwrap();
    let uids = store.uids(inbox_id).unwrap();
    let messages = |uids: &[engine::Uid]| engine::Messages {
        mailbox: "INBOX".into(),
        uid_validity: inbox.sync.as_ref().unwrap().uid_validity,
        uids: uids.to_vec(),
    };
    let actions = [
        engine::Action::Flag {
            messages: messages(&uids),
            mode: engine::StoreMode::Add,
            flags: Flags {
                seen: true,
                ..Flags::default()
            },
        },
        engine::Action::Move {
            messages: messages(&uids[..1]),
            to: "Archive".into(),
        },
        engine::Action::Move {
            messages: messages(&uids[1..]),
            to: "Trash".into(),
        },
    ];
    for action in &actions {
        store.queue(ACCOUNT, action).unwrap();
    }
    poll(&mut store, None).await.unwrap();
    let local: Vec<usize> = ["INBOX", "Archive", "Trash"]
        .into_iter()
        .map(|name| {
            let mailboxes = store.mailboxes(ACCOUNT).unwrap();
            let (id, _) = mailboxes.into_iter().find(|(_, m)| m.name == name).unwrap();
            store.uids(id).unwrap().len()
        })
        .collect();
    let seeded = fixture::seeded("INBOX");
    assert_eq!(
        (local, store.next_action(ACCOUNT).unwrap(), on_server().await),
        (vec![0, 1, seeded - 1], None, seeded)
    );
}

/// Stalwart says `* BYE` to POP3 sessions as it stops or drops them; the client reads any line
/// that is not `+OK` or `-ERR` as a network error, so the poll stops there without QUIT.
#[tokio::test]
async fn a_connection_lost_mid_download_resumes_without_duplicates_or_loss() {
    if !fresh_fixture() {
        return;
    }
    let (_dir, mut store) = open();
    let mut pop3 = login().await.unwrap();
    let result = poll_pop3(&mut pop3, &mut store, ACCOUNT, Some(0), |event| {
        if matches!(event, SyncEvent::Progress { done: 5, .. }) {
            fixture::stop();
        }
    })
    .await;
    drop(pop3);
    let stored_before = inbox_message_ids(&store).len();
    fixture::start();
    let on_server_after_loss = on_server().await;
    while poll(&mut store, Some(0)).await.unwrap() {}
    let ids = inbox_message_ids(&store);
    let unique: HashSet<&String> = ids.iter().collect();
    assert_eq!(
        (
            result.is_err(),
            stored_before,
            on_server_after_loss,
            ids.len(),
            unique.len(),
            on_server().await
        ),
        (
            true,
            5,
            fixture::seeded("INBOX"),
            fixture::seeded("INBOX"),
            fixture::seeded("INBOX"),
            0
        )
    );
}

#[tokio::test]
async fn the_watcher_downloads_new_mail_when_woken() {
    if !fresh_fixture() {
        return;
    }
    let (_dir, mut store) = open();
    let (sender, mut events) = unbounded_channel();
    let wake = Notify::new();
    let watcher = watch_pop3(
        login,
        tokio::time::sleep,
        || wake.notified(),
        &mut store,
        ACCOUNT,
        None,
        move |event| drop(sender.send(event)),
    );
    let test = async {
        let mut watching = 0;
        while let Some(event) = events.recv().await {
            match event {
                SyncEvent::Watching if watching == 0 => {
                    watching += 1;
                    deliver(1).await;
                    wake.notify_one();
                }
                SyncEvent::Progress { done, total, .. } if watching == 1 => return (done, total),
                _ => {}
            }
        }
        panic!("the watcher stopped");
    };
    tokio::select! {
        stopped = watcher => panic!("the watcher stopped: {stopped:?}"),
        found = tokio::time::timeout(Duration::from_secs(30), test) => {
            assert_eq!(found.expect("no new mail within 30 s"), (1, 1));
        }
    }
}
