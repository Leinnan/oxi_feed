//! Persisting parsed entries and fanning new ones out to subscribers.

use std::collections::{HashMap, HashSet};

use sqlx::{SqliteConnection, SqlitePool};

use super::parse::ParsedEntry;
use crate::AppResult;

/// Hex digest used to index entry GUIDs (GUIDs can be arbitrarily long).
fn guid_hash(guid: &str) -> String {
    blake3::hash(guid.as_bytes()).to_hex()[..32].to_owned()
}

/// Digest of the user-visible parts of an entry, to detect edits.
fn content_hash(entry: &ParsedEntry) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in [
        entry.title.as_str(),
        entry.url.as_deref().unwrap_or_default(),
        entry.author.as_str(),
        entry.content_html.as_str(),
    ] {
        hasher.update(part.as_bytes());
        hasher.update(&[0]);
    }
    hasher.finalize().to_hex()[..32].to_owned()
}

/// Upserts `entries` of `feed_id` in one write transaction and returns how
/// many were new. See [`store_entries_in`].
///
/// # Errors
///
/// Returns a database error when the transaction fails.
pub async fn store_entries(
    db: &SqlitePool,
    feed_id: i64,
    entries: &[ParsedEntry],
    now: i64,
) -> AppResult<usize> {
    let mut tx = crate::db::write_tx(db).await?;
    let new = store_entries_in(&mut tx, feed_id, entries, now).await?;
    tx.commit().await?;
    Ok(new)
}

/// Upserts `entries` of `feed_id` on `conn` (inside the caller's write
/// transaction) and returns how many were new. New entries get an unread
/// state row for every subscriber; edited entries are updated in place
/// without touching read state; every entry still listed is stamped
/// `last_seen_at` in bulk.
///
/// # Errors
///
/// Returns a database error when a statement fails.
pub async fn store_entries_in(
    conn: &mut SqliteConnection,
    feed_id: i64,
    entries: &[ParsedEntry],
    now: i64,
) -> AppResult<usize> {
    // A document may repeat an id; the first occurrence wins.
    let mut seen = HashSet::new();
    let entries: Vec<(String, &ParsedEntry)> = entries
        .iter()
        .map(|entry| (guid_hash(&entry.guid), entry))
        .filter(|(hash, _)| seen.insert(hash.clone()))
        .collect();

    let mut existing = existing_entries(conn, feed_id, &entries).await?;
    adopt_imported(conn, feed_id, &entries, &mut existing).await?;
    let mut unchanged = Vec::new();
    let mut inserted = Vec::new();
    for (guid_hash, entry) in &entries {
        let content_hash = content_hash(entry);
        match existing.get(guid_hash) {
            Some((id, stored_hash)) if *stored_hash == content_hash => unchanged.push(*id),
            Some((id, _)) => {
                sqlx::query(
                    "UPDATE entries SET url = ?, title = ?, author = ?, content_html = ?,
                       summary = ?, content_hash = ?, updated_at = ?, last_seen_at = ?
                     WHERE id = ?",
                )
                .bind(&entry.url)
                .bind(&entry.title)
                .bind(&entry.author)
                .bind(&entry.content_html)
                .bind(&entry.summary)
                .bind(&content_hash)
                .bind(entry.updated_at.unwrap_or(now))
                .bind(now)
                .bind(id)
                .execute(&mut *conn)
                .await?;
            }
            None => {
                let id: i64 = sqlx::query_scalar(
                    "INSERT INTO entries (feed_id, guid_hash, guid, url, title, author,
                       content_html, summary, content_hash, published_at, updated_at,
                       fetched_at, last_seen_at)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
                )
                .bind(feed_id)
                .bind(guid_hash)
                .bind(&entry.guid)
                .bind(&entry.url)
                .bind(&entry.title)
                .bind(&entry.author)
                .bind(&entry.content_html)
                .bind(&entry.summary)
                .bind(&content_hash)
                .bind(entry.published_at)
                .bind(entry.updated_at)
                .bind(now)
                .bind(now)
                .fetch_one(&mut *conn)
                .await?;
                sqlx::query(
                    "INSERT OR IGNORE INTO entry_states (user_id, entry_id, feed_id, published_at)
                     SELECT user_id, ?, feed_id, ? FROM subscriptions WHERE feed_id = ?",
                )
                .bind(id)
                .bind(entry.published_at)
                .bind(feed_id)
                .execute(&mut *conn)
                .await?;
                inserted.push((id, *entry));
            }
        }
    }

    let new_ids: Vec<i64> = inserted.iter().map(|(id, _)| *id).collect();
    index_and_stamp(conn, &new_ids, &unchanged, now).await?;
    crate::filters::apply_to_new(conn, feed_id, &inserted, now).await?;
    Ok(inserted.len())
}

/// Entries imported from FreshRSS may be keyed by an id that differs from
/// the one the feed itself serves. A fetched entry whose id is unknown but
/// whose link matches an imported entry of the same feed takes that entry
/// over (re-keyed, no longer marked imported), so its reading state stays.
/// Imported entries found by id stop being marked imported too.
async fn adopt_imported(
    conn: &mut SqliteConnection,
    feed_id: i64,
    entries: &[(String, &ParsedEntry)],
    existing: &mut HashMap<String, (i64, String)>,
) -> AppResult<()> {
    let known: Vec<i64> = existing.values().map(|(id, _)| *id).collect();
    if !known.is_empty() {
        sqlx::query(
            "UPDATE entries SET imported = 0
             WHERE imported = 1 AND id IN (SELECT value FROM json_each(?))",
        )
        .bind(crate::db::json_list(&known))
        .execute(&mut *conn)
        .await?;
    }
    let unknown: Vec<(&String, &ParsedEntry, &str)> = entries
        .iter()
        .filter(|(hash, _)| !existing.contains_key(hash))
        .filter_map(|(hash, entry)| entry.url.as_deref().map(|url| (hash, *entry, url)))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let urls: Vec<&str> = unknown.iter().map(|(_, _, url)| *url).collect();
    let mut candidates: HashMap<String, (i64, String)> =
        sqlx::query_as::<_, (String, i64, String)>(
            "SELECT url, id, content_hash FROM entries
         WHERE feed_id = ? AND imported = 1 AND url IN (SELECT value FROM json_each(?))",
        )
        .bind(feed_id)
        .bind(crate::db::json_list(&urls))
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|(url, id, hash)| (url, (id, hash)))
        .collect();
    for (hash, entry, url) in unknown {
        let Some((id, stored_hash)) = candidates.remove(url) else {
            continue;
        };
        sqlx::query("UPDATE entries SET guid_hash = ?, guid = ?, imported = 0 WHERE id = ?")
            .bind(hash)
            .bind(&entry.guid)
            .bind(id)
            .execute(&mut *conn)
            .await?;
        existing.insert(hash.clone(), (id, stored_hash));
    }
    Ok(())
}

/// One entry from an export, with the importing user's state.
#[derive(Debug)]
pub struct ImportedEntry {
    /// The entry, sanitized like a fetched one.
    pub entry: ParsedEntry,
    /// When the exporting reader first stored it (Unix seconds).
    pub fetched_at: i64,
    /// Read state: `Some(true)` read, `Some(false)` unread, `None` unknown.
    pub read: Option<bool>,
    /// Starred by the user.
    pub starred: bool,
    /// The user's labels on the entry.
    pub labels: Vec<String>,
}

/// What [`import_entries`] did.
#[derive(Debug, Default, Clone, Copy)]
pub struct ImportCounts {
    /// Entries stored for the first time.
    pub inserted: usize,
    /// Entries that already existed (by id or link).
    pub matched: usize,
    /// States set to read.
    pub read: usize,
    /// States starred.
    pub starred: usize,
    /// Label assignments.
    pub labelled: usize,
    /// Labels refused for their name.
    pub invalid_labels: usize,
}

/// Stores exported entries of `feed_id` for `user_id` (inside the caller's
/// write transaction). Entries already stored (by id, else by link) are
/// reused; new ones are stored marked as imported. Only the importing user
/// gets state rows: other subscribers of a shared feed are not handed old
/// entries as unread.
///
/// # Errors
///
/// Returns a database error when a statement fails.
pub async fn import_entries(
    conn: &mut SqliteConnection,
    feed_id: i64,
    user_id: i64,
    items: &[ImportedEntry],
    now: i64,
) -> AppResult<ImportCounts> {
    let mut seen = HashSet::new();
    let items: Vec<(String, &ImportedEntry)> = items
        .iter()
        .map(|item| (guid_hash(&item.entry.guid), item))
        .filter(|(hash, _)| seen.insert(hash.clone()))
        .collect();
    let parsed: Vec<(String, &ParsedEntry)> = items
        .iter()
        .map(|(hash, item)| (hash.clone(), &item.entry))
        .collect();
    let existing = existing_entries(conn, feed_id, &parsed).await?;
    // Entries the feed already delivered under another id share the link.
    let urls: Vec<&str> = items
        .iter()
        .filter(|(hash, _)| !existing.contains_key(hash))
        .filter_map(|(_, item)| item.entry.url.as_deref())
        .collect();
    let by_url: HashMap<String, i64> = if urls.is_empty() {
        HashMap::new()
    } else {
        sqlx::query_as::<_, (String, i64)>(
            "SELECT url, min(id) FROM entries
             WHERE feed_id = ? AND url IN (SELECT value FROM json_each(?)) GROUP BY url",
        )
        .bind(feed_id)
        .bind(crate::db::json_list(&urls))
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect()
    };

    let mut counts = ImportCounts::default();
    let mut inserted = Vec::new();
    let mut tags: HashMap<String, i64> = HashMap::new();
    for (hash, item) in &items {
        let entry = &item.entry;
        let known = existing.get(hash).map(|(id, _)| *id).or_else(|| {
            entry
                .url
                .as_deref()
                .and_then(|url| by_url.get(url).copied())
        });
        let entry_id = if let Some(id) = known {
            counts.matched += 1;
            id
        } else {
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO entries (feed_id, guid_hash, guid, url, title, author,
                   content_html, summary, content_hash, published_at, updated_at,
                   fetched_at, last_seen_at, imported)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1) RETURNING id",
            )
            .bind(feed_id)
            .bind(hash)
            .bind(&entry.guid)
            .bind(&entry.url)
            .bind(&entry.title)
            .bind(&entry.author)
            .bind(&entry.content_html)
            .bind(&entry.summary)
            .bind(content_hash(entry))
            .bind(entry.published_at)
            .bind(entry.updated_at)
            .bind(item.fetched_at)
            .bind(now)
            .fetch_one(&mut *conn)
            .await?;
            inserted.push(id);
            counts.inserted += 1;
            id
        };
        upsert_state(conn, user_id, entry_id, item, now).await?;
        if item.read == Some(true) {
            counts.read += 1;
        }
        if item.starred {
            counts.starred += 1;
        }
        attach_labels(
            conn,
            user_id,
            entry_id,
            &item.labels,
            &mut tags,
            &mut counts,
        )
        .await?;
    }
    index_and_stamp(conn, &inserted, &[], now).await?;
    Ok(counts)
}

/// Writes the importing user's state for an entry: the export's read state
/// wins when it has one, a star is never removed.
async fn upsert_state(
    conn: &mut SqliteConnection,
    user_id: i64,
    entry_id: i64,
    item: &ImportedEntry,
    now: i64,
) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO entry_states
           (user_id, entry_id, feed_id, published_at, is_read, read_at, is_starred, starred_at)
         SELECT ?1, e.id, e.feed_id, e.published_at, COALESCE(?2, 0),
                CASE WHEN ?2 = 1 THEN ?4 END, ?3, CASE WHEN ?3 = 1 THEN ?4 END
         FROM entries e WHERE e.id = ?5
         ON CONFLICT(user_id, entry_id) DO UPDATE SET
           is_read = COALESCE(?2, entry_states.is_read),
           read_at = CASE WHEN COALESCE(?2, entry_states.is_read) = 1
                          THEN COALESCE(entry_states.read_at, ?4) END,
           is_starred = max(entry_states.is_starred, ?3),
           starred_at = CASE WHEN max(entry_states.is_starred, ?3) = 1
                             THEN COALESCE(entry_states.starred_at, ?4) END",
    )
    .bind(user_id)
    .bind(item.read)
    .bind(item.starred)
    .bind(now)
    .bind(entry_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Labels an entry for the user, creating labels on first use (`tags`
/// caches their ids for the batch).
async fn attach_labels(
    conn: &mut SqliteConnection,
    user_id: i64,
    entry_id: i64,
    labels: &[String],
    tags: &mut HashMap<String, i64>,
    counts: &mut ImportCounts,
) -> AppResult<()> {
    for label in labels {
        let Ok(name) = crate::reader::tag_name(label) else {
            counts.invalid_labels += 1;
            continue;
        };
        let tag_id = if let Some(id) = tags.get(&name) {
            *id
        } else {
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO tags (user_id, name) VALUES (?, ?)
                 ON CONFLICT(user_id, name) DO UPDATE SET name = excluded.name RETURNING id",
            )
            .bind(user_id)
            .bind(&name)
            .fetch_one(&mut *conn)
            .await?;
            tags.insert(name, id);
            id
        };
        sqlx::query(
            "INSERT OR IGNORE INTO entry_tags (user_id, entry_id, tag_id) VALUES (?, ?, ?)",
        )
        .bind(user_id)
        .bind(entry_id)
        .bind(tag_id)
        .execute(&mut *conn)
        .await?;
        counts.labelled += 1;
    }
    Ok(())
}

/// Stored `(id, content_hash)` of the given entries, keyed by GUID hash.
async fn existing_entries(
    conn: &mut SqliteConnection,
    feed_id: i64,
    entries: &[(String, &ParsedEntry)],
) -> AppResult<HashMap<String, (i64, String)>> {
    let hashes: Vec<&str> = entries.iter().map(|(hash, _)| hash.as_str()).collect();
    let mut existing = HashMap::with_capacity(entries.len());
    for (hash, id, stored) in sqlx::query_as::<_, (String, i64, String)>(
        "SELECT guid_hash, id, content_hash FROM entries
         WHERE feed_id = ? AND guid_hash IN (SELECT value FROM json_each(?))",
    )
    .bind(feed_id)
    .bind(crate::db::json_list(&hashes))
    .fetch_all(&mut *conn)
    .await?
    {
        existing.insert(hash, (id, stored));
    }
    Ok(existing)
}

/// Adds new entries to the search index and stamps `last_seen_at` on the
/// unchanged ones, in bulk.
async fn index_and_stamp(
    conn: &mut SqliteConnection,
    inserted: &[i64],
    unchanged: &[i64],
    now: i64,
) -> AppResult<()> {
    // Index new entries for search in one statement per chunk: FTS5 writes
    // one segment per statement, so per-row inserts would fragment it.
    if !inserted.is_empty() {
        sqlx::query(
            "INSERT INTO entries_fts (rowid, title, author, summary)
             SELECT id, title, author, summary FROM entries
             WHERE id IN (SELECT value FROM json_each(?))",
        )
        .bind(crate::db::json_list(inserted))
        .execute(&mut *conn)
        .await?;
    }
    if !unchanged.is_empty() {
        sqlx::query(
            "UPDATE entries SET last_seen_at = ? WHERE id IN (SELECT value FROM json_each(?))",
        )
        .bind(now)
        .bind(crate::db::json_list(unchanged))
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Gives a new subscriber unread state rows for the newest `limit` entries
/// already stored for the feed.
///
/// # Errors
///
/// Returns a database error when the insert fails.
pub async fn backfill_states(
    db: &SqlitePool,
    user_id: i64,
    feed_id: i64,
    limit: i64,
) -> AppResult<()> {
    sqlx::query(
        "INSERT OR IGNORE INTO entry_states (user_id, entry_id, feed_id, published_at)
         SELECT ?, id, feed_id, published_at FROM entries WHERE feed_id = ?
         ORDER BY published_at DESC, id DESC LIMIT ?",
    )
    .bind(user_id)
    .bind(feed_id)
    .bind(limit)
    .execute(db)
    .await?;
    Ok(())
}
