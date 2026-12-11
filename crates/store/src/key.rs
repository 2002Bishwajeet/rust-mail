use std::fmt;

use crate::{Error, Result};

const KEY_LEN: usize = 32;
const KEYRING_SERVICE: &str = "rust-mail";

/// A 256-bit SQLCipher database key. `Debug` never prints the bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct Key([u8; KEY_LEN]);

impl Key {
    pub fn generate() -> Result<Key> {
        let mut bytes = [0; KEY_LEN];
        getrandom::fill(&mut bytes).map_err(|e| Error::Key(e.to_string()))?;
        Ok(Key(bytes))
    }

    pub const fn from_bytes(bytes: [u8; KEY_LEN]) -> Key {
        Key(bytes)
    }

    pub(crate) fn hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Key(redacted)")
    }
}

/// Where the database key comes from.
pub trait KeySource {
    fn key(&self) -> Result<Key>;
}

/// The key of one profile's database in the OS keyring; created on first use. Open the store
/// with [`Store::open_with`](crate::Store::open_with) so first use is serialised.
#[derive(Debug, Clone)]
pub struct KeyringKey {
    profile: String,
}

impl KeyringKey {
    pub fn new(profile: impl Into<String>) -> KeyringKey {
        KeyringKey {
            profile: profile.into(),
        }
    }
}

impl KeySource for KeyringKey {
    fn key(&self) -> Result<Key> {
        let entry = keyring::Entry::new(KEYRING_SERVICE, &self.profile).map_err(keyring_error)?;
        key_in(&entry)
    }
}

/// The IMAP password of `account` in the OS keyring, where the app saves it at sign-in.
pub fn account_password(account: engine::AccountId) -> Result<String> {
    let entry =
        keyring::Entry::new(KEYRING_SERVICE, &format!("account-{}", account.0)).map_err(keyring_error)?;
    password_in(&entry, account)
}

fn password_in(entry: &keyring::Entry, account: engine::AccountId) -> Result<String> {
    entry.get_password().map_err(|error| match error {
        keyring::Error::NoEntry => Error::Key(format!("no password saved for account {}", account.0)),
        other => keyring_error(other),
    })
}

fn key_in(entry: &keyring::Entry) -> Result<Key> {
    match entry.get_secret() {
        Ok(secret) => <[u8; KEY_LEN]>::try_from(secret)
            .map(Key)
            .map_err(|_| Error::Key("the keyring entry is not a 32-byte key".into())),
        Err(keyring::Error::NoEntry) => {
            let key = Key::generate()?;
            entry.set_secret(&key.0).map_err(keyring_error)?;
            Ok(key)
        }
        Err(e) => Err(keyring_error(e)),
    }
}

fn keyring_error(error: keyring::Error) -> Error {
    match error {
        keyring::Error::BadEncoding(_) | keyring::Error::BadDataFormat(..) => {
            Error::Key("the keyring entry is malformed".into())
        }
        other => Error::Key(other.to_string()),
    }
}

/// A fixed key, so tests never touch the OS keyring.
#[cfg(any(test, feature = "testing"))]
#[derive(Debug, Clone, Copy)]
pub struct TestKey;

#[cfg(any(test, feature = "testing"))]
impl KeySource for TestKey {
    fn key(&self) -> Result<Key> {
        Ok(Key([0x5a; KEY_LEN]))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn mock_entry() -> keyring::Entry {
        let store: Arc<keyring_core::CredentialStore> = keyring_core::mock::Store::new().unwrap();
        keyring::Entry {
            inner: keyring_core::Entry::new_in_store(&store, KEYRING_SERVICE, "profile").unwrap(),
        }
    }

    #[test]
    fn a_missing_account_password_says_which_account() {
        let error = password_in(&mock_entry(), engine::AccountId(7)).unwrap_err();
        assert_eq!(error, Error::Key("no password saved for account 7".into()));
    }

    #[test]
    fn a_saved_account_password_is_returned() {
        let entry = mock_entry();
        entry.set_password("hunter2").unwrap();
        assert_eq!(password_in(&entry, engine::AccountId(1)).unwrap(), "hunter2");
    }

    #[test]
    fn debug_output_hides_the_key() {
        let key = TestKey.key().unwrap();
        assert_eq!(format!("{key:?}"), "Key(redacted)");
    }

    #[test]
    fn generated_keys_differ() {
        assert_ne!(Key::generate().unwrap(), Key::generate().unwrap());
    }

    #[test]
    fn keyring_key_is_created_once_and_then_reused() {
        let entry = mock_entry();
        let first = key_in(&entry).unwrap();
        assert_eq!(key_in(&entry).unwrap(), first);
    }

    #[test]
    fn keyring_key_is_stored_as_raw_bytes() {
        let entry = mock_entry();
        let key = key_in(&entry).unwrap();
        assert_eq!(entry.get_secret().unwrap(), key.0);
    }

    #[test]
    fn keyring_entry_of_wrong_length_is_rejected_without_echoing_it() {
        let entry = mock_entry();
        entry.set_secret(b"hunter2").unwrap();
        let error = key_in(&entry).unwrap_err().to_string();
        assert!(!error.contains("hunter2"), "{error}");
    }
}
