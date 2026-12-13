-- When the retention job cleared the message's text (`body` = '') and its template's
-- parameters. NULL: the text is all there. Only `messages` is altered; a nullable column
-- rewrites nothing.
ALTER TABLE messages ADD COLUMN redacted_at timestamptz;
