//! HTTP retrieval of feed documents: conditional requests, size and time
//! limits, and redirects followed manually so every hop passes the
//! destination policy.

use std::{net::IpAddr, sync::Arc, time::Duration};

use reqwest::{StatusCode, header, redirect};
use url::{Host, Url};

use crate::{AppState, net_policy};

const MAX_REDIRECTS: usize = 5;
const ACCEPT: &str = "application/rss+xml, application/atom+xml, application/feed+json, \
    application/json;q=0.9, application/xml;q=0.9, text/xml;q=0.9, text/html;q=0.8, */*;q=0.5";

/// Validators from the previous successful fetch.
#[derive(Debug, Default, Clone)]
pub struct Validators {
    /// `ETag` returned last time.
    pub etag: Option<String>,
    /// `Last-Modified` returned last time.
    pub last_modified: Option<String>,
}

/// A downloaded document.
#[derive(Debug)]
pub struct Fetched {
    /// URL the document was finally served from.
    pub final_url: Url,
    /// Set when every redirect hop was permanent: the feed has moved.
    pub moved_to: Option<Url>,
    /// Raw, still encoded body.
    pub body: Vec<u8>,
    /// `Content-Type` header, if any.
    pub content_type: Option<String>,
    /// Validators for the next conditional request.
    pub validators: Validators,
    /// WebSub hub and topic advertised in `Link` headers, which take
    /// precedence over links in the document.
    pub websub_links: (Option<String>, Option<String>),
    /// Hex digest of the body, to recognize a document fetched before.
    pub body_hash: String,
}

/// Result of a fetch that reached the server.
#[derive(Debug)]
// One value per fetch, consumed right away: boxing would only add an
// allocation.
#[allow(clippy::large_enum_variant)]
pub enum Outcome {
    /// `304 Not Modified`.
    NotModified {
        /// Set when every redirect hop was permanent.
        moved_to: Option<Url>,
    },
    /// A fresh document.
    Fetched(Fetched),
}

/// Why a fetch failed.
#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    /// The URL is malformed or not http(s).
    #[error("invalid feed URL: {0}")]
    InvalidUrl(String),
    /// The destination resolved only to forbidden addresses.
    #[error("{0}")]
    Blocked(#[from] net_policy::PolicyError),
    /// The server answered with an error status.
    #[error("server answered HTTP {status}")]
    Status {
        /// HTTP status code.
        status: u16,
        /// Seconds from a `Retry-After` header.
        retry_after: Option<i64>,
    },
    /// The document exceeds `OXI_FEED_MAX_FEED_BYTES`.
    #[error("feed exceeds the {0} byte limit")]
    TooLarge(usize),
    /// More than five redirects.
    #[error("too many redirects")]
    TooManyRedirects,
    /// Connection, TLS or timeout failure.
    #[error("request failed: {0}")]
    Network(String),
}

impl FetchError {
    /// Seconds the server asked us to wait, if it did.
    #[must_use]
    pub fn retry_after(&self) -> Option<i64> {
        match self {
            Self::Status { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

/// Parses and validates a user-supplied feed URL. A missing scheme defaults
/// to `https://`.
///
/// # Errors
///
/// Returns [`FetchError::InvalidUrl`] for non-http(s) or host-less URLs.
pub fn parse_url(raw: &str) -> Result<Url, FetchError> {
    let raw = raw.trim();
    let candidate = if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("https://{raw}")
    };
    let mut url =
        Url::parse(&candidate).map_err(|error| FetchError::InvalidUrl(error.to_string()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(FetchError::InvalidUrl(
            "only http and https are supported".into(),
        ));
    }
    if url.host().is_none() {
        return Err(FetchError::InvalidUrl("the URL has no host".into()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(FetchError::InvalidUrl(
            "credentials in feed URLs are not supported".into(),
        ));
    }
    url.set_fragment(None);
    Ok(url)
}

/// Checks a URL whose host is an IP literal; such hosts never reach the
/// client's policy resolver. Names are checked by that resolver at connect
/// time.
pub(crate) fn check_ip_literal(state: &AppState, url: &Url) -> Result<(), FetchError> {
    let ip = match url.host() {
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip),
        Some(Host::Domain(_)) => return Ok(()),
        None => return Err(FetchError::InvalidUrl("the URL has no host".into())),
    };
    if state.config.allow_private_feeds || net_policy::is_allowed_destination(ip) {
        Ok(())
    } else {
        Err(net_policy::PolicyError::Blocked.into())
    }
}

/// Builds the shared feed client. Connections and TLS sessions are pooled
/// across fetches; every new connection resolves through
/// [`net_policy::PolicyResolver`].
///
/// # Errors
///
/// Returns a description when the TLS backend cannot be initialized.
pub fn build_client(
    config: &crate::Config,
    resolver: Arc<dyn net_policy::Resolver>,
) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(redirect::Policy::none())
        .no_proxy()
        .timeout(Duration::from_secs(config.fetch_timeout_secs))
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(60))
        .user_agent(config.user_agent.as_str())
        .dns_resolver(Arc::new(net_policy::PolicyResolver::new(
            resolver,
            config.allow_private_feeds,
        )))
        .build()
        .map_err(|error| error.to_string())
}

/// Maps a transport error, recognizing destinations the policy refused.
fn network_error(error: reqwest::Error) -> FetchError {
    if let Some(policy) = net_policy::find_policy_error(&error) {
        return match policy {
            net_policy::PolicyError::Blocked => net_policy::PolicyError::Blocked.into(),
            net_policy::PolicyError::Resolution(host) => {
                net_policy::PolicyError::Resolution(host.clone()).into()
            }
        };
    }
    FetchError::Network(error.without_url().to_string())
}

fn header_string(headers: &header::HeaderMap, name: header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// `(hub, self)` URLs from `Link: <url>; rel="hub"` headers, resolved against
/// the document URL.
fn websub_links(headers: &header::HeaderMap, base: &Url) -> (Option<String>, Option<String>) {
    let (mut hub, mut topic) = (None, None);
    for value in headers.get_all(header::LINK) {
        let Ok(value) = value.to_str() else { continue };
        for link in value.split(',') {
            let mut parts = link.split(';');
            let Some(target) = parts
                .next()
                .map(str::trim)
                .and_then(|target| target.strip_prefix('<')?.strip_suffix('>'))
                .and_then(|target| base.join(target).ok())
                .filter(|url| matches!(url.scheme(), "http" | "https"))
            else {
                continue;
            };
            for parameter in parts {
                let Some((key, rels)) = parameter.split_once('=') else {
                    continue;
                };
                if !key.trim().eq_ignore_ascii_case("rel") {
                    continue;
                }
                for rel in rels.trim().trim_matches('"').split_whitespace() {
                    match rel.to_ascii_lowercase().as_str() {
                        "hub" if hub.is_none() => hub = Some(target.to_string()),
                        "self" if topic.is_none() => topic = Some(target.to_string()),
                        _ => {}
                    }
                }
            }
        }
    }
    (hub, topic)
}

/// Seconds to wait from a `Retry-After` value: delta seconds or an HTTP
/// date (dates in the past mean "now").
fn parse_retry_after(value: &str, now: std::time::SystemTime) -> Option<i64> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<i64>() {
        return Some(seconds.max(0));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    let wait = at.duration_since(now).unwrap_or_default();
    Some(i64::try_from(wait.as_secs()).unwrap_or(i64::MAX))
}

/// Fetches `url`, sending the validators for a conditional request.
///
/// # Errors
///
/// Returns a [`FetchError`] for invalid or forbidden destinations, error
/// statuses, oversized bodies, redirect loops and network failures.
pub async fn fetch(
    state: &AppState,
    url: &Url,
    validators: &Validators,
) -> Result<Outcome, FetchError> {
    fetch_limited(state, url, validators, state.config.max_feed_bytes).await
}

/// [`fetch`] with an explicit body size limit (web pages and icons use
/// smaller limits than feeds).
///
/// # Errors
///
/// As [`fetch`].
pub async fn fetch_limited(
    state: &AppState,
    url: &Url,
    validators: &Validators,
    limit: usize,
) -> Result<Outcome, FetchError> {
    let mut current = url.clone();
    let mut all_permanent = true;
    for _ in 0..=MAX_REDIRECTS {
        check_ip_literal(state, &current)?;
        let mut request = state
            .http
            .get(current.clone())
            .header(header::ACCEPT, ACCEPT);
        if let Some(etag) = &validators.etag {
            request = request.header(header::IF_NONE_MATCH, etag);
        }
        if let Some(modified) = &validators.last_modified {
            request = request.header(header::IF_MODIFIED_SINCE, modified);
        }
        let mut response = request.send().await.map_err(network_error)?;
        let status = response.status();

        if status.is_redirection() && status != StatusCode::NOT_MODIFIED {
            let location = header_string(response.headers(), header::LOCATION)
                .ok_or_else(|| FetchError::Network("redirect without Location".into()))?;
            let next = current
                .join(&location)
                .map_err(|error| FetchError::InvalidUrl(error.to_string()))?;
            if !matches!(next.scheme(), "http" | "https") {
                return Err(FetchError::InvalidUrl("redirect to a non-http URL".into()));
            }
            all_permanent &= matches!(
                status,
                StatusCode::MOVED_PERMANENTLY | StatusCode::PERMANENT_REDIRECT
            );
            current = next;
            continue;
        }

        let moved_to = (all_permanent && current != *url).then(|| current.clone());
        if status == StatusCode::NOT_MODIFIED {
            return Ok(Outcome::NotModified { moved_to });
        }
        if !status.is_success() {
            let retry_after = header_string(response.headers(), header::RETRY_AFTER)
                .and_then(|value| parse_retry_after(&value, std::time::SystemTime::now()));
            return Err(FetchError::Status {
                status: status.as_u16(),
                retry_after,
            });
        }

        if response
            .content_length()
            .is_some_and(|length| length > limit as u64)
        {
            return Err(FetchError::TooLarge(limit));
        }
        let headers = response.headers().clone();
        // Sized up front when the length is known (uncompressed responses),
        // instead of growing by doubling to up to twice the body.
        let mut body = Vec::with_capacity(response.content_length().map_or(0, |length| {
            usize::try_from(length).unwrap_or(limit).min(limit)
        }));
        while let Some(chunk) = response.chunk().await.map_err(network_error)? {
            if body.len() + chunk.len() > limit {
                return Err(FetchError::TooLarge(limit));
            }
            body.extend_from_slice(&chunk);
        }
        let websub_links = websub_links(&headers, &current);
        let body_hash = blake3::hash(&body).to_hex().to_string();
        return Ok(Outcome::Fetched(Fetched {
            body_hash,
            final_url: current,
            moved_to,
            body,
            content_type: header_string(&headers, header::CONTENT_TYPE),
            websub_links,
            validators: Validators {
                etag: header_string(&headers, header::ETAG),
                last_modified: header_string(&headers, header::LAST_MODIFIED),
            },
        }));
    }
    Err(FetchError::TooManyRedirects)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::{parse_retry_after, parse_url, websub_links};

    #[test]
    fn websub_links_are_read_from_headers() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.append(
            reqwest::header::LINK,
            r#"<https://hub.example/>; rel="hub", </feed.xml>; rel="self""#
                .parse()
                .unwrap(),
        );
        let base = url::Url::parse("https://site.example/blog/feed").unwrap();
        assert_eq!(
            websub_links(&headers, &base),
            (
                Some("https://hub.example/".into()),
                Some("https://site.example/feed.xml".into())
            )
        );
        assert_eq!(
            websub_links(&reqwest::header::HeaderMap::new(), &base),
            (None, None)
        );
    }

    #[test]
    fn retry_after_accepts_seconds_and_dates() {
        let now = UNIX_EPOCH + Duration::from_mins(24_090_208); // 21 Oct 2015 07:28:00 GMT
        assert_eq!(parse_retry_after(" 120 ", now), Some(120));
        assert_eq!(parse_retry_after("-5", now), Some(0));
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 08:28:00 GMT", now),
            Some(3600)
        );
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 06:00:00 GMT", now),
            Some(0)
        );
        assert_eq!(parse_retry_after("soon", now), None);
    }

    #[test]
    fn urls_are_normalized_and_validated() {
        assert_eq!(
            parse_url("example.com/feed.xml").unwrap().as_str(),
            "https://example.com/feed.xml"
        );
        assert_eq!(
            parse_url(" http://example.com/a#frag ").unwrap().as_str(),
            "http://example.com/a"
        );
        assert!(parse_url("ftp://example.com/").is_err());
        assert!(parse_url("file:///etc/passwd").is_err());
        assert!(parse_url("https://user:pw@example.com/").is_err());
    }
}
