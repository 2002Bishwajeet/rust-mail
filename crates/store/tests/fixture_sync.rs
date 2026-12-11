//! Sync, bodies, IDLE and queued actions against the local Stalwart fixture (scripts/fixture/),
//! through `imap::Session` into a real store. Each test resets the server, so nextest runs them
//! one at a time (`.config/nextest.toml`).

mod common;

use std::time::Duration;

use common::{key, open};
use engine::{
    AccountId, Action, Error, FlagUpdate, Flags, IdleEvent, ImapSession, Mailbox, MailboxId, MailboxRole,
    MessageSummary, Messages, ModSeq, Query, Result, SERVER_PAGE, ServerSearch, StoreMode, SyncEvent,
    SyncState, Uid, UidRange, UidValidity, fetch_body, sync_account, watch_inbox,
};
use fixture::{ALICE, Account, BOB};
use imap::Session;
use mail_store::{Order, Store, StoredMessage};
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const ACCOUNT: AccountId = AccountId(1);

fn uid(n: u32) -> Uid {
    Uid::new(n).unwrap()
}

fn all() -> UidRange {
    UidRange::new(uid(1), uid(u32::MAX)).unwrap()
}

fn flagged() -> Flags {
    Flags {
        flagged: true,
        ..Flags::default()
    }
}

fn fresh_fixture() -> bool {
    if !fixture::start() {
        return false;
    }
    fixture::reset();
    true
}

async fn login(account: Account) -> Result<Session> {
    let mut session = Session::connect(fixture::HOST, fixture::IMAPS_PORT, fixture::tls_config()).await?;
    session.login(account.email, account.password).await?;
    Ok(session)
}

async fn sync(imap: &mut impl ImapSession, store: &mut Store) -> Vec<SyncEvent> {
    let mut events = Vec::new();
    sync_account(imap, store, ACCOUNT, |e| events.push(e))
        .await
        .unwrap();
    events
}

fn message(n: usize) -> Vec<u8> {
    format!(
        "From: Load <load@rust-mail.test>\r\nTo: Bob <bob@rust-mail.test>\r\n\
         Subject: Load {n}\r\nMessage-ID: <load-{n}@rust-mail.test>\r\n\r\nBody {n}\r\n"
    )
    .into_bytes()
}

fn corpus(path: &str) -> Vec<u8> {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/fixture/corpus/");
    std::fs::read(format!("{dir}{path}")).unwrap()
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

async fn on_server(account: Account, name: &str) -> Vec<MessageSummary> {
    let mut session = login(account).await.unwrap();
    session.select(name).await.unwrap();
    session.fetch_summaries(all()).await.unwrap()
}

fn inbox_messages(uid_validity: UidValidity, uids: &[u32]) -> Messages {
    Messages {
        mailbox: "INBOX".into(),
        uid_validity,
        uids: uids.iter().copied().map(uid).collect(),
    }
}

async fn wait_for(
    events: &mut UnboundedReceiver<SyncEvent>,
    wanted: impl Fn(&SyncEvent) -> bool,
) -> SyncEvent {
    let found = async {
        while let Some(event) = events.recv().await {
            if wanted(&event) {
                return event;
            }
        }
        panic!("the watcher stopped");
    };
    tokio::time::timeout(Duration::from_secs(20), found)
        .await
        .expect("no such event within 20 s")
}

async fn watching(
    account: Account,
    store: &mut Store,
    test: impl AsyncFnOnce(&mut UnboundedReceiver<SyncEvent>, &Notify),
) {
    let (sender, mut events) = unbounded_channel();
    let wake = Notify::new();
    let watcher = watch_inbox(
        || login(account),
        tokio::time::sleep,
        || wake.notified(),
        store,
        ACCOUNT,
        move |event| drop(sender.send(event)),
    );
    tokio::select! {
        stopped = watcher => panic!("the watcher stopped: {stopped:?}"),
        () = test(&mut events, &wake) => {}
    }
}

#[tokio::test]
async fn first_sync_stores_the_mailboxes_with_their_roles() {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    sync(&mut login(ALICE).await.unwrap(), &mut store).await;
    let roles: Vec<(String, Option<MailboxRole>)> = store
        .mailboxes(ACCOUNT)
        .unwrap()
        .into_iter()
        .map(|(_, m)| (m.name, m.role))
        .collect();
    assert_eq!(
        roles,
        [
            ("Archive".into(), Some(MailboxRole::Archive)),
            ("Deleted Items".into(), Some(MailboxRole::Trash)),
            ("Drafts".into(), Some(MailboxRole::Drafts)),
            ("INBOX".into(), Some(MailboxRole::Inbox)),
            ("Junk Mail".into(), Some(MailboxRole::Junk)),
            ("Sent Items".into(), Some(MailboxRole::Sent)),
        ]
    );
}

fn server_search(store: &Store, query: &str) -> ServerSearch {
    let mailboxes: Vec<Mailbox> = store
        .mailboxes(ACCOUNT)
        .unwrap()
        .into_iter()
        .map(|(_, m)| m)
        .collect();
    ServerSearch::new(ACCOUNT, &Query::parse(query), &mailboxes)
}

#[tokio::test]
async fn server_search_fetches_25_messages_at_a_time() {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    let mut imap = login(ALICE).await.unwrap();
    sync(&mut imap, &mut store).await;
    let local = store
        .search(&Query::parse("-is:starred"), Order::Newest, 1000)
        .unwrap()
        .messages
        .len();
    let mut search = server_search(&store, "-is:starred");
    let mut pages = Vec::new();
    while !search.is_done() {
        pages.push(search.next_page(&mut imap).await.unwrap().len());
    }
    let mut expected = vec![SERVER_PAGE; local / SERVER_PAGE];
    expected.extend(Some(local % SERVER_PAGE).filter(|&rest| rest > 0));
    assert_eq!((local > SERVER_PAGE, pages), (true, expected));
}

#[tokio::test]
async fn server_search_widens_local_results_with_body_matches() {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    let mut imap = login(ALICE).await.unwrap();
    sync(&mut imap, &mut store).await;
    let mut found = store
        .search(&Query::parse("body:plain"), Order::Relevance, 50)
        .unwrap();
    let local = found.messages.len();
    let hits = server_search(&store, "body:plain")
        .next_page(&mut imap)
        .await
        .unwrap();
    let on_server = hits.len();
    store
        .widen(&Query::parse("body:plain"), &mut found, hits)
        .unwrap();
    let mut subjects: Vec<String> = found
        .messages
        .iter()
        .filter_map(|m| m.envelope.subject.clone())
        .collect();
    subjects.sort();
    assert_eq!(
        (local, on_server, found.server.len(), subjects.first().cloned()),
        (0, found.messages.len(), 0, Some("Plain note 1".to_owned()))
    );
}

#[tokio::test]
async fn first_sync_stores_every_message_with_progress_events() {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    let events = sync(&mut login(ALICE).await.unwrap(), &mut store).await;
    let mut progress: Vec<(String, usize, usize)> = events
        .into_iter()
        .filter_map(|event| match event {
            SyncEvent::Progress { mailbox, done, total } => Some((mailbox, done, total)),
            _ => None,
        })
        .collect();
    progress[1..].sort();
    let seeded = |mailbox: &str, seeded: &str| {
        let count = fixture::seeded(seeded);
        (mailbox.to_owned(), count, count)
    };
    assert_eq!(
        progress,
        [
            seeded("INBOX", "INBOX"),
            seeded("Archive", "Archive"),
            seeded("Sent Items", "Sent"),
        ]
    );
}

#[tokio::test]
async fn first_sync_stores_envelopes_and_flags() {
    if !fresh_fixture() {
        return;
    }
    let mut writer = login(ALICE).await.unwrap();
    writer.select("INBOX").await.unwrap();
    writer
        .store_flags(&[uid(23)], StoreMode::Add, &flagged())
        .await
        .unwrap();
    let mut store = open().store;
    sync(&mut login(ALICE).await.unwrap(), &mut store).await;
    let stored = at(&store, "INBOX", 23);
    assert_eq!(
        (stored.envelope.subject.as_deref(), stored.flags.flagged),
        (Some("Grüße aus München"), true)
    );
}

async fn change_alices_inbox() {
    let mut writer = login(ALICE).await.unwrap();
    writer.select("INBOX").await.unwrap();
    writer
        .store_flags(&[uid(5)], StoreMode::Add, &flagged())
        .await
        .unwrap();
    let deleted = Flags {
        deleted: true,
        ..Flags::default()
    };
    writer
        .store_flags(&[uid(3), uid(4)], StoreMode::Add, &deleted)
        .await
        .unwrap();
    writer.expunge(&[uid(3), uid(4)]).await.unwrap();
    writer
        .append("INBOX", &message(1), &Flags::default())
        .await
        .unwrap();
}

fn alices_changed_inbox_is_stored(store: &Store) {
    let seeded = u32::try_from(fixture::seeded("INBOX")).unwrap();
    let expected: Vec<u32> = (1..=seeded + 1).filter(|n| ![3, 4].contains(n)).collect();
    let fifth = at(store, "INBOX", 5).flags.flagged;
    assert_eq!((uids(store, "INBOX"), fifth), (expected, true));
}

#[tokio::test]
async fn incremental_sync_with_qresync_stores_new_mail_flag_changes_and_deletions() {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    let mut imap = login(ALICE).await.unwrap();
    sync(&mut imap, &mut store).await;
    change_alices_inbox().await;
    let events = sync(&mut imap, &mut store).await;
    alices_changed_inbox_is_stored(&store);
    let new_mail = SyncEvent::Progress {
        mailbox: "INBOX".into(),
        done: 1,
        total: 1,
    };
    assert_eq!(events, [new_mail]);
}

struct WithoutCondstore(Session);

fn without_modseq(mut updates: Vec<FlagUpdate>) -> Vec<FlagUpdate> {
    for update in &mut updates {
        update.modseq = None;
    }
    updates
}

impl ImapSession for WithoutCondstore {
    async fn login(&mut self, username: &str, password: &str) -> Result<()> {
        self.0.login(username, password).await
    }

    async fn list_mailboxes(&mut self) -> Result<Vec<Mailbox>> {
        self.0.list_mailboxes().await
    }

    async fn select(&mut self, mailbox: &str) -> Result<SyncState> {
        let state = self.0.select(mailbox).await?;
        Ok(SyncState {
            highest_modseq: None,
            ..state
        })
    }

    async fn select_qresync(
        &mut self,
        mailbox: &str,
        _uid_validity: UidValidity,
        _modseq: ModSeq,
    ) -> Result<(SyncState, Option<Vec<UidRange>>)> {
        Ok((self.select(mailbox).await?, None))
    }

    async fn fetch_summaries(&mut self, uids: UidRange) -> Result<Vec<MessageSummary>> {
        let mut summaries = self.0.fetch_summaries(uids).await?;
        for summary in &mut summaries {
            summary.modseq = None;
        }
        Ok(summaries)
    }

    async fn fetch_summaries_of(&mut self, uids: &[Uid]) -> Result<Vec<MessageSummary>> {
        let mut summaries = self.0.fetch_summaries_of(uids).await?;
        for summary in &mut summaries {
            summary.modseq = None;
        }
        Ok(summaries)
    }

    async fn search(&mut self, query: &Query) -> Result<Vec<Uid>> {
        self.0.search(query).await
    }

    async fn fetch_flags(&mut self, uids: UidRange) -> Result<Vec<FlagUpdate>> {
        Ok(without_modseq(self.0.fetch_flags(uids).await?))
    }

    async fn fetch_flags_changed_since(&mut self, _modseq: ModSeq) -> Result<Vec<FlagUpdate>> {
        Err(Error::Protocol("server lacks CONDSTORE".into()))
    }

    async fn list_uids(&mut self) -> Result<Vec<Uid>> {
        self.0.list_uids().await
    }

    async fn fetch_body_chunk(&mut self, uid: Uid, offset: u64, max_len: u32) -> Result<Vec<u8>> {
        self.0.fetch_body_chunk(uid, offset, max_len).await
    }

    async fn store_flags(&mut self, uids: &[Uid], mode: StoreMode, flags: &Flags) -> Result<()> {
        self.0.store_flags(uids, mode, flags).await
    }

    async fn move_messages(&mut self, uids: &[Uid], to: &str) -> Result<()> {
        self.0.move_messages(uids, to).await
    }

    async fn expunge(&mut self, uids: &[Uid]) -> Result<()> {
        self.0.expunge(uids).await
    }

    async fn append(&mut self, mailbox: &str, message: &[u8], flags: &Flags) -> Result<Option<Uid>> {
        self.0.append(mailbox, message, flags).await
    }

    fn can_idle(&self) -> bool {
        self.0.can_idle()
    }

    async fn idle(&mut self, timeout: Duration, wake: impl Future<Output = ()> + Send) -> Result<IdleEvent> {
        self.0.idle(timeout, wake).await
    }
}

#[tokio::test]
async fn incremental_sync_without_condstore_compares_uids_and_flags() {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    let mut imap = WithoutCondstore(login(ALICE).await.unwrap());
    sync(&mut imap, &mut store).await;
    change_alices_inbox().await;
    sync(&mut imap, &mut store).await;
    alices_changed_inbox_is_stored(&store);
}

fn raw_imap(account: &Account, commands: &[&str]) {
    let mut imap = fixture::Imap::login(account);
    for command in commands {
        let reply = imap.run(command, None).unwrap();
        assert!(reply.status.starts_with("OK"), "{command}: {}", reply.status);
    }
}

#[tokio::test]
async fn new_uid_validity_resyncs_the_mailbox() {
    if !fresh_fixture() {
        return;
    }
    raw_imap(&BOB, &["CREATE Lists"]);
    let mut writer = login(BOB).await.unwrap();
    for n in 1..=2 {
        writer
            .append("Lists", &message(n), &Flags::default())
            .await
            .unwrap();
    }
    let mut store = open().store;
    let mut imap = login(BOB).await.unwrap();
    sync(&mut imap, &mut store).await;
    let before = store.mailboxes(ACCOUNT).unwrap();

    raw_imap(&BOB, &["DELETE Lists", "CREATE Lists"]);
    writer
        .append("Lists", &message(3), &Flags::default())
        .await
        .unwrap();
    sync(&mut imap, &mut store).await;

    let validity = |mailboxes: &[(MailboxId, Mailbox)]| {
        let lists = mailboxes.iter().find(|(_, m)| m.name == "Lists").unwrap();
        lists.1.sync.unwrap().uid_validity
    };
    assert_ne!(validity(&before), validity(&store.mailboxes(ACCOUNT).unwrap()));
    let stored = uids(&store, "Lists");
    let subjects: Vec<String> = stored
        .iter()
        .map(|&n| at(&store, "Lists", n).envelope.subject.unwrap())
        .collect();
    assert_eq!(subjects, ["Load 3"]);
}

#[tokio::test]
async fn mailbox_deleted_on_the_server_is_dropped() {
    if !fresh_fixture() {
        return;
    }
    raw_imap(&BOB, &["CREATE Old"]);
    let mut store = open().store;
    let mut imap = login(BOB).await.unwrap();
    sync(&mut imap, &mut store).await;
    raw_imap(&BOB, &["DELETE Old"]);
    sync(&mut imap, &mut store).await;
    let mailboxes = store.mailboxes(ACCOUNT).unwrap();
    assert!(!mailboxes.iter().any(|(_, m)| m.name == "Old"), "{mailboxes:?}");
}

#[tokio::test]
async fn body_is_fetched_on_request_and_stored() {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    let mut imap = login(ALICE).await.unwrap();
    sync(&mut imap, &mut store).await;
    let id = at(&store, "INBOX", 22).id;
    let body = fetch_body(&mut imap, &mut store, id).await.unwrap();
    let expected = corpus("INBOX/22-attachments.eml");
    assert_eq!(
        (
            body,
            store.body(id).unwrap(),
            store.message(id).unwrap().unwrap().body_fetched
        ),
        (expected.clone(), Some(expected), true)
    );
}

#[tokio::test]
async fn idle_on_the_inbox_triggers_an_incremental_sync() {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    watching(BOB, &mut store, async |events, _| {
        wait_for(events, |e| *e == SyncEvent::Watching).await;
        let mut writer = login(BOB).await.unwrap();
        writer
            .append("INBOX", &message(1), &Flags::default())
            .await
            .unwrap();
        wait_for(
            events,
            |e| matches!(e, SyncEvent::Progress { mailbox, .. } if mailbox == "INBOX"),
        )
        .await;
    })
    .await;
    assert_eq!(uids(&store, "INBOX"), [1]);
}

#[tokio::test]
async fn watcher_reconnects_with_backoff_when_the_server_comes_back() {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    let mut pauses = Vec::new();
    watching(BOB, &mut store, async |events, _| {
        wait_for(events, |e| *e == SyncEvent::Watching).await;
        fixture::stop();
        for _ in 0..2 {
            match wait_for(events, |e| matches!(e, SyncEvent::Retrying { .. })).await {
                SyncEvent::Retrying { after, error } => {
                    assert!(matches!(error, Error::Network(_)), "{error:?}");
                    pauses.push(after);
                }
                other => unreachable!("{other:?}"),
            }
        }
        assert!(fixture::start());
        wait_for(events, |e| *e == SyncEvent::Watching).await;
        let mut writer = login(BOB).await.unwrap();
        writer
            .append("INBOX", &message(1), &Flags::default())
            .await
            .unwrap();
        wait_for(
            events,
            |e| matches!(e, SyncEvent::Progress { mailbox, .. } if mailbox == "INBOX"),
        )
        .await;
    })
    .await;
    assert_eq!(
        (pauses, uids(&store, "INBOX")),
        (vec![Duration::from_secs(1), Duration::from_secs(2)], vec![1])
    );
}

#[tokio::test]
async fn offline_actions_replay_in_order_once_the_server_is_back() {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    sync(&mut login(ALICE).await.unwrap(), &mut store).await;
    let validity = store.mailboxes(ACCOUNT).unwrap();
    let validity = validity
        .iter()
        .find(|(_, m)| m.name == "INBOX")
        .and_then(|(_, m)| m.sync)
        .unwrap()
        .uid_validity;
    let flag = |uids: &[u32]| Action::Flag {
        messages: inbox_messages(validity, uids),
        mode: StoreMode::Add,
        flags: flagged(),
    };
    let draft = message(1);
    let moved = at(&store, "INBOX", 8).id;

    fixture::stop();
    let actions = [
        flag(&[5]),
        flag(&[8]),
        Action::Move {
            messages: inbox_messages(validity, &[8]),
            to: "Archive".into(),
        },
        Action::Delete {
            messages: inbox_messages(validity, &[7]),
        },
        Action::AppendDraft {
            draft: 1,
            message: draft.clone(),
            replaces: Vec::new(),
        },
    ];
    for action in &actions {
        store.queue(ACCOUNT, action).unwrap();
    }
    let offline = login(ALICE).await.map(drop);
    assert!(matches!(offline, Err(Error::Network(_))), "{offline:?}");
    assert!(at(&store, "INBOX", 5).flags.flagged);
    assert!(!uids(&store, "INBOX").iter().any(|n| [7, 8].contains(n)));

    let mut refused = Vec::new();
    watching(ALICE, &mut store, async |events, _| {
        wait_for(events, |e| matches!(e, SyncEvent::Retrying { .. })).await;
        assert!(fixture::start());
        let back = |e: &SyncEvent| matches!(e, SyncEvent::Watching | SyncEvent::Refused { .. });
        while let event @ SyncEvent::Refused { .. } = wait_for(events, back).await {
            refused.push(event);
        }
    })
    .await;
    let archived = store.message(moved).unwrap().unwrap();
    assert_eq!(
        (
            refused,
            store.next_action(ACCOUNT).unwrap(),
            archived.mailbox,
            archived.uid.is_some()
        ),
        (vec![], None, mailbox(&store, "Archive"), true)
    );

    let inbox = on_server(ALICE, "INBOX").await;
    let inbox_uids: Vec<u32> = inbox.iter().map(|s| s.uid.get()).collect();
    assert!(inbox.iter().any(|s| s.uid == uid(5) && s.flags.flagged));
    assert!(!inbox_uids.contains(&7) && !inbox_uids.contains(&8));
    let archive = on_server(ALICE, "Archive").await;
    let moved = archive.last().unwrap();
    assert_eq!(
        (
            archive.len(),
            moved.envelope.message_id.as_deref(),
            moved.flags.flagged
        ),
        (
            fixture::seeded("Archive") + 1,
            Some("<7@corpus.rust-mail.test>"),
            true
        )
    );
    let mut drafts = login(ALICE).await.unwrap();
    drafts.select("Drafts").await.unwrap();
    let saved = drafts.list_uids().await.unwrap();
    let body = drafts.fetch_body_chunk(saved[0], 0, 1 << 20).await.unwrap();
    assert_eq!((saved.len(), body), (1, draft));
}

#[tokio::test]
async fn action_queued_while_the_watcher_idles_reaches_the_server_once_woken() {
    if !fresh_fixture() {
        return;
    }
    let fixture = open();
    let mut app = Store::open(&fixture.path, &key()).unwrap();
    let mut store = fixture.store;
    watching(ALICE, &mut store, async |events, wake| {
        wait_for(events, |e| *e == SyncEvent::Watching).await;
        let mailboxes = app.mailboxes(ACCOUNT).unwrap();
        let inbox = mailboxes.iter().find(|(_, m)| m.name == "INBOX").unwrap();
        let flag = Action::Flag {
            messages: inbox_messages(inbox.1.sync.unwrap().uid_validity, &[5]),
            mode: StoreMode::Add,
            flags: flagged(),
        };
        app.queue(ACCOUNT, &flag).unwrap();
        wake.notify_one();
        wait_for(events, |e| *e == SyncEvent::Watching).await;
    })
    .await;
    let inbox = on_server(ALICE, "INBOX").await;
    assert!(inbox.iter().any(|s| s.uid == uid(5) && s.flags.flagged));
}

fn proc_status_kib(field: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with(field)).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

fn reply(conn: &mut fixture::Connection, tag: &str) -> String {
    loop {
        let line = conn.line().unwrap();
        if let Some(status) = line.strip_prefix(tag) {
            return status.trim().to_owned();
        }
    }
}

/// Appends `messages` to the INBOX of `account` in one MULTIAPPEND (RFC 3502) with LITERAL+
/// (RFC 7888) literals: the fixture refuses thousands of separate APPENDs a minute.
fn multiappend(account: &Account, messages: impl Iterator<Item = Vec<u8>>) {
    let mut conn = fixture::Connection::open(fixture::IMAPS_PORT).unwrap();
    conn.line().unwrap();
    conn.send(&format!("a LOGIN \"{}\" \"{}\"", account.email, account.password))
        .unwrap();
    assert!(reply(&mut conn, "a ").starts_with("OK"));
    let mut command = b"b APPEND INBOX".to_vec();
    for message in messages {
        command.extend(format!(" {{{}+}}\r\n", message.len()).as_bytes());
        command.extend(message);
    }
    command.extend(b"\r\n");
    conn.write(&command).unwrap();
    let status = reply(&mut conn, "b ");
    assert!(status.starts_with("OK"), "{status}");
}

#[tokio::test]
async fn syncing_2000_messages_grows_peak_rss_by_less_than_50_mb() {
    if !fresh_fixture() {
        return;
    }
    multiappend(&BOB, (0..2000).map(message));
    let mut store = open().store;
    let mut imap = login(BOB).await.unwrap();

    // Writing 5 resets VmHWM to the current RSS (proc(5), /proc/pid/clear_refs).
    std::fs::write("/proc/self/clear_refs", "5").unwrap();
    let baseline = proc_status_kib("VmRSS:");
    sync(&mut imap, &mut store).await;
    let peak = proc_status_kib("VmHWM:");

    let newest_first = at(&store, "INBOX", 2000).id < at(&store, "INBOX", 1).id;
    assert_eq!((uids(&store, "INBOX").len(), newest_first), (2000, true));
    let growth_kib = peak.saturating_sub(baseline);
    eprintln!("2000 messages: peak RSS grew {growth_kib} KiB");
    assert!(growth_kib < 50 * 1024, "peak RSS grew {growth_kib} KiB");
}
