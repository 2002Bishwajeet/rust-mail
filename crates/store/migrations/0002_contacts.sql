-- address and words are lower-cased by the application: SQLite's lower() only folds ASCII.
CREATE TABLE contacts (
    address TEXT PRIMARY KEY,
    name TEXT,
    words TEXT NOT NULL,
    last_seen INTEGER NOT NULL,
    sent_count INTEGER NOT NULL DEFAULT 0,
    received_count INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;

-- Messages already counted in contacts, so a resync or a second copy never counts twice. Keys are
-- 16-byte hashes and the table is append-only: rows outlive the messages they stand for.
CREATE TABLE counted_messages (key BLOB PRIMARY KEY) WITHOUT ROWID;

-- Covers suggest() so it reads contacts in rank order, stops at its limit and never visits the table.
CREATE INDEX contacts_rank ON contacts (sent_count DESC, last_seen DESC, received_count DESC, address, name, words);
