-- Actions waiting for the server, oldest first, in server terms: a mailbox name and UIDs under
-- its UIDVALIDITY, since the local rows they were taken on may be gone by the time they replay.
DROP TABLE outbox;
CREATE TABLE outbox (
    id INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    action TEXT NOT NULL,
    mailbox TEXT,
    uid_validity INTEGER,
    uids TEXT,
    mode TEXT,
    flags INTEGER,
    keywords TEXT,
    target TEXT,
    message BLOB
);
CREATE INDEX outbox_by_account ON outbox (account_id);
