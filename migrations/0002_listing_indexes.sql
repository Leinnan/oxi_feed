-- Listing indexes ------------------------------------------------------------
--
-- Entry lists are ordered by publication time and paged by keyset. With the
-- order column on `entries` only, every page scanned all of a user's state
-- rows and sorted them. A copy of `published_at` on `entry_states` (never
-- changes once stored) lets each list walk an index in order instead.

ALTER TABLE entry_states ADD COLUMN published_at INTEGER NOT NULL DEFAULT 0;

UPDATE entry_states
SET published_at = (SELECT e.published_at FROM entries e WHERE e.id = entry_states.entry_id);

DROP INDEX entry_states_unread;
DROP INDEX entry_states_starred;

-- All articles, unread or read only.
CREATE INDEX entry_states_user_read_time
    ON entry_states(user_id, is_read, published_at, entry_id);
-- All articles, read and unread.
CREATE INDEX entry_states_user_time
    ON entry_states(user_id, published_at, entry_id);
-- One feed (and categories, feed by feed); also unread counts per feed.
CREATE INDEX entry_states_user_feed_read_time
    ON entry_states(user_id, feed_id, is_read, published_at, entry_id);
-- Starred.
CREATE INDEX entry_states_user_starred_time
    ON entry_states(user_id, published_at, entry_id) WHERE is_starred = 1;

-- Category listings select the category's feeds; deleting a category nulls
-- its subscriptions.
CREATE INDEX subscriptions_category ON subscriptions(category_id);

-- Search index maintenance -----------------------------------------------------
--
-- A per-row insert trigger makes FTS5 flush a new segment for every stored
-- entry (each statement inside the transaction is a savepoint), and the
-- automatic merges of those segments grow with the index. Entries are now
-- indexed in bulk by `store_entries`, once per refresh.
DROP TRIGGER entries_fts_insert;
