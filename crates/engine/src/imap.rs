use std::future::Future;
use std::time::Duration;

use crate::{
    Error, FlagUpdate, Flags, Mailbox, MailboxRole, MessageStructure, MessageSummary, ModSeq, Query, Result,
    Section, StoreMode, SyncState, Uid, UidRange, UidValidity,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleEvent {
    Changed,
    TimedOut,
    /// The `wake` future given to [`ImapSession::idle`] completed first.
    Woken,
}

/// One IMAP connection. Commands after `select` act on the selected mailbox.
/// Implementations sit behind this trait so the IMAP crate can be swapped (ADR-0002).
pub trait ImapSession: Send {
    fn login(&mut self, username: &str, password: &str) -> impl Future<Output = Result<()>> + Send;

    fn list_mailboxes(&mut self) -> impl Future<Output = Result<Vec<Mailbox>>> + Send;

    fn select(&mut self, mailbox: &str) -> impl Future<Output = Result<SyncState>> + Send;

    /// The state of `mailbox` without selecting it (STATUS, RFC 9051 §6.3.11), with
    /// HIGHESTMODSEQ when the server has CONDSTORE. A mailbox that can't be selected is
    /// `NotFound`.
    fn status(&mut self, mailbox: &str) -> impl Future<Output = Result<SyncState>> + Send;

    /// SELECT that also reports the UID ranges expunged since `modseq` under `uid_validity`
    /// (QRESYNC, RFC 7162 §3.2.5). The ranges may span UIDs the caller never had, up to
    /// `1:4294967295`, and a changed UIDVALIDITY reports none. `None` instead of ranges when
    /// the server lacks QRESYNC.
    fn select_qresync(
        &mut self,
        mailbox: &str,
        uid_validity: UidValidity,
        modseq: ModSeq,
    ) -> impl Future<Output = Result<(SyncState, Option<Vec<UidRange>>)>> + Send;

    /// Envelopes and flags of the messages in `uids` that still exist, in UID order.
    fn fetch_summaries(&mut self, uids: UidRange)
    -> impl Future<Output = Result<Vec<MessageSummary>>> + Send;

    /// Envelopes and flags of those of `uids` that still exist, in UID order.
    fn fetch_summaries_of(
        &mut self,
        uids: &[Uid],
    ) -> impl Future<Output = Result<Vec<MessageSummary>>> + Send;

    /// UIDs of the messages that `query` matches, ascending (UID SEARCH, RFC 9051 §6.4.4). Give
    /// it a [`Query::for_server`].
    fn search(&mut self, query: &Query) -> impl Future<Output = Result<Vec<Uid>>> + Send;

    /// Flags of the messages in `uids` that still exist, in UID order.
    fn fetch_flags(&mut self, uids: UidRange) -> impl Future<Output = Result<Vec<FlagUpdate>>> + Send;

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

    /// Size and BODYSTRUCTURE of the messages in `uids` that still exist, in one FETCH.
    fn fetch_structures(
        &mut self,
        uids: &[Uid],
    ) -> impl Future<Output = Result<Vec<MessageStructure>>> + Send;

    /// `sections` of each message in `uids` that still exists, in one FETCH of
    /// `BODY.PEEK[section]` items: per message its UID and the content of each section, in the
    /// order of `sections`.
    fn fetch_sections(
        &mut self,
        uids: &[Uid],
        sections: &[Section],
    ) -> impl Future<Output = Result<Vec<(Uid, Vec<Vec<u8>>)>>> + Send;

    /// UIDs that no longer exist are ignored, as IMAP does.
    fn store_flags(
        &mut self,
        uids: &[Uid],
        mode: StoreMode,
        flags: &Flags,
    ) -> impl Future<Output = Result<()>> + Send;

    fn move_messages(&mut self, uids: &[Uid], to: &str) -> impl Future<Output = Result<()>> + Send;

    fn create_mailbox(&mut self, name: &str) -> impl Future<Output = Result<()>> + Send;

    /// Removes those of `uids` that carry `\Deleted` (RFC 4315 UID EXPUNGE). Fails without
    /// sending anything when the server lacks UIDPLUS, since a plain EXPUNGE would also remove
    /// other messages flagged `\Deleted`.
    fn expunge(&mut self, uids: &[Uid]) -> impl Future<Output = Result<()>> + Send;

    /// The new message's UID when the server reports it (RFC 4315 APPENDUID).
    fn append(
        &mut self,
        mailbox: &str,
        message: &[u8],
        flags: &Flags,
    ) -> impl Future<Output = Result<Option<Uid>>> + Send;

    /// Whether the server offers [`idle`](Self::idle) (RFC 2177; part of IMAP4rev2, RFC 9051).
    fn can_idle(&self) -> bool;

    /// Waits until the selected mailbox changes, `timeout` passes or `wake` completes, and leaves
    /// the connection ready for the next command.
    fn idle(
        &mut self,
        timeout: Duration,
        wake: impl Future<Output = ()> + Send,
    ) -> impl Future<Output = Result<IdleEvent>> + Send;
}

/// Sets `\Deleted` on `uids` in the selected mailbox and expunges them (RFC 4315 UID EXPUNGE).
/// When the expunge fails the flag is cleared again, so the messages don't linger as deleted.
pub(crate) async fn delete_messages(imap: &mut impl ImapSession, uids: &[Uid]) -> Result<()> {
    let deleted = Flags {
        deleted: true,
        ..Flags::default()
    };
    imap.store_flags(uids, StoreMode::Add, &deleted).await?;
    if let Err(error) = imap.expunge(uids).await {
        let _ = imap.store_flags(uids, StoreMode::Remove, &deleted).await;
        return Err(error);
    }
    Ok(())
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
