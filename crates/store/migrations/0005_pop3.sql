-- POP3 accounts (SPEC §3.2a) download into a local Inbox, and all their mailboxes are local.
ALTER TABLE accounts ADD COLUMN protocol TEXT NOT NULL DEFAULT 'imap';
-- Days after its download at which a message is deleted from the POP3 server; NULL leaves it.
ALTER TABLE accounts ADD COLUMN pop3_delete_after_days INTEGER;

-- The messages a POP3 account downloaded that the server still listed at the last poll, by
-- unique-id (RFC 1939 §7 UIDL) and the size it was listed with, so nothing downloads twice.
CREATE TABLE pop3_downloads (
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    uidl TEXT NOT NULL,
    size INTEGER NOT NULL,
    downloaded_at INTEGER NOT NULL,
    PRIMARY KEY (account_id, uidl)
) WITHOUT ROWID;

-- A POP3 account keeps each message it stores locally, even when two share a Message-ID.
DROP INDEX messages_by_message_id;
CREATE INDEX messages_by_message_id ON messages (account_id, message_id);
