//! The local mail database: SQLCipher-encrypted SQLite with an FTS5 search index (ADR-0003).

mod agent_log;
mod contacts;
mod drafts;
mod key;
mod listing;
mod local;
mod messages;
mod outbox;
mod search;
mod thread;

use std::fs::File;
use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode, TransactionBehavior};

pub use agent_log::AgentCall;
#[cfg(any(test, feature = "testing"))]
pub use key::TestKey;
pub use key::{Key, KeySource, KeyringKey};
pub use listing::ThreadRow;
pub use messages::StoredMessage;
pub use outbox::FailedDraft;
pub use search::{Found, Order};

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
    #[error("no stored mailbox {0:?}")]
    NoSuchMailbox(String),
    #[error("UIDVALIDITY of {0:?} is not the one the action was made under")]
    StaleUidValidity(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Error::Database(error.to_string())
    }
}

const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_init.sql"),
    include_str!("../migrations/0002_contacts.sql"),
    include_str!("../migrations/0003_outbox_actions.sql"),
    include_str!("../migrations/0004_body_fetch.sql"),
    include_str!("../migrations/0005_draft_cancelled.sql"),
    include_str!("../migrations/0006_history_below.sql"),
    include_str!("../migrations/0007_synced_at.sql"),
    include_str!("../migrations/0008_outbox_refusals.sql"),
    include_str!("../migrations/0009_drafts_and_contacts.sql"),
];

/// Stores older than this schema version hold messages whose senders and recipients were never
/// counted as contacts.
const CONTACTS_BACKFILLED: usize = 9;

/// One profile's database. Not `Sync`: give each thread its own `Store`.
pub struct Store {
    conn: Connection,
    next_draft: u64,
}

/// Page cache per connection, in KiB. SQLite's default (about 2 MB) is smaller than the
/// `contacts_rank` index at 20,000 contacts, so autocomplete would re-read and decrypt pages on
/// every keystroke and miss its 5 ms target. The cost is at most 6 MB more resident memory per
/// connection, and only after a large table has been scanned.
const PAGE_CACHE_KIB: u32 = 8000;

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
        enable_wal(&conn)?;
        conn.execute_batch(&format!(
            "PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON; PRAGMA cache_size = -{PAGE_CACHE_KIB};"
        ))?;
        let mut store = Store { conn, next_draft: 1 };
        store.migrate()?;
        store.next_draft = outbox::first_free_draft_id(&store.conn)?;
        Ok(store)
    }

    /// Opens the database at `path` with the key from `keys`, holding an exclusive lock on
    /// `<path>.lock` throughout. A key source that creates its key on first use (`KeyringKey`)
    /// is check-then-act: two processes or threads opening a new profile at once would each
    /// create a key, and the database would end up encrypted with the one that was overwritten.
    pub fn open_with(path: &Path, keys: &dyn KeySource) -> Result<Store> {
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let lock = File::create(&lock_path).map_err(lock_error)?;
        lock.lock().map_err(lock_error)?;
        Store::open(path, &keys.key()?)
    }

    fn migrate(&mut self) -> Result<()> {
        let tx = self.write()?;
        let applied: usize = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if applied < MIGRATIONS.len() {
            for sql in &MIGRATIONS[applied..] {
                tx.execute_batch(sql)?;
            }
            tx.pragma_update(None, "user_version", MIGRATIONS.len())?;
        }
        if applied < CONTACTS_BACKFILLED {
            contacts::backfill(&tx)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Takes the write lock up front: a deferred transaction that reads first fails with
    /// SQLITE_BUSY, without waiting, when another connection commits before its first write.
    fn write(&mut self) -> Result<rusqlite::Transaction<'_>> {
        Ok(self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?)
    }
}

fn lock_error(error: std::io::Error) -> Error {
    Error::Database(format!("cannot lock the database: {error}"))
}

/// SQLite does not call the busy handler for the switch to WAL, which upgrades a read lock: a
/// connection racing another one on a new file gets SQLITE_BUSY at once, so retry it ourselves.
fn enable_wal(conn: &Connection) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(())) {
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == ErrorCode::DatabaseBusy && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            other => return Ok(other?),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use engine::{MailboxId, Uid};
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
    fn migrations_run_in_the_order_of_their_numbered_files() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/migrations");
        let mut files: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        files.sort();
        let numbers: Vec<String> = files.iter().map(|name| name[..4].to_owned()).collect();
        let contents: Vec<String> = files
            .iter()
            .map(|name| fs::read_to_string(format!("{dir}/{name}")).unwrap())
            .collect();
        let expected: Vec<String> = (1..=MIGRATIONS.len()).map(|n| format!("{n:04}")).collect();
        let migrations: Vec<String> = MIGRATIONS.iter().map(|sql| sql.to_string()).collect();
        assert_eq!((numbers, contents), (expected, migrations));
    }

    #[test]
    fn profile_at_any_earlier_schema_version_upgrades_with_its_messages() {
        for applied in 1..MIGRATIONS.len() {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("mail.db");
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!("PRAGMA key = \"x'{}'\";", test_key().hex()))
                .unwrap();
            for sql in &MIGRATIONS[..applied] {
                conn.execute_batch(sql).unwrap();
            }
            conn.pragma_update(None, "user_version", applied).unwrap();
            conn.execute_batch(
                "INSERT INTO accounts (id, host, port, tls, username) VALUES (1, 'h', 993, 'implicit', 'u');
                 INSERT INTO mailboxes (id, account_id, name) VALUES (1, 1, 'INBOX');
                 INSERT INTO messages (id, account_id, sender, recipients, cc, refs) VALUES (1, 1, '', '', '', '');
                 INSERT INTO mailbox_messages (message_id, mailbox_id, uid, flags, keywords)
                     VALUES (1, 1, 7, 0, '');",
            )
            .unwrap();
            drop(conn);
            let store = Store::open(&path, &test_key()).unwrap();
            let uids = store.uids(MailboxId(1)).unwrap();
            assert_eq!(uids, [Uid::new(7).unwrap()], "from version {applied}");
        }
    }

    /// A store from before contacts were ranked, holding `sql`'s rows, opened and upgraded.
    fn upgraded_from_before_contact_ranking(dir: &TempDir, sql: &str) -> Store {
        let path = dir.path().join("mail.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!("PRAGMA key = \"x'{}'\";", test_key().hex()))
            .unwrap();
        for sql in &MIGRATIONS[..CONTACTS_BACKFILLED - 1] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", CONTACTS_BACKFILLED - 1)
            .unwrap();
        conn.execute_batch(
            "INSERT INTO accounts (id, host, port, tls, username) VALUES (1, 'h', 993, 'implicit', 'u');
             INSERT INTO mailboxes (id, account_id, name, role) VALUES (1, 1, 'INBOX', 'inbox');",
        )
        .unwrap();
        conn.execute_batch(sql).unwrap();
        drop(conn);
        drop(Store::open(&path, &test_key()).unwrap());
        Store::open(&path, &test_key()).unwrap()
    }

    fn suggested(store: &Store, prefix: &str) -> Vec<(Option<String>, String)> {
        let found = store.suggest(prefix, 5).unwrap();
        found
            .into_iter()
            .map(|address| (address.name, address.email))
            .collect()
    }

    #[test]
    fn a_store_from_before_contact_counting_counts_its_messages_on_upgrade() {
        let dir = TempDir::new().unwrap();
        let store = upgraded_from_before_contact_ranking(
            &dir,
            "INSERT INTO messages (id, account_id, sender, recipients, cc, refs, date, message_id)
                 VALUES (1, 1, 'Sam\u{1f}sam@example.com', '', '', '', 10, 'm@example.com');
             INSERT INTO mailbox_messages (message_id, mailbox_id, uid, flags, keywords)
                 VALUES (1, 1, 7, 0, '');",
        );
        let counted: u32 = store
            .conn
            .query_row("SELECT received_count FROM contacts", [], |row| row.get(0))
            .unwrap();
        assert_eq!((store.suggest("sam", 5).unwrap().len(), counted), (1, 1));
    }

    #[test]
    fn a_contact_seen_in_the_future_before_the_upgrade_takes_the_name_of_later_mail() {
        let dir = TempDir::new().unwrap();
        let mut store = upgraded_from_before_contact_ranking(
            &dir,
            "INSERT INTO contacts (address, name, words, last_seen, sent_count, received_count)
                 VALUES ('sam@example.com', 'Spoofed', ' spoofed sam@example.com', 4102444800, 0, 1);",
        );
        let real = engine::Address {
            name: Some("Sam Real".into()),
            email: "sam@example.com".into(),
        };
        store
            .record_sent("m@example.com", &[real], std::time::SystemTime::now())
            .unwrap();
        assert_eq!(
            suggested(&store, "sam"),
            [(Some("Sam Real".into()), "sam@example.com".into())]
        );
    }

    #[test]
    fn a_contact_only_received_from_before_the_upgrade_is_hidden_by_its_next_list_mail() {
        let dir = TempDir::new().unwrap();
        let mut store = upgraded_from_before_contact_ranking(
            &dir,
            "INSERT INTO contacts (address, name, words, last_seen, sent_count, received_count) VALUES
                 ('rust-users@lists.example.org', NULL, ' rust-users@lists.example.org', 10, 0, 3),
                 ('rusty@example.org', NULL, ' rusty@example.org', 10, 0, 3);",
        );
        let before = suggested(&store, "rust").len();
        let list_mail = engine::MessageSummary {
            uid: Uid::new(8).unwrap(),
            flags: engine::Flags::default(),
            envelope: engine::Envelope {
                from: vec![engine::Address {
                    name: None,
                    email: "rust-users@lists.example.org".into(),
                }],
                message_id: Some("list@example.org".into()),
                bulk: true,
                ..engine::Envelope::default()
            },
            modseq: None,
        };
        store.add_messages(MailboxId(1), &[list_mail]).unwrap();
        assert_eq!(
            (before, suggested(&store, "rust")),
            (2, vec![(None, "rusty@example.org".into())])
        );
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
            "contacts",
            "counted_messages",
            "drafts",
            "forgotten_contacts",
            "identities",
            "mailbox_messages",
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

    #[test]
    fn every_foreign_key_is_indexed() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("mail.db"), &test_key()).unwrap();
        let mut stmt = store
            .conn
            .prepare(
                "SELECT t.name, f.\"from\" FROM sqlite_master t, pragma_foreign_key_list(t.name) f
                 WHERE t.type = 'table'
                 AND NOT EXISTS (SELECT 1 FROM pragma_index_list(t.name) i,
                     pragma_index_info(i.name) c WHERE c.seqno = 0 AND c.name = f.\"from\")
                 AND NOT EXISTS (SELECT 1 FROM pragma_table_info(t.name) p
                     WHERE p.pk = 1 AND p.type = 'INTEGER' AND p.name = f.\"from\")",
            )
            .unwrap();
        let unindexed: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(unindexed.is_empty(), "{unindexed:?}");
    }
}
