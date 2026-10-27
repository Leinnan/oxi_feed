#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::similar_names,
    clippy::format_collect,
    clippy::too_many_lines,
    missing_docs
)]

mod common;

use oxi_feed::{feed, retention, scheduler};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

fn rss(items: &[(&str, &str)]) -> String {
    let items: String = items
        .iter()
        .map(|(guid, title)| {
            format!(
                "<item><guid>{guid}</guid><title>{title}</title><link>https://example.com/{guid}</link>\
                 <description>&lt;p&gt;{title} body&lt;/p&gt;</description>\
                 <pubDate>Tue, 10 Jun 2025 04:00:00 GMT</pubDate></item>"
            )
        })
        .collect();
    format!(
        r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Test Feed</title><link>https://example.com/</link>{items}</channel></rss>"#
    )
}

async fn user(app: &common::TestApp, name: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO users (username, display_name, password_hash) VALUES (?, ?, 'x') RETURNING id",
    )
    .bind(name)
    .bind(name)
    .fetch_one(&app.state.db)
    .await
    .unwrap()
}

async fn count(app: &common::TestApp, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(&app.state.db)
        .await
        .unwrap()
}

async fn make_due(app: &common::TestApp) {
    sqlx::query("UPDATE feeds SET next_fetch_at = 0")
        .execute(&app.state.db)
        .await
        .unwrap();
}

#[tokio::test]
async fn subscribing_stores_entries_and_states() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(rss(&[("a", "Alpha"), ("b", "Beta")]), "application/rss+xml"),
        )
        .mount(&server)
        .await;
    let app = common::app().await;
    let alice = user(&app, "alice").await;

    let url = format!("{}/feed.xml", server.uri());
    let result = feed::subscribe(&app.state, alice, &url, None)
        .await
        .unwrap();
    assert_eq!(result.title, "Test Feed");
    assert!(!result.already_subscribed);
    assert_eq!(count(&app, "SELECT count(*) FROM entries").await, 2);
    assert_eq!(
        count(&app, "SELECT count(*) FROM entry_states WHERE is_read = 0").await,
        2
    );
    // Stored entries are indexed for search.
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM entries_fts WHERE entries_fts MATCH 'beta'"
        )
        .await,
        1
    );

    // Subscribing again is idempotent and does not refetch.
    let again = feed::subscribe(&app.state, alice, &url, None)
        .await
        .unwrap();
    assert!(again.already_subscribed);

    // A second user shares the feed and gets the backlog without a fetch.
    let bob = user(&app, "bob").await;
    feed::subscribe(&app.state, bob, &url, None).await.unwrap();
    assert_eq!(count(&app, "SELECT count(*) FROM feeds").await, 1);
    assert_eq!(count(&app, "SELECT count(*) FROM entry_states").await, 4);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn conditional_requests_and_new_entries_on_refresh() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .and(header("if-none-match", "\"v1\""))
        .respond_with(ResponseTemplate::new(304))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"v1\"")
                .set_body_raw(rss(&[("a", "Alpha")]), "application/rss+xml"),
        )
        .up_to_n_times(1)
        .with_priority(2)
        .mount(&server)
        .await;
    let app = common::app().await;
    let alice = user(&app, "alice").await;
    let url = format!("{}/feed.xml", server.uri());
    let subscribed = feed::subscribe(&app.state, alice, &url, None)
        .await
        .unwrap();

    make_due(&app).await;
    let reports = scheduler::refresh_due(&app.state).await.unwrap();
    assert_eq!(reports.len(), 1);
    assert!(reports[0].not_modified, "{reports:?}");

    // The feed changes: a new entry appears and an old one is edited.
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            rss(&[("a", "Alpha v2"), ("c", "Gamma")]),
            "application/rss+xml",
        ))
        .mount(&server)
        .await;
    sqlx::query("UPDATE entry_states SET is_read = 1")
        .execute(&app.state.db)
        .await
        .unwrap();
    make_due(&app).await;
    let report = feed::refresh_feed(&app.state, subscribed.feed_id)
        .await
        .unwrap();
    assert_eq!(report.new_entries, 1);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM entries WHERE title = 'Alpha v2'"
        )
        .await,
        1
    );
    // Editing does not resurrect read state; only the new entry is unread.
    assert_eq!(
        count(&app, "SELECT count(*) FROM entry_states WHERE is_read = 0").await,
        1
    );
}

#[tokio::test]
async fn permanent_redirects_move_the_feed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/old.xml"))
        .respond_with(ResponseTemplate::new(301).insert_header("location", "/new.xml"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/new.xml"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(rss(&[("a", "Alpha")]), "application/rss+xml"),
        )
        .mount(&server)
        .await;
    let app = common::app().await;
    let alice = user(&app, "alice").await;
    feed::subscribe(
        &app.state,
        alice,
        &format!("{}/old.xml", server.uri()),
        None,
    )
    .await
    .unwrap();
    let stored: String = sqlx::query_scalar("SELECT url FROM feeds")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(stored, format!("{}/new.xml", server.uri()));
}

#[tokio::test]
async fn html_pages_are_searched_for_feeds() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<!doctype html><html><head><link rel="alternate" type="application/atom+xml" href="/atom"></head></html>"#,
            "text/html; charset=utf-8",
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/atom"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<feed xmlns="http://www.w3.org/2005/Atom"><title>Atom Site</title><id>x</id><entry><id>e</id><title>E</title></entry></feed>"#,
            "application/atom+xml",
        ))
        .mount(&server)
        .await;
    let app = common::app().await;
    let alice = user(&app, "alice").await;
    let result = feed::subscribe(&app.state, alice, &format!("{}/", server.uri()), None)
        .await
        .unwrap();
    assert_eq!(result.title, "Atom Site");
}

#[tokio::test]
async fn invalid_and_oversized_documents_are_rejected() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/big.xml"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("x".repeat(5000), "application/rss+xml"),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/plain"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("hello", "text/plain"))
        .mount(&server)
        .await;
    let app = common::app_with(|config| config.max_feed_bytes = 1000).await;
    let alice = user(&app, "alice").await;
    let error = feed::subscribe(
        &app.state,
        alice,
        &format!("{}/big.xml", server.uri()),
        None,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("byte limit"), "{error}");
    let error = feed::subscribe(&app.state, alice, &format!("{}/plain", server.uri()), None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("not a valid feed"), "{error}");
    assert_eq!(count(&app, "SELECT count(*) FROM subscriptions").await, 0);
}

#[tokio::test]
async fn private_destinations_are_blocked_by_default() {
    let server = MockServer::start().await;
    let app = common::app_with(|config| config.allow_private_feeds = false).await;
    let alice = user(&app, "alice").await;
    let error = feed::subscribe(
        &app.state,
        alice,
        &format!("{}/feed.xml", server.uri()),
        None,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("private network"), "{error}");

    // Names resolving to internal addresses are blocked too.
    let pinned = app
        .state
        .clone()
        .with_resolver(common::pinned("169.254.169.254"))
        .unwrap();
    let error = feed::subscribe(&pinned, alice, "http://metadata.example/feed", None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("private network"), "{error}");
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn failures_back_off_and_recover() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(rss(&[("a", "Alpha")]), "application/rss+xml"),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let app = common::app().await;
    let alice = user(&app, "alice").await;
    let feed = feed::subscribe(
        &app.state,
        alice,
        &format!("{}/feed.xml", server.uri()),
        None,
    )
    .await
    .unwrap();
    server.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "7200"))
        .mount(&server)
        .await;

    let report = feed::refresh_feed(&app.state, feed.feed_id).await.unwrap();
    assert!(report.error.unwrap().contains("503"));
    let (errors, next, now): (i64, i64, i64) =
        sqlx::query_as("SELECT error_count, next_fetch_at, unixepoch() FROM feeds WHERE id = ?")
            .bind(feed.feed_id)
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert_eq!(errors, 1);
    assert!(next - now >= 7199, "Retry-After must be honoured");

    // Locked or not-yet-due feeds are not claimed.
    assert!(
        scheduler::claim_due(&app.state, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn retention_keeps_unread_starred_and_recent_entries() {
    let app = common::app_with(|config| config.retention_days = 1).await;
    let alice = user(&app, "alice").await;
    let feed_id: i64 =
        sqlx::query_scalar("INSERT INTO feeds (url) VALUES ('https://x.example/f') RETURNING id")
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    sqlx::query("INSERT INTO subscriptions (user_id, feed_id) VALUES (?, ?)")
        .bind(alice)
        .bind(feed_id)
        .execute(&app.state.db)
        .await
        .unwrap();
    // 60 old entries, all read, gone from the feed; one starred, one unread.
    for i in 0..60_i64 {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO entries (feed_id, guid_hash, guid, content_hash, published_at, last_seen_at)
             VALUES (?, ?, ?, 'h', unixepoch() - 864000 - ?, unixepoch() - 864000) RETURNING id",
        )
        .bind(feed_id)
        .bind(format!("g{i}"))
        .bind(format!("g{i}"))
        .bind(i)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
        let (read, starred) = match i {
            58 => (1, 1),
            59 => (0, 0),
            _ => (1, 0),
        };
        sqlx::query("INSERT INTO entry_states (user_id, entry_id, feed_id, is_read, is_starred) VALUES (?, ?, ?, ?, ?)")
            .bind(alice)
            .bind(id)
            .bind(feed_id)
            .bind(read)
            .bind(starred)
            .execute(&app.state.db)
            .await
            .unwrap();
    }
    common::index_for_search(&app).await;
    let purged = retention::purge(&app.state).await.unwrap();
    // The newest 50 stay, plus the starred and the unread one.
    assert_eq!(purged.entries, 8);
    assert_eq!(count(&app, "SELECT count(*) FROM entries").await, 52);
}

#[tokio::test]
async fn retention_keeps_the_newest_entries_of_each_feed() {
    let app = common::app_with(|config| config.retention_days = 1).await;
    let alice = user(&app, "alice").await;
    // Old, read entries no longer listed: 70 in one feed, 30 in another.
    for (url, entries) in [
        ("https://big.example/f", 70_i64),
        ("https://small.example/f", 30),
    ] {
        let feed_id: i64 = sqlx::query_scalar("INSERT INTO feeds (url) VALUES (?) RETURNING id")
            .bind(url)
            .fetch_one(&app.state.db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO subscriptions (user_id, feed_id) VALUES (?, ?)")
            .bind(alice)
            .bind(feed_id)
            .execute(&app.state.db)
            .await
            .unwrap();
        for i in 0..entries {
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO entries (feed_id, guid_hash, guid, content_hash, published_at, last_seen_at)
                 VALUES (?, ?, ?, 'h', unixepoch() - 864000 - ?, unixepoch() - 864000) RETURNING id",
            )
            .bind(feed_id)
            .bind(format!("g{i}"))
            .bind(format!("g{i}"))
            .bind(i)
            .fetch_one(&app.state.db)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO entry_states (user_id, entry_id, feed_id, is_read) VALUES (?, ?, ?, 1)",
            )
            .bind(alice)
            .bind(id)
            .bind(feed_id)
            .execute(&app.state.db)
            .await
            .unwrap();
        }
    }
    common::index_for_search(&app).await;
    let purged = retention::purge(&app.state).await.unwrap();
    // Only the big feed's 20 oldest go; each feed keeps its newest 50.
    assert_eq!(purged.entries, 20);
    let oldest_left: i64 = sqlx::query_scalar(
        "SELECT max(CAST(substr(guid, 2) AS INTEGER)) FROM entries e
         JOIN feeds f ON f.id = e.feed_id WHERE f.url = 'https://big.example/f'",
    )
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert_eq!(oldest_left, 49);
    assert_eq!(count(&app, "SELECT count(*) FROM entries").await, 80);
}

#[tokio::test]
async fn concurrent_refreshes_and_reader_writes_do_not_fail() {
    let server = MockServer::start().await;
    let items: Vec<(String, String)> = (0..200)
        .map(|index| (format!("g{index}"), format!("Item {index}")))
        .collect();
    let refs: Vec<(&str, &str)> = items
        .iter()
        .map(|(guid, title)| (guid.as_str(), title.as_str()))
        .collect();
    let body = rss(&refs);
    for index in 0..8 {
        Mock::given(method("GET"))
            .and(path(format!("/feed{index}.xml")))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(body.clone(), "application/rss+xml"),
            )
            .mount(&server)
            .await;
    }
    let app = common::app().await;
    let alice = user(&app, "alice").await;
    for index in 0..8 {
        feed::subscribe_deferred(
            &app.state,
            alice,
            &format!("{}/feed{index}.xml", server.uri()),
            None,
            None,
        )
        .await
        .unwrap();
    }
    // Refresh all eight feeds while the reader keeps marking entries read.
    let state = app.state.clone();
    let writer = tokio::spawn(async move {
        for _ in 0..50 {
            oxi_feed::reader::mark_stream_read(
                &state.db,
                alice,
                &oxi_feed::reader::Stream::All,
                None,
            )
            .await
            .unwrap();
            tokio::task::yield_now().await;
        }
    });
    let reports = scheduler::refresh_due(&app.state).await.unwrap();
    writer.await.unwrap();
    assert_eq!(reports.len(), 8);
    assert!(reports.iter().all(|report| report.error.is_none()));
    assert_eq!(count(&app, "SELECT count(*) FROM entries").await, 1600);
    assert_eq!(count(&app, "SELECT count(*) FROM entry_states").await, 1600);
}

#[tokio::test]
async fn identical_bodies_are_not_parsed_again_but_keep_entries_fresh() {
    let server = MockServer::start().await;
    // No validators: every poll downloads the same document.
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(rss(&[("a", "Alpha"), ("b", "Beta")]), "application/rss+xml"),
        )
        .up_to_n_times(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            rss(&[("a", "Alpha"), ("b", "Beta"), ("c", "Gamma")]),
            "application/rss+xml",
        ))
        .mount(&server)
        .await;
    let app = common::app().await;
    let alice = user(&app, "alice").await;
    let url = format!("{}/feed.xml", server.uri());
    let feed_id = feed::subscribe(&app.state, alice, &url, None)
        .await
        .unwrap()
        .feed_id;

    // Age the entries, then poll the identical document.
    sqlx::query("UPDATE entries SET last_seen_at = last_seen_at - 1000")
        .execute(&app.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE feeds SET listed_at = listed_at - 1000")
        .execute(&app.state.db)
        .await
        .unwrap();
    let report = feed::refresh_feed(&app.state, feed_id).await.unwrap();
    assert!(
        report.not_modified,
        "identical body is treated as unchanged"
    );
    assert_eq!(report.new_entries, 0);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM entries WHERE last_seen_at >= unixepoch() - 5"
        )
        .await,
        2,
        "entries still listed are stamped"
    );

    // A changed document is processed normally.
    let report = feed::refresh_feed(&app.state, feed_id).await.unwrap();
    assert!(!report.not_modified);
    assert_eq!(report.new_entries, 1);
}

#[tokio::test]
async fn not_modified_responses_keep_listed_entries_fresh() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .and(header("if-none-match", "\"v1\""))
        .respond_with(ResponseTemplate::new(304))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"v1\"")
                .set_body_raw(rss(&[("a", "Alpha")]), "application/rss+xml"),
        )
        .mount(&server)
        .await;
    let app = common::app().await;
    let alice = user(&app, "alice").await;
    let feed_id = feed::subscribe(
        &app.state,
        alice,
        &format!("{}/feed.xml", server.uri()),
        None,
    )
    .await
    .unwrap()
    .feed_id;
    sqlx::query("UPDATE entries SET last_seen_at = last_seen_at - 5000")
        .execute(&app.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE feeds SET listed_at = listed_at - 5000")
        .execute(&app.state.db)
        .await
        .unwrap();
    let report = feed::refresh_feed(&app.state, feed_id).await.unwrap();
    assert!(report.not_modified);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM entries WHERE last_seen_at >= unixepoch() - 5"
        )
        .await,
        1
    );
}
