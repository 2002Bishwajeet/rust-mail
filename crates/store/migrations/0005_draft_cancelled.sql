-- Drafts the user cancelled, kept so a save still in flight can tell its draft is gone rather
-- than guess from the queue. Draft ids are never reused, so the rows stay.
CREATE TABLE draft_cancelled (
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    draft INTEGER NOT NULL,
    PRIMARY KEY (account_id, draft)
);
