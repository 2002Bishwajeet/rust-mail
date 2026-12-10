//! Sync, bodies, queued actions and the Inbox watcher, from the engine's fake server into a real
//! store.

mod common;

use std::future::ready;
use std::time::Duration;

use common::open;
use engine::testing::{FakeServer, FakeSession};
use engine::{
    AccountId, Action, Error, Flags, ImapSession, MailboxId, MailboxRole, MessageId, Messages, Replay,
    StoreMode, SyncEvent, Uid, UidRange, UidValidity, fetch_body, replay, sync_account, watch_inbox,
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

/// The `attempt`th connection a watcher opens to `server`: after the `last` one, a refused login,
/// which stops the watcher.
async fn connection(server: FakeServer, attempt: usize, last: usize) -> engine::Result<FakeSession> {
    if attempt > last {
        return Err(Error::Auth("stop the test".into()));
    }
    let mut session = server.session();
    session.login("ada", "secret").await?;
    Ok(session)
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

fn archive(uids: &[u32]) -> Action {
    Action::Move {
        messages: inbox_messages(uids),
        to: "Archive".into(),
    }
}

fn refusal() -> Error {
    Error::Protocol("MOVE: NO [CANNOT] not allowed".into())
}

/// INBOX with message 1 synced and its body stored.
async fn inbox_with_a_stored_body(server: &FakeServer) -> (Store, MessageId) {
    deliver(server, "INBOX", [1]);
    let mut store = open().store;
    sync(server, &mut store).await;
    let id = at(&store, "INBOX", 1).id;
    fetch_body(&mut session(server).await, &mut store, id)
        .await
        .unwrap();
    (store, id)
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
    let second = at(&store, "INBOX", 2);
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
        (uids(store, "INBOX"), at(store, "INBOX", 2).flags),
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
async fn new_mail_is_fetched_without_the_stored_messages_around_it() {
    let server = server();
    server.without_qresync();
    deliver(&server, "INBOX", 1..=5);
    let mut store = open().store;
    sync(&server, &mut store).await;
    store
        .remove_messages(mailbox(&store, "INBOX"), &[uid(2)])
        .unwrap();
    deliver(&server, "INBOX", [6]);
    server.take_fetched();
    sync(&server, &mut store).await;
    let range = |first, last| UidRange::new(uid(first), uid(last)).unwrap();
    assert_eq!(server.take_fetched(), [range(6, 6), range(2, 2)]);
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
        .map(|n| at(&store, "INBOX", n).envelope.subject.unwrap())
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
    assert_eq!(at(&store, "INBOX", 1).flags, flagged());
}

#[tokio::test]
async fn queued_move_keeps_the_body_and_search_entry() {
    let server = server();
    let (mut store, id) = inbox_with_a_stored_body(&server).await;
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    let found: Vec<_> = store
        .search("body", 10)
        .unwrap()
        .into_iter()
        .map(|m| (m.id, m.mailbox, m.uid))
        .collect();
    assert_eq!(
        (store.body(id).unwrap(), found),
        (Some(raw(1)), vec![(id, mailbox(&store, "Archive"), None)])
    );
}

#[tokio::test]
async fn replayed_move_lands_in_the_target_with_its_body() {
    let server = server();
    let (mut store, id) = inbox_with_a_stored_body(&server).await;
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    sync(&server, &mut store).await;
    let stored = store.message(id).unwrap().unwrap();
    assert_eq!(
        (
            uids(&store, "INBOX"),
            uids(&store, "Archive"),
            (stored.mailbox, stored.uid),
            store.body(id).unwrap()
        ),
        (
            vec![],
            vec![1],
            (mailbox(&store, "Archive"), Some(uid(1))),
            Some(raw(1))
        )
    );
}

#[tokio::test]
async fn queued_move_and_delete_leave_the_mailbox_at_once() {
    let server = server();
    deliver(&server, "INBOX", 1..=3);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let delete_two = Action::Delete {
        messages: inbox_messages(&[2]),
    };
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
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
        archive(&[2]),
        Action::Delete {
            messages: inbox_messages(&[3]),
        },
        Action::AppendDraft { message: raw(9) },
    ];
    for action in &actions {
        store.queue(ACCOUNT, action).unwrap();
    }
    let replayed = replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    let inbox: Vec<_> = on_server(&server, "INBOX").await;
    assert_eq!(
        (
            replayed,
            inbox,
            on_server(&server, "Archive").await.len(),
            on_server(&server, "Drafts").await.len(),
            store.next_action(ACCOUNT).unwrap(),
        ),
        (
            Replay::default(),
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
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    let mut imap = session(&server).await;
    server.fail_next("select", Error::Network("connection refused".into()));
    let offline = replay(&mut imap, &mut store, ACCOUNT).await;
    assert_eq!(offline.stopped, Some(Error::Network("connection refused".into())));
    assert!(matches!(
        store.next_action(ACCOUNT),
        Ok(Some((_, Action::Flag { .. })))
    ));

    assert_eq!(replay(&mut imap, &mut store, ACCOUNT).await, Replay::default());
    assert_eq!(on_server(&server, "Archive").await, [(1, flagged())]);
}

#[tokio::test]
async fn refused_action_is_dropped_and_reported() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    server.fail_next("move_messages", refusal());
    let replayed = replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    let expected = Replay {
        refused: vec![(archive(&[1]), refusal())],
        stopped: None,
    };
    assert_eq!((replayed, store.next_action(ACCOUNT).unwrap()), (expected, None));
}

#[tokio::test]
async fn refusal_before_a_lost_connection_is_still_reported() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let draft = Action::AppendDraft { message: raw(9) };
    let flag = Action::Flag {
        messages: inbox_messages(&[1]),
        mode: StoreMode::Add,
        flags: flagged(),
    };
    store.queue(ACCOUNT, &draft).unwrap();
    store.queue(ACCOUNT, &flag).unwrap();
    let over_quota = Error::Protocol("APPEND: NO [OVERQUOTA] mailbox full".into());
    let reset = Error::Network("connection reset".into());
    server.fail_next("append", over_quota.clone());
    server.fail_next("store_flags", reset.clone());
    let replayed = replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    let expected = Replay {
        refused: vec![(draft, over_quota)],
        stopped: Some(reset),
    };
    let queued = store.next_action(ACCOUNT).unwrap().map(|(_, action)| action);
    assert_eq!((replayed, queued), (expected, Some(flag)));
}

#[tokio::test]
async fn message_of_a_refused_move_returns_with_its_body_on_the_next_sync() {
    let server = server();
    let (mut store, id) = inbox_with_a_stored_body(&server).await;
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    server.fail_next("move_messages", refusal());
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    sync(&server, &mut store).await;
    let stored = store.message(id).unwrap().unwrap();
    assert_eq!(
        (
            uids(&store, "INBOX"),
            (stored.mailbox, stored.uid),
            store.body(id).unwrap()
        ),
        (vec![1], (mailbox(&store, "INBOX"), Some(uid(1))), Some(raw(1)))
    );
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
    let mut attempts = 0;
    let connect = || {
        attempts += 1;
        connection(server.clone(), attempts, 1)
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
async fn watcher_backoff_grows_until_idle_has_run() {
    let server = server();
    let mut store = open().store;
    let mut attempts = 0;
    let connect = || {
        attempts += 1;
        connection(server.clone(), attempts, 3)
    };
    let mut watching = 0;
    let on_event = |event: SyncEvent| {
        if event == SyncEvent::Watching {
            watching += 1;
            if watching != 3 {
                server.fail_next("idle", Error::Network("connection reset".into()));
            }
        }
    };
    let mut pauses = Vec::new();
    let sleep = |pause| {
        pauses.push(pause);
        ready(())
    };
    watch_inbox(connect, sleep, &mut store, ACCOUNT, on_event).await;
    assert_eq!(pauses, [1, 2, 1].map(Duration::from_secs));
}

#[tokio::test]
async fn watcher_polls_the_inbox_on_a_server_without_idle() {
    let server = server();
    server.without_idle();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    let mut attempts = 0;
    let connect = || {
        attempts += 1;
        connection(server.clone(), attempts, 1)
    };
    let mut pauses = Vec::new();
    let sleep = |pause| {
        pauses.push(pause);
        match pauses.len() {
            1 => deliver(&server, "INBOX", [2]),
            2 => server.fail_next("select", Error::Network("connection reset".into())),
            _ => {}
        }
        ready(())
    };
    watch_inbox(connect, sleep, &mut store, ACCOUNT, drop).await;
    let poll = Duration::from_secs(5 * 60);
    assert_eq!(
        (pauses, uids(&store, "INBOX")),
        (vec![poll, poll, Duration::from_secs(1)], vec![1, 2])
    );
}

#[tokio::test]
async fn watcher_keeps_watching_when_one_mailbox_fails() {
    let server = server();
    let broken = Error::Protocol("FETCH: 1 response could not be decoded".into());
    server.break_mailbox("Archive", broken.clone());
    let mut store = open().store;
    let mut attempts = 0;
    let connect = || {
        attempts += 1;
        connection(server.clone(), attempts, 1)
    };
    let mut events = Vec::new();
    let on_event = |event: SyncEvent| {
        if event == SyncEvent::Watching {
            server.fail_next("idle", Error::Network("connection reset".into()));
        }
        events.push(event);
    };
    watch_inbox(connect, |_| ready(()), &mut store, ACCOUNT, on_event).await;
    let failed = SyncEvent::Failed {
        mailbox: "Archive".into(),
        error: broken,
    };
    assert_eq!(events[..2], [failed, SyncEvent::Watching]);
}

#[tokio::test]
async fn watcher_replays_the_queue_once_back_online() {
    let server = server();
    deliver(&server, "INBOX", 1..=2);
    let mut store = open().store;
    sync(&server, &mut store).await;
    server.without_condstore();
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    let flag = Action::Flag {
        messages: inbox_messages(&[2]),
        mode: StoreMode::Add,
        flags: flagged(),
    };
    store.queue(ACCOUNT, &flag).unwrap();
    let mut attempts = 0;
    let connect = || {
        attempts += 1;
        let (server, attempt) = (server.clone(), attempts);
        async move {
            match attempt {
                1 => Err(Error::Network("connection refused".into())),
                _ => connection(server, attempt, 2).await,
            }
        }
    };
    let mut progress = Vec::new();
    let on_event = |event: SyncEvent| match event {
        SyncEvent::Watching => server.fail_next("idle", Error::Network("connection reset".into())),
        SyncEvent::Progress { mailbox, .. } => progress.push(mailbox),
        _ => {}
    };
    watch_inbox(connect, |_| ready(()), &mut store, ACCOUNT, on_event).await;
    assert_eq!(
        (
            on_server(&server, "INBOX").await,
            progress,
            uids(&store, "INBOX"),
            uids(&store, "Archive"),
            at(&store, "INBOX", 2).flags
        ),
        (
            vec![(2, flagged())],
            vec!["Archive".to_owned()],
            vec![2],
            vec![1],
            flagged()
        )
    );
}

#[tokio::test]
async fn watcher_reports_refused_actions() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    server.fail_next("move_messages", refusal());
    let mut attempts = 0;
    let connect = || {
        attempts += 1;
        connection(server.clone(), attempts, 1)
    };
    let mut events = Vec::new();
    let on_event = |event: SyncEvent| {
        if event == SyncEvent::Watching {
            server.fail_next("idle", Error::Network("connection reset".into()));
        }
        events.push(event);
    };
    watch_inbox(connect, |_| ready(()), &mut store, ACCOUNT, on_event).await;
    let refused = SyncEvent::Refused {
        action: archive(&[1]),
        error: refusal(),
    };
    assert_eq!(events.first(), Some(&refused));
}
