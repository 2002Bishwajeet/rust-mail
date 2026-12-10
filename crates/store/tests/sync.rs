//! Sync, bodies, queued actions and the Inbox watcher, from the engine's fake server into a real
//! store.

mod common;

use std::future::ready;
use std::time::Duration;

use common::open;
use engine::testing::{FakeServer, FakeSession};
use engine::{
    AccountId, Action, Error, Flags, ImapSession, MailboxId, MailboxRole, Messages, StoreMode, SyncEvent,
    Uid, UidRange, UidValidity, fetch_body, replay, sync_account, watch_inbox,
};
use mail_store::{Store, StoredMessage};

const ACCOUNT: AccountId = AccountId(1);

fn uid(n: u32) -> Uid {
    Uid::new(n).unwrap()
}

fn all() -> UidRange {
    UidRange::new(uid(1), uid(u32::MAX)).unwrap()
}

fn raw(n: u32) -> Vec<u8> {
    format!(
        "From: Bob <bob@example.org>\r\nTo: ada@example.org\r\nSubject: Message {n}\r\n\
         Message-ID: <{n}@example.org>\r\n\r\nBody of message {n}.\r\n"
    )
    .into_bytes()
}

fn flagged() -> Flags {
    Flags {
        flagged: true,
        ..Flags::default()
    }
}

fn server() -> FakeServer {
    let server = FakeServer::new("ada", "secret");
    server.add_mailbox("Archive", Some(MailboxRole::Archive));
    server.add_mailbox("Drafts", Some(MailboxRole::Drafts));
    server
}

fn deliver(server: &FakeServer, mailbox: &str, numbers: impl IntoIterator<Item = u32>) {
    for n in numbers {
        server.deliver(mailbox, &raw(n)).unwrap();
    }
}

async fn session(server: &FakeServer) -> FakeSession {
    let mut session = server.session();
    session.login("ada", "secret").await.unwrap();
    session
}

async fn sync(server: &FakeServer, store: &mut Store) -> Vec<SyncEvent> {
    let mut events = Vec::new();
    sync_account(&mut session(server).await, store, ACCOUNT, |e| events.push(e))
        .await
        .unwrap();
    events
}

fn mailbox(store: &Store, name: &str) -> MailboxId {
    let mailboxes = store.mailboxes(ACCOUNT).unwrap();
    mailboxes.into_iter().find(|(_, m)| m.name == name).unwrap().0
}

fn uids(store: &Store, name: &str) -> Vec<u32> {
    let stored = store.uids(mailbox(store, name)).unwrap();
    stored.into_iter().map(Uid::get).collect()
}

fn at(store: &Store, name: &str, n: u32) -> StoredMessage {
    store.message_at(mailbox(store, name), uid(n)).unwrap().unwrap()
}

async fn on_server(server: &FakeServer, name: &str) -> Vec<(u32, Flags)> {
    let mut session = session(server).await;
    session.select(name).await.unwrap();
    let summaries = session.fetch_summaries(all()).await.unwrap();
    summaries.into_iter().map(|s| (s.uid.get(), s.flags)).collect()
}

fn inbox_messages(uids: &[u32]) -> Messages {
    Messages {
        mailbox: "INBOX".into(),
        uid_validity: UidValidity::new(1).unwrap(),
        uids: uids.iter().copied().map(uid).collect(),
    }
}

#[tokio::test]
async fn first_sync_stores_the_mailboxes_with_their_roles() {
    let server = server();
    let mut store = open().store;
    sync(&server, &mut store).await;
    let roles: Vec<_> = store
        .mailboxes(ACCOUNT)
        .unwrap()
        .into_iter()
        .map(|(_, m)| (m.name, m.role))
        .collect();
    assert_eq!(
        roles,
        [
            ("Archive".into(), Some(MailboxRole::Archive)),
            ("Drafts".into(), Some(MailboxRole::Drafts)),
            ("INBOX".into(), Some(MailboxRole::Inbox)),
        ]
    );
}

#[tokio::test]
async fn mailbox_the_server_no_longer_lists_is_dropped_with_its_messages() {
    let server = server();
    deliver(&server, "Archive", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let archived = at(&store, "Archive", 1).id;
    let renamed = FakeServer::new("ada", "secret");
    renamed.add_mailbox("Drafts", Some(MailboxRole::Drafts));
    sync(&renamed, &mut store).await;
    let names: Vec<String> = store
        .mailboxes(ACCOUNT)
        .unwrap()
        .into_iter()
        .map(|(_, m)| m.name)
        .collect();
    assert_eq!(
        (names, store.message(archived).unwrap()),
        (vec!["Drafts".to_owned(), "INBOX".to_owned()], None)
    );
}

#[tokio::test]
async fn first_sync_stores_envelopes_and_flags() {
    let server = server();
    deliver(&server, "INBOX", 1..=3);
    let mut writer = session(&server).await;
    writer.select("INBOX").await.unwrap();
    writer
        .store_flags(&[uid(2)], StoreMode::Add, &flagged())
        .await
        .unwrap();
    let mut store = open().store;
    sync(&server, &mut store).await;
    let second = at(&store, "INBOX", 2).summary;
    assert_eq!(
        (uids(&store, "INBOX"), second.envelope.subject, second.flags),
        (vec![1, 2, 3], Some("Message 2".into()), flagged())
    );
}

#[tokio::test]
async fn first_sync_reports_progress_per_batch() {
    let server = server();
    deliver(&server, "INBOX", 1..=450);
    let mut store = open().store;
    let progress = |done| SyncEvent::Progress {
        mailbox: "INBOX".into(),
        done,
        total: 450,
    };
    assert_eq!(
        sync(&server, &mut store).await,
        [progress(200), progress(400), progress(450)]
    );
}

#[tokio::test]
async fn first_sync_stores_the_newest_messages_first() {
    let server = server();
    deliver(&server, "INBOX", 1..=450);
    let mut store = open().store;
    sync(&server, &mut store).await;
    assert!(at(&store, "INBOX", 450).id < at(&store, "INBOX", 1).id);
}

#[tokio::test]
async fn interrupted_first_sync_resumes_without_duplicates() {
    let server = server();
    deliver(&server, "INBOX", 1..=450);
    let mut store = open().store;
    let interrupt = |_| server.fail_next("fetch_summaries", Error::Network("reset".into()));
    let result = sync_account(&mut session(&server).await, &mut store, ACCOUNT, interrupt).await;
    assert_eq!(result, Err(Error::Network("reset".into())));
    assert_eq!(uids(&store, "INBOX").len(), 200);

    sync(&server, &mut store).await;
    assert_eq!(uids(&store, "INBOX"), (1..=450).collect::<Vec<_>>());
}

#[tokio::test]
async fn mailbox_that_cannot_be_selected_is_skipped() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    deliver(&server, "Archive", [2]);
    server.fail_next("select", Error::NotFound("INBOX: \\Noselect".into()));
    let mut store = open().store;
    sync(&server, &mut store).await;
    assert_eq!(
        (uids(&store, "INBOX"), uids(&store, "Archive")),
        (vec![], vec![1])
    );
}

/// New mail in INBOX, a flag change on 2 and 3 deleted, since the first sync.
async fn changes_after_a_first_sync(server: &FakeServer) -> Store {
    deliver(server, "INBOX", 1..=5);
    let mut store = open().store;
    sync(server, &mut store).await;
    let mut writer = session(server).await;
    writer.select("INBOX").await.unwrap();
    writer
        .store_flags(&[uid(2)], StoreMode::Add, &flagged())
        .await
        .unwrap();
    let deleted = Flags {
        deleted: true,
        ..Flags::default()
    };
    writer
        .store_flags(&[uid(3)], StoreMode::Add, &deleted)
        .await
        .unwrap();
    writer.expunge(&[uid(3)]).await.unwrap();
    deliver(server, "INBOX", [6]);
    store
}

fn changes_are_stored(store: &Store) {
    assert_eq!(
        (uids(store, "INBOX"), at(store, "INBOX", 2).summary.flags),
        (vec![1, 2, 4, 5, 6], flagged())
    );
}

#[tokio::test]
async fn incremental_sync_with_qresync_needs_no_uid_list() {
    let server = server();
    let mut store = changes_after_a_first_sync(&server).await;
    server.fail_next("list_uids", Error::Protocol("UID SEARCH not expected".into()));
    sync(&server, &mut store).await;
    changes_are_stored(&store);
}

#[tokio::test]
async fn incremental_sync_with_condstore_fetches_only_changed_flags() {
    let server = server();
    server.without_qresync();
    let mut store = changes_after_a_first_sync(&server).await;
    server.fail_next(
        "fetch_flags",
        Error::Protocol("full flag fetch not expected".into()),
    );
    sync(&server, &mut store).await;
    changes_are_stored(&store);
}

#[tokio::test]
async fn incremental_sync_without_condstore_compares_uids_and_flags() {
    let server = server();
    server.without_condstore();
    let mut store = changes_after_a_first_sync(&server).await;
    sync(&server, &mut store).await;
    changes_are_stored(&store);
}

#[tokio::test]
async fn unchanged_mailbox_is_not_fetched_again() {
    let server = server();
    deliver(&server, "INBOX", 1..=3);
    let mut store = open().store;
    sync(&server, &mut store).await;
    for command in ["list_uids", "fetch_flags_changed_since", "fetch_summaries"] {
        server.fail_next(command, Error::Protocol(format!("{command} not expected")));
    }
    let mut events = Vec::new();
    let result = sync_account(&mut session(&server).await, &mut store, ACCOUNT, |e| {
        events.push(e)
    })
    .await;
    assert_eq!((result, events), (Ok(()), vec![]));
}

#[tokio::test]
async fn new_uid_validity_resyncs_the_mailbox() {
    let server = server();
    deliver(&server, "INBOX", 1..=3);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let mut writer = session(&server).await;
    writer.select("INBOX").await.unwrap();
    writer.move_messages(&[uid(1)], "Archive").await.unwrap();
    server.change_uid_validity("INBOX").unwrap();
    sync(&server, &mut store).await;
    let subjects: Vec<_> = [1, 2]
        .map(|n| at(&store, "INBOX", n).summary.envelope.subject.unwrap())
        .into();
    assert_eq!(
        (uids(&store, "INBOX"), subjects),
        (vec![1, 2], vec!["Message 2".to_owned(), "Message 3".to_owned()])
    );
}

#[tokio::test]
async fn body_is_fetched_on_request_and_stored() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let id = at(&store, "INBOX", 1).id;
    let body = fetch_body(&mut session(&server).await, &mut store, id)
        .await
        .unwrap();
    assert_eq!((body, store.body(id).unwrap()), (raw(1), Some(raw(1))));
}

#[tokio::test]
async fn stored_body_is_not_fetched_again() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let id = at(&store, "INBOX", 1).id;
    let mut imap = session(&server).await;
    fetch_body(&mut imap, &mut store, id).await.unwrap();
    server.fail_next("fetch_body_chunk", Error::Network("offline".into()));
    assert_eq!(fetch_body(&mut imap, &mut store, id).await, Ok(raw(1)));
}

#[tokio::test]
async fn fetched_body_is_searchable() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let id = at(&store, "INBOX", 1).id;
    fetch_body(&mut session(&server).await, &mut store, id)
        .await
        .unwrap();
    let found: Vec<_> = store.search("body", 10).unwrap().iter().map(|m| m.id).collect();
    assert_eq!(found, [id]);
}

#[tokio::test]
async fn body_of_a_renumbered_mailbox_is_refused() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let id = at(&store, "INBOX", 1).id;
    server.change_uid_validity("INBOX").unwrap();
    let result = fetch_body(&mut session(&server).await, &mut store, id).await;
    assert_eq!(
        result,
        Err(Error::UidValidityChanged {
            mailbox: "INBOX".into()
        })
    );
}

#[tokio::test]
async fn queued_flag_shows_at_once() {
    let server = server();
    deliver(&server, "INBOX", 1..=2);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let flag = Action::Flag {
        messages: inbox_messages(&[1]),
        mode: StoreMode::Add,
        flags: flagged(),
    };
    store.queue(ACCOUNT, &flag).unwrap();
    assert_eq!(at(&store, "INBOX", 1).summary.flags, flagged());
}

#[tokio::test]
async fn queued_move_and_delete_leave_the_mailbox_at_once() {
    let server = server();
    deliver(&server, "INBOX", 1..=3);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let move_one = Action::Move {
        messages: inbox_messages(&[1]),
        to: "Archive".into(),
    };
    let delete_two = Action::Delete {
        messages: inbox_messages(&[2]),
    };
    store.queue(ACCOUNT, &move_one).unwrap();
    store.queue(ACCOUNT, &delete_two).unwrap();
    assert_eq!(uids(&store, "INBOX"), [3]);
}

#[tokio::test]
async fn replay_makes_the_queued_actions_on_the_server() {
    let server = server();
    deliver(&server, "INBOX", 1..=4);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let actions = [
        Action::Flag {
            messages: inbox_messages(&[1]),
            mode: StoreMode::Add,
            flags: flagged(),
        },
        Action::Move {
            messages: inbox_messages(&[2]),
            to: "Archive".into(),
        },
        Action::Delete {
            messages: inbox_messages(&[3]),
        },
        Action::AppendDraft { message: raw(9) },
    ];
    for action in &actions {
        store.queue(ACCOUNT, action).unwrap();
    }
    let refused = replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    let inbox: Vec<_> = on_server(&server, "INBOX").await;
    assert_eq!(
        (
            refused,
            inbox,
            on_server(&server, "Archive").await.len(),
            on_server(&server, "Drafts").await.len(),
            store.next_action(ACCOUNT).unwrap(),
        ),
        (
            Ok(vec![]),
            vec![(1, flagged()), (4, Flags::default())],
            1,
            1,
            None
        )
    );
}

#[tokio::test]
async fn actions_wait_while_offline_and_replay_in_order() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    store
        .queue(
            ACCOUNT,
            &Action::Flag {
                messages: inbox_messages(&[1]),
                mode: StoreMode::Add,
                flags: flagged(),
            },
        )
        .unwrap();
    store
        .queue(
            ACCOUNT,
            &Action::Move {
                messages: inbox_messages(&[1]),
                to: "Archive".into(),
            },
        )
        .unwrap();
    let mut imap = session(&server).await;
    server.fail_next("select", Error::Network("connection refused".into()));
    let offline = replay(&mut imap, &mut store, ACCOUNT).await;
    assert_eq!(offline, Err(Error::Network("connection refused".into())));
    assert!(matches!(
        store.next_action(ACCOUNT),
        Ok(Some((_, Action::Flag { .. })))
    ));

    assert_eq!(replay(&mut imap, &mut store, ACCOUNT).await, Ok(vec![]));
    assert_eq!(on_server(&server, "Archive").await, [(1, flagged())]);
}

#[tokio::test]
async fn refused_action_is_dropped_and_reported() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let nowhere = Action::Move {
        messages: inbox_messages(&[1]),
        to: "Nope".into(),
    };
    store.queue(ACCOUNT, &nowhere).unwrap();
    let refused = replay(&mut session(&server).await, &mut store, ACCOUNT)
        .await
        .unwrap();
    assert!(matches!(&refused[..], [(action, Error::NotFound(_))] if *action == nowhere));
    assert_eq!(store.next_action(ACCOUNT).unwrap(), None);
}

#[tokio::test]
async fn message_of_a_refused_move_returns_on_the_next_sync() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let nowhere = Action::Move {
        messages: inbox_messages(&[1]),
        to: "Nope".into(),
    };
    store.queue(ACCOUNT, &nowhere).unwrap();
    replay(&mut session(&server).await, &mut store, ACCOUNT)
        .await
        .unwrap();
    sync(&server, &mut store).await;
    assert_eq!(uids(&store, "INBOX"), [1]);
}

#[tokio::test]
async fn watcher_retries_after_pauses_that_double_up_to_five_minutes() {
    let mut store = open().store;
    let mut attempts = 0;
    let connect = || {
        attempts += 1;
        let error = match attempts {
            1..=11 => Error::Network("connection refused".into()),
            _ => Error::Auth("invalid credentials".into()),
        };
        ready(Err::<FakeSession, _>(error))
    };
    let mut pauses = Vec::new();
    let sleep = |pause| {
        pauses.push(pause);
        ready(())
    };
    let stopped = watch_inbox(connect, sleep, &mut store, ACCOUNT, drop).await;
    let seconds: Vec<u64> = pauses.iter().map(Duration::as_secs).collect();
    assert_eq!(
        (stopped, seconds),
        (
            Error::Auth("invalid credentials".into()),
            vec![1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300]
        )
    );
}

#[tokio::test]
async fn watcher_syncs_the_inbox_when_idle_reports_a_change() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    let mut connects = 0;
    let connect = || {
        connects += 1;
        let (server, first) = (server.clone(), connects == 1);
        async move {
            if !first {
                return Err(Error::Auth("stop the test".into()));
            }
            let mut session = server.session();
            session.login("ada", "secret").await?;
            Ok(session)
        }
    };
    let mut watching = 0;
    let on_event = |event: SyncEvent| {
        if event == SyncEvent::Watching {
            watching += 1;
            match watching {
                1 => deliver(&server, "INBOX", [2]),
                _ => server.fail_next("idle", Error::Network("connection reset".into())),
            }
        }
    };
    watch_inbox(connect, |_| ready(()), &mut store, ACCOUNT, on_event).await;
    assert_eq!((watching, uids(&store, "INBOX")), (2, vec![1, 2]));
}

#[tokio::test]
async fn watcher_reconnects_after_a_dropped_connection() {
    let server = server();
    let mut store = open().store;
    let mut connects = 0;
    let connect = || {
        connects += 1;
        let (server, attempt) = (server.clone(), connects);
        async move {
            if attempt > 2 {
                return Err(Error::Auth("stop the test".into()));
            }
            let mut session = server.session();
            session.login("ada", "secret").await?;
            Ok(session)
        }
    };
    let mut events = Vec::new();
    let on_event = |event: SyncEvent| {
        if event == SyncEvent::Watching {
            server.fail_next("idle", Error::Network("connection reset".into()));
        }
        events.push(event);
    };
    watch_inbox(connect, |_| ready(()), &mut store, ACCOUNT, on_event).await;
    let retrying = SyncEvent::Retrying {
        after: Duration::from_secs(1),
        error: Error::Network("connection reset".into()),
    };
    assert_eq!(
        events,
        [
            SyncEvent::Watching,
            retrying.clone(),
            SyncEvent::Watching,
            retrying
        ]
    );
}
