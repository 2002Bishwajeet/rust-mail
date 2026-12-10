//! OpenPGP for mail with rPGP: keys, reading PGP/MIME (RFC 3156) and inline PGP, writing
//! PGP/MIME, and Web Key Directory lookups.

mod keys;
mod open;
mod protect;
mod wkd;

pub use keys::{Fingerprint, PublicKey, SecretKeyStore, generate_key, import_secret_key};
pub use open::{MAX_PLAINTEXT, Opened, SignatureCheck, SignatureStatus, open};
pub use protect::{Protection, protect};
pub use wkd::{HttpsWkd, WkdClient, wkd_lookup, wkd_urls};

/// OpenPGP errors. Messages are owned strings so the enum crosses FFI unchanged (ADR-0005).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("OpenPGP: {0}")]
    Pgp(String),
    #[error("the message expands past {} bytes", open::MAX_PLAINTEXT)]
    TooLarge,
    #[error("none of our secret keys can decrypt this message")]
    NoDecryptionKey,
    #[error("no secret key for {0}")]
    NoSecretKey(String),
    #[error("no public key for {0}")]
    NoPublicKey(String),
    #[error("key {0} cannot encrypt")]
    NoEncryptionSubkey(String),
    #[error("key store: {0}")]
    Store(String),
    #[error("WKD: {0}")]
    Wkd(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl From<pgp::errors::Error> for Error {
    fn from(error: pgp::errors::Error) -> Self {
        Error::Pgp(error.to_string())
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Error::Pgp(error.to_string())
    }
}
