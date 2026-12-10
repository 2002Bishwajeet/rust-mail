-- address and words are lower-cased by the application: SQLite's lower() only folds ASCII.
CREATE TABLE contacts (
    address TEXT PRIMARY KEY,
    name TEXT,
    words TEXT NOT NULL,
    last_seen INTEGER NOT NULL,
    sent_count INTEGER NOT NULL DEFAULT 0,
    received_count INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;

-- Messages already counted in contacts, so a resync or a second copy never counts twice.
CREATE TABLE counted_messages (key TEXT PRIMARY KEY) WITHOUT ROWID;
