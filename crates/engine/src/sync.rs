use std::convert::Infallible;
use std::future::Future;
use std::time::Duration;

use crate::{
    AccountId, Action, Error, FlagUpdate, ImapSession, Mailbox, MailboxId, MailboxRole, MessageId,
    MessageSummary, Result, SyncState, Uid, UidRange,
};

/// UIDs per envelope FETCH, and so per store transaction.
const BATCH: usize = 200;
const BODY_CHUNK: u32 = 1024 * 1024;
/// Under the 29 minutes after which RFC 2177 lets a server log out an idle client.
const IDLE_TIMEOUT: Duration = Duration::from_secs(25 * 60);
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LAST_RETRY: Duration = Duration::from_secs(5 * 60);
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

    /// The UIDs stored in `mailbox`, ascending.
    fn uids(&self, mailbox: MailboxId) -> Result<Vec<Uid>>;

    fn add_messages(&mut self, mailbox: MailboxId, messages: &[MessageSummary]) -> Result<()>;

    /// Sets the flags of the stored messages among `updates`; other UIDs are skipped.
    fn update_flags(&mut self, mailbox: MailboxId, updates: &[FlagUpdate]) -> Result<()>;

    /// Takes `uids` out of `mailbox`, and deletes every message left in no mailbox.
    fn remove_messages(&mut self, mailbox: MailboxId, uids: &[Uid]) -> Result<()>;

    /// The raw message, when its body is stored.
    fn body(&self, message: MessageId) -> Result<Option<Vec<u8>>>;

    /// A mailbox holding `message`, and its UID there.
    fn copy_of(&self, message: MessageId) -> Result<Option<(Mailbox, Uid)>>;

    /// Stores the raw message and makes its text searchable.
    fn save_body(&mut self, message: MessageId, raw: &[u8]) -> Result<()>;

    /// The oldest action queued for `account`, with its queue id.
    fn next_action(&self, account: AccountId) -> Result<Option<(u64, Action)>>;

    fn dequeue(&mut self, id: u64) -> Result<()>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncEvent {
    /// `done` of the `total` new messages of `mailbox` are stored, newest first.
    Progress {
        mailbox: String,
        done: usize,
        total: usize,
    },
    /// The Inbox watcher is in step with the server and waits for news.
    Watching,
    /// The Inbox watcher lost its connection, or could not open one, and tries again `after`.
    Retrying { after: Duration, error: Error },
}

/// Brings every mailbox of `account` into the store, the Inbox first, with the envelopes and
/// flags of its messages, newest first, and drops the stored mailboxes the server no longer
/// lists. After the first sync only changes are fetched: with CONDSTORE/QRESYNC (RFC 7162) when
/// the server has them, else by comparing UIDs and flags. A mailbox that can't be selected,
/// such as a `\Noselect` parent, is skipped.
pub async fn sync_account(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    mut on_event: impl FnMut(SyncEvent),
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
        let mailbox = Mailbox { sync, ..mailbox };
        match update(imap, store, account, id, mailbox, &mut on_event).await {
            Err(Error::NotFound(_)) => {}
            result => result?,
        }
    }
    Ok(())
}

/// Brings one mailbox stored by [`sync_account`] up to date.
pub async fn sync_mailbox(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    name: &str,
    mut on_event: impl FnMut(SyncEvent),
) -> Result<()> {
    let (id, mailbox) = stored_mailbox(store, account, name)?
        .ok_or_else(|| Error::NotFound(format!("mailbox {name} is not stored")))?;
    update(imap, store, account, id, mailbox, &mut on_event).await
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

/// `mailbox.sync` is the state its messages were last stored under, if any.
async fn update(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    id: MailboxId,
    mut mailbox: Mailbox,
    on_event: &mut impl FnMut(SyncEvent),
) -> Result<()> {
    let cached = mailbox.sync;
    let (state, vanished) = match cached.and_then(|c| Some((c.uid_validity, c.highest_modseq?))) {
        Some((uid_validity, modseq)) => imap.select_qresync(&mailbox.name, uid_validity, modseq).await?,
        None => (imap.select(&mailbox.name).await?, None),
    };
    if state.highest_modseq.is_some() && cached == Some(state) {
        return Ok(());
    }
    let cached = cached.filter(|c| c.uid_validity == state.uid_validity);
    if cached.is_none() {
        mailbox.sync = Some(SyncState {
            highest_modseq: None,
            ..state
        });
        store.save_mailbox(account, &mailbox)?;
    }
    let since = cached
        .filter(|_| state.highest_modseq.is_some())
        .and_then(|c| Some((c.uid_next, c.highest_modseq?)));

    let mut local = store.uids(id)?;
    let (gone, new, total) = match (since, vanished) {
        (Some((uid_next, _)), Some(vanished)) => {
            let gone: Vec<Uid> = local
                .iter()
                .copied()
                .filter(|&uid| vanished.iter().any(|range| range.contains(uid)))
                .collect();
            let left = local.len() - gone.len();
            let total = usize::try_from(state.message_count).map_or(0, |n| n.saturating_sub(left));
            (gone, ranges_down(uid_next, state.uid_next), total)
        }
        _ => {
            let server = imap.list_uids().await?;
            let new = absent(&server, &local);
            let batches = new
                .rchunks(BATCH)
                .filter_map(|chunk| UidRange::new(*chunk.first()?, *chunk.last()?))
                .collect();
            (absent(&local, &server), batches, new.len())
        }
    };
    store.remove_messages(id, &gone)?;
    local.retain(|uid| gone.binary_search(uid).is_err());

    let updates = match (since, local.first(), local.last()) {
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
    Ok(())
}

/// The UIDs in sorted `these` that sorted `others` lacks.
fn absent(these: &[Uid], others: &[Uid]) -> Vec<Uid> {
    these
        .iter()
        .copied()
        .filter(|uid| others.binary_search(uid).is_err())
        .collect()
}

/// `from..until` in ranges of at most [`BATCH`] UIDs, the highest first.
fn ranges_down(from: Uid, until: Uid) -> Vec<UidRange> {
    let mut ranges = Vec::new();
    let mut end = until.get();
    while end > from.get() {
        let start = end.saturating_sub(BATCH as u32).max(from.get());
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

/// Keeps `account` in step on a connection of its own, opened by `connect`: syncs every mailbox
/// after each (re)connect, then waits on the Inbox with IDLE (RFC 2177) and syncs it whenever
/// it changes. A failed connection is retried after a pause that doubles from 1 s to 5 min.
/// Returns only when the server refuses the login: retrying a refused password risks a lockout.
pub async fn watch_inbox<S, C, Z>(
    mut connect: impl FnMut() -> C,
    mut sleep: impl FnMut(Duration) -> Z,
    store: &mut impl LocalStore,
    account: AccountId,
    mut on_event: impl FnMut(SyncEvent),
) -> Error
where
    S: ImapSession,
    C: Future<Output = Result<S>>,
    Z: Future<Output = ()>,
{
    let mut retry = None;
    loop {
        let error = match connect().await {
            Ok(mut imap) => {
                let Err(error) = watch(&mut imap, store, account, &mut on_event, &mut retry).await;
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

async fn watch(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    on_event: &mut impl FnMut(SyncEvent),
    retry: &mut Option<Duration>,
) -> Result<Infallible> {
    sync_account(imap, store, account, &mut *on_event).await?;
    loop {
        sync_mailbox(imap, store, account, INBOX, &mut *on_event).await?;
        *retry = None;
        on_event(SyncEvent::Watching);
        imap.idle(IDLE_TIMEOUT).await?;
    }
}
