-- FreshRSS import -----------------------------------------------------------------

-- Entries brought in from an export rather than fetched. A later fetch that
-- does not find an entry by its id adopts an imported entry with the same
-- link (FreshRSS may have keyed it differently), keeping its reading state.
ALTER TABLE entries ADD COLUMN imported INTEGER NOT NULL DEFAULT 0
    CHECK (imported IN (0, 1));
CREATE INDEX entries_imported_url ON entries(feed_id, url) WHERE imported = 1;

-- Background imports started from the Feeds page.
CREATE TABLE import_jobs (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    -- 'running', 'done' or 'failed'.
    status TEXT NOT NULL CHECK (status IN ('running', 'done', 'failed')),
    -- Progress and summary counters (JSON object).
    counters_json TEXT NOT NULL DEFAULT '{}',
    -- Problems worth showing (JSON array of strings).
    notes_json TEXT NOT NULL DEFAULT '[]',
    error TEXT,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    finished_at INTEGER
);
CREATE INDEX import_jobs_user ON import_jobs(user_id, id);
