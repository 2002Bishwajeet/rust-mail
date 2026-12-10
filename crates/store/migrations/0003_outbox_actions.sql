-- Actions waiting for the server, oldest first, in server terms: a mailbox name and UIDs under
-- its UIDVALIDITY, since the local rows they were taken on may be gone by the time they replay.
DROP TABLE outbox;
CREATE TABLE outbox (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    action TEXT NOT NULL,
    mailbox TEXT,
    uid_validity INTEGER,
    uids TEXT,
    mode TEXT,
    flags INTEGER,
    keywords TEXT,
    target TEXT,
    draft INTEGER,
    message BLOB
);
CREATE INDEX outbox_by_account ON outbox (account_id);

-- The versions of each draft that saves through the outbox left on the server, so that the next
-- save of the draft deletes them.
CREATE TABLE draft_versions (
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    draft INTEGER NOT NULL,
    uid_validity INTEGER NOT NULL,
    uid INTEGER NOT NULL,
    PRIMARY KEY (account_id, draft, uid_validity, uid)
);

-- A copy with no UID is one a queued move put in its mailbox ahead of the server, so the message
-- keeps its body and search entry; the mailbox's sync replaces it with the copy the server has.
CREATE TABLE mailbox_messages_new (
    message_id INTEGER NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    mailbox_id INTEGER NOT NULL REFERENCES mailboxes (id) ON DELETE CASCADE,
    uid INTEGER,
    modseq INTEGER,
    flags INTEGER NOT NULL,
    keywords TEXT NOT NULL,
    UNIQUE (mailbox_id, uid)
);
INSERT INTO mailbox_messages_new (rowid, message_id, mailbox_id, uid, modseq, flags, keywords)
    SELECT rowid, message_id, mailbox_id, uid, modseq, flags, keywords FROM mailbox_messages;
DROP TABLE mailbox_messages;
ALTER TABLE mailbox_messages_new RENAME TO mailbox_messages;
CREATE INDEX mailbox_messages_by_message ON mailbox_messages (message_id);
