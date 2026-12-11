//! Sync, bodies, queued actions and the Inbox watcher, from the engine's fake server into a real
//! store.

mod common;

use std::future::{pending, ready};
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use common::{key, open, search};
use engine::testing::{FakeServer, FakeSession};
use engine::{
    AccountId, Action, Check, Error, Flags, ImapSession, MailboxId, MailboxRole, MessageId, Messages, Pacing,
    Queued, Replay, SavedDraft, StoreMode, SyncEvent, Uid, UidRange, UidValidity, cancel_draft, fetch_body,
    replay, save_draft, sync_account, sync_mailbox, watch_inbox,
};
use mail_store::{FailedDraft, Store, StoredMessage};
use tokio::sync::Notify;

const ACCOUNT: AccountId = AccountId(1);
const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);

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

fn seen() -> Flags {
    Flags {
        seen: true,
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

async fn drafts_on_server(server: &FakeServer) -> Vec<Vec<u8>> {
    let mut session = session(server).await;
    session.select("Drafts").await.unwrap();
    let mut drafts = Vec::new();
    for uid in session.list_uids().await.unwrap() {
        drafts.push(session.fetch_body_chunk(uid, 0, u32::MAX).await.unwrap());
    }
    drafts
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

fn draft_save(n: u32) -> Action {
    draft_save_of(1, n)
}

fn draft_save_of(draft: u64, n: u32) -> Action {
    Action::AppendDraft {
        draft,
        message: raw(n),
        replaces: Vec::new(),
    }
}

fn refusal() -> Error {
    Error::Protocol("MOVE: NO [CANNOT] not allowed".into())
}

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
async fn sync_records_when_each_mailbox_was_last_in_step() {
    let server = server();
    let mut store = open().store;
    let inbox = mailbox(&store, "INBOX");
    let before = store.synced_at(inbox).unwrap();
    let start = std::time::SystemTime::now() - Duration::from_secs(1);
    sync(&server, &mut store).await;
    let after = store.synced_at(inbox).unwrap();
    assert_eq!((before, after.is_some_and(|t| t >= start)), (None, true));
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
    let found: Vec<_> = search(&store, "body", 10).iter().map(|m| m.id).collect();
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
    let found: Vec<_> = search(&store, "body", 10)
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
        draft_save(9),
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
            Replay {
                moved_to: vec!["Archive".into()],
                ..Replay::default()
            },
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
        Ok(Some(Queued {
            action: Action::Flag { .. },
            ..
        }))
    ));

    assert_eq!(replay(&mut imap, &mut store, ACCOUNT).await.stopped, None);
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
        ..Replay::default()
    };
    assert_eq!((replayed, store.next_action(ACCOUNT).unwrap()), (expected, None));
}

#[tokio::test]
async fn refusal_before_a_lost_connection_is_still_reported() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let draft = draft_save(9);
    let flag = Action::Flag {
        messages: inbox_messages(&[1]),
        mode: StoreMode::Add,
        flags: flagged(),
    };
    store.queue(ACCOUNT, &draft).unwrap();
    store.queue(ACCOUNT, &flag).unwrap();
    let no_permission = Error::Protocol("APPEND: NO [NOPERM] read-only".into());
    let reset = Error::Network("connection reset".into());
    server.fail_next("append", no_permission.clone());
    server.fail_next("store_flags", reset.clone());
    let replayed = replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    let expected = Replay {
        refused: vec![(draft, no_permission)],
        stopped: Some(reset),
        ..Replay::default()
    };
    let queued = store.next_action(ACCOUNT).unwrap().map(|queued| queued.action);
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
async fn refused_move_puts_the_message_back_at_once_and_leaves_no_copy_in_the_target() {
    let server = server();
    let (mut store, id) = inbox_with_a_stored_body(&server).await;
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    server.fail_next("move_messages", refusal());
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    let back = (uids(&store, "INBOX"), store.body(id).unwrap());
    store
        .remove_messages(mailbox(&store, "INBOX"), &[uid(1)])
        .unwrap();
    let anywhere_else = store.message(id).unwrap();
    assert_eq!((back, anywhere_else), ((vec![1], Some(raw(1))), None));
}

#[tokio::test]
async fn message_of_a_refused_delete_returns_when_its_mailbox_syncs() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let delete = Action::Delete {
        messages: inbox_messages(&[1]),
    };
    store.queue(ACCOUNT, &delete).unwrap();
    server.fail_next("store_flags", refusal());
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    let gone = uids(&store, "INBOX");
    sync_mailbox(&mut session(&server).await, &mut store, ACCOUNT, "INBOX", drop)
        .await
        .unwrap();
    assert_eq!((gone, uids(&store, "INBOX")), (vec![], vec![1]));
}

fn in_use() -> Error {
    Error::Deferred("[INUSE] IMAP MOVE failed: NO mailbox in use".into())
}

fn queued_actions(store: &Store) -> Option<Action> {
    store.next_action(ACCOUNT).unwrap().map(|queued| queued.action)
}

#[tokio::test]
async fn deferred_action_stays_queued_and_holds_back_the_later_ones_until_its_retry() {
    let server = server();
    deliver(&server, "INBOX", 1..=2);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let star_two = Action::Flag {
        messages: inbox_messages(&[2]),
        mode: StoreMode::Add,
        flags: flagged(),
    };
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    store.queue(ACCOUNT, &star_two).unwrap();
    server.fail_next("move_messages", in_use());
    let first = replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    let again = replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    let held = |replayed: Replay| {
        let retry_at = replayed.retry_at.is_some();
        (
            retry_at,
            Replay {
                retry_at: None,
                ..replayed
            },
        )
    };
    assert_eq!(
        (
            held(first),
            held(again),
            queued_actions(&store),
            on_server(&server, "INBOX").await
        ),
        (
            (true, Replay::default()),
            (true, Replay::default()),
            Some(archive(&[1])),
            vec![(1, Flags::default()), (2, Flags::default())]
        )
    );
}

#[tokio::test]
async fn deferred_action_waits_a_minute_before_its_retry() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    server.fail_next("move_messages", in_use());
    let before = std::time::SystemTime::now();
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    let held = store.next_action(ACCOUNT).unwrap().unwrap();
    let wait = held.retry_at.unwrap().duration_since(before).unwrap();
    assert_eq!(
        (held.deferrals, wait > 50 * SECOND && wait <= 2 * MINUTE),
        (1, true),
        "{wait:?}"
    );
}

#[tokio::test]
async fn deferred_action_waits_a_minute_from_when_it_was_turned_away() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    let draft_saved = std::sync::Arc::new(std::sync::Mutex::new(None));
    let saved = draft_saved.clone();
    server.after_next("append", move || {
        std::thread::sleep(Duration::from_millis(20));
        *saved.lock().unwrap() = Some(std::time::SystemTime::now());
    });
    server.fail_next("move_messages", in_use());
    let replayed = replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    let turned_away = draft_saved.lock().unwrap().unwrap();
    assert!(replayed.retry_at.unwrap() >= turned_away + MINUTE);
}

#[tokio::test]
async fn deferred_action_is_made_once_its_retry_is_due() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    server.fail_next("move_messages", in_use());
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    let held = store.next_action(ACCOUNT).unwrap().unwrap();
    store
        .defer(held.id, held.deferrals, std::time::UNIX_EPOCH)
        .unwrap();
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    assert_eq!(
        (queued_actions(&store), on_server(&server, "Archive").await.len()),
        (None, 1)
    );
}

#[tokio::test]
async fn watcher_idles_only_until_a_deferred_action_is_due() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    server.fail_next("move_messages", in_use());
    let mut attempts = 0;
    let connect = || {
        attempts += 1;
        connection(server.clone(), attempts, 1)
    };
    let on_event = |event: SyncEvent| {
        if event == SyncEvent::Watching {
            server.fail_next("idle", Error::Network("connection reset".into()));
        }
    };
    watch_inbox(
        connect,
        |_| ready(()),
        pending,
        &mut Pacing::default(),
        &mut store,
        ACCOUNT,
        on_event,
    )
    .await;
    let timeouts = server.take_idle_timeouts();
    assert!(
        matches!(timeouts[..], [timeout] if timeout > 50 * SECOND && timeout <= MINUTE),
        "{timeouts:?}"
    );
}

#[tokio::test]
async fn watcher_polls_again_when_a_deferred_action_is_due() {
    let server = server();
    server.without_idle();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    server.fail_next("move_messages", in_use());
    let mut attempts = 0;
    let connect = || {
        attempts += 1;
        connection(server.clone(), attempts, 1)
    };
    let mut pauses = Vec::new();
    let sleep = |pause| {
        pauses.push(pause);
        server.fail_next("select", Error::Network("connection reset".into()));
        ready(())
    };
    watch_inbox(
        connect,
        sleep,
        pending,
        &mut Pacing::default(),
        &mut store,
        ACCOUNT,
        drop,
    )
    .await;
    assert!(
        pauses
            .first()
            .is_some_and(|&poll| poll > 50 * SECOND && poll <= MINUTE),
        "{pauses:?}"
    );
}

#[tokio::test]
async fn action_deferred_too_often_is_refused_and_undone() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    let mut replayed = Replay::default();
    for _ in 0..10 {
        if let Some(held) = store.next_action(ACCOUNT).unwrap() {
            store
                .defer(held.id, held.deferrals, std::time::UNIX_EPOCH)
                .unwrap();
        }
        server.fail_next("move_messages", in_use());
        replayed = replay(&mut session(&server).await, &mut store, ACCOUNT).await;
        if !replayed.refused.is_empty() {
            break;
        }
    }
    assert_eq!(
        (replayed.refused, queued_actions(&store), uids(&store, "INBOX")),
        (vec![(archive(&[1]), in_use())], None, vec![1])
    );
}

#[tokio::test]
async fn refused_draft_save_is_kept_as_a_failed_draft() {
    let server = server();
    let mut store = open().store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    let read_only = Error::NotFound("Drafts: [NOPERM] IMAP APPEND failed: NO read-only".into());
    server.fail_next("append", read_only.clone());
    let replayed = replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    let failed = FailedDraft {
        draft: 1,
        message: raw(1),
        error: read_only.to_string(),
    };
    assert_eq!(
        (
            replayed.refused,
            queued_actions(&store),
            store.failed_drafts(ACCOUNT).unwrap()
        ),
        (vec![(draft_save(1), read_only)], None, vec![failed])
    );
}

#[tokio::test]
async fn failed_draft_queued_again_lands_in_drafts() {
    let server = server();
    let mut store = open().store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    server.fail_next("append", refusal());
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    let failed = store.failed_drafts(ACCOUNT).unwrap().remove(0);
    store.queue(ACCOUNT, &draft_save_of(failed.draft, 1)).unwrap();
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    assert_eq!(
        (
            store.failed_drafts(ACCOUNT).unwrap(),
            drafts_on_server(&server).await
        ),
        (vec![], vec![raw(1)])
    );
}

#[tokio::test]
async fn cancelling_a_failed_draft_drops_it() {
    let server = server();
    let mut store = open().store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    server.fail_next("append", refusal());
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    cancel_draft(&mut session(&server).await, &mut store, ACCOUNT, 1)
        .await
        .unwrap();
    assert_eq!(store.failed_drafts(ACCOUNT).unwrap(), vec![]);
}

#[tokio::test]
async fn draft_appended_before_the_connection_dropped_counts_as_saved() {
    let server = server();
    let mut store = open().store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    server.fail_after_next_append(Error::Network("connection reset".into()));
    let dropped = replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    store.queue(ACCOUNT, &draft_save(2)).unwrap();
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    assert_eq!(
        (dropped.stopped.is_some(), drafts_on_server(&server).await),
        (true, vec![raw(2)])
    );
}

fn within_jitter(pauses: &[Duration], bases: &[Duration]) -> bool {
    pauses.len() == bases.len()
        && pauses
            .iter()
            .zip(bases)
            .all(|(pause, base)| pause >= base && *pause <= base.mul_f64(1.25))
}

async fn watch_refused(failures: &[Error], pacing: &mut Pacing) -> (Error, Vec<Duration>) {
    let server = server();
    let mut store = open().store;
    let mut attempts = 0;
    let connect = || {
        if let Some(error) = failures.get(attempts) {
            server.fail_next("login", error.clone());
        }
        attempts += 1;
        connection(server.clone(), attempts, failures.len())
    };
    let mut pauses = Vec::new();
    let sleep = |pause| {
        pauses.push(pause);
        ready(())
    };
    let stopped = watch_inbox(connect, sleep, pending, pacing, &mut store, ACCOUNT, drop).await;
    (stopped, pauses)
}

#[tokio::test]
async fn watcher_retries_a_lost_network_after_pauses_that_double_up_to_five_minutes() {
    let failures = vec![Error::Network("connection refused".into()); 11];
    let (_, pauses) = watch_refused(&failures, &mut Pacing::default()).await;
    let bases = [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300].map(|s| s * SECOND);
    assert!(within_jitter(&pauses, &bases), "{pauses:?}");
}

#[tokio::test]
async fn watcher_leaves_a_busy_server_alone_from_one_minute_to_one_hour() {
    let (_, pauses) = watch_refused(&vec![unavailable(); 8], &mut Pacing::default()).await;
    let bases = [1, 2, 4, 8, 16, 32, 60, 60].map(|m| m * MINUTE);
    assert!(within_jitter(&pauses, &bases), "{pauses:?}");
}

#[tokio::test]
async fn watcher_waits_as_long_as_the_server_says() {
    let throttled = Error::Busy {
        reason: "NO Request is throttled. Suggested Backoff Time: 1800000 milliseconds".into(),
        wait: Some(30 * MINUTE),
    };
    let (_, pauses) = watch_refused(&[throttled], &mut Pacing::default()).await;
    assert!(
        pauses.len() == 1 && (30 * MINUTE..=33 * MINUTE).contains(&pauses[0]),
        "{pauses:?}"
    );
}

fn too_many_connections() -> Error {
    Error::TooManyConnections("NO Too many simultaneous connections".into())
}

fn unavailable() -> Error {
    Error::Busy {
        reason: "NO [UNAVAILABLE] try later".into(),
        wait: None,
    }
}

#[tokio::test]
async fn watcher_turned_away_for_too_many_connections_waits() {
    let failures = [too_many_connections(), too_many_connections()];
    let (_, pauses) = watch_refused(&failures, &mut Pacing::default()).await;
    assert!(within_jitter(&pauses, &[MINUTE, 2 * MINUTE]), "{pauses:?}");
}

#[tokio::test]
async fn watcher_stops_on_a_refused_password_and_asks_for_it() {
    let mut pacing = Pacing::default();
    let (stopped, pauses) = watch_refused(&[], &mut pacing).await;
    assert_eq!(
        (stopped, pauses, pacing.needs_password()),
        (Error::Auth("stop the test".into()), vec![], true)
    );
}

#[tokio::test]
async fn refused_password_is_tried_again_after_five_minutes_then_ten() {
    let mut pacing = Pacing::default();
    let mut pauses = Vec::new();
    for _ in 0..3 {
        pauses.extend(watch_refused(&[], &mut pacing).await.1);
    }
    let bases = [5 * MINUTE, 10 * MINUTE];
    let started_late_by_at_most_a_second = pauses.len() == 2
        && pauses
            .iter()
            .zip(bases)
            .all(|(pause, base)| (base - SECOND..=base.mul_f64(1.25)).contains(pause));
    assert!(started_late_by_at_most_a_second, "{pauses:?}");
}

#[tokio::test]
async fn a_sign_in_that_works_starts_refused_passwords_over() {
    let mut pacing = Pacing::default();
    watch_refused(&[], &mut pacing).await;
    let server = server();
    server.fail_next("list_mailboxes", Error::Network("reset".into()));
    let mut store = open().store;
    let mut attempts = 0;
    let connect = || {
        attempts += 1;
        connection(server.clone(), attempts, 1)
    };
    let mut pauses = Vec::new();
    let sleep = |pause| {
        pauses.push(pause);
        ready(())
    };
    watch_inbox(connect, sleep, pending, &mut pacing, &mut store, ACCOUNT, drop).await;
    let left = pacing.wait(Instant::now(), Check::Background);
    assert!(
        pauses.len() == 2 && within_jitter(&pauses[1..], &[SECOND]) && left <= Some(5 * MINUTE.mul_f64(1.25)),
        "{pauses:?} {left:?}"
    );
}

#[tokio::test]
async fn new_password_is_tried_at_once() {
    let mut pacing = Pacing::default();
    watch_refused(&[], &mut pacing).await;
    pacing.password_changed();
    let (_, pauses) = watch_refused(&[], &mut pacing).await;
    assert_eq!(pauses, []);
}

async fn woken_during_the_first_pause(failures: &[Error], pacing: &mut Pacing) -> Vec<Duration> {
    let server = server();
    let mut store = open().store;
    let mut attempts = 0;
    let connect = || {
        if let Some(error) = failures.get(attempts) {
            server.fail_next("login", error.clone());
        }
        attempts += 1;
        connection(server.clone(), attempts, failures.len())
    };
    let mut pauses = Vec::new();
    let sleep = |pause| {
        pauses.push(pause);
        let first = pauses.len() == 1;
        async move {
            if first {
                pending::<()>().await;
            }
        }
    };
    watch_inbox(connect, sleep, || ready(()), pacing, &mut store, ACCOUNT, drop).await;
    pauses
}

#[tokio::test]
async fn woken_watcher_skips_a_network_backoff() {
    let lost = Error::Network("connection refused".into());
    let pauses = woken_during_the_first_pause(&[lost], &mut Pacing::default()).await;
    assert!(within_jitter(&pauses, &[SECOND]), "{pauses:?}");
}

#[tokio::test]
async fn woken_watcher_still_leaves_a_busy_server_alone() {
    let mut waited_out = Vec::new();
    for refusal in [unavailable(), too_many_connections()] {
        let pauses = woken_during_the_first_pause(&[refusal], &mut Pacing::default()).await;
        waited_out.push(pauses.len() == 2 && (pauses[0] - SECOND..=pauses[0]).contains(&pauses[1]));
    }
    assert_eq!(waited_out, [true; 2]);
}

#[tokio::test]
async fn woken_watcher_still_waits_as_long_as_the_server_says() {
    let throttled = Error::Busy {
        reason: "NO Request is throttled. Suggested Backoff Time: 1800000 milliseconds".into(),
        wait: Some(30 * MINUTE),
    };
    let pauses = woken_during_the_first_pause(&[throttled], &mut Pacing::default()).await;
    let waited_out = pauses.len() == 2 && (pauses[0] - SECOND..=pauses[0]).contains(&pauses[1]);
    assert!(waited_out, "{pauses:?}");
}

#[tokio::test]
async fn woken_watcher_does_not_retry_a_refused_password_early() {
    let mut pacing = Pacing::default();
    watch_refused(&[], &mut pacing).await;
    let pauses = woken_during_the_first_pause(&[], &mut pacing).await;
    let waited_out = pauses.len() == 2 && (pauses[0] - SECOND..=pauses[0]).contains(&pauses[1]);
    assert!(waited_out, "{pauses:?}");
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
    watch_inbox(
        connect,
        |_| ready(()),
        pending,
        &mut Pacing::default(),
        &mut store,
        ACCOUNT,
        on_event,
    )
    .await;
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
    watch_inbox(
        connect,
        sleep,
        pending,
        &mut Pacing::default(),
        &mut store,
        ACCOUNT,
        on_event,
    )
    .await;
    assert!(
        within_jitter(&pauses, &[SECOND, 2 * SECOND, SECOND]),
        "{pauses:?}"
    );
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
    watch_inbox(
        connect,
        sleep,
        pending,
        &mut Pacing::default(),
        &mut store,
        ACCOUNT,
        drop,
    )
    .await;
    let poll = Duration::from_secs(5 * 60);
    assert_eq!(
        (
            &pauses[..2],
            within_jitter(&pauses[2..], &[SECOND]),
            uids(&store, "INBOX")
        ),
        (&[poll, poll][..], true, vec![1, 2])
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
    watch_inbox(
        connect,
        |_| ready(()),
        pending,
        &mut Pacing::default(),
        &mut store,
        ACCOUNT,
        on_event,
    )
    .await;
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
    watch_inbox(
        connect,
        |_| ready(()),
        pending,
        &mut Pacing::default(),
        &mut store,
        ACCOUNT,
        on_event,
    )
    .await;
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
async fn watcher_reports_refused_actions_in_words() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    let read_only = Error::Protocol("[NOPERM] IMAP MOVE failed: NO read-only".into());
    server.fail_next("move_messages", read_only.clone());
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
    watch_inbox(
        connect,
        |_| ready(()),
        pending,
        &mut Pacing::default(),
        &mut store,
        ACCOUNT,
        on_event,
    )
    .await;
    let refused = SyncEvent::Refused {
        action: archive(&[1]),
        error: read_only,
        summary: "Couldn't move 1 message to Archive: no permission".into(),
    };
    assert_eq!(events.first(), Some(&refused));
}

#[tokio::test]
async fn sync_does_not_fetch_again_what_a_queued_move_or_delete_took_out() {
    let server = server();
    server.without_qresync();
    deliver(&server, "INBOX", 1..=3);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let delete_two = Action::Delete {
        messages: inbox_messages(&[2]),
    };
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    store.queue(ACCOUNT, &delete_two).unwrap();
    deliver(&server, "INBOX", [4]);
    server.take_fetched();
    sync(&server, &mut store).await;
    let four = UidRange::new(uid(4), uid(4)).unwrap();
    assert_eq!(
        (uids(&store, "INBOX"), server.take_fetched()),
        (vec![3, 4], vec![four])
    );
}

#[tokio::test]
async fn sync_keeps_a_queued_flag_change_on_top_of_the_servers_flags() {
    let server = server();
    server.without_condstore();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let mark_read = Action::Flag {
        messages: inbox_messages(&[1]),
        mode: StoreMode::Add,
        flags: seen(),
    };
    store.queue(ACCOUNT, &mark_read).unwrap();
    let mut other = session(&server).await;
    other.select("INBOX").await.unwrap();
    other
        .store_flags(&[uid(1)], StoreMode::Add, &flagged())
        .await
        .unwrap();
    sync(&server, &mut store).await;
    let both = Flags {
        seen: true,
        flagged: true,
        ..Flags::default()
    };
    assert_eq!(at(&store, "INBOX", 1).flags, both);
}

#[tokio::test]
async fn watcher_replays_a_move_queued_while_it_watches() {
    let server = server();
    server.without_qresync();
    deliver(&server, "INBOX", 1..=2);
    let fixture = open();
    let mut app = Store::open(&fixture.path, &key()).unwrap();
    let mut store = fixture.store;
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
                1 => {
                    app.queue(ACCOUNT, &archive(&[1])).unwrap();
                    deliver(&server, "INBOX", [3]);
                }
                _ => server.fail_next("idle", Error::Network("connection reset".into())),
            }
        }
    };
    watch_inbox(
        connect,
        |_| ready(()),
        pending,
        &mut Pacing::default(),
        &mut store,
        ACCOUNT,
        on_event,
    )
    .await;
    assert_eq!(
        (
            on_server(&server, "Archive").await.len(),
            uids(&store, "INBOX"),
            at(&store, "Archive", 1).envelope.subject
        ),
        (1, vec![2, 3], Some("Message 1".into()))
    );
}

fn progress(mailbox: &str, done: usize, total: usize) -> SyncEvent {
    SyncEvent::Progress {
        mailbox: mailbox.into(),
        done,
        total,
    }
}

async fn watch_until_idle(server: &FakeServer, store: &mut Store, mut on_event: impl FnMut(SyncEvent)) {
    let mut attempts = 0;
    let connect = || {
        attempts += 1;
        connection(server.clone(), attempts, 1)
    };
    let on_event = |event: SyncEvent| {
        if event == SyncEvent::Watching {
            server.fail_next("idle", Error::Network("connection reset".into()));
        }
        on_event(event);
    };
    watch_inbox(
        connect,
        |_| ready(()),
        pending,
        &mut Pacing::default(),
        store,
        ACCOUNT,
        on_event,
    )
    .await;
}

#[tokio::test]
async fn watcher_stores_new_inbox_mail_before_the_next_history_batch() {
    let server = server();
    deliver(&server, "INBOX", 1..=1000);
    let mut store = open().store;
    let mut events = Vec::new();
    watch_until_idle(&server, &mut store, |event| {
        if event == progress("INBOX", 200, 1000) {
            deliver(&server, "INBOX", [1001]);
        }
        events.push(event);
    })
    .await;
    assert_eq!(
        events[..3],
        [
            progress("INBOX", 200, 1000),
            progress("INBOX", 1, 1),
            progress("INBOX", 400, 1000)
        ]
    );
}

#[tokio::test]
async fn watcher_without_condstore_compares_flags_during_the_history_only_when_the_inbox_changed() {
    let server = server();
    server.without_condstore();
    deliver(&server, "INBOX", 1..=1000);
    let mut store = open().store;
    let mut events = Vec::new();
    watch_until_idle(&server, &mut store, |event| {
        if event == progress("INBOX", 200, 1000) {
            deliver(&server, "INBOX", [1001]);
        }
        events.push(event);
    })
    .await;
    assert_eq!(
        events[..2],
        [progress("INBOX", 200, 1000), progress("INBOX", 1, 1)]
    );
    assert_eq!(
        server.take_flags_fetched(),
        [UidRange::new(uid(801), uid(1000)).unwrap()]
    );
    assert_eq!(uids(&store, "INBOX"), (1..=1001).collect::<Vec<_>>());
}

#[tokio::test]
async fn watcher_without_condstore_applies_an_expunge_during_the_history() {
    let server = server();
    server.without_condstore();
    deliver(&server, "INBOX", 1..=1000);
    let mut store = open().store;
    watch_until_idle(&server, &mut store, |event| {
        if event == progress("INBOX", 200, 1000) {
            server.expunge("INBOX", uid(1000)).unwrap();
        }
    })
    .await;
    let compared = UidRange::new(uid(801), uid(999)).unwrap();
    assert_eq!(server.take_flags_fetched(), [compared]);
    assert_eq!(uids(&store, "INBOX"), (1..=999).collect::<Vec<_>>());
}

#[tokio::test]
async fn watcher_fetches_history_newest_first_in_batches_inbox_first() {
    let server = server();
    deliver(&server, "Archive", 1..=2);
    deliver(&server, "INBOX", 3..=452);
    let mut store = open().store;
    watch_until_idle(&server, &mut store, drop).await;
    let range = |first, last| UidRange::new(uid(first), uid(last)).unwrap();
    assert_eq!(
        server.take_fetched(),
        [range(251, 450), range(51, 250), range(1, 50), range(1, 2)]
    );
}

#[tokio::test]
async fn watcher_resumes_history_left_by_an_earlier_connection() {
    let server = server();
    deliver(&server, "INBOX", 1..=450);
    let mut store = open().store;
    let interrupt = |_| server.fail_next("fetch_summaries", Error::Network("reset".into()));
    let interrupted = sync_account(&mut session(&server).await, &mut store, ACCOUNT, interrupt).await;
    assert!(interrupted.is_err());
    watch_until_idle(&server, &mut store, drop).await;
    assert_eq!(uids(&store, "INBOX"), (1..=450).collect::<Vec<_>>());
}

#[tokio::test]
async fn watcher_fetches_again_the_inbox_history_a_failed_batch_left() {
    let server = server();
    deliver(&server, "INBOX", 1..=450);
    let mut store = open().store;
    let unavailable = Error::Protocol("NO [UNAVAILABLE] try again later".into());
    let mut attempts = 0;
    let connect = || {
        attempts += 1;
        connection(server.clone(), attempts, 1)
    };
    let mut events = Vec::new();
    let on_event = |event: SyncEvent| {
        if event == progress("INBOX", 200, 450) {
            server.fail_next("fetch_summaries", unavailable.clone());
        }
        if events.contains(&SyncEvent::Watching) && event == SyncEvent::Watching {
            server.fail_next("idle", Error::Network("connection reset".into()));
        }
        events.push(event);
    };
    watch_inbox(
        connect,
        |_| ready(()),
        pending,
        &mut Pacing::default(),
        &mut store,
        ACCOUNT,
        on_event,
    )
    .await;
    let failed = SyncEvent::Failed {
        mailbox: "INBOX".into(),
        error: unavailable,
    };
    assert_eq!(
        events[..6],
        [
            progress("INBOX", 200, 450),
            failed,
            SyncEvent::Watching,
            progress("INBOX", 200, 250),
            progress("INBOX", 250, 250),
            SyncEvent::Watching
        ]
    );
    assert_eq!(uids(&store, "INBOX"), (1..=450).collect::<Vec<_>>());
}

#[tokio::test]
async fn watcher_idles_on_the_inbox_after_the_last_history_batch_failed_in_another_mailbox() {
    let server = server();
    deliver(&server, "INBOX", 1..=2);
    deliver(&server, "Archive", 3..=4);
    let mut store = open().store;
    let unavailable = Error::Protocol("NO [UNAVAILABLE] try again later".into());
    let (mut failed, mut selected_when_idling) = (false, None);
    watch_until_idle(&server, &mut store, |event| match event {
        SyncEvent::Progress { mailbox, .. } if mailbox == "INBOX" => {
            server.fail_next("fetch_summaries", unavailable.clone());
        }
        SyncEvent::Failed { mailbox, .. } => failed = mailbox == "Archive",
        SyncEvent::Watching => selected_when_idling = server.take_opened().pop(),
        _ => {}
    })
    .await;
    assert_eq!((failed, selected_when_idling.as_deref()), (true, Some("INBOX")));
}

#[tokio::test]
async fn watcher_restarts_history_of_a_mailbox_renumbered_while_it_backfills() {
    let server = server();
    deliver(&server, "INBOX", 1..=450);
    let mut writer = session(&server).await;
    writer.select("INBOX").await.unwrap();
    let deleted = Flags {
        deleted: true,
        ..Flags::default()
    };
    writer
        .store_flags(&[uid(1)], StoreMode::Add, &deleted)
        .await
        .unwrap();
    writer.expunge(&[uid(1)]).await.unwrap();
    let mut store = open().store;
    let mut renumbered = false;
    watch_until_idle(&server, &mut store, |event| {
        if !renumbered && matches!(event, SyncEvent::Progress { .. }) {
            server.change_uid_validity("INBOX").unwrap();
            renumbered = true;
        }
    })
    .await;
    let subjects: Vec<String> = [1, 449]
        .into_iter()
        .map(|n| at(&store, "INBOX", n).envelope.subject.unwrap())
        .collect();
    assert_eq!(
        (uids(&store, "INBOX").len(), subjects),
        (449, vec!["Message 2".into(), "Message 450".into()])
    );
}

#[tokio::test]
async fn woken_watcher_replays_without_waiting_for_the_next_poll() {
    let server = server();
    server.without_idle();
    deliver(&server, "INBOX", [1]);
    let fixture = open();
    let mut app = Store::open(&fixture.path, &key()).unwrap();
    let mut store = fixture.store;
    let queued = Notify::new();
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
                1 => app.queue(ACCOUNT, &archive(&[1])).unwrap(),
                _ => server.fail_next("select", Error::Network("connection reset".into())),
            }
            queued.notify_one();
        }
    };
    let poll = Duration::from_secs(5 * 60);
    let sleep = |pause: Duration| async move {
        if pause == poll {
            pending::<()>().await;
        }
    };
    watch_inbox(
        connect,
        sleep,
        || queued.notified(),
        &mut Pacing::default(),
        &mut store,
        ACCOUNT,
        on_event,
    )
    .await;
    assert_eq!(on_server(&server, "Archive").await.len(), 1);
}

#[tokio::test]
async fn two_queued_saves_of_a_draft_leave_one_copy() {
    let server = server();
    let mut store = open().store;
    sync(&server, &mut store).await;
    let online = save_draft(&mut session(&server).await, &raw(1), &[])
        .await
        .unwrap();
    for n in [2, 3] {
        let save = Action::AppendDraft {
            draft: 1,
            message: raw(n),
            replaces: online.versions(),
        };
        store.queue(ACCOUNT, &save).unwrap();
    }
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    assert_eq!(drafts_on_server(&server).await, [raw(3)]);
}

#[tokio::test]
async fn queued_save_replaces_the_version_an_earlier_replay_saved() {
    let server = server();
    let mut store = open().store;
    sync(&server, &mut store).await;
    for n in [1, 2] {
        store.queue(ACCOUNT, &draft_save(n)).unwrap();
        replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    }
    assert_eq!(drafts_on_server(&server).await, [raw(2)]);
}

#[tokio::test]
async fn save_queued_while_an_earlier_one_is_on_its_way_replaces_what_that_one_saved() {
    let mut store = open().store;
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    let on_its_way = store.next_action(ACCOUNT).unwrap().unwrap().id;
    store.queue(ACCOUNT, &draft_save(2)).unwrap();
    let saved = SavedDraft {
        uid_validity: UidValidity::new(1).unwrap(),
        uid: uid(7),
    };
    store.draft_saved(ACCOUNT, on_its_way, 1, &[saved]).unwrap();
    let next = store.next_action(ACCOUNT).unwrap().map(|queued| queued.action);
    let expected = Action::AppendDraft {
        draft: 1,
        message: raw(2),
        replaces: vec![saved],
    };
    assert_eq!(next, Some(expected));
}

/// Runs a future of the fake server, which never waits, to completion.
fn at_once<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("the fake server never waits"),
    }
}

fn flag_on_server(server: &FakeServer, mailbox: &str, uids: &[u32]) {
    at_once(async {
        let mut other = session(server).await;
        other.select(mailbox).await.unwrap();
        let uids: Vec<Uid> = uids.iter().copied().map(uid).collect();
        other
            .store_flags(&uids, StoreMode::Add, &flagged())
            .await
            .unwrap();
    });
}

async fn oldest_and_newest_of_1001_flagged_on_a_server_without_condstore() -> (FakeServer, Store) {
    let server = server();
    server.without_condstore();
    deliver(&server, "INBOX", 1..=1001);
    let mut store = open().store;
    sync(&server, &mut store).await;
    flag_on_server(&server, "INBOX", &[1, 1001]);
    (server, store)
}

fn flagged_in_inbox(store: &Store, numbers: &[u32]) -> Vec<bool> {
    numbers
        .iter()
        .map(|&n| at(store, "INBOX", n).flags.flagged)
        .collect()
}

#[tokio::test]
async fn mailbox_sync_without_condstore_compares_the_flags_of_the_newest_1000_messages() {
    let (server, mut store) = oldest_and_newest_of_1001_flagged_on_a_server_without_condstore().await;
    sync_mailbox(&mut session(&server).await, &mut store, ACCOUNT, "INBOX", drop)
        .await
        .unwrap();
    assert_eq!(flagged_in_inbox(&store, &[1, 1001]), [false, true]);
}

#[tokio::test]
async fn account_sync_without_condstore_compares_every_flag() {
    let (server, mut store) = oldest_and_newest_of_1001_flagged_on_a_server_without_condstore().await;
    sync(&server, &mut store).await;
    assert_eq!(flagged_in_inbox(&store, &[1, 1001]), [true, true]);
}

/// Runs the watcher on `server` until it has watched `passes` times, calling `between` with the
/// number of each pass after it reports `Watching`, and returns the mailboxes each pass opened.
async fn opened_per_pass(
    server: &FakeServer,
    store: &mut Store,
    passes: usize,
    mut between: impl FnMut(usize),
) -> Vec<Vec<String>> {
    let mut attempts = 0;
    let connect = || {
        attempts += 1;
        connection(server.clone(), attempts, 1)
    };
    let mut opened = Vec::new();
    let on_event = |event: SyncEvent| {
        if event == SyncEvent::Watching {
            opened.push(server.take_opened());
            between(opened.len());
            if opened.len() == passes {
                server.fail_next("idle", Error::Network("connection reset".into()));
            }
        }
    };
    let mut pacing = Pacing::default();
    watch_inbox(
        connect,
        |_| ready(()),
        pending,
        &mut pacing,
        store,
        ACCOUNT,
        on_event,
    )
    .await;
    opened
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|&n| n.to_owned()).collect()
}

#[tokio::test]
async fn watcher_opens_only_the_mailboxes_whose_status_changed() {
    let server = server();
    server.without_condstore();
    let mut store = open().store;
    let opened = opened_per_pass(&server, &mut store, 2, |pass| {
        if pass == 1 {
            deliver(&server, "Archive", [1]);
        }
    })
    .await;
    assert_eq!(
        (&opened[1], uids(&store, "Archive")),
        (&names(&["Archive", "INBOX"]), vec![1])
    );
}

#[tokio::test]
async fn watcher_opens_every_mailbox_on_every_fifth_pass() {
    let server = server();
    server.without_condstore();
    let mut store = open().store;
    let opened = opened_per_pass(&server, &mut store, 7, drop).await;
    let sweep = names(&["INBOX", "Archive", "Drafts", "INBOX"]);
    let inbox = names(&["INBOX"]);
    assert_eq!(
        opened,
        [&sweep, &inbox, &inbox, &inbox, &inbox, &sweep, &inbox].map(Clone::clone)
    );
}

#[tokio::test]
async fn watcher_with_condstore_opens_on_later_sweeps_only_the_mailboxes_whose_status_changed() {
    let server = server();
    let mut store = open().store;
    let opened = opened_per_pass(&server, &mut store, 6, drop).await;
    assert_eq!(opened[5], names(&["INBOX"]));
}

#[tokio::test]
async fn later_sweep_without_condstore_compares_the_flags_of_the_newest_1000_messages() {
    let server = server();
    server.without_condstore();
    deliver(&server, "INBOX", 1..=1001);
    let mut store = open().store;
    opened_per_pass(&server, &mut store, 6, |pass| {
        if pass == 5 {
            flag_on_server(&server, "INBOX", &[1, 1001]);
        }
    })
    .await;
    assert_eq!(flagged_in_inbox(&store, &[1, 1001]), [false, true]);
}

#[tokio::test]
async fn later_sweep_without_condstore_compares_every_flag_of_a_refused_actions_mailbox() {
    let server = server();
    server.without_condstore();
    deliver(&server, "INBOX", 1..=1001);
    let fixture = open();
    let mut app = Store::open(&fixture.path, &key()).unwrap();
    let mut store = fixture.store;
    opened_per_pass(&server, &mut store, 6, |pass| {
        if pass == 5 {
            let flag = Action::Flag {
                messages: inbox_messages(&[1]),
                mode: StoreMode::Add,
                flags: flagged(),
            };
            app.queue(ACCOUNT, &flag).unwrap();
            server.fail_next("store_flags", refusal());
        }
    })
    .await;
    assert_eq!(flagged_in_inbox(&store, &[1]), [false]);
}

#[tokio::test]
async fn watcher_without_condstore_leaves_an_unchanged_inbox_alone() {
    let server = server();
    server.without_condstore();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    let mut attempts = 0;
    let connect = || {
        attempts += 1;
        connection(server.clone(), attempts, 1)
    };
    let mut events = Vec::new();
    let mut watching = 0;
    let on_event = |event: SyncEvent| {
        if event == SyncEvent::Watching {
            watching += 1;
            match watching {
                1 => {
                    for command in ["list_uids", "fetch_flags", "fetch_summaries"] {
                        let error = Error::Protocol(format!("{command} not expected"));
                        server.fail_next(command, error);
                    }
                }
                _ => server.fail_next("idle", Error::Network("connection reset".into())),
            }
        }
        events.push(event);
    };
    let mut pacing = Pacing::default();
    watch_inbox(
        connect,
        |_| ready(()),
        pending,
        &mut pacing,
        &mut store,
        ACCOUNT,
        on_event,
    )
    .await;
    let failed = events
        .iter()
        .filter(|e| matches!(e, SyncEvent::Failed { .. }))
        .count();
    assert_eq!((watching, failed), (2, 0));
}

#[tokio::test]
async fn watcher_without_condstore_compares_the_inbox_flags_when_idle_reports_a_change() {
    let server = server();
    server.without_condstore();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    opened_per_pass(&server, &mut store, 2, |pass| {
        if pass == 1 {
            flag_on_server(&server, "INBOX", &[1]);
        }
    })
    .await;
    assert_eq!(at(&store, "INBOX", 1).flags, flagged());
}

#[tokio::test]
async fn watcher_without_condstore_restores_the_message_of_a_refused_move() {
    let server = server();
    server.without_condstore();
    deliver(&server, "INBOX", 1..=2);
    let fixture = open();
    let mut app = Store::open(&fixture.path, &key()).unwrap();
    let mut store = fixture.store;
    opened_per_pass(&server, &mut store, 2, |pass| {
        if pass == 1 {
            app.queue(ACCOUNT, &archive(&[1])).unwrap();
            server.fail_next("move_messages", refusal());
        }
    })
    .await;
    assert_eq!(uids(&store, "INBOX"), [1, 2]);
}

#[tokio::test]
async fn sync_without_condstore_does_not_fetch_again_what_a_queued_move_or_delete_took_out() {
    let server = server();
    server.without_condstore();
    deliver(&server, "INBOX", 1..=3);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let delete_two = Action::Delete {
        messages: inbox_messages(&[2]),
    };
    store.queue(ACCOUNT, &archive(&[1])).unwrap();
    store.queue(ACCOUNT, &delete_two).unwrap();
    deliver(&server, "INBOX", [4]);
    server.take_fetched();
    sync(&server, &mut store).await;
    let four = UidRange::new(uid(4), uid(4)).unwrap();
    assert_eq!(
        (uids(&store, "INBOX"), server.take_fetched()),
        (vec![3, 4], vec![four])
    );
}

fn flag_oldest_of_inbox() -> Action {
    Action::Flag {
        messages: inbox_messages(&[1]),
        mode: StoreMode::Add,
        flags: flagged(),
    }
}

#[tokio::test]
async fn mailbox_sync_with_condstore_after_a_refused_action_compares_every_flag() {
    let server = server();
    deliver(&server, "INBOX", 1..=1001);
    let mut store = open().store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &flag_oldest_of_inbox()).unwrap();
    server.fail_next("store_flags", refusal());
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    sync_mailbox(&mut session(&server).await, &mut store, ACCOUNT, "INBOX", drop)
        .await
        .unwrap();
    assert_eq!(flagged_in_inbox(&store, &[1]), [false]);
}

#[tokio::test]
async fn watcher_with_condstore_compares_every_flag_after_a_refused_actions_sync_failed() {
    let server = server();
    deliver(&server, "INBOX", 1..=1001);
    let fixture = open();
    let mut app = Store::open(&fixture.path, &key()).unwrap();
    let mut store = fixture.store;
    opened_per_pass(&server, &mut store, 3, |pass| {
        if pass == 1 {
            app.queue(ACCOUNT, &flag_oldest_of_inbox()).unwrap();
            server.fail_next("store_flags", refusal());
            server.fail_next("list_uids", Error::Protocol("list_uids failed".into()));
        }
    })
    .await;
    assert_eq!(flagged_in_inbox(&store, &[1]), [false]);
}

fn stale(action: Action) -> Action {
    match action {
        Action::Flag {
            messages,
            mode,
            flags,
        } => Action::Flag {
            messages: Messages {
                uid_validity: UidValidity::new(9).unwrap(),
                ..messages
            },
            mode,
            flags,
        },
        Action::Move { messages, to } => Action::Move {
            messages: Messages {
                uid_validity: UidValidity::new(9).unwrap(),
                ..messages
            },
            to,
        },
        Action::Delete { messages } => Action::Delete {
            messages: Messages {
                uid_validity: UidValidity::new(9).unwrap(),
                ..messages
            },
        },
        other => other,
    }
}

#[tokio::test]
async fn queue_refuses_uids_taken_under_another_uid_validity() {
    let server = server();
    deliver(&server, "INBOX", [1]);
    let mut store = open().store;
    sync(&server, &mut store).await;
    let flag = Action::Flag {
        messages: inbox_messages(&[1]),
        mode: StoreMode::Add,
        flags: seen(),
    };
    let delete = Action::Delete {
        messages: inbox_messages(&[1]),
    };
    for action in [flag, archive(&[1]), delete] {
        let result = store.queue(ACCOUNT, &stale(action));
        assert!(matches!(result, Err(mail_store::Error::StaleUidValidity(_))));
    }
    assert_eq!(store.next_action(ACCOUNT).unwrap(), None);
    assert_eq!(uids(&store, "INBOX"), [1]);
}

#[tokio::test]
async fn restart_does_not_make_a_reused_draft_id_replace_another_drafts_copy() {
    let server = server();
    let fixture = open();
    let (path, _dir) = (fixture.path.clone(), fixture.dir);
    let mut store = fixture.store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    drop(store);
    let mut store = Store::open(&path, &mail_store::Key::from_bytes([0x11; 32])).unwrap();
    let next = store.next_draft_id();
    assert_ne!(next, 1);
    store.queue(ACCOUNT, &draft_save_of(next, 2)).unwrap();
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    assert_eq!(drafts_on_server(&server).await, [raw(1), raw(2)]);
}

#[tokio::test]
async fn restart_keeps_a_queued_save_apart_from_a_reused_draft_id() {
    let server = server();
    let fixture = open();
    let (path, _dir) = (fixture.path.clone(), fixture.dir);
    let mut store = fixture.store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    drop(store);
    let mut store = Store::open(&path, &mail_store::Key::from_bytes([0x11; 32])).unwrap();
    let next = store.next_draft_id();
    assert_ne!(next, 1);
    store.queue(ACCOUNT, &draft_save_of(next, 2)).unwrap();
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    assert_eq!(drafts_on_server(&server).await, [raw(1), raw(2)]);
}

#[tokio::test]
async fn restart_keeps_the_versions_of_a_queued_save_and_apart_from_a_reused_draft_id() {
    let server = server();
    let fixture = open();
    let (path, _dir) = (fixture.path.clone(), fixture.dir);
    let mut store = fixture.store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    store.queue(ACCOUNT, &draft_save(2)).unwrap();
    drop(store);
    let mut store = Store::open(&path, &mail_store::Key::from_bytes([0x11; 32])).unwrap();
    let next = store.next_draft_id();
    store.queue(ACCOUNT, &draft_save_of(next, 3)).unwrap();
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    assert_eq!(drafts_on_server(&server).await, [raw(2), raw(3)]);
}

#[tokio::test]
async fn a_second_handle_does_not_detach_the_queued_saves_of_the_running_app() {
    let server = server();
    let fixture = open();
    let (path, _dir) = (fixture.path.clone(), fixture.dir);
    let mut store = fixture.store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    store.queue(ACCOUNT, &draft_save(2)).unwrap();
    drop(Store::open(&path, &mail_store::Key::from_bytes([0x11; 32])).unwrap());
    store.queue(ACCOUNT, &draft_save(3)).unwrap();
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    assert_eq!(drafts_on_server(&server).await, [raw(3)]);
}

#[test]
fn draft_ids_are_not_handed_out_twice() {
    let mut store = open().store;
    store.queue(ACCOUNT, &draft_save_of(5, 1)).unwrap();
    drop(store);
    let fixture = open();
    let mut fresh = fixture.store;
    let first = fresh.next_draft_id();
    assert_eq!(fresh.next_draft_id(), first + 1);
}

#[tokio::test]
async fn cancelled_draft_saves_are_not_replayed_and_its_versions_are_handed_back() {
    let server = server();
    let mut store = open().store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    store.queue(ACCOUNT, &draft_save(2)).unwrap();
    let versions = store.cancel_draft(ACCOUNT, 1).unwrap();
    assert_eq!(store.next_action(ACCOUNT).unwrap(), None);
    assert_eq!(versions.len(), 1);
    assert_eq!(store.cancel_draft(ACCOUNT, 1).unwrap(), versions);
    store.forget_draft(ACCOUNT, 1).unwrap();
    assert_eq!(store.cancel_draft(ACCOUNT, 1).unwrap(), []);
}

#[tokio::test]
async fn a_save_finishing_after_its_draft_was_cancelled_hands_its_versions_back() {
    let mut store = open().store;
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    let on_its_way = store.next_action(ACCOUNT).unwrap().unwrap().id;
    store.cancel_draft(ACCOUNT, 1).unwrap();
    let saved = SavedDraft {
        uid_validity: UidValidity::new(1).unwrap(),
        uid: uid(7),
    };
    let orphans = store.draft_saved(ACCOUNT, on_its_way, 1, &[saved]).unwrap();
    assert_eq!(orphans, [saved]);
    assert_eq!(store.cancel_draft(ACCOUNT, 1).unwrap(), [saved]);
}

#[tokio::test]
async fn a_save_dequeued_by_a_concurrent_replay_is_not_taken_for_a_cancelled_draft() {
    let mut store = open().store;
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    let id = store.next_action(ACCOUNT).unwrap().unwrap().id;
    store.dequeue(id).unwrap();
    let saved = SavedDraft {
        uid_validity: UidValidity::new(1).unwrap(),
        uid: uid(7),
    };
    assert_eq!(store.draft_saved(ACCOUNT, id, 1, &[saved]).unwrap(), []);
    assert_eq!(store.cancel_draft(ACCOUNT, 1).unwrap(), [saved]);
}

#[tokio::test]
async fn replaying_a_save_that_already_reached_the_server_leaves_one_copy() {
    let server = server();
    let mut store = open().store;
    sync(&server, &mut store).await;
    save_draft(&mut session(&server).await, &raw(1), &[])
        .await
        .unwrap();
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    assert_eq!(drafts_on_server(&server).await, [raw(1)]);
}

#[tokio::test]
async fn cancelling_a_draft_deletes_its_versions_from_drafts() {
    let server = server();
    let mut store = open().store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    store.queue(ACCOUNT, &draft_save(2)).unwrap();
    cancel_draft(&mut session(&server).await, &mut store, ACCOUNT, 1)
        .await
        .unwrap();
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    assert_eq!(drafts_on_server(&server).await, Vec::<Vec<u8>>::new());
}

#[tokio::test]
async fn cancelling_a_draft_whose_delete_failed_can_be_retried() {
    let server = server();
    let mut store = open().store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    server.fail_next("expunge", Error::Network("connection reset".into()));
    let failed = cancel_draft(&mut session(&server).await, &mut store, ACCOUNT, 1).await;
    assert!(failed.is_err());
    cancel_draft(&mut session(&server).await, &mut store, ACCOUNT, 1)
        .await
        .unwrap();
    assert_eq!(drafts_on_server(&server).await, Vec::<Vec<u8>>::new());
}

#[tokio::test]
async fn replay_deletes_the_version_a_save_appended_while_its_draft_was_cancelled() {
    let server = server();
    let fixture = open();
    let path = fixture.path.clone();
    let mut store = fixture.store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    server.after_next("append", move || {
        let mut app = Store::open(&path, &key()).unwrap();
        app.cancel_draft(ACCOUNT, 1).unwrap();
    });
    let done = replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    assert_eq!(done.stopped, None);
    assert_eq!(drafts_on_server(&server).await, Vec::<Vec<u8>>::new());
}

#[tokio::test]
async fn replay_reports_the_cancelled_draft_whose_copy_it_could_not_delete() {
    let server = server();
    let fixture = open();
    let path = fixture.path.clone();
    let mut store = fixture.store;
    sync(&server, &mut store).await;
    store.queue(ACCOUNT, &draft_save(1)).unwrap();
    server.after_next("append", move || {
        let mut app = Store::open(&path, &key()).unwrap();
        app.cancel_draft(ACCOUNT, 1).unwrap();
    });
    server.fail_next(
        "expunge",
        Error::Protocol("EXPUNGE: NO [CANNOT] not allowed".into()),
    );
    let done = replay(&mut session(&server).await, &mut store, ACCOUNT).await;
    assert_eq!(done.undeleted, [1]);
    assert_eq!(done.stopped, None);
    cancel_draft(&mut session(&server).await, &mut store, ACCOUNT, 1)
        .await
        .unwrap();
    assert_eq!(drafts_on_server(&server).await, Vec::<Vec<u8>>::new());
}
