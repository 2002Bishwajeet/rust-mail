CREATE TABLE accounts (
    id INTEGER PRIMARY KEY,
    host TEXT NOT NULL,
    port INTEGER NOT NULL,
    tls TEXT NOT NULL,
    username TEXT NOT NULL
);

CREATE TABLE identities (
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    name TEXT,
    email TEXT NOT NULL,
    reply_to_name TEXT,
    reply_to_email TEXT,
    signature TEXT NOT NULL,
    is_default INTEGER NOT NULL,
    PRIMARY KEY (account_id, position)
);

CREATE TABLE mailboxes (
    id INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    delimiter TEXT,
    role TEXT,
    uid_validity INTEGER,
    uid_next INTEGER,
    message_count INTEGER,
    highest_modseq INTEGER,
    UNIQUE (account_id, name)
);

CREATE TABLE messages (
    id INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    mailbox_id INTEGER NOT NULL REFERENCES mailboxes (id) ON DELETE CASCADE,
    uid INTEGER NOT NULL,
    modseq INTEGER,
    flags INTEGER NOT NULL,
    keywords TEXT NOT NULL,
    sender TEXT NOT NULL,
    recipients TEXT NOT NULL,
    cc TEXT NOT NULL,
    subject TEXT,
    date INTEGER,
    message_id TEXT,
    in_reply_to TEXT,
    refs TEXT NOT NULL,
    thread_subject TEXT NOT NULL DEFAULT '',
    thread_id INTEGER NOT NULL DEFAULT 0,
    body_fetched INTEGER NOT NULL DEFAULT 0,
    UNIQUE (mailbox_id, uid)
);
CREATE INDEX messages_by_message_id ON messages (account_id, message_id);
CREATE INDEX messages_by_thread_subject ON messages (account_id, thread_subject);
CREATE INDEX messages_by_thread ON messages (thread_id);

-- Every In-Reply-To and References id, so a parent arriving after its replies finds them.
CREATE TABLE message_refs (
    message_id INTEGER NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    ref TEXT NOT NULL
);
CREATE INDEX message_refs_by_ref ON message_refs (ref);

-- The raw RFC 5322 message, deflate-compressed (RFC 1951).
CREATE TABLE bodies (
    message_id INTEGER PRIMARY KEY REFERENCES messages (id) ON DELETE CASCADE,
    raw BLOB NOT NULL
);

CREATE TABLE attachments (
    id INTEGER PRIMARY KEY,
    message_id INTEGER NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    part TEXT NOT NULL,
    filename TEXT,
    mime_type TEXT NOT NULL,
    size INTEGER NOT NULL
);

CREATE TABLE outbox (
    id INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    action TEXT NOT NULL,
    payload BLOB NOT NULL,
    created_at INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    last_error TEXT
);

CREATE TABLE agent_log (
    id INTEGER PRIMARY KEY,
    at INTEGER NOT NULL,
    tool TEXT NOT NULL,
    arguments TEXT NOT NULL,
    outcome TEXT NOT NULL
);

-- Contentless: the index keeps no copy of the text, and rowid is messages.id.
CREATE VIRTUAL TABLE search USING fts5 (
    sender, recipients, subject, body,
    content = '', contentless_delete = 1, prefix = '2 3',
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TRIGGER messages_unindex AFTER DELETE ON messages BEGIN
    DELETE FROM search WHERE rowid = old.id;
END;
