//! Periodic cleanup: purges old read entries, abandoned feeds, expired
//! sessions and stale throttle rows.

use std::time::Duration;

use tokio::sync::watch;

use crate::{AppResult, AppState, db::now};

/// Newest entries of every feed that are never purged.
const KEEP_PER_FEED: i64 = 50;
/// Entries still listed by their feed within this window are kept.
const SEEN_GRACE_SECS: i64 = 2 * 86_400;
/// Feeds whose ids are read per query while purging.
const FEED_PAGE: i64 = 500;
/// Entries deleted per write transaction.
const DELETE_BATCH: usize = 1_000;
/// How often the cleanup runs.
const INTERVAL: Duration = Duration::from_hours(6);

/// What one cleanup removed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Purged {
    /// Entries deleted.
    pub entries: u64,
    /// Feeds without subscribers deleted.
    pub feeds: u64,
}

/// Deletes entries older than the retention window that no subscriber has
/// unread, starred or labelled, that their feed no longer lists, and that are not
/// among the newest entries of their feed; then deletes feeds nobody
/// follows, expired sessions and old throttle rows.
///
/// # Errors
///
/// Returns a database error when a delete fails.
pub async fn purge(state: &AppState) -> AppResult<Purged> {
    let now = now();
    let cutoff = now - state.config.retention_days * 86_400;
    // Candidates are chosen one feed at a time (read-only queries), then
    // deleted in small write transactions so the reader and the refresh
    // worker never wait long for the write lock. Ranking per feed keeps
    // the sort, and the candidate list, to one feed's entries instead of
    // the whole table.
    let mut entries = 0;
    let mut after_feed = 0_i64;
    loop {
        let feed_ids: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM feeds WHERE id > ? ORDER BY id LIMIT ?")
                .bind(after_feed)
                .bind(FEED_PAGE)
                .fetch_all(&state.db)
                .await?;
        let Some(&last) = feed_ids.last() else {
            break;
        };
        after_feed = last;
        for feed_id in feed_ids {
            entries += purge_feed(state, feed_id, cutoff, now).await?;
        }
    }
    // Feeds nobody follows go, unless someone still keeps one of their
    // entries starred or labelled (deleting the feed would cascade to them).
    let feeds = sqlx::query(
        "DELETE FROM feeds WHERE NOT EXISTS (SELECT 1 FROM subscriptions s WHERE s.feed_id = feeds.id)
           AND NOT EXISTS (SELECT 1 FROM entry_states st
                           WHERE st.feed_id = feeds.id AND st.is_starred = 1)
           AND NOT EXISTS (SELECT 1 FROM entry_tags et JOIN entries e ON e.id = et.entry_id
                           WHERE e.feed_id = feeds.id)
           AND created_at < ?",
    )
    .bind(now - 86_400)
    .execute(&state.db)
    .await?
    .rows_affected();
    sqlx::query("DELETE FROM sessions WHERE expires_at < ?")
        .bind(now)
        .execute(&state.db)
        .await?;
    sqlx::query("DELETE FROM login_throttle WHERE updated_at < ?")
        .bind(now - 86_400)
        .execute(&state.db)
        .await?;
    sqlx::query("PRAGMA optimize").execute(&state.db).await?;
    Ok(Purged { entries, feeds })
}

/// Purges one feed's entries past its newest [`KEEP_PER_FEED`]; returns the
/// number deleted.
async fn purge_feed(state: &AppState, feed_id: i64, cutoff: i64, now: i64) -> AppResult<u64> {
    let candidates: Vec<i64> = sqlx::query_scalar(
        "SELECT ranked.id FROM (
           SELECT e.id, e.published_at, e.last_seen_at FROM entries e
           WHERE e.feed_id = ?
           ORDER BY e.published_at DESC, e.id DESC
           LIMIT -1 OFFSET ?) ranked
         WHERE ranked.published_at < ? AND ranked.last_seen_at < ?
           AND NOT EXISTS (
             SELECT 1 FROM entry_states s
             WHERE s.entry_id = ranked.id AND (s.is_read = 0 OR s.is_starred = 1))
           AND NOT EXISTS (SELECT 1 FROM entry_tags t WHERE t.entry_id = ranked.id)",
    )
    .bind(feed_id)
    .bind(KEEP_PER_FEED)
    .bind(cutoff)
    .bind(now - SEEN_GRACE_SECS)
    .fetch_all(&state.db)
    .await?;
    let mut entries = 0;
    for chunk in candidates.chunks(DELETE_BATCH) {
        let mut tx = crate::db::write_tx(&state.db).await?;
        // Re-check inside the transaction: a user may have starred,
        // labelled or un-read an entry since the candidates were chosen.
        entries += sqlx::query(
            "DELETE FROM entries WHERE id IN (SELECT value FROM json_each(?))
               AND NOT EXISTS (SELECT 1 FROM entry_states s
                 WHERE s.entry_id = entries.id AND (s.is_read = 0 OR s.is_starred = 1))
               AND NOT EXISTS (SELECT 1 FROM entry_tags t WHERE t.entry_id = entries.id)",
        )
        .bind(crate::db::json_list(chunk))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
    }
    Ok(entries)
}

/// Runs [`purge`] periodically until `shutdown` flips to true.
pub async fn run(state: AppState, mut shutdown: watch::Receiver<bool>) {
    loop {
        match purge(&state).await {
            Ok(purged) if purged != Purged::default() => {
                tracing::info!(
                    entries = purged.entries,
                    feeds = purged.feeds,
                    "retention purge"
                );
            }
            Ok(_) => {}
            Err(error) => tracing::error!(%error, "retention purge failed"),
        }
        tokio::select! {
            () = tokio::time::sleep(INTERVAL) => {},
            _ = shutdown.changed() => {},
        }
        if *shutdown.borrow() {
            break;
        }
    }
}
