-- Instance ------------------------------------------------------------------

-- Server-generated secrets and markers, e.g. the key deriving Google Reader
-- write tokens.
CREATE TABLE instance_settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- Accounts ------------------------------------------------------------------

CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    username TEXT NOT NULL UNIQUE COLLATE NOCASE,
    display_name TEXT NOT NULL,
    password_hash TEXT NOT NULL,
    is_admin INTEGER NOT NULL DEFAULT 0 CHECK (is_admin IN (0, 1)),
    is_active INTEGER NOT NULL DEFAULT 1 CHECK (is_active IN (0, 1)),
    -- Display preferences, edited on /settings.
    mark_read_on_open INTEGER NOT NULL DEFAULT 1 CHECK (mark_read_on_open IN (0, 1)),
    unread_only INTEGER NOT NULL DEFAULT 1 CHECK (unread_only IN (0, 1)),
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
);

-- Serializes the first-user bootstrap so two racing requests cannot both
-- create an administrator.
CREATE TABLE bootstrap_lock (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    touched_at INTEGER NOT NULL
);

CREATE TABLE sessions (
    token_hash TEXT PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    csrf_token TEXT NOT NULL,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    expires_at INTEGER NOT NULL
);
CREATE INDEX sessions_user ON sessions(user_id);

CREATE TABLE login_throttle (
    identity_hash TEXT PRIMARY KEY,
    failures INTEGER NOT NULL,
    locked_until INTEGER,
    updated_at INTEGER NOT NULL
);

-- Separate password for Google Reader API clients (FreshRSS "API password"),
-- so the web password never has to be typed into a third-party app.
CREATE TABLE api_passwords (
    user_id INTEGER PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    password_hash TEXT NOT NULL,
    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
);

-- Tokens issued by ClientLogin; only the SHA-256 is stored.
CREATE TABLE api_tokens (
    token_hash TEXT PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    last_used_at INTEGER
);
CREATE INDEX api_tokens_user ON api_tokens(user_id);

CREATE TABLE audit_log (
    id INTEGER PRIMARY KEY,
    actor_user_id INTEGER REFERENCES users(id) ON DELETE SET NULL,
    action TEXT NOT NULL,
    target TEXT,
    details_json TEXT NOT NULL DEFAULT '{}',
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
);

-- Feeds and entries (shared across users) -----------------------------------

CREATE TABLE feeds (
    id INTEGER PRIMARY KEY,
    url TEXT NOT NULL UNIQUE,
    site_url TEXT,
    title TEXT NOT NULL DEFAULT '',
    description TEXT NOT NULL DEFAULT '',
    icon_url TEXT,
    etag TEXT,
    last_modified TEXT,
    last_fetched_at INTEGER,
    last_success_at INTEGER,
    next_fetch_at INTEGER NOT NULL DEFAULT 0,
    locked_at INTEGER,
    error_count INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE INDEX feeds_due ON feeds(next_fetch_at);

CREATE TABLE entries (
    id INTEGER PRIMARY KEY,
    feed_id INTEGER NOT NULL REFERENCES feeds(id) ON DELETE CASCADE,
    guid_hash TEXT NOT NULL,
    guid TEXT NOT NULL,
    url TEXT,
    title TEXT NOT NULL DEFAULT '',
    author TEXT NOT NULL DEFAULT '',
    -- Sanitized HTML; the only column templates render unescaped.
    content_html TEXT NOT NULL DEFAULT '',
    -- Plain-text excerpt for lists and search.
    summary TEXT NOT NULL DEFAULT '',
    content_hash TEXT NOT NULL,
    published_at INTEGER NOT NULL,
    updated_at INTEGER,
    fetched_at INTEGER NOT NULL DEFAULT (unixepoch()),
    -- Last fetch whose document still listed the entry; retention never
    -- purges entries the feed still serves, or they would come back as new.
    last_seen_at INTEGER NOT NULL DEFAULT (unixepoch()),
    UNIQUE (feed_id, guid_hash)
);
CREATE INDEX entries_feed_published ON entries(feed_id, published_at DESC);
CREATE INDEX entries_published ON entries(published_at DESC, id DESC);

CREATE VIRTUAL TABLE entries_fts USING fts5(
    title,
    author,
    summary,
    content = 'entries',
    content_rowid = 'id',
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TRIGGER entries_fts_insert AFTER INSERT ON entries BEGIN
    INSERT INTO entries_fts(rowid, title, author, summary)
    VALUES (new.id, new.title, new.author, new.summary);
END;

CREATE TRIGGER entries_fts_delete AFTER DELETE ON entries BEGIN
    INSERT INTO entries_fts(entries_fts, rowid, title, author, summary)
    VALUES ('delete', old.id, old.title, old.author, old.summary);
END;

CREATE TRIGGER entries_fts_update AFTER UPDATE OF title, author, summary ON entries BEGIN
    INSERT INTO entries_fts(entries_fts, rowid, title, author, summary)
    VALUES ('delete', old.id, old.title, old.author, old.summary);
    INSERT INTO entries_fts(rowid, title, author, summary)
    VALUES (new.id, new.title, new.author, new.summary);
END;

-- Per-user organisation and state -------------------------------------------

CREATE TABLE categories (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    position INTEGER NOT NULL DEFAULT 0,
    UNIQUE (user_id, name)
);

CREATE TABLE subscriptions (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    feed_id INTEGER NOT NULL REFERENCES feeds(id) ON DELETE CASCADE,
    category_id INTEGER REFERENCES categories(id) ON DELETE SET NULL,
    custom_title TEXT,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    UNIQUE (user_id, feed_id)
);
CREATE INDEX subscriptions_feed ON subscriptions(feed_id);

-- One row per (subscriber, entry), written when the entry is stored. Keeps
-- unread counts and stream filters plain indexed lookups.
CREATE TABLE entry_states (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    entry_id INTEGER NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
    feed_id INTEGER NOT NULL REFERENCES feeds(id) ON DELETE CASCADE,
    is_read INTEGER NOT NULL DEFAULT 0 CHECK (is_read IN (0, 1)),
    is_starred INTEGER NOT NULL DEFAULT 0 CHECK (is_starred IN (0, 1)),
    read_at INTEGER,
    starred_at INTEGER,
    PRIMARY KEY (user_id, entry_id)
) WITHOUT ROWID;
CREATE INDEX entry_states_unread ON entry_states(user_id, is_read, feed_id);
CREATE INDEX entry_states_starred ON entry_states(user_id, is_starred);
CREATE INDEX entry_states_entry ON entry_states(entry_id);
