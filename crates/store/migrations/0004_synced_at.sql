-- When each mailbox was last in step with the server, in seconds since the Unix epoch: how fresh
-- the stored copy is.
ALTER TABLE mailboxes ADD COLUMN synced_at INTEGER;
