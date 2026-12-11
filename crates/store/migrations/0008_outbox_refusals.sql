-- How often the server turned a queued action away for now, and when to try it again (#100).
ALTER TABLE outbox ADD COLUMN deferrals INTEGER NOT NULL DEFAULT 0;
ALTER TABLE outbox ADD COLUMN retry_at INTEGER;
-- Why the server refused a draft save, kept so the draft isn't lost; NULL while it is queued.
ALTER TABLE outbox ADD COLUMN failed TEXT;
-- For a move, each UID it took with the stored message there, as "uid:message" pairs, so a
-- refused move can put the messages back.
ALTER TABLE outbox ADD COLUMN moved TEXT;
