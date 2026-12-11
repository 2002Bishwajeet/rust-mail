use std::collections::VecDeque;
use std::convert::Infallible;
use std::future::{poll_fn, ready};
use std::pin::pin;
use std::task::Poll;
use std::time::{Duration, Instant, SystemTime};

use crate::{
    AccountId, Action, Check, Error, FlagUpdate, IdleEvent, ImapSession, Mailbox, MailboxId, MailboxRole,
    MessageId, MessageSummary, Pacing, Result, SavedDraft, SyncState, Uid, UidRange, UidValidity, WantedBody,
    replay,
};

#[cfg(any(test, feature = "testing"))]
use crate::testing::Clock;
#[cfg(not(any(test, feature = "testing")))]
use std::time::Instant as Clock;

const UIDS_PER_FETCH: usize = 200;
/// How long the watcher goes at most between syncs of every mailbox, which also bounds IDLE:
/// under the 29 minutes after which RFC 2177 lets a server log out an idle client.
const SWEEP_INTERVAL: Duration = Duration::from_secs(15 * 60);
const POLL_INTERVAL: Duration = Duration::from_secs(5 * 60);
const INBOX: &str = "INBOX";
/// Without CONDSTORE, how many of the newest messages a sync compares flags of, unless it
/// compares them all.
const FLAG_WINDOW: usize = 1000;
/// The watcher opens every mailbox on one cycle in this many, and else only the mailboxes whose
/// STATUS changed. Without CONDSTORE, STATUS can't tell when only flags changed.
const SWEEP_EVERY: u32 = 5;

/// How much of a mailbox a sync compares on a server without CONDSTORE, where only a
/// comparison finds deletions and flag changes. With CONDSTORE the server reports what changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Compare {
    /// Nothing while SELECT reports the state of the last sync, else as `Recent`.
    IfChanged,
    /// Every UID, and the flags of the newest [`FLAG_WINDOW`] messages.
    Recent,
    /// Every UID and every flag.
    All,
}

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
    /// the moved messages; the store notes the time as the mailbox's last sync.
    fn settle_moves(&mut self, mailbox: MailboxId) -> Result<()>;

    /// The stored message to read: the raw message, or what [`save_text_parts`] stored.
    ///
    /// [`save_text_parts`]: LocalStore::save_text_parts
    fn body(&self, message: MessageId) -> Result<Option<Vec<u8>>>;

    /// The raw message, when it is stored whole.
    fn source(&self, message: MessageId) -> Result<Option<Vec<u8>>>;

    /// A mailbox holding `message`, and its UID there.
    fn copy_of(&self, message: MessageId) -> Result<Option<(MailboxId, Mailbox, Uid)>>;

    /// Stores the raw message and makes its text searchable; [`Error::NotFound`] when `message`
    /// is no longer stored.
    fn save_body(&mut self, message: MessageId, raw: &[u8]) -> Result<()>;

    /// Stores `readable`, the message with its attachments left out, and makes its text
    /// searchable, unless the raw message is stored already; [`Error::NotFound`] when `message`
    /// is no longer stored.
    fn save_text_parts(&mut self, message: MessageId, readable: &[u8]) -> Result<()>;

    /// Up to `limit` messages of `mailbox` stored without a body whose next background attempt
    /// is due at `now`, the highest UID first.
    fn bodies_wanted(&self, mailbox: MailboxId, now: SystemTime, limit: usize) -> Result<Vec<WantedBody>>;

    /// Records that the background fetch of `message`'s body failed `failures` times, and holds
    /// off the next attempt until `retry_at`.
    fn body_failed(&mut self, message: MessageId, failures: u32, retry_at: SystemTime) -> Result<()>;

    /// The oldest action queued for `account`, with its queue id.
    fn next_action(&self, account: AccountId) -> Result<Option<(u64, Action)>>;

    fn dequeue(&mut self, id: u64) -> Result<()>;

    /// Dequeues `id`, a save of `draft` that left `versions` in the Drafts mailbox, and records
    /// them as the versions the next save of `draft` replaces. If `draft` was cancelled
    /// meanwhile, returns `versions`, which the caller should delete, then `forget_draft`.
    fn draft_saved(
        &mut self,
        account: AccountId,
        id: u64,
        draft: u64,
        versions: &[SavedDraft],
    ) -> Result<Vec<SavedDraft>>;

    /// Drops the saves queued for `draft` and returns the versions known to be on the server.
    /// They stay recorded until `forget_draft`.
    fn cancel_draft(&mut self, account: AccountId, draft: u64) -> Result<Vec<SavedDraft>>;

    /// Forgets the versions of `draft`, once they are deleted from the server.
    fn forget_draft(&mut self, account: AccountId, draft: u64) -> Result<()>;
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

/// What a wake of [`watch_inbox`] asks for. Every wake replays the queued actions first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wake {
    /// Replay the queued actions.
    Replay,
    /// Sync this mailbox now, such as the one the user opened, and fetch its history next.
    Mailbox(String),
    /// Sync every mailbox now, as a manual refresh.
    Everything,
}

/// Brings every mailbox of `account` into the store, the Inbox first, with the envelopes and
/// flags of its messages, newest first, and drops the stored mailboxes the server no longer
/// lists. After the first sync only changes are fetched: with CONDSTORE/QRESYNC (RFC 7162) when
/// the server has them, else by comparing every UID and flag. A mailbox that can't be selected,
/// such as a `\Noselect` parent, is skipped; one that fails otherwise is reported as
/// [`SyncEvent::Failed`]. Only a lost connection, a refused login or a busy server stops the sync.
///
/// The new mail of every mailbox comes first, then the history, Inbox first. A sync that was
/// interrupted picks the history up where it stopped.
pub async fn sync_account(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    mut on_event: impl FnMut(SyncEvent),
) -> Result<()> {
    sync_listed(imap, store, account, Compare::All, &[], &mut on_event).await?;
    let mut history = plan_history(imap, store, account, &mut on_event).await?;
    while backfill(imap, store, &mut history, &mut on_event).await? {}
    Ok(())
}

/// Syncs every listed mailbox as [`sync_account`] does, comparing as much as `compare` says,
/// and those named in `refused` in full. Short of a full compare, a mailbox with CONDSTORE is
/// opened only when its STATUS changed, as that reports flag changes too.
async fn sync_listed(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    compare: Compare,
    refused: &[String],
    on_event: &mut impl FnMut(SyncEvent),
) -> Result<()> {
    let mut listed = imap.list_mailboxes().await?;
    listed.sort_by_key(|m| m.role != Some(MailboxRole::Inbox));
    let stored = store.mailboxes(account)?;
    for (id, _) in stored
        .iter()
        .filter(|(_, m)| !listed.iter().any(|l| l.name == m.name))
    {
        store.remove_mailbox(*id)?;
    }
    for mailbox in listed {
        let sync = stored
            .iter()
            .find(|(_, m)| m.name == mailbox.name)
            .and_then(|(_, m)| m.sync);
        let id = store.save_mailbox(account, &mailbox)?;
        let name = mailbox.name.clone();
        let mailbox = Mailbox { sync, ..mailbox };
        let result = if compare == Compare::All || refused.contains(&name) {
            update(imap, store, account, id, mailbox, Compare::All, on_event).await
        } else if sync.is_some_and(|s| s.highest_modseq.is_some()) {
            update_if_status_changed(imap, store, account, id, mailbox, on_event).await
        } else {
            update(imap, store, account, id, mailbox, compare, on_event).await
        };
        report_failure(result, name, on_event)?;
    }
    Ok(())
}

pub(crate) fn report_failure(
    result: Result<()>,
    mailbox: String,
    on_event: &mut impl FnMut(SyncEvent),
) -> Result<()> {
    match result {
        Err(error) if error.ends_session() => Err(error),
        Ok(()) | Err(Error::NotFound(_)) => Ok(()),
        Err(error) => {
            on_event(SyncEvent::Failed { mailbox, error });
            Ok(())
        }
    }
}

/// Brings one mailbox stored by [`sync_account`] up to date, history included. Without
/// CONDSTORE, only the flags of its newest 1,000 messages are compared.
pub async fn sync_mailbox(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    name: &str,
    mut on_event: impl FnMut(SyncEvent),
) -> Result<()> {
    let stored = |store: &_| {
        stored_mailbox(store, account, name)?
            .ok_or_else(|| Error::NotFound(format!("mailbox {name} is not stored")))
    };
    let (id, mailbox) = stored(store)?;
    update(imap, store, account, id, mailbox, Compare::Recent, &mut on_event).await?;
    let (id, mailbox) = stored(store)?;
    let mut history = Vec::from_iter(plan(imap, store, id, mailbox).await?);
    while backfill(imap, store, &mut history, &mut on_event).await? {}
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

async fn update(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    id: MailboxId,
    mut mailbox: Mailbox,
    compare: Compare,
    on_event: &mut impl FnMut(SyncEvent),
) -> Result<()> {
    let cached = mailbox.sync;
    let (state, vanished) = match cached.and_then(|c| Some((c.uid_validity, c.highest_modseq?))) {
        Some((uid_validity, modseq)) => imap.select_qresync(&mailbox.name, uid_validity, modseq).await?,
        None => (imap.select(&mailbox.name).await?, None),
    };
    if cached == Some(state) && (state.highest_modseq.is_some() || compare == Compare::IfChanged) {
        return store.settle_moves(id);
    }
    let cached = cached.filter(|c| c.uid_validity == state.uid_validity);
    if cached.is_none() {
        let history_below = (state.message_count > 0).then_some(state.uid_next);
        store.set_history_below(id, history_below)?;
        mailbox.sync = Some(SyncState {
            highest_modseq: None,
            ..state
        });
        store.save_mailbox(account, &mailbox)?;
    }
    let since = cached
        .filter(|_| state.highest_modseq.is_some())
        .and_then(|c| Some((c.uid_next, c.highest_modseq?)));

    let mut local = store.known_uids(id)?;
    let (gone, new, total) = match (since, vanished) {
        (Some((uid_next, _)), Some(vanished)) => {
            let gone: Vec<Uid> = local
                .iter()
                .copied()
                .filter(|&uid| vanished.iter().any(|range| range.contains(uid)))
                .collect();
            let left = local.len() - gone.len();
            let unstored = usize::try_from(state.message_count).map_or(0, |n| n.saturating_sub(left));
            let arrived = state.uid_next.get().saturating_sub(uid_next.get()) as usize;
            let new = new_uid_batches(uid_next, state.uid_next);
            (gone, new, unstored.min(arrived))
        }
        _ => {
            let server = imap.list_uids().await?;
            let gone = missing_from(&server, &local);
            let history_below = store.history_below(id)?;
            let above = history_below.map_or(0, |below| server.partition_point(|&uid| uid < below));
            let new_uids = &server[above..];
            let total = missing_from(&local, new_uids).len();
            (gone, unstored_batches(new_uids, &local), total)
        }
    };
    store.remove_messages(id, &gone)?;
    local.retain(|uid| gone.binary_search(uid).is_err());

    let compared = match compare == Compare::All || state.highest_modseq.is_some() {
        true => &local[..],
        false => &local[local.len().saturating_sub(FLAG_WINDOW)..],
    };
    let updates = match (since, compared.first(), compared.last()) {
        (Some((_, modseq)), _, _) => imap.fetch_flags_changed_since(modseq).await?,
        (None, Some(&first), Some(&last)) => match UidRange::new(first, last) {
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
    store.settle_moves(id)
}

struct History {
    mailbox: String,
    id: MailboxId,
    uid_validity: UidValidity,
    newest_first: VecDeque<UidRange>,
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
        let Some(range) = self.newest_first.pop_front() else {
            return Ok(());
        };
        if imap.select(&self.mailbox).await?.uid_validity != self.uid_validity {
            self.newest_first.clear();
            return Ok(());
        }
        let batch = imap.fetch_summaries(range).await?;
        store.add_messages(self.id, &batch)?;
        let below = (!self.newest_first.is_empty()).then_some(range.first());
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

async fn plan_history(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    on_event: &mut impl FnMut(SyncEvent),
) -> Result<Vec<History>> {
    let mut mailboxes = store.mailboxes(account)?;
    mailboxes.sort_by_key(|(_, m)| m.role != Some(MailboxRole::Inbox));
    let mut history = Vec::new();
    for (id, mailbox) in mailboxes {
        let name = mailbox.name.clone();
        let planned = plan(imap, store, id, mailbox).await;
        report_failure(planned.map(|left| history.extend(left)), name, on_event)?;
    }
    Ok(history)
}

async fn plan(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    id: MailboxId,
    mailbox: Mailbox,
) -> Result<Option<History>> {
    let (Some(below), Some(sync)) = (store.history_below(id)?, mailbox.sync) else {
        return Ok(None);
    };
    if imap.select(&mailbox.name).await?.uid_validity != sync.uid_validity {
        return Ok(None);
    }
    let mut server = imap.list_uids().await?;
    server.retain(|&uid| uid < below);
    let local = store.known_uids(id)?;
    let newest_first = VecDeque::from(unstored_batches(&server, &local));
    if newest_first.is_empty() {
        store.set_history_below(id, None)?;
        return Ok(None);
    }
    Ok(Some(History {
        mailbox: mailbox.name,
        id,
        uid_validity: sync.uid_validity,
        total: missing_from(&local, &server).len(),
        newest_first,
        done: 0,
    }))
}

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
    let stored = result.is_ok();
    if !stored || first.newest_first.is_empty() {
        let first = history.remove(0);
        report_failure(result, first.mailbox, on_event)?;
    }
    Ok(stored || !history.is_empty())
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

/// Keeps `account` in step on a connection of its own, opened by `connect`. Over and over, it
/// replays the queued actions, syncs the mailboxes, and waits on the Inbox with IDLE (RFC 2177),
/// or for 5 min on a server without IDLE, until it changes or the future from `wake` completes
/// with what it asks for. Queue an action, then wake the watcher with [`Wake::Replay`], e.g. from
/// a channel.
///
/// After each (re)connect it syncs every mailbox as [`sync_account`] does. It lists and opens
/// every mailbox again on every 5th pass after that, 15 minutes after it last did at the latest,
/// and when woken with [`Wake::Everything`], but compares flags as [`sync_mailbox`] does, and
/// opens a mailbox with CONDSTORE only when its STATUS changed. On the passes between, it opens
/// only the mailboxes whose STATUS changed, the one a [`Wake::Mailbox`] names, and the Inbox;
/// those two it compares like [`sync_mailbox`], the Inbox only when IDLE reported a change or a
/// wake named it. The mailboxes of actions the server refused are compared in full on the next
/// pass.
///
/// A mailbox's history, the mail it held when sync first saw it, is left out of those syncs.
/// While history is left, each pass stores one batch of it, newest first and the Inbox's first,
/// then syncs the Inbox and goes round again without waiting, opening other mailboxes only for
/// refused actions and wakes. New Inbox mail so waits for one batch at most. The history of the
/// mailbox a wake names comes next. History a failed batch left is fetched again after the next
/// wait.
///
/// A failed connection is retried after the pause `pacing` sets for the failure, and pauses
/// start over once a batch of history, IDLE or a poll has run. Returns only when the server
/// refuses the login, with [`Pacing::needs_password`] on: retrying a refused password risks a
/// lockout. Called again, it first waits out the pause `pacing` still holds. A wake during a
/// pause is a manual check ([`Check::Manual`]): it reconnects at once after a network failure,
/// and otherwise waits out the rest of the pause.
pub async fn watch_inbox<S, C, Z, W>(
    mut connect: impl FnMut() -> C,
    mut sleep: impl FnMut(Duration) -> Z,
    mut wake: impl FnMut() -> W,
    pacing: &mut Pacing,
    store: &mut impl LocalStore,
    account: AccountId,
    mut on_event: impl FnMut(SyncEvent),
) -> Error
where
    S: ImapSession,
    C: Future<Output = Result<S>>,
    Z: Future<Output = ()>,
    W: Future<Output = Wake> + Send,
{
    if let Some(pause) = pacing.wait(Instant::now(), Check::Background) {
        wait_out(pause, pacing, &mut sleep, &mut wake).await;
    }
    loop {
        let error = match connect().await {
            Ok(mut imap) => {
                pacing.signed_in();
                let Err(error) = watch(
                    &mut imap,
                    &mut sleep,
                    &mut wake,
                    pacing,
                    store,
                    account,
                    &mut on_event,
                )
                .await;
                error
            }
            Err(error) => error,
        };
        let after = pacing.failed(&error, Instant::now());
        if matches!(error, Error::Auth(_)) {
            return error;
        }
        on_event(SyncEvent::Retrying { after, error });
        wait_out(after, pacing, &mut sleep, &mut wake).await;
    }
}

async fn watch<Z, W>(
    imap: &mut impl ImapSession,
    sleep: &mut impl FnMut(Duration) -> Z,
    wake: &mut impl FnMut() -> W,
    pacing: &mut Pacing,
    store: &mut impl LocalStore,
    account: AccountId,
    on_event: &mut impl FnMut(SyncEvent),
) -> Result<Infallible>
where
    Z: Future<Output = ()>,
    W: Future<Output = Wake> + Send,
{
    let (mut pass, mut inbox_changed, mut sweep_at) = (0_u32, false, Clock::now() + SWEEP_INTERVAL);
    let (mut history, mut backfilling, mut woke) = (Vec::new(), false, None);
    loop {
        let refused = replay_reporting(imap, store, account, on_event).await?;
        let opened = match &woke {
            Some(Wake::Mailbox(name)) => Some(name.as_str()),
            _ => None,
        };
        if let Some(name) = opened.filter(|&name| name != INBOX) {
            update_stored(imap, store, account, name, Compare::Recent, on_event).await?;
            history.sort_by_key(|h: &History| h.mailbox != name);
        }
        let sweep = woke == Some(Wake::Everything)
            || !backfilling && (pass.is_multiple_of(SWEEP_EVERY) || Clock::now() >= sweep_at);
        let inbox = if sweep {
            sweep_at = Clock::now() + SWEEP_INTERVAL;
            let compare = if pass == 0 { Compare::All } else { Compare::Recent };
            sync_listed(imap, store, account, compare, &refused, on_event).await?;
            Compare::IfChanged
        } else {
            sync_changed(imap, store, account, &refused, !backfilling, on_event).await?;
            let asked = inbox_changed || opened == Some(INBOX);
            match (refused.iter().any(|name| name == INBOX), asked) {
                (true, _) => Compare::All,
                (false, true) => Compare::Recent,
                (false, false) => Compare::IfChanged,
            }
        };
        if history.is_empty() {
            history = plan_history(imap, store, account, on_event).await?;
        }
        backfilling = backfill(imap, store, &mut history, on_event).await?;
        update_stored(imap, store, account, INBOX, inbox, on_event).await?;
        if backfilling {
            pacing.succeeded();
            inbox_changed = false;
            woke = first_of(async { Some(wake().await) }, ready(None)).await;
            continue;
        }
        on_event(SyncEvent::Watching);
        let until_sweep = sweep_at.saturating_duration_since(Clock::now());
        (inbox_changed, woke) = wait(imap, sleep, wake, until_sweep).await?;
        pacing.succeeded();
        pass = pass.wrapping_add(1);
    }
}

/// Waits on the Inbox with IDLE, or for a poll on a server without IDLE, until it changes, the
/// future from `wake` completes, or `timeout` passes. Returns whether IDLE reported a change, and
/// what a wake asked for.
async fn wait<Z, W>(
    imap: &mut impl ImapSession,
    sleep: &mut impl FnMut(Duration) -> Z,
    wake: &mut impl FnMut() -> W,
    timeout: Duration,
) -> Result<(bool, Option<Wake>)>
where
    Z: Future<Output = ()>,
    W: Future<Output = Wake> + Send,
{
    if !imap.can_idle() {
        let polled = async {
            sleep(POLL_INTERVAL.min(timeout)).await;
            None
        };
        return Ok((false, first_of(polled, async { Some(wake().await) }).await));
    }
    let mut woke = None;
    let woken = wake();
    let event = imap.idle(timeout, async { woke = Some(woken.await) }).await?;
    Ok((event == IdleEvent::Changed, woke))
}

/// Syncs the stored mailbox `name`, if there is one, and reports its failure as
/// [`sync_account`] does.
async fn update_stored(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    name: &str,
    compare: Compare,
    on_event: &mut impl FnMut(SyncEvent),
) -> Result<()> {
    let result = match stored_mailbox(store, account, name)? {
        Some((id, mailbox)) => update(imap, store, account, id, mailbox, compare, on_event).await,
        None => Ok(()),
    };
    report_failure(result, name.to_owned(), on_event)
}

async fn wait_out<Z, W>(
    pause: Duration,
    pacing: &Pacing,
    sleep: &mut impl FnMut(Duration) -> Z,
    wake: &mut impl FnMut() -> W,
) where
    Z: Future<Output = ()>,
    W: Future,
{
    let slept = async {
        sleep(pause).await;
        false
    };
    let woken = async {
        wake().await;
        true
    };
    if first_of(slept, woken).await
        && let Some(left) = pacing.wait(Instant::now(), Check::Manual)
    {
        sleep(left).await;
    }
}

/// Syncs the stored mailboxes other than the Inbox: in full those named in `refused`, and with
/// `by_status` the others whose STATUS changed since their last sync.
async fn sync_changed(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    refused: &[String],
    by_status: bool,
    on_event: &mut impl FnMut(SyncEvent),
) -> Result<()> {
    for (id, mailbox) in store.mailboxes(account)? {
        if mailbox.name == INBOX {
            continue;
        }
        let name = mailbox.name.clone();
        let result = match (refused.contains(&name), by_status) {
            (true, _) => update(imap, store, account, id, mailbox, Compare::All, on_event).await,
            (false, true) => update_if_status_changed(imap, store, account, id, mailbox, on_event).await,
            (false, false) => continue,
        };
        report_failure(result, name, on_event)?;
    }
    Ok(())
}

async fn update_if_status_changed(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    id: MailboxId,
    mailbox: Mailbox,
    on_event: &mut impl FnMut(SyncEvent),
) -> Result<()> {
    if mailbox.sync == Some(imap.status(&mailbox.name).await?) {
        return store.settle_moves(id);
    }
    update(imap, store, account, id, mailbox, Compare::IfChanged, on_event).await
}

/// Replays the queue, reporting refused actions, and returns the mailboxes of those actions.
async fn replay_reporting(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    on_event: &mut impl FnMut(SyncEvent),
) -> Result<Vec<String>> {
    let replayed = replay(imap, store, account).await;
    let mut mailboxes = Vec::new();
    for (action, error) in replayed.refused {
        mailboxes.extend(action.messages().map(|m| m.mailbox.clone()));
        on_event(SyncEvent::Refused { action, error });
    }
    match replayed.stopped {
        Some(error) => Err(error),
        None => Ok(mailboxes),
    }
}

async fn first_of<T>(a: impl Future<Output = T>, b: impl Future<Output = T>) -> T {
    let (mut a, mut b) = (pin!(a), pin!(b));
    poll_fn(|cx| match a.as_mut().poll(cx) {
        Poll::Ready(out) => Poll::Ready(out),
        Poll::Pending => b.as_mut().poll(cx),
    })
    .await
}
