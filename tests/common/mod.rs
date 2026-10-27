//! Shared fixtures for the integration test suites.
//!
//! Kept as ordinary helper functions (not macros) so setup stays readable
//! and each suite only uses what it needs.

#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(missing_docs)]

use std::{collections::HashMap, sync::Arc};

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Method, Request, StatusCode, header},
};
use http_body_util::BodyExt;
use oxi_feed::{AppState, Config, router};
use tower::ServiceExt;

/// A fully wired application on a temporary on-disk database.
pub struct TestApp {
    pub state: AppState,
    pub router: Router,
    _dir: tempfile::TempDir,
}

pub fn test_config(database_url: String) -> Config {
    Config {
        database_url,
        background_workers: false,
        allow_private_feeds: true,
        ..Config::default()
    }
}

pub async fn app() -> TestApp {
    app_with(|_| {}).await
}

pub async fn app_with(adjust: impl FnOnce(&mut Config)) -> TestApp {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}/test.db?mode=rwc", dir.path().display());
    let mut config = test_config(url);
    adjust(&mut config);
    let db = oxi_feed::connect(&config.database_url).await.unwrap();
    let state = AppState::new(config, db).await.unwrap();
    TestApp {
        router: router(state.clone()),
        state,
        _dir: dir,
    }
}

impl TestApp {
    pub fn client(&self) -> Client {
        Client {
            app: self.router.clone(),
            cookies: HashMap::new(),
            csrf: None,
        }
    }

    /// Creates the administrator through `/bootstrap` and returns a signed-in
    /// client.
    pub async fn admin(&self) -> Client {
        let mut client = self.client();
        client.bootstrap("admin", "admin-password").await;
        client
    }

    /// Creates a regular user directly and returns a signed-in client.
    pub async fn user(&self, admin: &mut Client, username: &str) -> Client {
        let response = admin
            .post_form(
                "/admin/users",
                &[("username", username), ("password", "user-password")],
            )
            .await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", response.body);
        let mut client = self.client();
        client.login(username, "user-password").await;
        client
    }
}

/// A decoded response.
pub struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

impl Response {
    pub fn location(&self) -> Option<&str> {
        self.headers
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|error| panic!("invalid JSON ({error}): {}", self.body))
    }
}

/// Minimal browser: keeps cookies and the last seen CSRF token.
pub struct Client {
    app: Router,
    cookies: HashMap<String, String>,
    pub csrf: Option<String>,
}

impl Client {
    /// The `Cookie` header this client would send.
    pub fn cookie_header(&self) -> String {
        self.cookies
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    pub async fn request(
        &mut self,
        method: Method,
        uri: &str,
        headers: &[(&str, &str)],
        body: Option<String>,
    ) -> Response {
        let mut builder = Request::builder().method(method).uri(uri);
        if !self.cookies.is_empty() {
            let cookie = self
                .cookies
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join("; ");
            builder = builder.header(header::COOKIE, cookie);
        }
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let request = builder
            .body(body.map_or_else(Body::empty, Body::from))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        for value in response.headers().get_all(header::SET_COOKIE) {
            let raw = value.to_str().unwrap();
            let pair = raw.split(';').next().unwrap();
            let (name, value) = pair.split_once('=').unwrap();
            let expired = raw.contains("Max-Age=0") || value.is_empty();
            if expired {
                self.cookies.remove(name);
            } else {
                self.cookies.insert(name.to_owned(), value.to_owned());
            }
        }
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8_lossy(&bytes).into_owned();
        if let Some(token) = extract_csrf(&body) {
            self.csrf = Some(token);
        }
        Response {
            status,
            headers,
            body,
        }
    }

    pub async fn get(&mut self, uri: &str) -> Response {
        self.request(Method::GET, uri, &[], None).await
    }

    pub async fn htmx_get(&mut self, uri: &str) -> Response {
        self.request(Method::GET, uri, &[("hx-request", "true")], None)
            .await
    }

    /// Posts a urlencoded form with the current CSRF token added.
    pub async fn post_form(&mut self, uri: &str, fields: &[(&str, &str)]) -> Response {
        let token = self.csrf.clone().unwrap_or_default();
        let mut all: Vec<(&str, &str)> = vec![("csrf_token", token.as_str())];
        all.extend_from_slice(fields);
        let body = serde_urlencoded::to_string(&all).unwrap();
        self.request(
            Method::POST,
            uri,
            &[("content-type", "application/x-www-form-urlencoded")],
            Some(body),
        )
        .await
    }

    /// Posts like htmx does: CSRF in the header, `HX-Request` set.
    pub async fn htmx_post(&mut self, uri: &str, fields: &[(&str, &str)]) -> Response {
        let token = self.csrf.clone().unwrap_or_default();
        let body = serde_urlencoded::to_string(fields).unwrap();
        self.request(
            Method::POST,
            uri,
            &[
                ("content-type", "application/x-www-form-urlencoded"),
                ("hx-request", "true"),
                ("x-csrf-token", token.as_str()),
            ],
            Some(body),
        )
        .await
    }

    pub async fn bootstrap(&mut self, username: &str, password: &str) {
        self.get("/bootstrap").await;
        let response = self
            .post_form(
                "/bootstrap",
                &[("username", username), ("password", password)],
            )
            .await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", response.body);
        self.get("/settings").await;
    }

    pub async fn login(&mut self, username: &str, password: &str) {
        self.get("/login").await;
        let response = self
            .post_form("/login", &[("username", username), ("password", password)])
            .await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", response.body);
        self.get("/settings").await;
    }
}

fn extract_csrf(body: &str) -> Option<String> {
    for marker in [
        r#"name="csrf_token" value=""#,
        r#"name="csrf-token" content=""#,
    ] {
        if let Some(start) = body.find(marker) {
            let rest = &body[start + marker.len()..];
            let token = &rest[..rest.find('"')?];
            if !token.is_empty() {
                return Some(token.to_owned());
            }
        }
    }
    None
}

/// Seeds a feed with `titles` as entries (newest first) and subscribes
/// `username` to it. Returns `(feed_id, entry_ids)`.
pub async fn seed_feed(
    app: &TestApp,
    username: &str,
    url: &str,
    titles: &[&str],
) -> (i64, Vec<i64>) {
    let db = &app.state.db;
    let user_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = ?")
        .bind(username)
        .fetch_one(db)
        .await
        .unwrap();
    let feed_id: i64 = sqlx::query_scalar(
        "INSERT INTO feeds (url, title, next_fetch_at) VALUES (?, ?, unixepoch() + 3600)
         ON CONFLICT(url) DO UPDATE SET url = excluded.url RETURNING id",
    )
    .bind(url)
    .bind(format!("Feed {url}"))
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query("INSERT OR IGNORE INTO subscriptions (user_id, feed_id) VALUES (?, ?)")
        .bind(user_id)
        .bind(feed_id)
        .execute(db)
        .await
        .unwrap();
    let mut ids = Vec::new();
    for (index, title) in titles.iter().enumerate() {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO entries (feed_id, guid_hash, guid, url, title, summary, content_html,
               content_hash, published_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, 'h', unixepoch() - ?) RETURNING id",
        )
        .bind(feed_id)
        .bind(format!("{url}{title}"))
        .bind(format!("{url}{title}"))
        .bind(format!("https://example.com/{index}"))
        .bind(*title)
        .bind(format!("Summary of {title}"))
        .bind(format!("<p>Body of {title}</p>"))
        .bind(i64::try_from(index).unwrap() * 60)
        .fetch_one(db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO entry_states (user_id, entry_id, feed_id, published_at)
             SELECT ?, id, feed_id, published_at FROM entries WHERE id = ?",
        )
        .bind(user_id)
        .bind(id)
        .execute(db)
        .await
        .unwrap();
        ids.push(id);
    }
    index_for_search(app).await;
    (feed_id, ids)
}

/// Rebuilds the search index after entries were inserted directly (the
/// application indexes entries in `store_entries`, not by trigger).
pub async fn index_for_search(app: &TestApp) {
    sqlx::query("INSERT INTO entries_fts (entries_fts) VALUES ('rebuild')")
        .execute(&app.state.db)
        .await
        .unwrap();
}

/// Resolver that pins every lookup to one address so tests never touch real
/// DNS.
pub struct Pinned(pub std::net::IpAddr);

impl oxi_feed::Resolver for Pinned {
    fn resolve(&self, _host: String, _port: u16) -> oxi_feed::net_policy::BoxResolveFuture {
        let ip = self.0;
        Box::pin(async move { Ok(vec![ip]) })
    }
}

pub fn pinned(ip: &str) -> Arc<dyn oxi_feed::Resolver> {
    Arc::new(Pinned(ip.parse().unwrap()))
}
