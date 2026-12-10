//! Mail engine: domain types and sync orchestration, independent of any UI.

mod actions;
mod drafts;
mod error;
mod identity;
mod imap;
mod notifications;
mod send;
mod sync;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod types;

pub use actions::{Action, Messages, Replay, replay};
pub use drafts::{DraftSave, SavedDraft, delete_draft, save_draft};
pub use error::{Error, Result};
pub use identity::{Identities, Identity};
pub use imap::{IdleEvent, ImapSession};
pub use notifications::{
    Alert, AlertId, AlertKind, InboxChange, InboxChanges, MailKey, NewMail, Notifier, SUMMARY_OVER,
};
pub use send::{Delivery, Outbox, Outgoing, Rejected, Transport};
pub use sync::{LocalStore, SyncEvent, fetch_body, sync_account, sync_mailbox, watch_inbox};
pub use types::{
    Account, AccountId, Address, Envelope, FlagUpdate, Flags, Mailbox, MailboxId, MailboxRole, MessageId,
    MessageSummary, ModSeq, StoreMode, SyncState, ThreadId, TlsMode, Uid, UidRange, UidValidity,
};

pub const fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    #[test]
    fn reports_crate_version() {
        assert_eq!(super::version(), "0.1.0");
    }
}
