use std::time::Duration;

/// Engine errors. Messages are owned strings so the enum crosses FFI unchanged (ADR-0005).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("network error: {0}")]
    Network(String),
    #[error("authentication failed: {0}")]
    Auth(String),
    /// The server asked to be left alone for a while: for `wait` when it named how long.
    #[error("server busy: {reason}")]
    Busy { reason: String, wait: Option<Duration> },
    /// The server turned the connection away because the account has too many open.
    #[error("too many connections: {0}")]
    TooManyConnections(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("not found: {0}")]
    NotFound(String),
    /// The message was deleted on the server, and is now removed from the store too.
    #[error("the message was deleted on the server")]
    Gone,
    /// The server is up but turned this away for now (an RFC 5321 4yz reply, or a tagged NO to an
    /// IMAP FETCH); a later attempt may succeed.
    #[error("deferred: {0}")]
    Deferred(String),
    /// The server refused the message or one of its addresses for good; retrying won't help.
    #[error("rejected: {0}")]
    Rejected(String),
    /// The server renumbered the mailbox; every cached UID in it is void (RFC 9051 §2.3.1.1).
    #[error("UIDVALIDITY of {mailbox} changed")]
    UidValidityChanged { mailbox: String },
    /// The local store failed to read or write.
    #[error("store: {0}")]
    Store(String),
}

impl Error {
    pub(crate) fn is_busy(&self) -> bool {
        matches!(self, Self::Busy { .. } | Self::TooManyConnections(_))
    }

    pub(crate) fn ends_session(&self) -> bool {
        matches!(self, Self::Network(_) | Self::Auth(_)) || self.is_busy()
    }
}

pub type Result<T> = std::result::Result<T, Error>;
