-- Drafts being written (#20), saved every few seconds so that neither closing the compose pane
-- nor quitting loses one. Attachments are file paths, read when the draft is sent. `id` also
-- names the draft's saves to the server (outbox.draft).
CREATE TABLE drafts (
    id INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    answers_message INTEGER,
    answer TEXT,
    sender TEXT NOT NULL,
    recipients TEXT NOT NULL,
    cc TEXT NOT NULL,
    bcc TEXT NOT NULL,
    subject TEXT NOT NULL,
    body TEXT NOT NULL,
    quoted TEXT NOT NULL,
    in_reply_to TEXT,
    refs TEXT NOT NULL,
    attachments TEXT NOT NULL,
    sending INTEGER NOT NULL DEFAULT 0,
    saved_at INTEGER NOT NULL
);
CREATE INDEX drafts_by_account ON drafts (account_id);

-- Senders seen only in mailing-list, bulk or no-reply mail, suggested once the user sends to them.
-- NULL: not known, for contacts counted before List-Id was looked at; the next mail from them
-- decides.
ALTER TABLE contacts ADD COLUMN bulk INTEGER;
-- How often and how lately a contact was seen, as one number that orders them whatever the time
-- now (store/src/contacts.rs, `rank`). The store fills it in for the contacts already here.
ALTER TABLE contacts ADD COLUMN rank REAL NOT NULL DEFAULT 0;
DROP INDEX contacts_rank;
CREATE INDEX contacts_rank ON contacts (sent_count > 0 DESC, rank DESC, address, name, words, bulk, sent_count);

-- Addresses the user removed from suggestions: synced mail doesn't add them back, sending to
-- them does.
CREATE TABLE forgotten_contacts (address TEXT PRIMARY KEY) WITHOUT ROWID;
