//! The local mail database: SQLCipher-encrypted SQLite with an FTS5 search index (ADR-0003).

mod key;
mod messages;
mod thread;

use std::path::Path;

use rusqlite::{Connection, ErrorCode};

#[cfg(any(test, feature = "testing"))]
pub use key::TestKey;
pub use key::{Key, KeySource, KeyringKey};
pub use messages::{MailboxId, StoredMessage};

/// Store errors. Messages are owned strings so the enum crosses FFI unchanged (ADR-0005).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("wrong database key, or not a rust-mail database")]
    WrongKey,
    #[error("database key: {0}")]
    Key(String),
    #[error("database: {0}")]
    Database(String),
    #[error("no stored message {0}")]
    NoSuchMessage(u64),
}

pub type Result<T> = std::result::Result<T, Error>;

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Error::Database(error.to_string())
    }
}

const MIGRATIONS: &[&str] = &[include_str!("../migrations/0001_init.sql")];

/// One profile's database. Not `Sync`: give each thread its own `Store`.
pub struct Store {
    conn: Connection,
}

impl Store {
    /// Opens or creates the database at `path`, encrypted with `key`, and brings its schema up to
    /// date.
    pub fn open(path: &Path, key: &Key) -> Result<Store> {
        let conn = Connection::open(path)?;
        conn.execute_batch(&format!("PRAGMA key = \"x'{}'\";", key.hex()))
            .map_err(|_| Error::Key("SQLCipher refused the key".into()))?;
        match conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(())) {
            Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == ErrorCode::NotADatabase => {
                return Err(Error::WrongKey);
            }
            other => other?,
        }
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;",
        )?;
        let mut store = Store { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&mut self) -> Result<()> {
        let applied: usize = self.conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        for (version, sql) in MIGRATIONS.iter().enumerate().skip(applied) {
            let tx = self.conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", version + 1)?;
            tx.commit()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    fn test_key() -> Key {
        TestKey.key().unwrap()
    }

    fn create(dir: &TempDir) -> std::path::PathBuf {
        let path = dir.path().join("mail.db");
        Store::open(&path, &test_key()).unwrap();
        path
    }

    #[test]
    fn reopens_with_the_same_key() {
        let dir = TempDir::new().unwrap();
        let path = create(&dir);
        assert!(Store::open(&path, &test_key()).is_ok());
    }

    #[test]
    fn wrong_key_fails_cleanly() {
        let dir = TempDir::new().unwrap();
        let path = create(&dir);
        let other = Key::from_bytes([7; 32]);
        assert_eq!(Store::open(&path, &other).err(), Some(Error::WrongKey));
    }

    #[test]
    fn wrong_key_error_does_not_contain_either_key() {
        let dir = TempDir::new().unwrap();
        let path = create(&dir);
        let other = Key::from_bytes([7; 32]);
        let error = Store::open(&path, &other).err().unwrap();
        let shown = format!("{error} {error:?}");
        assert!(!shown.contains(&other.hex()) && !shown.contains(&test_key().hex()));
    }

    #[test]
    fn plain_sqlite_cannot_read_the_file() {
        let dir = TempDir::new().unwrap();
        let path = create(&dir);
        let plain = Connection::open(&path).unwrap();
        let read = plain.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()));
        assert!(matches!(
            read,
            Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == ErrorCode::NotADatabase
        ));
    }

    #[test]
    fn file_has_no_sqlite_header() {
        let dir = TempDir::new().unwrap();
        let path = create(&dir);
        let bytes = fs::read(path).unwrap();
        assert!(!bytes.starts_with(b"SQLite format 3\0"));
    }

    #[test]
    fn migrations_record_the_schema_version() {
        let dir = TempDir::new().unwrap();
        let path = create(&dir);
        let store = Store::open(&path, &test_key()).unwrap();
        let version: usize = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len());
    }

    #[test]
    fn schema_has_every_table() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("mail.db"), &test_key()).unwrap();
        let mut stmt = store
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        let tables: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let expected = [
            "accounts",
            "agent_log",
            "attachments",
            "bodies",
            "identities",
            "mailboxes",
            "message_refs",
            "messages",
            "outbox",
            "search",
        ];
        assert!(
            expected.iter().all(|t| tables.iter().any(|n| n == t)),
            "{tables:?}"
        );
    }
}
