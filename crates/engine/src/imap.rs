use std::future::Future;
use std::time::Duration;

use crate::{
    FlagUpdate, Flags, Mailbox, MessageSummary, ModSeq, Result, StoreMode, SyncState, Uid, UidRange,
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

    /// The raw RFC 5322 message.
    fn fetch_body(&mut self, uid: Uid) -> impl Future<Output = Result<Vec<u8>>> + Send;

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
