//! Sync, bodies, IDLE and queued actions against the local Stalwart fixture (scripts/fixture/),
//! through `imap::Session` into a real store. Each test resets the server, so nextest runs them
//! one at a time (`.config/nextest.toml`).

mod common;

use std::time::{Duration, Instant, SystemTime};

use common::{key, open};
use engine::{
    AccountId, Action, ByteBudget, Error, FlagUpdate, Flags, IdleEvent, ImapSession, Mailbox, MailboxId,
    MailboxRole, MessageStructure, MessageSummary, Messages, ModSeq, Pacing, Query, Result, SERVER_PAGE,
    Section, ServerSearch, StoreMode, SyncEvent, SyncState, Uid, UidRange, UidValidity, Wake, fetch_bodies,
    fetch_body, fetch_source, sync_account, watch_inbox,
};
use fixture::{ALICE, Account, BOB};
use imap::Session;
use mail_store::{Order, Store, StoredMessage};
use tokio::sync::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const ACCOUNT: AccountId = AccountId(1);

/// Runs each test twice: against the fixture as it is, and as a server without CONDSTORE and
/// QRESYNC (#84).
macro_rules! with_and_without_condstore {
    ($($test:ident),* $(,)?) => {$(
        mod $test {
            #[tokio::test]
            async fn with_condstore() {
                super::$test(super::Server::Condstore).await;
            }

            #[tokio::test]
            async fn without_condstore() {
                super::$test(super::Server::Plain).await;
            }
        }
    )*};
}

with_and_without_condstore!(
    first_sync_stores_the_mailboxes_with_their_roles,
    first_sync_stores_every_message_with_progress_events,
    first_sync_stores_envelopes_and_flags,
    incremental_sync_stores_new_mail_flag_changes_and_deletions,
    new_uid_validity_resyncs_the_mailbox,
    mailbox_deleted_on_the_server_is_dropped,
    body_is_fetched_on_request_and_stored,
    idle_on_the_inbox_triggers_an_incremental_sync,
    idle_on_the_inbox_brings_a_flag_change,
    watcher_syncs_another_mailbox_once_its_status_changed,
    watcher_asked_for_a_mailbox_brings_mail_another_session_appended_there,
    watcher_reconnects_with_backoff_when_the_server_comes_back,
    offline_actions_replay_in_order_once_the_server_is_back,
    action_queued_while_the_watcher_idles_reaches_the_server_once_woken,
    syncing_2000_messages_grows_peak_rss_by_less_than_50_mb,
    inbox_mail_arrives_within_5_s_during_a_10000_message_first_sync,
);

/// Which fixture sync talks to. Stalwart can't turn CONDSTORE and QRESYNC off, so `Plain` hides
/// them from sync as a server without them would.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Server {
    Condstore,
    Plain,
}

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

async fn connect(account: Account, server: Server) -> Result<Imap> {
    Ok(Imap {
        session: login(account).await?,
        server,
    })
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
    server: Server,
    store: &mut Store,
    test: impl AsyncFnOnce(&mut UnboundedReceiver<SyncEvent>, &UnboundedSender<Wake>),
) {
    let (sender, mut events) = unbounded_channel();
    let (wake, asked) = unbounded_channel();
    let asked = Mutex::new(asked);
    let mut pacing = Pacing::default();
    let watcher = watch_inbox(
        || connect(account, server),
        tokio::time::sleep,
        || async {
            asked
                .lock()
                .await
                .recv()
                .await
                .expect("the test holds the sender")
        },
        &mut pacing,
        store,
        ACCOUNT,
        move |event| drop(sender.send(event)),
    );
    tokio::select! {
        stopped = watcher => panic!("the watcher stopped: {stopped:?}"),
        () = test(&mut events, &wake) => {}
    }
}

async fn first_sync_stores_the_mailboxes_with_their_roles(server: Server) {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    sync(&mut connect(ALICE, server).await.unwrap(), &mut store).await;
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

async fn first_sync_stores_every_message_with_progress_events(server: Server) {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    let events = sync(&mut connect(ALICE, server).await.unwrap(), &mut store).await;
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

async fn first_sync_stores_envelopes_and_flags(server: Server) {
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
    sync(&mut connect(ALICE, server).await.unwrap(), &mut store).await;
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

async fn incremental_sync_stores_new_mail_flag_changes_and_deletions(server: Server) {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    let mut imap = connect(ALICE, server).await.unwrap();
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

struct Imap {
    session: Session,
    server: Server,
}

impl Imap {
    fn plain(&self) -> bool {
        self.server == Server::Plain
    }

    fn state(&self, state: SyncState) -> SyncState {
        match self.plain() {
            true => SyncState {
                highest_modseq: None,
                ..state
            },
            false => state,
        }
    }

    fn summaries(&self, mut summaries: Vec<MessageSummary>) -> Vec<MessageSummary> {
        if self.plain() {
            for summary in &mut summaries {
                summary.modseq = None;
            }
        }
        summaries
    }

    fn flags(&self, mut updates: Vec<FlagUpdate>) -> Vec<FlagUpdate> {
        if self.plain() {
            for update in &mut updates {
                update.modseq = None;
            }
        }
        updates
    }
}

impl ImapSession for Imap {
    async fn login(&mut self, username: &str, password: &str) -> Result<()> {
        self.session.login(username, password).await
    }

    async fn list_mailboxes(&mut self) -> Result<Vec<Mailbox>> {
        self.session.list_mailboxes().await
    }

    async fn select(&mut self, mailbox: &str) -> Result<SyncState> {
        let state = self.session.select(mailbox).await?;
        Ok(self.state(state))
    }

    async fn status(&mut self, mailbox: &str) -> Result<SyncState> {
        let state = self.session.status(mailbox).await?;
        Ok(self.state(state))
    }

    async fn select_qresync(
        &mut self,
        mailbox: &str,
        uid_validity: UidValidity,
        modseq: ModSeq,
    ) -> Result<(SyncState, Option<Vec<UidRange>>)> {
        match self.plain() {
            true => Ok((self.select(mailbox).await?, None)),
            false => self.session.select_qresync(mailbox, uid_validity, modseq).await,
        }
    }

    async fn fetch_summaries(&mut self, uids: UidRange) -> Result<Vec<MessageSummary>> {
        let summaries = self.session.fetch_summaries(uids).await?;
        Ok(self.summaries(summaries))
    }

    async fn fetch_summaries_of(&mut self, uids: &[Uid]) -> Result<Vec<MessageSummary>> {
        let summaries = self.session.fetch_summaries_of(uids).await?;
        Ok(self.summaries(summaries))
    }

    async fn search(&mut self, query: &Query) -> Result<Vec<Uid>> {
        self.session.search(query).await
    }

    async fn fetch_flags(&mut self, uids: UidRange) -> Result<Vec<FlagUpdate>> {
        let updates = self.session.fetch_flags(uids).await?;
        Ok(self.flags(updates))
    }

    async fn fetch_flags_changed_since(&mut self, modseq: ModSeq) -> Result<Vec<FlagUpdate>> {
        match self.plain() {
            true => Err(Error::Protocol("server lacks CONDSTORE".into())),
            false => self.session.fetch_flags_changed_since(modseq).await,
        }
    }

    async fn list_uids(&mut self) -> Result<Vec<Uid>> {
        self.session.list_uids().await
    }

    async fn fetch_body_chunk(&mut self, uid: Uid, offset: u64, max_len: u32) -> Result<Vec<u8>> {
        self.session.fetch_body_chunk(uid, offset, max_len).await
    }

    async fn fetch_structures(&mut self, uids: &[Uid]) -> Result<Vec<MessageStructure>> {
        self.session.fetch_structures(uids).await
    }

    async fn fetch_sections(
        &mut self,
        uids: &[Uid],
        sections: &[Section],
    ) -> Result<Vec<(Uid, Vec<Vec<u8>>)>> {
        self.session.fetch_sections(uids, sections).await
    }

    async fn store_flags(&mut self, uids: &[Uid], mode: StoreMode, flags: &Flags) -> Result<()> {
        self.session.store_flags(uids, mode, flags).await
    }

    async fn move_messages(&mut self, uids: &[Uid], to: &str) -> Result<()> {
        self.session.move_messages(uids, to).await
    }

    async fn expunge(&mut self, uids: &[Uid]) -> Result<()> {
        self.session.expunge(uids).await
    }

    async fn append(&mut self, mailbox: &str, message: &[u8], flags: &Flags) -> Result<Option<Uid>> {
        self.session.append(mailbox, message, flags).await
    }

    fn can_idle(&self) -> bool {
        self.session.can_idle()
    }

    async fn idle(&mut self, timeout: Duration, wake: impl Future<Output = ()> + Send) -> Result<IdleEvent> {
        self.session.idle(timeout, wake).await
    }
}

fn raw_imap(account: &Account, commands: &[&str]) {
    let mut imap = fixture::Imap::login(account);
    for command in commands {
        let reply = imap.run(command, None).unwrap();
        assert!(reply.status.starts_with("OK"), "{command}: {}", reply.status);
    }
}

async fn new_uid_validity_resyncs_the_mailbox(server: Server) {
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
    let mut imap = connect(BOB, server).await.unwrap();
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

async fn mailbox_deleted_on_the_server_is_dropped(server: Server) {
    if !fresh_fixture() {
        return;
    }
    raw_imap(&BOB, &["CREATE Old"]);
    let mut store = open().store;
    let mut imap = connect(BOB, server).await.unwrap();
    sync(&mut imap, &mut store).await;
    raw_imap(&BOB, &["DELETE Old"]);
    sync(&mut imap, &mut store).await;
    let mailboxes = store.mailboxes(ACCOUNT).unwrap();
    assert!(!mailboxes.iter().any(|(_, m)| m.name == "Old"), "{mailboxes:?}");
}

async fn body_is_fetched_on_request_and_stored(server: Server) {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    let mut imap = connect(ALICE, server).await.unwrap();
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

async fn idle_on_the_inbox_triggers_an_incremental_sync(server: Server) {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    watching(BOB, server, &mut store, async |events, _| {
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

async fn idle_on_the_inbox_brings_a_flag_change(server: Server) {
    if !fresh_fixture() {
        return;
    }
    let mut writer = login(BOB).await.unwrap();
    writer
        .append("INBOX", &message(1), &Flags::default())
        .await
        .unwrap();
    let mut store = open().store;
    watching(BOB, server, &mut store, async |events, _| {
        wait_for(events, |e| *e == SyncEvent::Watching).await;
        writer.select("INBOX").await.unwrap();
        writer
            .store_flags(&[uid(1)], StoreMode::Add, &flagged())
            .await
            .unwrap();
        wait_for(events, |e| *e == SyncEvent::Watching).await;
    })
    .await;
    assert!(at(&store, "INBOX", 1).flags.flagged);
}

async fn watcher_syncs_another_mailbox_once_its_status_changed(server: Server) {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    watching(BOB, server, &mut store, async |events, wake| {
        wait_for(events, |e| *e == SyncEvent::Watching).await;
        let mut writer = login(BOB).await.unwrap();
        writer
            .append("Drafts", &message(1), &Flags::default())
            .await
            .unwrap();
        wake.send(Wake::Replay).unwrap();
        wait_for(
            events,
            |e| matches!(e, SyncEvent::Progress { mailbox, .. } if mailbox == "Drafts"),
        )
        .await;
    })
    .await;
    assert_eq!(uids(&store, "Drafts"), [1]);
}

async fn watcher_asked_for_a_mailbox_brings_mail_another_session_appended_there(server: Server) {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    let mut appended = None;
    watching(ALICE, server, &mut store, async |events, wake| {
        wait_for(events, |e| *e == SyncEvent::Watching).await;
        let mut writer = login(ALICE).await.unwrap();
        appended = writer
            .append("Archive", &message(1), &Flags::default())
            .await
            .unwrap();
        wake.send(Wake::Mailbox("Archive".into())).unwrap();
        wait_for(
            events,
            |e| matches!(e, SyncEvent::Progress { mailbox, .. } if mailbox == "Archive"),
        )
        .await;
    })
    .await;
    let subject = at(&store, "Archive", appended.unwrap().get()).envelope.subject;
    assert_eq!(subject.as_deref(), Some("Load 1"));
}

async fn watcher_reconnects_with_backoff_when_the_server_comes_back(server: Server) {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    let mut pauses = Vec::new();
    watching(BOB, server, &mut store, async |events, _| {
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
    let jittered = |pause: Duration, base: u128| (base * 1000..=base * 1250).contains(&pause.as_millis());
    assert_eq!(
        (
            jittered(pauses[0], 1) && jittered(pauses[1], 2),
            uids(&store, "INBOX")
        ),
        (true, vec![1]),
        "{pauses:?}"
    );
}

async fn offline_actions_replay_in_order_once_the_server_is_back(server: Server) {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    sync(&mut connect(ALICE, server).await.unwrap(), &mut store).await;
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
    watching(ALICE, server, &mut store, async |events, _| {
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

async fn action_queued_while_the_watcher_idles_reaches_the_server_once_woken(server: Server) {
    if !fresh_fixture() {
        return;
    }
    let fixture = open();
    let mut app = Store::open(&fixture.path, &key()).unwrap();
    let mut store = fixture.store;
    watching(ALICE, server, &mut store, async |events, wake| {
        wait_for(events, |e| *e == SyncEvent::Watching).await;
        let mailboxes = app.mailboxes(ACCOUNT).unwrap();
        let inbox = mailboxes.iter().find(|(_, m)| m.name == "INBOX").unwrap();
        let flag = Action::Flag {
            messages: inbox_messages(inbox.1.sync.unwrap().uid_validity, &[5]),
            mode: StoreMode::Add,
            flags: flagged(),
        };
        app.queue(ACCOUNT, &flag).unwrap();
        wake.send(Wake::Replay).unwrap();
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

async fn inbox_mail_arrives_within_5_s_during_a_10000_message_first_sync(server: Server) {
    const HISTORY: usize = 10_000;
    if !fresh_fixture() {
        return;
    }
    multiappend(&BOB, (0..HISTORY).map(message));
    let mut store = open().store;
    let mut backfilled = 0;
    let mut waited = Duration::MAX;
    watching(BOB, server, &mut store, async |events, _| {
        let progress = |e: &SyncEvent| matches!(e, SyncEvent::Progress { .. });
        wait_for(events, progress).await;
        let mut writer = login(BOB).await.unwrap();
        writer
            .append("INBOX", &message(HISTORY), &Flags::default())
            .await
            .unwrap();
        let delivered = Instant::now();
        while let SyncEvent::Progress {
            done, total: HISTORY, ..
        } = wait_for(events, progress).await
        {
            backfilled = done;
        }
        waited = delivered.elapsed();
    })
    .await;
    assert!(
        waited < Duration::from_secs(5) && backfilled < HISTORY,
        "new mail took {waited:?}, after {backfilled} of {HISTORY} history messages"
    );
}

async fn syncing_2000_messages_grows_peak_rss_by_less_than_50_mb(server: Server) {
    if !fresh_fixture() {
        return;
    }
    multiappend(&BOB, (0..2000).map(message));
    let mut store = open().store;
    let mut imap = connect(BOB, server).await.unwrap();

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

async fn fetch_all_bodies(imap: &mut impl ImapSession, store: &mut Store) -> Vec<SyncEvent> {
    let mut events = Vec::new();
    let budget = ByteBudget::new(16 * 1024 * 1024);
    fetch_bodies(imap, store, &budget, ACCOUNT, SystemTime::now(), |e| {
        events.push(e)
    })
    .await
    .unwrap();
    events
}

#[tokio::test]
async fn background_fetch_stores_every_body_whole() {
    if !fresh_fixture() {
        return;
    }
    let mut store = open().store;
    let mut imap = login(ALICE).await.unwrap();
    sync(&mut imap, &mut store).await;
    let events = fetch_all_bodies(&mut imap, &mut store).await;
    let missing: usize = ["INBOX", "Archive", "Sent Items"]
        .iter()
        .map(|name| {
            store
                .bodies_wanted(mailbox(&store, name), SystemTime::now(), 100)
                .unwrap()
                .len()
        })
        .sum();
    let pgp = store.source(at(&store, "INBOX", 27).id).unwrap();
    assert_eq!(
        (events, missing, pgp),
        (Vec::new(), 0, Some(corpus("INBOX/27-pgp.eml")))
    );
}

/// Over 2 MiB: a text and an HTML alternative, then a 3 MiB attachment.
fn large_report() -> Vec<u8> {
    let attachment = "QVRUQUNIRUQ=\r\n".repeat(3 * 1024 * 1024 / 14);
    format!(
        "From: Load <load@rust-mail.test>\r\nTo: Bob <bob@rust-mail.test>\r\nSubject: Large report\r\n\
         Message-ID: <large@rust-mail.test>\r\nMIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"outer\"\r\n\r\n\
         --outer\r\nContent-Type: multipart/alternative; boundary=\"inner\"\r\n\r\n\
         --inner\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nThe pelican report.\r\n\
         --inner\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>The pelican report.</p>\r\n\
         --inner--\r\n\
         --outer\r\nContent-Type: application/octet-stream; name=\"data.bin\"\r\n\
         Content-Disposition: attachment; filename=\"data.bin\"\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{attachment}--outer--\r\n"
    )
    .into_bytes()
}

#[tokio::test]
async fn large_message_is_fetched_without_its_attachment_until_its_source_is_asked_for() {
    if !fresh_fixture() {
        return;
    }
    let mut imap = login(BOB).await.unwrap();
    imap.append("INBOX", &large_report(), &Flags::default())
        .await
        .unwrap();
    let mut store = open().store;
    sync(&mut imap, &mut store).await;
    fetch_all_bodies(&mut imap, &mut store).await;
    let id = at(&store, "INBOX", 1).id;
    let readable = store.body(id).unwrap().unwrap();
    let parsed = mail_mime::parse(&readable);
    let read = (
        parsed.text.as_deref().map(str::trim),
        parsed.html.is_some(),
        readable.len() < 4096,
        store.source(id).unwrap().is_none(),
    );
    let source = fetch_source(&mut imap, &mut store, id).await.unwrap();
    assert_eq!(
        (read, source == large_report()),
        ((Some("The pelican report."), true, true, true), true)
    );
}
