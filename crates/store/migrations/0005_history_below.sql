-- The UID below which a mailbox still holds history sync has to store: the mail that was there
-- when sync first saw the mailbox under its UIDVALIDITY. NULL once all of it is stored (#83).
ALTER TABLE mailboxes ADD COLUMN history_below INTEGER;
