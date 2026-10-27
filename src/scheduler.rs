//! Background refresh worker.
//!
//! Due feeds are claimed atomically (`locked_at`), so a crashed or slow
//! refresh never blocks a feed for longer than the lock timeout, and fetched
//! concurrently up to `OXI_FEED_MAX_CONCURRENT_FETCHES`. The worker sleeps
//! until the next poll, a manual refresh request, or shutdown.

use std::{sync::Arc, time::Duration};

use tokio::{sync::Semaphore, sync::watch, task::JoinSet};

use crate::{AppResult, AppState, db::now, feed};

/// Seconds after which a claimed feed is considered abandoned.
const LOCK_TIMEOUT_SECS: i64 = 300;
/// Poll interval when nothing is due.
const IDLE_POLL: Duration = Duration::from_secs(30);

/// Claims up to `limit` due feeds that still have subscribers.
///
/// # Errors
///
/// Returns a database error when the claim fails.
pub async fn claim_due(state: &AppState, limit: usize) -> AppResult<Vec<i64>> {
    let now = now();
    let ids = sqlx::query_scalar(
        "UPDATE feeds SET locked_at = ?
         WHERE id IN (
           SELECT f.id FROM feeds f
           WHERE f.next_fetch_at <= ?
             AND (f.locked_at IS NULL OR f.locked_at < ?)
             AND EXISTS (SELECT 1 FROM subscriptions s WHERE s.feed_id = f.id)
           ORDER BY f.next_fetch_at LIMIT ?)
         RETURNING id",
    )
    .bind(now)
    .bind(now)
    .bind(now - LOCK_TIMEOUT_SECS)
    .bind(i64::try_from(limit).unwrap_or(i64::MAX))
    .fetch_all(&state.db)
    .await?;
    Ok(ids)
}

/// Claims one feed for an immediate refresh, regardless of its schedule.
/// Returns false when another refresh holds it.
///
/// # Errors
///
/// Returns a database error when the claim fails.
pub async fn claim(state: &AppState, feed_id: i64) -> AppResult<bool> {
    let now = now();
    let claimed = sqlx::query(
        "UPDATE feeds SET locked_at = ?
         WHERE id = ? AND (locked_at IS NULL OR locked_at < ?)",
    )
    .bind(now)
    .bind(feed_id)
    .bind(now - LOCK_TIMEOUT_SECS)
    .execute(&state.db)
    .await?
    .rows_affected();
    Ok(claimed == 1)
}

/// Marks feeds as due now and wakes the worker.
///
/// # Errors
///
/// Returns a database error when the update fails.
pub async fn request_refresh(state: &AppState, feed_ids: &[i64]) -> AppResult<()> {
    for feed_id in feed_ids {
        sqlx::query("UPDATE feeds SET next_fetch_at = 0 WHERE id = ?")
            .bind(feed_id)
            .execute(&state.db)
            .await?;
    }
    state.refresh_signal.notify_one();
    Ok(())
}

/// Refreshes every due feed once, concurrently, and waits for completion.
/// Used by tests and by the worker loop.
///
/// # Errors
///
/// Returns a database error when claiming fails.
pub async fn refresh_due(state: &AppState) -> AppResult<Vec<feed::RefreshReport>> {
    let ids = claim_due(state, usize::MAX >> 1).await?;
    let semaphore = Arc::new(Semaphore::new(state.config.max_concurrent_fetches));
    let mut tasks = JoinSet::new();
    for id in ids {
        let state = state.clone();
        let semaphore = semaphore.clone();
        tasks.spawn(async move {
            let _permit = semaphore.acquire_owned().await;
            feed::refresh_feed(&state, id).await
        });
    }
    let mut reports = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        if let Ok(Ok(report)) = joined {
            reports.push(report);
        }
    }
    Ok(reports)
}

/// Runs the refresh loop until `shutdown` flips to true.
pub async fn run(state: AppState, mut shutdown: watch::Receiver<bool>) {
    tracing::info!("refresh worker started");
    let limit = state.config.max_concurrent_fetches;
    let mut tasks: JoinSet<()> = JoinSet::new();
    loop {
        if *shutdown.borrow() {
            break;
        }
        while tasks.try_join_next().is_some() {}
        let free = limit.saturating_sub(tasks.len());
        let claimed = if free == 0 {
            Vec::new()
        } else {
            match claim_due(&state, free).await {
                Ok(ids) => ids,
                Err(error) => {
                    tracing::error!(%error, "claiming due feeds failed");
                    Vec::new()
                }
            }
        };
        let idle = claimed.is_empty();
        for feed_id in claimed {
            let state = state.clone();
            tasks.spawn(async move {
                match feed::refresh_feed(&state, feed_id).await {
                    Ok(report) if report.new_entries > 0 => {
                        tracing::info!(feed_id, new = report.new_entries, "feed refreshed");
                    }
                    Ok(_) => {}
                    Err(error) => tracing::error!(feed_id, %error, "feed refresh crashed"),
                }
            });
        }
        if free == 0 {
            // Every slot is busy: wait for one to finish.
            tokio::select! {
                _ = tasks.join_next() => {},
                _ = shutdown.changed() => {},
            }
        } else if idle {
            tokio::select! {
                () = tokio::time::sleep(IDLE_POLL) => {},
                () = state.refresh_signal.notified() => {},
                _ = shutdown.changed() => {},
            }
        }
    }
    // Let in-flight refreshes finish so locks are released cleanly.
    while tasks.join_next().await.is_some() {}
    tracing::info!("refresh worker stopped");
}
