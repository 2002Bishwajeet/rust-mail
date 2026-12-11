use std::convert::Infallible;
use std::future::poll_fn;
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use crate::{
    AccountId, Action, Error, FlagUpdate, ImapSession, Mailbox, MailboxId, MailboxRole, MessageId,
    MessageSummary, Result, SavedDraft, SyncState, Uid, UidRange, UidValidity, replay,
};

const UIDS_PER_FETCH: usize = 200;
const BODY_CHUNK: u32 = 1024 * 1024;
/// Under the 29 minutes after which RFC 2177 lets a server log out an idle client.
const IDLE_TIMEOUT: Duration = Duration::from_secs(25 * 60);
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LAST_RETRY: Duration = Duration::from_secs(5 * 60);
const POLL_INTERVAL: Duration = Duration::from_secs(5 * 60);
const INBOX: &str = "INBOX";

/// The local copy of an account's mail that sync keeps in step with the server. It is a
/// trait because the store crate builds on the engine's types.
pub trait LocalStore {
    /// The stored mailboxes of `account`, each with the state of its last complete sync.
    fn mailboxes(&self, account: AccountId) -> Result<Vec<(MailboxId, Mailbox)>>;

    /// Inserts the mailbox, or updates the one with the same name. `sync: None` keeps the stored
    /// state; a new UIDVALIDITY drops the stored messages of the mailbox.
    fn save_mailbox(&mut self, account: AccountId, mailbox: &Mailbox) -> Result<MailboxId>;

    /// Deletes the mailbox with its messages, but not their copies in other mailboxes.
    fn remove_mailbox(&mut self, mailbox: MailboxId) -> Result<()>;

    /// The UIDs of `mailbox` that sync must not fetch, ascending: those stored there, and those a
    /// queued move or delete took out of it.
    fn known_uids(&self, mailbox: MailboxId) -> Result<Vec<Uid>>;

    /// The UID below which `mailbox` still holds history for sync to store: the mail that was
    /// there when sync first saw the mailbox under its UIDVALIDITY. `None` once all of it is
    /// stored, and for a mailbox sync has not seen.
    fn history_below(&self, mailbox: MailboxId) -> Result<Option<Uid>>;

    fn set_history_below(&mut self, mailbox: MailboxId, below: Option<Uid>) -> Result<()>;

    fn add_messages(&mut self, mailbox: MailboxId, messages: &[MessageSummary]) -> Result<()>;

    /// Sets the flags of the stored messages among `updates`, with the queued flag changes to
    /// them made again on top; other UIDs are skipped.
    fn update_flags(&mut self, mailbox: MailboxId, updates: &[FlagUpdate]) -> Result<()>;

    /// Takes `uids` out of `mailbox`, and deletes every message left in no mailbox.
    fn remove_messages(&mut self, mailbox: MailboxId, uids: &[Uid]) -> Result<()>;

    /// Drops the copies that queued moves put in `mailbox` ahead of the server, unless a move to
    /// it is still queued. Called once `mailbox` is in step with the server, which by then holds
    /// the moved messages.
    fn settle_moves(&mut self, mailbox: MailboxId) -> Result<()>;

    /// The raw message, when its body is stored.
    fn body(&self, message: MessageId) -> Result<Option<Vec<u8>>>;

    /// A mailbox holding `message`, and its UID there.
    fn copy_of(&self, message: MessageId) -> Result<Option<(Mailbox, Uid)>>;

    /// Stores the raw message and makes its text searchable.
    fn save_body(&mut self, message: MessageId, raw: &[u8]) -> Result<()>;

    /// The oldest action queued for `account`, with its queue id.
    fn next_action(&self, account: AccountId) -> Result<Option<(u64, Action)>>;

    fn dequeue(&mut self, id: u64) -> Result<()>;

    /// Dequeues `id`, a save of `draft` that left `versions` in the Drafts mailbox, and records
    /// them as the versions the next save of `draft` replaces.
    fn draft_saved(&mut self, account: AccountId, id: u64, draft: u64, versions: &[SavedDraft])
    -> Result<()>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncEvent {
    /// `done` of the `total` messages of `mailbox` being fetched are stored, newest first:
    /// either its new mail, or its history, the mail it held when sync first saw it.
    Progress {
        mailbox: String,
        done: usize,
        total: usize,
    },
    /// `mailbox` could not be synced and was skipped.
    Failed { mailbox: String, error: Error },
    /// The server refused a queued action, which is dropped.
    Refused { action: Action, error: Error },
    /// The Inbox watcher is in step with the server, history included, and waits for news.
    Watching,
    /// The Inbox watcher lost its connection, or could not open one, and tries again `after`.
    Retrying { after: Duration, error: Error },
}

/// Brings every mailbox of `account` into the store, the Inbox first, with the envelopes and
/// flags of its messages, newest first, and drops the stored mailboxes the server no longer
/// lists. After the first sync only changes are fetched: with CONDSTORE/QRESYNC (RFC 7162) when
/// the server has them, else by comparing UIDs and flags. A mailbox that can't be selected,
/// such as a `\Noselect` parent, is skipped; one that fails otherwise is reported as
/// [`SyncEvent::Failed`]. Only a lost connection or a refused login stops the sync.
///
/// The new mail of every mailbox comes first, then the history, Inbox first. A sync that was
/// interrupted picks the history up where it stopped.
pub async fn sync_account(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    mut on_event: impl FnMut(SyncEvent),
) -> Result<()> {
    let mut history = sync_new_mail(imap, store, account, &mut on_event).await?;
    while backfill(imap, store, &mut history, &mut on_event).await? {}
    Ok(())
}

/// Stores the new mail of every mailbox, drops the mailboxes the server no longer lists, and
/// returns the history left to store.
async fn sync_new_mail(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    on_event: &mut impl FnMut(SyncEvent),
) -> Result<Vec<History>> {
    let mut listed = imap.list_mailboxes().await?;
    listed.sort_by_key(|m| m.role != Some(MailboxRole::Inbox));
    let stored = store.mailboxes(account)?;
    for (id, _) in stored
        .iter()
        .filter(|(_, m)| !listed.iter().any(|l| l.name == m.name))
    {
        store.remove_mailbox(*id)?;
    }
    let mut history = Vec::new();
    for mailbox in listed {
        let sync = stored
            .iter()
            .find(|(_, m)| m.name == mailbox.name)
            .and_then(|(_, m)| m.sync);
        let id = store.save_mailbox(account, &mailbox)?;
        let name = mailbox.name.clone();
        let mailbox = Mailbox { sync, ..mailbox };
        let result = update(imap, store, account, id, mailbox, Pass::Plan, on_event).await;
        report_failure(result.map(|left| history.extend(left)), name, on_event)?;
    }
    Ok(history)
}

fn report_failure(result: Result<()>, mailbox: String, on_event: &mut impl FnMut(SyncEvent)) -> Result<()> {
    match result {
        Err(error @ (Error::Network(_) | Error::Auth(_))) => Err(error),
        Ok(()) | Err(Error::NotFound(_)) => Ok(()),
        Err(error) => {
            on_event(SyncEvent::Failed { mailbox, error });
            Ok(())
        }
    }
}

/// Brings one mailbox stored by [`sync_account`] up to date, history included.
pub async fn sync_mailbox(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    name: &str,
    mut on_event: impl FnMut(SyncEvent),
) -> Result<()> {
    let mut history = Vec::new();
    sync_named(imap, store, account, name, true, &mut history, &mut on_event).await?;
    while backfill(imap, store, &mut history, &mut on_event).await? {}
    Ok(())
}

/// Stores the new mail of the stored mailbox `name`. When `plan` is set or the mailbox started
/// over, its history replaces what `history` held for it, ahead of the rest for the Inbox.
async fn sync_named(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    name: &str,
    plan: bool,
    history: &mut Vec<History>,
    on_event: &mut impl FnMut(SyncEvent),
) -> Result<()> {
    let (id, mailbox) = stored_mailbox(store, account, name)?
        .ok_or_else(|| Error::NotFound(format!("mailbox {name} is not stored")))?;
    let pass = match (plan, history.is_empty()) {
        (true, _) => Pass::Plan,
        (false, true) => Pass::Full,
        (false, false) => Pass::BetweenBatches,
    };
    let Some(left) = update(imap, store, account, id, mailbox, pass, on_event).await? else {
        return Ok(());
    };
    history.retain(|h| h.mailbox != left.mailbox);
    let at = if left.mailbox == INBOX { 0 } else { history.len() };
    history.insert(at, left);
    Ok(())
}

pub(crate) fn stored_mailbox(
    store: &impl LocalStore,
    account: AccountId,
    name: &str,
) -> Result<Option<(MailboxId, Mailbox)>> {
    Ok(store
        .mailboxes(account)?
        .into_iter()
        .find(|(_, m)| m.name == name))
}

/// Mail of one mailbox that was there before sync first saw the mailbox, under its current
/// UIDVALIDITY, and is not stored yet. It is fetched a batch at a time between rounds of new
/// mail, so a large first sync never holds new mail back.
struct History {
    mailbox: String,
    id: MailboxId,
    uid_validity: UidValidity,
    /// Oldest first, so the newest batch is popped next.
    batches: Vec<UidRange>,
    done: usize,
    total: usize,
}

impl History {
    async fn store_batch(
        &mut self,
        imap: &mut impl ImapSession,
        store: &mut impl LocalStore,
        on_event: &mut impl FnMut(SyncEvent),
    ) -> Result<()> {
        let Some(range) = self.batches.pop() else {
            return Ok(());
        };
        if imap.select(&self.mailbox).await?.uid_validity != self.uid_validity {
            self.batches.clear();
            return Ok(());
        }
        let batch = imap.fetch_summaries(range).await?;
        store.add_messages(self.id, &batch)?;
        let below = (!self.batches.is_empty()).then_some(range.first());
        store.set_history_below(self.id, below)?;
        self.done += batch.len();
        on_event(SyncEvent::Progress {
            mailbox: self.mailbox.clone(),
            done: self.done,
            total: self.total,
        });
        Ok(())
    }
}

/// Stores the newest batch left of the first mailbox in `history`. `false` when none is left.
async fn backfill(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    history: &mut Vec<History>,
    on_event: &mut impl FnMut(SyncEvent),
) -> Result<bool> {
    let Some(first) = history.first_mut() else {
        return Ok(false);
    };
    let result = first.store_batch(imap, store, on_event).await;
    if result.is_err() || first.batches.is_empty() {
        let first = history.remove(0);
        report_failure(result, first.mailbox, on_event)?;
    }
    Ok(true)
}

/// What [`update`] does besides storing the new mail of a mailbox.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// Applies the flag changes and deletions, and returns the history left to store.
    Plan,
    /// Applies the flag changes and deletions.
    Full,
    /// Runs between two batches of history. Without QRESYNC, when mail only arrived since the
    /// last pass, it fetches that mail alone: listing UIDs and fetching the flags of a large
    /// mailbox after every batch would make the backfill cost grow with its square.
    BetweenBatches,
}

/// Applies the flag changes and deletions in `mailbox` since its last sync and stores the
/// messages it lacks above its history. The first time sync sees the mailbox under its
/// UIDVALIDITY, all it holds is history. Returns the mailbox's [`History`] when `pass` plans or
/// the mailbox started over, and some of it is not stored.
async fn update(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    id: MailboxId,
    mut mailbox: Mailbox,
    pass: Pass,
    on_event: &mut impl FnMut(SyncEvent),
) -> Result<Option<History>> {
    let cached = mailbox.sync;
    let (state, vanished) = match cached.and_then(|c| Some((c.uid_validity, c.highest_modseq?))) {
        Some((uid_validity, modseq)) => imap.select_qresync(&mailbox.name, uid_validity, modseq).await?,
        None => (imap.select(&mailbox.name).await?, None),
    };
    if state.highest_modseq.is_some() && cached == Some(state) {
        store.settle_moves(id)?;
        if pass != Pass::Plan {
            return Ok(None);
        }
        return history(imap, store, id, mailbox.name, state.uid_validity, None).await;
    }
    let cached = cached.filter(|c| c.uid_validity == state.uid_validity);
    if cached.is_none() {
        store.set_history_below(id, Some(state.uid_next))?;
        mailbox.sync = Some(SyncState {
            highest_modseq: None,
            ..state
        });
        store.save_mailbox(account, &mailbox)?;
    }
    let since = cached
        .filter(|_| state.highest_modseq.is_some())
        .and_then(|c| Some((c.uid_next, c.highest_modseq?)));
    let history_below = store.history_below(id)?;
    let arrived_from = cached
        .filter(|_| pass == Pass::BetweenBatches && vanished.is_none())
        .and_then(|c| arrived_alone(c, state));

    let mut local = store.known_uids(id)?;
    let (gone, new, total, listed) = match (since, vanished, arrived_from) {
        (Some((uid_next, _)), Some(vanished), _) => {
            let gone: Vec<Uid> = local
                .iter()
                .copied()
                .filter(|&uid| vanished.iter().any(|range| range.contains(uid)))
                .collect();
            let left = local.len() - gone.len();
            let unstored = usize::try_from(state.message_count).map_or(0, |n| n.saturating_sub(left));
            let new_uids = state.uid_next.get().saturating_sub(uid_next.get()) as usize;
            let new = new_uid_batches(uid_next, state.uid_next);
            (gone, new, unstored.min(new_uids), None)
        }
        (_, _, Some(from)) => {
            let total = state.uid_next.get().saturating_sub(from.get()) as usize;
            (Vec::new(), new_uid_batches(from, state.uid_next), total, None)
        }
        _ => {
            let server = imap.list_uids().await?;
            let gone = missing_from(&server, &local);
            let above = history_below.map_or(0, |below| server.partition_point(|&uid| uid < below));
            let new_uids = &server[above..];
            let total = missing_from(&local, new_uids).len();
            let new = unstored_batches(new_uids, &local);
            (gone, new, total, Some(server))
        }
    };
    store.remove_messages(id, &gone)?;
    local.retain(|uid| gone.binary_search(uid).is_err());

    let updates = match (since, local.first(), local.last()) {
        (Some((_, modseq)), _, _) => imap.fetch_flags_changed_since(modseq).await?,
        (None, Some(&first), Some(&last)) if arrived_from.is_none() => match UidRange::new(first, last) {
            Some(range) => imap.fetch_flags(range).await?,
            None => Vec::new(),
        },
        (None, _, _) => Vec::new(),
    };
    store.update_flags(id, &updates)?;

    let mut done = 0;
    for range in new {
        let mut batch = imap.fetch_summaries(range).await?;
        batch.retain(|summary| local.binary_search(&summary.uid).is_err());
        store.add_messages(id, &batch)?;
        done += batch.len();
        on_event(SyncEvent::Progress {
            mailbox: mailbox.name.clone(),
            done,
            total,
        });
    }

    mailbox.sync = Some(state);
    store.save_mailbox(account, &mailbox)?;
    store.settle_moves(id)?;
    if pass != Pass::Plan && cached.is_some() {
        return Ok(None);
    }
    history(imap, store, id, mailbox.name, state.uid_validity, listed).await
}

/// The [`History`] of the selected mailbox `name`, unless all of it is stored. `listed` are its
/// UIDs on the server, when sync has them already.
async fn history(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    id: MailboxId,
    name: String,
    uid_validity: UidValidity,
    listed: Option<Vec<Uid>>,
) -> Result<Option<History>> {
    let Some(below) = store.history_below(id)? else {
        return Ok(None);
    };
    let mut server = match listed {
        Some(server) => server,
        None => imap.list_uids().await?,
    };
    server.retain(|&uid| uid < below);
    let local = store.known_uids(id)?;
    let mut batches = unstored_batches(&server, &local);
    if batches.is_empty() {
        store.set_history_below(id, None)?;
        return Ok(None);
    }
    batches.reverse();
    Ok(Some(History {
        mailbox: name,
        id,
        uid_validity,
        total: missing_from(&local, &server).len(),
        batches,
        done: 0,
    }))
}

/// The UIDNEXT of `cached` when mail only arrived since, none expunged: then the message count
/// grew by as much as UIDNEXT, which only arrivals raise (RFC 3501 §2.3.1.1).
fn arrived_alone(cached: SyncState, state: SyncState) -> Option<Uid> {
    let arrived = state.uid_next.get().checked_sub(cached.uid_next.get())?;
    (state.message_count.checked_sub(cached.message_count) == Some(arrived)).then_some(cached.uid_next)
}

fn missing_from(sorted: &[Uid], uids: &[Uid]) -> Vec<Uid> {
    uids.iter()
        .copied()
        .filter(|uid| sorted.binary_search(uid).is_err())
        .collect()
}

fn unstored_batches(server: &[Uid], local: &[Uid]) -> Vec<UidRange> {
    server
        .rsplit(|uid| local.binary_search(uid).is_ok())
        .flat_map(|run| run.rchunks(UIDS_PER_FETCH))
        .filter_map(|chunk| UidRange::new(*chunk.first()?, *chunk.last()?))
        .collect()
}

fn new_uid_batches(from: Uid, until: Uid) -> Vec<UidRange> {
    let mut ranges = Vec::new();
    let mut end = until.get();
    while end > from.get() {
        let start = end.saturating_sub(UIDS_PER_FETCH as u32).max(from.get());
        ranges.extend(
            Uid::new(start)
                .zip(Uid::new(end - 1))
                .and_then(|(first, last)| UidRange::new(first, last)),
        );
        end = start;
    }
    ranges
}

/// The raw message: from the store, or else fetched from the server in chunks and stored.
pub async fn fetch_body(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    message: MessageId,
) -> Result<Vec<u8>> {
    if let Some(raw) = store.body(message)? {
        return Ok(raw);
    }
    let (mailbox, uid) = store
        .copy_of(message)?
        .ok_or_else(|| Error::NotFound(format!("message {}", message.0)))?;
    let state = imap.select(&mailbox.name).await?;
    if mailbox.sync.map(|s| s.uid_validity) != Some(state.uid_validity) {
        return Err(Error::UidValidityChanged {
            mailbox: mailbox.name,
        });
    }
    let mut raw = Vec::new();
    loop {
        let chunk = imap.fetch_body_chunk(uid, raw.len() as u64, BODY_CHUNK).await?;
        let last = chunk.len() < BODY_CHUNK as usize;
        raw.extend_from_slice(&chunk);
        if last {
            break;
        }
    }
    store.save_body(message, &raw)?;
    Ok(raw)
}

/// Keeps `account` in step on a connection of its own, opened by `connect`. After each
/// (re)connect it replays the queued actions, then stores the new mail of every mailbox, leaving
/// history for later. Then, over and over, it replays the queue, syncs the mailboxes replayed
/// moves put messages in, and syncs the Inbox. While history is left it stores one batch of it,
/// newest first and the Inbox's first, and goes round again, so new mail waits at most one batch.
/// Once all is stored it waits on the Inbox with IDLE (RFC 2177), or for 5 min on a server
/// without IDLE, until it changes or the future from `wake` completes. Queue an action, then wake
/// the watcher, e.g. with a `tokio::sync::Notify` and `|| notify.notified()`.
///
/// A failed connection is retried after a pause that doubles from 1 s to 5 min, and starts
/// again from 1 s once a batch of history, IDLE or a poll has run. Returns only when the server
/// refuses the login: retrying a refused password risks a lockout.
pub async fn watch_inbox<S, C, Z, W>(
    mut connect: impl FnMut() -> C,
    mut sleep: impl FnMut(Duration) -> Z,
    mut wake: impl FnMut() -> W,
    store: &mut impl LocalStore,
    account: AccountId,
    mut on_event: impl FnMut(SyncEvent),
) -> Error
where
    S: ImapSession,
    C: Future<Output = Result<S>>,
    Z: Future<Output = ()>,
    W: Future<Output = ()> + Send,
{
    let mut retry = None;
    loop {
        let error = match connect().await {
            Ok(mut imap) => {
                let Err(error) = watch(
                    &mut imap,
                    &mut sleep,
                    &mut wake,
                    store,
                    account,
                    &mut on_event,
                    &mut retry,
                )
                .await;
                error
            }
            Err(error) => error,
        };
        if matches!(error, Error::Auth(_)) {
            return error;
        }
        let after = retry.map_or(FIRST_RETRY, |last: Duration| (last * 2).min(LAST_RETRY));
        retry = Some(after);
        on_event(SyncEvent::Retrying { after, error });
        sleep(after).await;
    }
}

async fn watch<Z, W>(
    imap: &mut impl ImapSession,
    sleep: &mut impl FnMut(Duration) -> Z,
    wake: &mut impl FnMut() -> W,
    store: &mut impl LocalStore,
    account: AccountId,
    on_event: &mut impl FnMut(SyncEvent),
    retry: &mut Option<Duration>,
) -> Result<Infallible>
where
    Z: Future<Output = ()>,
    W: Future<Output = ()> + Send,
{
    replay_reporting(imap, store, account, on_event).await?;
    let mut history = sync_new_mail(imap, store, account, on_event).await?;
    loop {
        let moved_to = replay_reporting(imap, store, account, on_event).await?;
        for mailbox in moved_to.into_iter().chain([INBOX.to_owned()]) {
            let result = sync_named(imap, store, account, &mailbox, false, &mut history, on_event).await;
            report_failure(result, mailbox, on_event)?;
        }
        if backfill(imap, store, &mut history, on_event).await? {
            *retry = None;
            continue;
        }
        on_event(SyncEvent::Watching);
        if imap.can_idle() {
            imap.idle(IDLE_TIMEOUT, wake()).await?;
        } else {
            first_of(sleep(POLL_INTERVAL), wake()).await;
        }
        *retry = None;
    }
}

async fn replay_reporting(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    on_event: &mut impl FnMut(SyncEvent),
) -> Result<Vec<String>> {
    let replayed = replay(imap, store, account).await;
    for (action, error) in replayed.refused {
        on_event(SyncEvent::Refused { action, error });
    }
    match replayed.stopped {
        Some(error) => Err(error),
        None => Ok(replayed.moved_to),
    }
}

async fn first_of(a: impl Future<Output = ()>, b: impl Future<Output = ()>) {
    let (mut a, mut b) = (pin!(a), pin!(b));
    poll_fn(|cx| match a.as_mut().poll(cx) {
        Poll::Ready(()) => Poll::Ready(()),
        Poll::Pending => b.as_mut().poll(cx),
    })
    .await;
}
