//! The feed engine: fetching, parsing, sanitizing and storing feeds, plus
//! the subscribe flow with autodiscovery.

pub mod discover;
pub mod extract;
pub mod fetch;
pub mod icons;
pub mod parse;
pub mod sanitize;
pub mod store;

use serde::Serialize;
use sqlx::SqliteConnection;
use url::Url;

use crate::{AppError, AppResult, AppState, db::now};
use fetch::{FetchError, Outcome, Validators};

/// Entries a new subscriber receives from a feed that is already stored.
const BACKFILL_ENTRIES: i64 = 50;
/// Longest wait between two fetches of a failing feed.
const MAX_BACKOFF_SECS: i64 = 86_400;
/// Polling slows down by this factor while WebSub pushes a feed.
const PUSH_POLL_FACTOR: i64 = 6;
/// Candidate URLs tried during autodiscovery.
const MAX_CANDIDATES: usize = 4;

/// What one refresh did, for logs and the UI.
#[derive(Debug, Serialize)]
pub struct RefreshReport {
    /// Feed id.
    pub feed_id: i64,
    /// Entries stored for the first time.
    pub new_entries: usize,
    /// The server answered `304 Not Modified`.
    pub not_modified: bool,
    /// Failure text when the refresh failed.
    pub error: Option<String>,
}

#[derive(sqlx::FromRow)]
struct FeedRow {
    url: String,
    etag: Option<String>,
    last_modified: Option<String>,
    error_count: i64,
    icon_checked_at: Option<i64>,
    body_hash: Option<String>,
}

/// Seconds until the next attempt after `errors` consecutive failures.
#[must_use]
pub fn backoff_secs(interval: i64, errors: i64) -> i64 {
    let exponent = u32::try_from(errors.clamp(0, 10)).unwrap_or(10);
    interval
        .saturating_mul(2_i64.saturating_pow(exponent))
        .min(MAX_BACKOFF_SECS)
}

/// Fetches one feed and stores what changed. Fetch and parse failures are
/// recorded on the feed (with exponential backoff) rather than returned.
///
/// # Errors
///
/// Returns a database error when the feed cannot be read or updated.
pub async fn refresh_feed(state: &AppState, feed_id: i64) -> AppResult<RefreshReport> {
    let _permit = state.heavy_permit().await;
    let feed = sqlx::query_as::<_, FeedRow>(
        "SELECT url, etag, last_modified, error_count, icon_checked_at, body_hash
         FROM feeds WHERE id = ?",
    )
    .bind(feed_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;
    let mut report = RefreshReport {
        feed_id,
        new_entries: 0,
        not_modified: false,
        error: None,
    };
    let validators = Validators {
        etag: feed.etag,
        last_modified: feed.last_modified,
    };
    let started = std::time::Instant::now();
    let result = match fetch::parse_url(&feed.url) {
        Ok(url) => fetch::fetch(state, &url, &validators)
            .await
            .map(|outcome| (url, outcome)),
        Err(error) => Err(error),
    };
    let metrics = &state.metrics;
    metrics.fetch_seconds.observe(started.elapsed());
    match &result {
        Ok((_, Outcome::NotModified { .. })) => metrics.fetch_not_modified.inc(),
        Ok(_) => metrics.fetch_ok.inc(),
        Err(_) => metrics.fetch_failed.inc(),
    }
    let now = now();
    match result {
        Ok((_, Outcome::NotModified { moved_to })) => {
            report.not_modified = true;
            record_unchanged(state, feed_id, now).await?;
            if let Some(target) = moved_to {
                move_feed(state, feed_id, &target).await?;
            }
        }
        // The same document as last time (servers without validators): no
        // parsing, sanitizing or comparing of every entry again.
        Ok((url, Outcome::Fetched(fetched)))
            if feed.body_hash.as_deref() == Some(fetched.body_hash.as_str()) =>
        {
            report.not_modified = true;
            record_unchanged(state, feed_id, now).await?;
            if let Some(target) = fetched.moved_to.filter(|target| *target != url) {
                move_feed(state, feed_id, &target).await?;
            }
        }
        Ok((url, Outcome::Fetched(mut fetched))) => {
            let body = std::mem::take(&mut fetched.body);
            // The body comes back from the parser unused: dropped here, so
            // it is not held through the store.
            let (_, parsed) = parse_off_thread(body, fetched.final_url.clone(), now).await;
            match parsed {
                Ok(parsed) => {
                    // One commit for the entries, the metadata and the schedule.
                    let mut tx = crate::db::write_tx(&state.db).await?;
                    report.new_entries =
                        store::store_entries_in(&mut tx, feed_id, &parsed.entries, now).await?;
                    metrics.entries_new.add(report.new_entries as u64);
                    update_metadata(&mut tx, feed_id, &parsed, &fetched, now).await?;
                    record_success(&mut tx, state, feed_id, now).await?;
                    tx.commit().await?;
                    if let Some(target) = fetched.moved_to.filter(|target| *target != url) {
                        move_feed(state, feed_id, &target).await?;
                    }
                    icons::refresh_icon_if_stale(state, feed_id, feed.icon_checked_at);
                    if report.new_entries > 0 {
                        state.extract_signal.notify_one();
                    }
                }
                Err(message) => {
                    metrics.fetch_unparsable.inc();
                    record_failure(state, feed_id, feed.error_count, now, &message, None).await?;
                    report.error = Some(message);
                }
            }
        }
        Err(error) => {
            let message = error.to_string();
            record_failure(
                state,
                feed_id,
                feed.error_count,
                now,
                &message,
                error.retry_after(),
            )
            .await?;
            report.error = Some(message);
        }
    }
    Ok(report)
}

/// Parses a document on the blocking pool: feed parsing and sanitizing
/// hundreds of entries is CPU work that would stall the async workers.
/// Hands the body back so autodiscovery can inspect it after a failure.
async fn parse_off_thread(
    body: Vec<u8>,
    base: Url,
    now: i64,
) -> (Vec<u8>, Result<parse::ParsedFeed, String>) {
    tokio::task::spawn_blocking(move || {
        let parsed = parse::parse(&body, &base, now).map_err(|error| error.to_string());
        (body, parsed)
    })
    .await
    .unwrap_or_else(|_| (Vec::new(), Err("the feed parser failed".into())))
}

/// Records a fetch whose document did not change (`304`, or an identical
/// body): the entries of the last stored document are still listed, so they
/// are stamped `last_seen_at` (retention keeps them), and the feed is
/// rescheduled.
async fn record_unchanged(state: &AppState, feed_id: i64, now: i64) -> AppResult<()> {
    let mut tx = crate::db::write_tx(&state.db).await?;
    // Entries listed by the last stored document (and pushed since).
    sqlx::query(
        "UPDATE entries SET last_seen_at = ?
         WHERE feed_id = ?
           AND last_seen_at >= (SELECT listed_at FROM feeds WHERE id = ?)",
    )
    .bind(now)
    .bind(feed_id)
    .bind(feed_id)
    .execute(&mut *tx)
    .await?;
    record_success(&mut tx, state, feed_id, now).await?;
    tx.commit().await?;
    Ok(())
}

async fn record_success(
    conn: &mut SqliteConnection,
    state: &AppState,
    feed_id: i64,
    now: i64,
) -> AppResult<()> {
    // Feeds pushed through WebSub are polled far less often (as a safety
    // net against missed deliveries).
    let interval = state.config.refresh_interval_secs;
    sqlx::query(
        "UPDATE feeds SET last_fetched_at = ?, last_success_at = ?, error_count = 0,
           last_error = NULL, locked_at = NULL,
           next_fetch_at = ? + CASE WHEN websub_state = 'active' AND websub_lease_until > ?
                                    THEN ? ELSE ? END
         WHERE id = ?",
    )
    .bind(now)
    .bind(now)
    .bind(now)
    .bind(now)
    .bind(
        interval
            .saturating_mul(PUSH_POLL_FACTOR)
            .min(MAX_BACKOFF_SECS),
    )
    .bind(interval)
    .bind(feed_id)
    .execute(conn)
    .await?;
    Ok(())
}

async fn record_failure(
    state: &AppState,
    feed_id: i64,
    previous_errors: i64,
    now: i64,
    message: &str,
    retry_after: Option<i64>,
) -> AppResult<()> {
    let errors = previous_errors + 1;
    let wait = backoff_secs(state.config.refresh_interval_secs, errors)
        .max(retry_after.unwrap_or(0).min(MAX_BACKOFF_SECS));
    tracing::info!(
        feed_id,
        errors,
        wait,
        error = message,
        "feed refresh failed"
    );
    sqlx::query(
        "UPDATE feeds SET last_fetched_at = ?, error_count = ?, last_error = ?,
           locked_at = NULL, next_fetch_at = ?
         WHERE id = ?",
    )
    .bind(now)
    .bind(errors)
    .bind(message)
    .bind(now + wait)
    .bind(feed_id)
    .execute(&state.db)
    .await?;
    Ok(())
}

async fn update_metadata(
    conn: &mut SqliteConnection,
    feed_id: i64,
    parsed: &parse::ParsedFeed,
    fetched: &fetch::Fetched,
    now: i64,
) -> AppResult<()> {
    let validators = &fetched.validators;
    // `Link` headers win over links in the document (WebSub discovery).
    let (header_hub, header_topic) = &fetched.websub_links;
    let hub = header_hub.as_ref().or(parsed.hub_url.as_ref());
    let topic = header_topic.as_ref().or(parsed.self_url.as_ref());
    sqlx::query(
        "UPDATE feeds SET
           title = CASE WHEN ? <> '' THEN ? ELSE title END,
           site_url = COALESCE(?, site_url),
           description = ?,
           icon_url = COALESCE(?, icon_url),
           etag = ?, last_modified = ?, body_hash = ?, listed_at = ?,
           -- A new or removed hub restarts the WebSub subscription.
           websub_state = CASE WHEN websub_hub IS ? THEN websub_state ELSE NULL END,
           websub_hub = ?,
           websub_topic = ?
         WHERE id = ?",
    )
    .bind(&parsed.title)
    .bind(&parsed.title)
    .bind(&parsed.site_url)
    .bind(&parsed.description)
    .bind(&parsed.icon_url)
    .bind(&validators.etag)
    .bind(&validators.last_modified)
    .bind(&fetched.body_hash)
    .bind(now)
    .bind(hub)
    .bind(hub)
    .bind(hub.and(topic))
    .bind(feed_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Follows a permanent redirect: renames the feed, or merges it into an
/// existing feed with the target URL.
async fn move_feed(state: &AppState, feed_id: i64, target: &Url) -> AppResult<()> {
    let mut tx = crate::db::write_tx(&state.db).await?;
    let existing: Option<i64> =
        sqlx::query_scalar("SELECT id FROM feeds WHERE url = ? AND id <> ?")
            .bind(target.as_str())
            .bind(feed_id)
            .fetch_optional(&mut *tx)
            .await?;
    match existing {
        None => {
            sqlx::query("UPDATE feeds SET url = ? WHERE id = ?")
                .bind(target.as_str())
                .bind(feed_id)
                .execute(&mut *tx)
                .await?;
        }
        Some(other) => {
            // Subscribers move over; users subscribed to both keep the
            // target subscription. Entries of the old feed are dropped.
            sqlx::query("UPDATE OR IGNORE subscriptions SET feed_id = ? WHERE feed_id = ?")
                .bind(other)
                .bind(feed_id)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT OR IGNORE INTO entry_states (user_id, entry_id, feed_id, published_at)
                 SELECT s.user_id, e.id, e.feed_id, e.published_at FROM subscriptions s
                 JOIN entries e ON e.feed_id = s.feed_id
                 WHERE s.feed_id = ? ORDER BY e.published_at DESC LIMIT 500",
            )
            .bind(other)
            .execute(&mut *tx)
            .await?;
            sqlx::query("DELETE FROM feeds WHERE id = ?")
                .bind(feed_id)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    tracing::info!(feed_id, target = %target, "feed moved permanently");
    Ok(())
}

/// Stores a feed document pushed by a WebSub hub: parsed against the
/// topic URL, stored like a fetch (one write transaction) without touching
/// the polling schedule. Returns the number of new entries.
///
/// # Errors
///
/// Returns a database error when storing fails; unparsable deliveries are
/// reported as `Ok(None)`.
pub async fn store_pushed(
    state: &AppState,
    feed_id: i64,
    body: Vec<u8>,
) -> AppResult<Option<usize>> {
    let base: Option<String> =
        sqlx::query_scalar("SELECT COALESCE(websub_topic, url) FROM feeds WHERE id = ?")
            .bind(feed_id)
            .fetch_optional(&state.db)
            .await?;
    let Some(base) = base.and_then(|raw| Url::parse(&raw).ok()) else {
        return Ok(None);
    };
    let _permit = state.heavy_permit().await;
    let now = now();
    let Ok(parsed) = parse_off_thread(body, base, now).await.1 else {
        return Ok(None);
    };
    let mut tx = crate::db::write_tx(&state.db).await?;
    let new = store::store_entries_in(&mut tx, feed_id, &parsed.entries, now).await?;
    sqlx::query("UPDATE feeds SET websub_last_push_at = ? WHERE id = ?")
        .bind(now)
        .bind(feed_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    state.metrics.entries_new.add(new as u64);
    if new > 0 {
        state.extract_signal.notify_one();
    }
    Ok(Some(new))
}

/// Result of subscribing.
#[derive(Debug, Serialize)]
pub struct Subscribed {
    /// The (possibly pre-existing) feed.
    pub feed_id: i64,
    /// Feed title for confirmation messages.
    pub title: String,
    /// The user was already subscribed.
    pub already_subscribed: bool,
}

fn input_error(error: &FetchError) -> AppError {
    AppError::BadRequest(match error {
        FetchError::Blocked(_) => {
            "that address is on a private network; feeds must be on the public internet".into()
        }
        other => other.to_string(),
    })
}

/// A document that parsed as a feed.
struct Located {
    url: Url,
    fetched: fetch::Fetched,
    parsed: parse::ParsedFeed,
}

/// Fetches `url`; when it is an HTML page, tries the feeds it advertises.
async fn locate_feed(state: &AppState, url: &Url) -> AppResult<Located> {
    let _permit = state.heavy_permit().await;
    let outcome = fetch::fetch(state, url, &Validators::default())
        .await
        .map_err(|error| input_error(&error))?;
    let Outcome::Fetched(mut fetched) = outcome else {
        return Err(AppError::BadRequest("the server sent no content".into()));
    };
    let now = now();
    let (body, parsed) = parse_off_thread(
        std::mem::take(&mut fetched.body),
        fetched.final_url.clone(),
        now,
    )
    .await;
    fetched.body = body;
    match parsed {
        Ok(parsed) => {
            let url = fetched.moved_to.clone().unwrap_or_else(|| url.clone());
            Ok(Located {
                url,
                fetched,
                parsed,
            })
        }
        Err(parse_error) => {
            if !discover::looks_like_html(fetched.content_type.as_deref(), &fetched.body) {
                return Err(AppError::BadRequest(parse_error));
            }
            for candidate in discover::candidates(&fetched.body, &fetched.final_url)
                .into_iter()
                .take(MAX_CANDIDATES)
            {
                let Ok(Outcome::Fetched(mut found)) =
                    fetch::fetch(state, &candidate, &Validators::default()).await
                else {
                    continue;
                };
                let (body, parsed) = parse_off_thread(
                    std::mem::take(&mut found.body),
                    found.final_url.clone(),
                    now,
                )
                .await;
                found.body = body;
                if let Ok(parsed) = parsed {
                    let url = found.moved_to.clone().unwrap_or(candidate);
                    return Ok(Located {
                        url,
                        fetched: found,
                        parsed,
                    });
                }
            }
            Err(AppError::BadRequest(format!(
                "no feed found at {url}; try the feed's own address"
            )))
        }
    }
}

/// Subscribes `user_id` to the feed at `raw_url` (a feed or a page that
/// advertises one), creating the shared feed if nobody follows it yet.
///
/// # Errors
///
/// Returns [`AppError::BadRequest`] for invalid, unreachable or non-feed
/// URLs, and a database error when storing fails.
pub async fn subscribe(
    state: &AppState,
    user_id: i64,
    raw_url: &str,
    category_id: Option<i64>,
) -> AppResult<Subscribed> {
    let url = fetch::parse_url(raw_url).map_err(|error| input_error(&error))?;
    if let Some(category_id) = category_id {
        let owned: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM categories WHERE id = ? AND user_id = ?)",
        )
        .bind(category_id)
        .bind(user_id)
        .fetch_one(&state.db)
        .await?;
        if !owned {
            return Err(AppError::NotFound);
        }
    }
    let (feed_id, located) = if let Some(feed_id) = known_feed(state, url.as_str()).await? {
        (feed_id, None)
    } else {
        let located = locate_feed(state, &url).await?;
        if let Some(feed_id) = known_feed(state, located.url.as_str()).await? {
            (feed_id, None)
        } else {
            let feed_id: i64 = sqlx::query_scalar(
                // Locked while this request stores the first fetch, so the
                // worker does not fetch the brand-new feed a second time.
                "INSERT INTO feeds (url, locked_at) VALUES (?, ?)
                 ON CONFLICT(url) DO UPDATE SET url = excluded.url RETURNING id",
            )
            .bind(located.url.as_str())
            .bind(now())
            .fetch_one(&state.db)
            .await?;
            (feed_id, Some(located))
        }
    };
    let inserted = sqlx::query(
        "INSERT INTO subscriptions (user_id, feed_id, category_id) VALUES (?, ?, ?)
         ON CONFLICT(user_id, feed_id) DO NOTHING",
    )
    .bind(user_id)
    .bind(feed_id)
    .bind(category_id)
    .execute(&state.db)
    .await?
    .rows_affected()
        == 1;
    if let Some(located) = located {
        let now = now();
        let mut tx = crate::db::write_tx(&state.db).await?;
        store::store_entries_in(&mut tx, feed_id, &located.parsed.entries, now).await?;
        update_metadata(&mut tx, feed_id, &located.parsed, &located.fetched, now).await?;
        record_success(&mut tx, state, feed_id, now).await?;
        tx.commit().await?;
        icons::refresh_icon_if_stale(state, feed_id, None);
    } else if inserted {
        store::backfill_states(&state.db, user_id, feed_id, BACKFILL_ENTRIES).await?;
    }
    let title: String = sqlx::query_scalar(
        "SELECT CASE WHEN title <> '' THEN title ELSE url END FROM feeds WHERE id = ?",
    )
    .bind(feed_id)
    .fetch_one(&state.db)
    .await?;
    Ok(Subscribed {
        feed_id,
        title,
        already_subscribed: !inserted,
    })
}

/// Subscribes without fetching (OPML import, API quick-add of many feeds):
/// unknown feeds are created due immediately and fetched by the worker.
/// Returns false when the user was already subscribed.
///
/// # Errors
///
/// Returns [`AppError::BadRequest`] for invalid URLs and a database error
/// when storing fails.
pub async fn subscribe_deferred(
    state: &AppState,
    user_id: i64,
    raw_url: &str,
    category_id: Option<i64>,
    title: Option<&str>,
) -> AppResult<bool> {
    let url = fetch::parse_url(raw_url).map_err(|error| input_error(&error))?;
    let feed_id: i64 = sqlx::query_scalar(
        "INSERT INTO feeds (url, title, next_fetch_at) VALUES (?, ?, 0)
         ON CONFLICT(url) DO UPDATE SET url = excluded.url RETURNING id",
    )
    .bind(url.as_str())
    .bind(title.unwrap_or_default())
    .fetch_one(&state.db)
    .await?;
    let inserted = sqlx::query(
        "INSERT INTO subscriptions (user_id, feed_id, category_id) VALUES (?, ?, ?)
         ON CONFLICT(user_id, feed_id) DO NOTHING",
    )
    .bind(user_id)
    .bind(feed_id)
    .bind(category_id)
    .execute(&state.db)
    .await?
    .rows_affected()
        == 1;
    if inserted {
        store::backfill_states(&state.db, user_id, feed_id, BACKFILL_ENTRIES).await?;
    }
    Ok(inserted)
}

async fn known_feed(state: &AppState, url: &str) -> AppResult<Option<i64>> {
    Ok(sqlx::query_scalar("SELECT id FROM feeds WHERE url = ?")
        .bind(url)
        .fetch_optional(&state.db)
        .await?)
}

#[cfg(test)]
mod tests {
    use super::backoff_secs;

    #[test]
    fn backoff_doubles_and_caps_at_a_day() {
        assert_eq!(backoff_secs(1800, 0), 1800);
        assert_eq!(backoff_secs(1800, 1), 3600);
        assert_eq!(backoff_secs(1800, 3), 14_400);
        assert_eq!(backoff_secs(1800, 9), 86_400);
        assert_eq!(backoff_secs(1800, 1000), 86_400);
    }
}
