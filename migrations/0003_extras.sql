-- Reading preferences ----------------------------------------------------------

-- Entries scrolled past in the list are marked read (FreshRSS option).
ALTER TABLE users ADD COLUMN mark_read_on_scroll INTEGER NOT NULL DEFAULT 0
    CHECK (mark_read_on_scroll IN (0, 1));

-- Favicons -----------------------------------------------------------------------

-- One small image per feed, fetched from the site and served by the app so
-- the reader never loads third-party icons directly.
CREATE TABLE feed_icons (
    feed_id INTEGER PRIMARY KEY REFERENCES feeds(id) ON DELETE CASCADE,
    content_type TEXT NOT NULL,
    data BLOB NOT NULL,
    fetched_at INTEGER NOT NULL
);
-- Last icon attempt (success or not), so failing sites are retried weekly.
ALTER TABLE feeds ADD COLUMN icon_checked_at INTEGER;

-- Full articles ------------------------------------------------------------------

-- Subscribers who prefer the full article over the feed's excerpt.
ALTER TABLE subscriptions ADD COLUMN full_content INTEGER NOT NULL DEFAULT 0
    CHECK (full_content IN (0, 1));

-- Readable content extracted from an entry's web page (shared, like entries).
CREATE TABLE entry_extracts (
    entry_id INTEGER PRIMARY KEY REFERENCES entries(id) ON DELETE CASCADE,
    -- Sanitized HTML; empty when extraction failed.
    content_html TEXT NOT NULL DEFAULT '',
    error TEXT,
    fetched_at INTEGER NOT NULL
);

-- Filter rules -------------------------------------------------------------------

-- Per-user actions applied to new entries whose text contains a phrase.
CREATE TABLE filter_rules (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    -- Scope: one feed, one category, or every subscription when both are NULL.
    feed_id INTEGER REFERENCES feeds(id) ON DELETE CASCADE,
    category_id INTEGER REFERENCES categories(id) ON DELETE CASCADE,
    field TEXT NOT NULL CHECK (field IN ('any', 'title', 'author', 'content')),
    -- Case-insensitive phrase.
    pattern TEXT NOT NULL,
    action TEXT NOT NULL CHECK (action IN ('mark_read', 'star')),
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE INDEX filter_rules_user ON filter_rules(user_id);

-- Entry labels (Google Reader user labels) ---------------------------------------

CREATE TABLE tags (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    UNIQUE (user_id, name)
);

CREATE TABLE entry_tags (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    entry_id INTEGER NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
    tag_id INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY (user_id, tag_id, entry_id)
) WITHOUT ROWID;
CREATE INDEX entry_tags_entry ON entry_tags(entry_id);

-- WebSub -------------------------------------------------------------------------

-- Hub and topic advertised by the feed (rel="hub" / rel="self").
ALTER TABLE feeds ADD COLUMN websub_hub TEXT;
ALTER TABLE feeds ADD COLUMN websub_topic TEXT;
-- Random per-feed secret: part of the callback path and the HMAC key the hub
-- signs deliveries with.
ALTER TABLE feeds ADD COLUMN websub_secret TEXT;
-- 'pending' (subscription requested), 'active' (verified), 'failed'.
ALTER TABLE feeds ADD COLUMN websub_state TEXT;
ALTER TABLE feeds ADD COLUMN websub_lease_until INTEGER;
-- Last (un)subscription request sent to the hub.
ALTER TABLE feeds ADD COLUMN websub_requested_at INTEGER;
ALTER TABLE feeds ADD COLUMN websub_last_push_at INTEGER;

-- The extraction worker looks for recently stored entries.
CREATE INDEX entries_fetched ON entries(fetched_at);
