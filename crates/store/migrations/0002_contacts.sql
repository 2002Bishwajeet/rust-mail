CREATE TABLE contacts (
    address TEXT PRIMARY KEY,
    name TEXT,
    words TEXT NOT NULL,
    last_seen INTEGER NOT NULL,
    sent_count INTEGER NOT NULL DEFAULT 0,
    received_count INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;

CREATE TABLE counted_messages (key BLOB PRIMARY KEY) WITHOUT ROWID;

CREATE INDEX contacts_rank ON contacts (sent_count DESC, last_seen DESC, received_count DESC, address, name, words);
