/// Engine errors. Messages are owned strings so the enum crosses FFI unchanged (ADR-0005).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("network error: {0}")]
    Network(String),
    #[error("authentication failed: {0}")]
    Auth(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("not found: {0}")]
    NotFound(String),
    /// The server is up but turned this away for now (an RFC 5321 4yz reply, a tagged NO to an
    /// IMAP FETCH, or a POP3 `[IN-USE]` or `[LOGIN-DELAY]`, RFC 2449 §8.1); a later attempt may
    /// succeed.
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

pub type Result<T> = std::result::Result<T, Error>;
