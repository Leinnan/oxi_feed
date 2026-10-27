-- Unread counts per feed (sidebar, every page and entry open; Google Reader
-- unread-count): a partial index over unread states only, so counting walks
-- the unread rows instead of every state of the user.
CREATE INDEX entry_states_unread_feed ON entry_states(user_id, feed_id) WHERE is_read = 0;

-- Digest of the last fetched document: an identical body (servers without
-- ETag/Last-Modified) is not parsed again.
ALTER TABLE feeds ADD COLUMN body_hash TEXT;
-- When the full document was last stored: every entry it listed has
-- `last_seen_at >= listed_at`, which unchanged fetches (304 or identical
-- body) re-stamp so retention keeps entries the feed still lists.
ALTER TABLE feeds ADD COLUMN listed_at INTEGER;
