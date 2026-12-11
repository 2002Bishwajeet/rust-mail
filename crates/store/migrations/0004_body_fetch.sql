-- 0 when the body is the message without its attachments, as fetched by its MIME structure; the
-- raw message replaces it once fetched whole.
ALTER TABLE bodies ADD COLUMN complete INTEGER NOT NULL DEFAULT 1;

-- Failed background fetches of the body, and the Unix time before which none is tried again.
ALTER TABLE messages ADD COLUMN body_failures INTEGER NOT NULL DEFAULT 0;
ALTER TABLE messages ADD COLUMN body_retry_at INTEGER;
