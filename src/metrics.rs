//! Prometheus metrics at `/metrics`, enabled by `OXI_FEED_METRICS_TOKEN`
//! (scrapers send it as a bearer token).
//!
//! Counters live in memory (since process start); gauges are read from the
//! database at scrape time. The text format is written by hand: a handful
//! of series does not justify a metrics dependency.

use std::{
    fmt::Write as _,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};

use crate::{AppResult, AppState, auth};

/// A monotonically increasing count.
#[derive(Debug, Default)]
pub struct Counter(AtomicU64);

impl Counter {
    /// Adds one.
    pub fn inc(&self) {
        self.add(1);
    }

    /// Adds `value`.
    pub fn add(&self, value: u64) {
        self.0.fetch_add(value, Ordering::Relaxed);
    }

    /// Current value.
    #[must_use]
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Upper bounds (seconds) of the fetch duration histogram buckets.
const FETCH_BUCKETS: [f64; 8] = [0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 20.0];

/// A cumulative histogram of durations.
#[derive(Debug, Default)]
pub struct Histogram {
    buckets: [AtomicU64; FETCH_BUCKETS.len()],
    count: AtomicU64,
    sum_micros: AtomicU64,
}

impl Histogram {
    /// Records one observation.
    pub fn observe(&self, elapsed: Duration) {
        let seconds = elapsed.as_secs_f64();
        for (bound, bucket) in FETCH_BUCKETS.iter().zip(&self.buckets) {
            if seconds <= *bound {
                bucket.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_micros.fetch_add(
            u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }
}

/// Process-wide counters.
#[derive(Debug, Default)]
pub struct Metrics {
    /// Feed fetches that returned a new document.
    pub fetch_ok: Counter,
    /// Feed fetches answered `304 Not Modified`.
    pub fetch_not_modified: Counter,
    /// Feed fetches that failed (network, HTTP status, policy, size).
    pub fetch_failed: Counter,
    /// Fetched documents that did not parse as feeds.
    pub fetch_unparsable: Counter,
    /// Duration of feed fetches.
    pub fetch_seconds: Histogram,
    /// Entries stored for the first time.
    pub entries_new: Counter,
    /// Full articles extracted.
    pub extract_ok: Counter,
    /// Full-article extractions that failed.
    pub extract_failed: Counter,
    /// WebSub deliveries stored.
    pub websub_deliveries: Counter,
    /// WebSub deliveries ignored for a bad signature.
    pub websub_rejected: Counter,
    /// HTTP responses by status class (1xx..5xx).
    pub http_responses: [Counter; 5],
}

impl Metrics {
    /// Counts an HTTP response.
    pub fn http_response(&self, status: StatusCode) {
        let class = usize::from(status.as_u16() / 100).clamp(1, 5) - 1;
        self.http_responses[class].inc();
    }
}

fn write_counter(out: &mut String, name: &str, help: &str, value: u64) {
    let _ = writeln!(
        out,
        "# HELP {name} {help}\n# TYPE {name} counter\n{name} {value}"
    );
}

fn write_gauge(out: &mut String, name: &str, help: &str, value: i64) {
    let _ = writeln!(
        out,
        "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}"
    );
}

/// Renders every series in the Prometheus text format.
///
/// # Errors
///
/// Returns a database error when a gauge query fails.
pub async fn render(state: &AppState) -> AppResult<String> {
    let mut out = String::new();
    write_counters(&mut out, &state.metrics);
    write_gauges(&mut out, state).await?;
    Ok(out)
}

/// The in-memory counters and the fetch histogram.
fn write_counters(out: &mut String, metrics: &Metrics) {
    let _ = writeln!(
        out,
        "# HELP oxi_feed_build_info Build information.\n# TYPE oxi_feed_build_info gauge\noxi_feed_build_info{{version=\"{}\"}} 1",
        env!("CARGO_PKG_VERSION")
    );
    let _ = writeln!(
        out,
        "# HELP oxi_feed_fetches_total Feed fetches by outcome.\n# TYPE oxi_feed_fetches_total counter"
    );
    for (outcome, counter) in [
        ("ok", &metrics.fetch_ok),
        ("not_modified", &metrics.fetch_not_modified),
        ("failed", &metrics.fetch_failed),
        ("unparsable", &metrics.fetch_unparsable),
    ] {
        let _ = writeln!(
            out,
            "oxi_feed_fetches_total{{outcome=\"{outcome}\"}} {}",
            counter.get()
        );
    }
    let histogram = &metrics.fetch_seconds;
    let _ = writeln!(
        out,
        "# HELP oxi_feed_fetch_duration_seconds Duration of feed fetches.\n# TYPE oxi_feed_fetch_duration_seconds histogram"
    );
    for (bound, bucket) in FETCH_BUCKETS.iter().zip(&histogram.buckets) {
        let _ = writeln!(
            out,
            "oxi_feed_fetch_duration_seconds_bucket{{le=\"{bound}\"}} {}",
            bucket.load(Ordering::Relaxed)
        );
    }
    let count = histogram.count.load(Ordering::Relaxed);
    #[allow(clippy::cast_precision_loss)] // microsecond sums stay far below 2^52
    let sum = histogram.sum_micros.load(Ordering::Relaxed) as f64 / 1_000_000.0;
    let _ = writeln!(
        out,
        "oxi_feed_fetch_duration_seconds_bucket{{le=\"+Inf\"}} {count}\noxi_feed_fetch_duration_seconds_sum {sum}\noxi_feed_fetch_duration_seconds_count {count}"
    );
    write_counter(
        out,
        "oxi_feed_entries_new_total",
        "Entries stored for the first time.",
        metrics.entries_new.get(),
    );
    let _ = writeln!(
        out,
        "# HELP oxi_feed_extractions_total Full-article extractions by outcome.\n# TYPE oxi_feed_extractions_total counter\noxi_feed_extractions_total{{outcome=\"ok\"}} {}\noxi_feed_extractions_total{{outcome=\"failed\"}} {}",
        metrics.extract_ok.get(),
        metrics.extract_failed.get()
    );
    let _ = writeln!(
        out,
        "# HELP oxi_feed_websub_deliveries_total WebSub deliveries by outcome.\n# TYPE oxi_feed_websub_deliveries_total counter\noxi_feed_websub_deliveries_total{{outcome=\"stored\"}} {}\noxi_feed_websub_deliveries_total{{outcome=\"bad_signature\"}} {}",
        metrics.websub_deliveries.get(),
        metrics.websub_rejected.get()
    );
    let _ = writeln!(
        out,
        "# HELP oxi_feed_http_responses_total HTTP responses by status class.\n# TYPE oxi_feed_http_responses_total counter"
    );
    for (index, counter) in metrics.http_responses.iter().enumerate() {
        let _ = writeln!(
            out,
            "oxi_feed_http_responses_total{{class=\"{}xx\"}} {}",
            index + 1,
            counter.get()
        );
    }
}

/// Gauges read from the database.
async fn write_gauges(out: &mut String, state: &AppState) -> AppResult<()> {
    let (users, feeds, failing, pushed, entries, states, subscriptions) =
        sqlx::query_as::<_, (i64, i64, i64, i64, i64, i64, i64)>(
            "SELECT (SELECT count(*) FROM users WHERE is_active = 1),
                    (SELECT count(*) FROM feeds),
                    (SELECT count(*) FROM feeds WHERE error_count > 0),
                    (SELECT count(*) FROM feeds WHERE websub_state = 'active'),
                    (SELECT count(*) FROM entries),
                    (SELECT count(*) FROM entry_states),
                    (SELECT count(*) FROM subscriptions)",
        )
        .fetch_one(&state.db)
        .await?;
    write_gauge(out, "oxi_feed_users", "Active user accounts.", users);
    write_gauge(out, "oxi_feed_feeds", "Stored feeds.", feeds);
    write_gauge(
        out,
        "oxi_feed_feeds_failing",
        "Feeds whose last fetch failed.",
        failing,
    );
    write_gauge(
        out,
        "oxi_feed_feeds_websub_active",
        "Feeds pushed through WebSub.",
        pushed,
    );
    write_gauge(out, "oxi_feed_entries", "Stored entries.", entries);
    write_gauge(
        out,
        "oxi_feed_entry_states",
        "Per-user entry state rows.",
        states,
    );
    write_gauge(
        out,
        "oxi_feed_subscriptions",
        "Subscriptions.",
        subscriptions,
    );
    Ok(())
}

/// `GET /metrics`: 404 unless `OXI_FEED_METRICS_TOKEN` is set, 401 without
/// the matching bearer token.
///
/// # Errors
///
/// Returns a database error when a gauge query fails.
pub async fn handler(State(state): State<AppState>, headers: HeaderMap) -> AppResult<Response> {
    let Some(token) = &state.config.metrics_token else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let supplied = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default();
    if !auth::secure_eq(token, supplied.trim()) {
        return Ok(StatusCode::UNAUTHORIZED.into_response());
    }
    Ok((
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        render(&state).await?,
    )
        .into_response())
}
