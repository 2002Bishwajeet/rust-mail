use std::future::Future;
use std::time::Duration;

use crate::{
    Error, FlagUpdate, Flags, Mailbox, MailboxRole, MessageSummary, ModSeq, Result, StoreMode, SyncState,
    Uid, UidRange,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleEvent {
    Changed,
    TimedOut,
}

/// One IMAP connection. Commands after `select` act on the selected mailbox.
/// Implementations sit behind this trait so the IMAP crate can be swapped (ADR-0002).
pub trait ImapSession: Send {
    fn login(&mut self, username: &str, password: &str) -> impl Future<Output = Result<()>> + Send;

    fn list_mailboxes(&mut self) -> impl Future<Output = Result<Vec<Mailbox>>> + Send;

    fn select(&mut self, mailbox: &str) -> impl Future<Output = Result<SyncState>> + Send;

    /// Envelopes and flags of the messages in `uids` that still exist, in UID order.
    fn fetch_summaries(&mut self, uids: UidRange)
    -> impl Future<Output = Result<Vec<MessageSummary>>> + Send;

    /// Flags of every message whose mod-sequence is above `modseq` (RFC 7162 CHANGEDSINCE).
    fn fetch_flags_changed_since(
        &mut self,
        modseq: ModSeq,
    ) -> impl Future<Output = Result<Vec<FlagUpdate>>> + Send;

    /// UIDs of every message in the mailbox, ascending. Sync diffs this against its cache to
    /// find expunged messages, with or without CONDSTORE/QRESYNC.
    fn list_uids(&mut self) -> impl Future<Output = Result<Vec<Uid>>> + Send;

    /// Up to `max_len` bytes of the raw RFC 5322 message from `offset` (BODY.PEEK[]<offset.max_len>,
    /// RFC 9051 §6.4.5). Fewer bytes than asked, or none, means the end; callers loop to stream.
    fn fetch_body_chunk(
        &mut self,
        uid: Uid,
        offset: u64,
        max_len: u32,
    ) -> impl Future<Output = Result<Vec<u8>>> + Send;

    /// UIDs that no longer exist are ignored, as IMAP does.
    fn store_flags(
        &mut self,
        uids: &[Uid],
        mode: StoreMode,
        flags: &Flags,
    ) -> impl Future<Output = Result<()>> + Send;

    fn move_messages(&mut self, uids: &[Uid], to: &str) -> impl Future<Output = Result<()>> + Send;

    /// Removes those of `uids` that carry `\Deleted` (RFC 4315 UID EXPUNGE).
    fn expunge(&mut self, uids: &[Uid]) -> impl Future<Output = Result<()>> + Send;

    /// The new message's UID when the server reports it (RFC 4315 APPENDUID).
    fn append(
        &mut self,
        mailbox: &str,
        message: &[u8],
        flags: &Flags,
    ) -> impl Future<Output = Result<Option<Uid>>> + Send;

    /// Waits until the selected mailbox changes or `timeout` passes.
    fn idle(&mut self, timeout: Duration) -> impl Future<Output = Result<IdleEvent>> + Send;
}

/// Name of the mailbox with `role`; `NotFound` when the server has none.
pub(crate) async fn mailbox_with_role(imap: &mut impl ImapSession, role: MailboxRole) -> Result<String> {
    imap.list_mailboxes()
        .await?
        .into_iter()
        .find(|m| m.role == Some(role))
        .map(|m| m.name)
        .ok_or_else(|| Error::NotFound(format!("{role:?} mailbox")))
}
