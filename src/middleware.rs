//! Access logging with trusted-proxy client IP resolution and the security
//! headers every first-party response carries.

use std::net::{IpAddr, SocketAddr};

use axum::{
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue},
    middleware::Next,
    response::Response,
};

use crate::AppState;

/// Logs one line per request, resolving the client IP via trusted proxies.
pub async fn access_log(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());
    let ip = peer.map(|peer| client_ip(&state.config.trusted_proxies, peer, request.headers()));
    let started = std::time::Instant::now();

    let response = next.run(request).await;
    state.metrics.http_response(response.status());
    // WebSub callback paths carry a secret: keep it out of the logs.
    let path = match path.strip_prefix("/websub/") {
        Some(rest) => format!("/websub/{}/…", rest.split('/').next().unwrap_or_default()),
        None => path,
    };

    tracing::info!(
        ip = ip.map(|ip| ip.to_string()).unwrap_or_default(),
        method = %method,
        path = %path,
        status = response.status().as_u16(),
        elapsed_ms = started.elapsed().as_millis(),
        "request"
    );
    response
}

/// Resolves the real client IP: when the peer is a trusted proxy, the
/// right-most untrusted `X-Forwarded-For` address wins.
#[must_use]
pub fn client_ip(trusted: &[IpAddr], peer: IpAddr, headers: &HeaderMap) -> IpAddr {
    if !trusted.contains(&peer) {
        return peer;
    }
    headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value
                .split(',')
                .rev()
                .filter_map(|item| item.trim().parse::<IpAddr>().ok())
                .find(|ip| !trusted.contains(ip))
        })
        .unwrap_or(peer)
}

/// Headers every first-party response carries. Images in entries come from
/// arbitrary hosts, so `img-src` and `media-src` are open; scripts, styles
/// and frames stay self-only.
pub fn security_header_values() -> [(HeaderName, HeaderValue); 4] {
    [
        (
            HeaderName::from_static("content-security-policy"),
            HeaderValue::from_static(
                "default-src 'self'; img-src * data:; media-src *; frame-src https://www.youtube-nocookie.com https://player.vimeo.com; base-uri 'self'; form-action 'self'; frame-ancestors 'none'; object-src 'none'",
            ),
        ),
        (
            HeaderName::from_static("x-content-type-options"),
            HeaderValue::from_static("nosniff"),
        ),
        (
            HeaderName::from_static("referrer-policy"),
            HeaderValue::from_static("same-origin"),
        ),
        (
            HeaderName::from_static("permissions-policy"),
            HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
        ),
    ]
}

/// Middleware inserting [`security_header_values`].
pub async fn security_headers(request: Request<Body>, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in security_header_values() {
        // A handler may set a stricter policy (served favicons do).
        if name == "content-security-policy" && headers.contains_key(&name) {
            continue;
        }
        headers.insert(name, value);
    }
    response
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::net::IpAddr;

    use axum::http::{HeaderMap, HeaderValue};

    use super::client_ip;

    #[test]
    fn forwarded_for_is_only_honoured_from_trusted_peers() {
        let proxy: IpAddr = "10.0.0.1".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("1.2.3.4, 5.6.7.8"),
        );
        assert_eq!(
            client_ip(&[proxy], proxy, &headers),
            "5.6.7.8".parse::<IpAddr>().unwrap()
        );
        let stranger: IpAddr = "9.9.9.9".parse().unwrap();
        assert_eq!(client_ip(&[proxy], stranger, &headers), stranger);
    }
}
