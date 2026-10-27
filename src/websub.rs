//! WebSub (PubSubHubbub) push for feeds that advertise a hub.
//!
//! When `OXI_FEED_PUBLIC_URL` is set, the worker subscribes to the hub of
//! every followed feed that names one, renews leases before they expire and
//! unsubscribes feeds nobody follows any more. The hub verifies the
//! subscription with a GET to the callback and then delivers new content
//! with signed POSTs. Callback URLs carry a random per-feed secret, which is
//! also the HMAC key of the signatures, so deliveries cannot be forged.
//! Polling continues at a slower pace as a safety net.

use std::time::Duration;

use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use tokio::sync::watch;
use url::Url;

use crate::{AppResult, AppState, auth, db::now, feed::fetch};

/// Lease requested from hubs.
const LEASE_SECS: i64 = 10 * 86_400;
/// Leases are renewed this long before they expire.
const RENEW_BEFORE_SECS: i64 = 86_400;
/// A request the hub never verified is repeated after this long.
const PENDING_RETRY_SECS: i64 = 3_600;
/// A refused or failed subscription is retried after this long.
const FAILED_RETRY_SECS: i64 = 86_400;
/// How often the worker checks subscriptions.
const INTERVAL: Duration = Duration::from_secs(600);

#[derive(sqlx::FromRow)]
struct HubFeed {
    id: i64,
    hub: String,
    topic: String,
    secret: Option<String>,
}

/// The callback URL of a feed.
fn callback(public_url: &Url, feed_id: i64, secret: &str) -> String {
    format!(
        "{}/websub/{feed_id}/{secret}",
        public_url.as_str().trim_end_matches('/')
    )
}

/// Sends a (un)subscription request to the hub. Returns a failure text when
/// the hub refuses or cannot be reached.
async fn request(state: &AppState, feed: &HubFeed, secret: &str, mode: &str) -> Result<(), String> {
    let Some(public_url) = &state.config.public_url else {
        return Err("no public URL configured".into());
    };
    let hub = fetch::parse_url(&feed.hub).map_err(|error| error.to_string())?;
    fetch::check_ip_literal(state, &hub).map_err(|error| error.to_string())?;
    let lease = LEASE_SECS.to_string();
    let callback = callback(public_url, feed.id, secret);
    let body = serde_urlencoded::to_string([
        ("hub.mode", mode),
        ("hub.topic", feed.topic.as_str()),
        ("hub.callback", callback.as_str()),
        ("hub.secret", secret),
        ("hub.lease_seconds", lease.as_str()),
    ])
    .map_err(|error| error.to_string())?;
    let response = state
        .http
        .post(hub)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|error| error.without_url().to_string())?;
    if response.status().is_success() {
        Ok(())
    } else {
        Err(format!("hub answered HTTP {}", response.status().as_u16()))
    }
}

/// Subscribes, renews and unsubscribes as needed. Returns the number of
/// requests sent.
///
/// # Errors
///
/// Returns a database error when listing or updating feeds fails.
pub async fn maintain(state: &AppState) -> AppResult<usize> {
    if state.config.public_url.is_none() {
        return Ok(0);
    }
    let now = now();
    let due = sqlx::query_as::<_, HubFeed>(
        "SELECT f.id, f.websub_hub AS hub, COALESCE(f.websub_topic, f.url) AS topic,
                f.websub_secret AS secret
         FROM feeds f
         WHERE f.websub_hub IS NOT NULL
           AND EXISTS (SELECT 1 FROM subscriptions s WHERE s.feed_id = f.id)
           AND (f.websub_state IS NULL
                OR (f.websub_state = 'active' AND f.websub_lease_until < ?)
                OR (f.websub_state = 'pending' AND f.websub_requested_at < ?)
                OR (f.websub_state IN ('failed', 'unsubscribing') AND f.websub_requested_at < ?))
         LIMIT 50",
    )
    .bind(now + RENEW_BEFORE_SECS)
    .bind(now - PENDING_RETRY_SECS)
    .bind(now - FAILED_RETRY_SECS)
    .fetch_all(&state.db)
    .await?;
    let mut sent = 0;
    for feed in &due {
        let secret = feed
            .secret
            .clone()
            .unwrap_or_else(|| auth::random_token(24));
        let outcome = request(state, feed, &secret, "subscribe").await;
        if let Err(error) = &outcome {
            tracing::info!(feed_id = feed.id, %error, "websub subscription failed");
        }
        sqlx::query(
            "UPDATE feeds SET websub_secret = ?, websub_requested_at = ?,
               websub_state = CASE WHEN ? THEN
                 CASE WHEN websub_state = 'active' THEN 'active' ELSE 'pending' END
               ELSE 'failed' END
             WHERE id = ?",
        )
        .bind(&secret)
        .bind(now)
        .bind(outcome.is_ok())
        .bind(feed.id)
        .execute(&state.db)
        .await?;
        sent += 1;
    }

    // Feeds nobody follows any more: tell the hub to stop.
    let orphaned = sqlx::query_as::<_, HubFeed>(
        "SELECT f.id, f.websub_hub AS hub, COALESCE(f.websub_topic, f.url) AS topic,
                f.websub_secret AS secret
         FROM feeds f
         WHERE f.websub_state = 'active' AND f.websub_secret IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM subscriptions s WHERE s.feed_id = f.id)
         LIMIT 50",
    )
    .fetch_all(&state.db)
    .await?;
    for feed in &orphaned {
        let secret = feed.secret.clone().unwrap_or_default();
        if let Err(error) = request(state, feed, &secret, "unsubscribe").await {
            tracing::info!(feed_id = feed.id, %error, "websub unsubscription failed");
        }
        sqlx::query(
            "UPDATE feeds SET websub_state = 'unsubscribing', websub_requested_at = ? WHERE id = ?",
        )
        .bind(now)
        .bind(feed.id)
        .execute(&state.db)
        .await?;
        sent += 1;
    }
    Ok(sent)
}

/// Runs [`maintain`] periodically until `shutdown` flips to true.
pub async fn run(state: AppState, mut shutdown: watch::Receiver<bool>) {
    if state.config.public_url.is_none() {
        tracing::info!("websub disabled: OXI_FEED_PUBLIC_URL is not set");
        return;
    }
    loop {
        if let Err(error) = maintain(&state).await {
            tracing::error!(%error, "websub maintenance failed");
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

#[derive(sqlx::FromRow)]
struct CallbackFeed {
    secret: String,
    topic: String,
    state: Option<String>,
}

async fn callback_feed(
    state: &AppState,
    feed_id: i64,
    secret: &str,
) -> AppResult<Option<CallbackFeed>> {
    let feed = sqlx::query_as::<_, CallbackFeed>(
        "SELECT websub_secret AS secret, COALESCE(websub_topic, url) AS topic,
                websub_state AS state
         FROM feeds WHERE id = ? AND websub_secret IS NOT NULL",
    )
    .bind(feed_id)
    .fetch_optional(&state.db)
    .await?;
    Ok(feed.filter(|feed| auth::secure_eq(&feed.secret, secret)))
}

/// Query parameters of a hub's verification request.
#[derive(Deserialize)]
pub struct Verification {
    #[serde(rename = "hub.mode", default)]
    mode: String,
    #[serde(rename = "hub.topic", default)]
    topic: String,
    #[serde(rename = "hub.challenge", default)]
    challenge: String,
    #[serde(rename = "hub.lease_seconds", default)]
    lease_seconds: Option<i64>,
}

fn not_found() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

/// `GET /websub/{feed_id}/{secret}`: the hub confirms a (un)subscription we
/// requested by having us echo its challenge.
///
/// # Errors
///
/// Returns a database error when the feed cannot be read or updated.
pub async fn verify(
    State(state): State<AppState>,
    Path((feed_id, secret)): Path<(i64, String)>,
    Query(query): Query<Verification>,
) -> AppResult<Response> {
    let Some(feed) = callback_feed(&state, feed_id, &secret).await? else {
        return Ok(not_found());
    };
    let pending = feed.state.as_deref();
    match query.mode.as_str() {
        "subscribe"
            if query.topic == feed.topic && matches!(pending, Some("pending" | "active")) =>
        {
            let lease = query
                .lease_seconds
                .unwrap_or(LEASE_SECS)
                .clamp(60, 365 * 86_400);
            sqlx::query(
                "UPDATE feeds SET websub_state = 'active', websub_lease_until = ? WHERE id = ?",
            )
            .bind(now() + lease)
            .bind(feed_id)
            .execute(&state.db)
            .await?;
            tracing::info!(feed_id, lease, "websub subscription verified");
            Ok(challenge(query.challenge))
        }
        "unsubscribe" if query.topic == feed.topic && pending == Some("unsubscribing") => {
            sqlx::query(
                "UPDATE feeds SET websub_state = NULL, websub_secret = NULL,
                   websub_lease_until = NULL WHERE id = ?",
            )
            .bind(feed_id)
            .execute(&state.db)
            .await?;
            Ok(challenge(query.challenge))
        }
        "denied" => {
            sqlx::query("UPDATE feeds SET websub_state = 'failed' WHERE id = ?")
                .bind(feed_id)
                .execute(&state.db)
                .await?;
            Ok(StatusCode::OK.into_response())
        }
        _ => Ok(not_found()),
    }
}

fn challenge(challenge: String) -> Response {
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        challenge,
    )
        .into_response()
}

/// Checks `X-Hub-Signature: <algorithm>=<hex HMAC of the body>`.
#[must_use]
pub fn signature_valid(secret: &str, body: &[u8], header: Option<&str>) -> bool {
    fn verify<M: Mac + KeyInit>(secret: &str, body: &[u8], expected: &[u8]) -> bool {
        let Ok(mut mac) = <M as KeyInit>::new_from_slice(secret.as_bytes()) else {
            return false;
        };
        mac.update(body);
        mac.verify_slice(expected).is_ok()
    }
    let Some((algorithm, hex)) = header.and_then(|value| value.trim().split_once('=')) else {
        return false;
    };
    let Some(expected) = decode_hex(hex) else {
        return false;
    };
    match algorithm.to_ascii_lowercase().as_str() {
        "sha1" => verify::<Hmac<sha1::Sha1>>(secret, body, &expected),
        "sha256" => verify::<Hmac<sha2::Sha256>>(secret, body, &expected),
        "sha384" => verify::<Hmac<sha2::Sha384>>(secret, body, &expected),
        "sha512" => verify::<Hmac<sha2::Sha512>>(secret, body, &expected),
        _ => false,
    }
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    let hex = hex.trim();
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(hex.get(index..index + 2)?, 16).ok())
        .collect()
}

/// `POST /websub/{feed_id}/{secret}`: a hub delivers new content. Deliveries
/// with a missing or wrong signature are acknowledged (as the protocol
/// requires) but ignored.
///
/// The body is only read once the path secret matched, so unknown callers
/// cannot make the server buffer documents.
///
/// # Errors
///
/// Returns a database error when storing fails.
pub async fn deliver(
    State(state): State<AppState>,
    Path((feed_id, secret)): Path<(i64, String)>,
    headers: HeaderMap,
    body: Body,
) -> AppResult<Response> {
    let Some(feed) = callback_feed(&state, feed_id, &secret).await? else {
        // Unknown callback: 410 tells the hub to stop delivering.
        return Ok(StatusCode::GONE.into_response());
    };
    let Ok(body) = axum::body::to_bytes(body, state.config.max_feed_bytes).await else {
        return Ok(StatusCode::PAYLOAD_TOO_LARGE.into_response());
    };
    let signature = headers
        .get("x-hub-signature")
        .and_then(|value| value.to_str().ok());
    if !signature_valid(&feed.secret, &body, signature) {
        tracing::warn!(feed_id, "websub delivery with an invalid signature ignored");
        state.metrics.websub_rejected.inc();
        return Ok(StatusCode::ACCEPTED.into_response());
    }
    if let Some(new) = crate::feed::store_pushed(&state, feed_id, Vec::from(body)).await? {
        state.metrics.websub_deliveries.inc();
        tracing::info!(feed_id, new, "websub delivery stored");
    } else {
        tracing::info!(feed_id, "websub delivery was not a feed");
    }
    Ok(StatusCode::ACCEPTED.into_response())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::fmt::Write as _;

    use hmac::{Hmac, KeyInit, Mac};

    use super::signature_valid;

    #[test]
    fn signatures_are_checked_per_algorithm() {
        let body = b"<feed/>";
        let mut mac = <Hmac<sha1::Sha1> as KeyInit>::new_from_slice(b"secret").unwrap();
        mac.update(body);
        let hex = mac
            .finalize()
            .into_bytes()
            .iter()
            .fold(String::new(), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            });
        assert!(signature_valid(
            "secret",
            body,
            Some(&format!("sha1={hex}"))
        ));
        assert!(!signature_valid(
            "other",
            body,
            Some(&format!("sha1={hex}"))
        ));
        assert!(!signature_valid(
            "secret",
            b"<feed>x</feed>",
            Some(&format!("sha1={hex}"))
        ));
        assert!(!signature_valid("secret", body, Some("md5=00")));
        assert!(!signature_valid("secret", body, None));
        assert!(!signature_valid("secret", body, Some("sha256=zz")));
    }
}
