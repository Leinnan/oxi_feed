#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::similar_names,
    clippy::format_collect,
    clippy::needless_pass_by_value,
    missing_docs
)]

//! Importing a FreshRSS export ZIP: subscriptions, settings, entries with
//! their reading state, and how later fetches treat the imported entries.

mod common;

use std::io::Write as _;

use axum::http::StatusCode;
use oxi_feed::{feed, retention, scheduler};
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const READ: &str = "user/-/state/com.google/read";
const UNREAD: &str = "user/-/state/com.google/unread";
const STARRED: &str = "user/-/state/com.google/starred";

/// One exported item in FreshRSS's `toGReader('freshrss')` shape.
fn item(
    feed_url: &str,
    guid: &str,
    link: &str,
    title: &str,
    categories: &[&str],
) -> serde_json::Value {
    let mut all = vec!["user/-/state/com.google/reading-list"];
    all.extend_from_slice(categories);
    json!({
        "frss:id": "1700000000000001",
        "id": "tag:google.com,2005:reader/item/00060a2b3c4d5e6f",
        "guid": guid,
        "crawlTimeMsec": "1760000000000",
        "timestampUsec": "1760000000000000",
        "published": 1_759_990_000,
        "title": title,
        "author": "Jane &amp; John",
        "canonical": [{ "href": link }],
        "alternate": [{ "href": link, "type": "text/html" }],
        "categories": all,
        "origin": { "streamId": "feed/3", "title": "Origin title", "htmlUrl": "https://site/", "feedUrl": feed_url },
        "content": { "content": format!("<p>Body of {title} <script>bad()</script></p>") },
    })
}

fn articles(items: Vec<serde_json::Value>) -> String {
    json!({
        "id": "user/admin/state/org.freshrss/all",
        "title": "List of articles",
        "author": "admin",
        "items": items,
    })
    .to_string()
}

fn zip(files: &[(&str, String)]) -> Vec<u8> {
    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, content) in files {
            writer.start_file(*name, options).unwrap();
            writer.write_all(content.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
    }
    buffer.into_inner()
}

fn rss(items: &[(&str, &str, &str)]) -> String {
    let items: String = items
        .iter()
        .map(|(guid, link, title)| {
            format!(
                "<item><guid isPermaLink=\"false\">{guid}</guid><title>{title}</title><link>{link}</link>\
                 <description>&lt;p&gt;Body of {title}&lt;/p&gt;</description>\
                 <pubDate>Tue, 10 Jun 2025 04:00:00 GMT</pubDate></item>"
            )
        })
        .collect();
    format!(
        r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Feed</title><link>https://site/</link>{items}</channel></rss>"#
    )
}

/// A FreshRSS-like export for two feeds served by `server`, plus a starred
/// entry of a feed that no longer exists.
fn export(server: &MockServer) -> Vec<u8> {
    let base = server.uri();
    let alpha = format!("{base}/alpha.xml");
    let beta = format!("{base}/beta.xml");
    let opml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<opml version="2.0" xmlns:frss="https://freshrss.org/opml">
<head><title>FreshRSS</title></head>
<body>
  <outline text="Tech">
    <outline text="Alpha Blog" type="rss" xmlUrl="{alpha}" htmlUrl="{base}/"
      frss:cssFullContent="article" frss:filtersActionRead="intitle:sponsored&#10;two words"/>
  </outline>
  <outline text="Beta" type="rss" xmlUrl="{beta}" frss:ttl="-1"/>
</body>
</opml>"#
    );
    let alpha_items = articles(vec![
        item(
            &alpha,
            "alpha-1",
            &format!("{base}/posts/a1"),
            "Alpha one",
            &[READ],
        ),
        item(
            &alpha,
            "alpha-2",
            &format!("{base}/posts/a2"),
            "Alpha two",
            &[UNREAD],
        ),
        item(
            &alpha,
            "alpha-3",
            &format!("{base}/posts/a3"),
            "Alpha three",
            &[READ, STARRED, "user/-/label/Later"],
        ),
    ]);
    // FreshRSS keyed this entry differently from the feed's own guid.
    let beta_items = articles(vec![item(
        &beta,
        "beta-legacy-1",
        &format!("{base}/posts/b1"),
        "Beta one",
        &[READ],
    )]);
    let starred = articles(vec![
        item(
            "https://gone.example/feed.xml",
            "gone-1",
            "https://gone.example/posts/1",
            "Gone but starred",
            &[READ, STARRED, "user/-/label/Archive"],
        ),
        item(
            &alpha,
            "alpha-3",
            &format!("{base}/posts/a3"),
            "Alpha three",
            &[READ, STARRED],
        ),
    ]);
    zip(&[
        ("feeds_2026-10-27.opml.xml", opml),
        ("feed_2026-10-27_1_3.json", alpha_items),
        ("feed_2026-10-27_2_4.json", beta_items),
        ("starred_2026-10-27.json", starred),
        ("README.txt", "not part of the export".into()),
    ])
}

async fn feed_server() -> MockServer {
    let server = MockServer::start().await;
    let base = server.uri();
    Mock::given(method("GET"))
        .and(path("/alpha.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            rss(&[
                ("alpha-1", &format!("{base}/posts/a1"), "Alpha one"),
                ("alpha-2", &format!("{base}/posts/a2"), "Alpha two"),
                ("alpha-3", &format!("{base}/posts/a3"), "Alpha three"),
                ("alpha-4", &format!("{base}/posts/a4"), "Alpha four"),
            ]),
            "application/rss+xml",
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/beta.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            rss(&[("beta-1", &format!("{base}/posts/b1"), "Beta one")]),
            "application/rss+xml",
        ))
        .mount(&server)
        .await;
    server
}

/// The test client sends bodies as strings; binary uploads go through the
/// router directly.
async fn upload_bytes(
    app: &common::TestApp,
    client: &mut common::Client,
    bytes: &[u8],
    options: &[&str],
) -> (StatusCode, String) {
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;
    // Fetch a page first so the client has a CSRF token and session cookie.
    let page = client.get("/subscriptions").await;
    assert_eq!(page.status, StatusCode::OK);
    let boundary = "----oxifeedtestboundary";
    let csrf = client.csrf.clone().unwrap_or_default();
    let mut body = Vec::new();
    let mut push = |header: String, value: &[u8]| {
        body.extend_from_slice(format!("--{boundary}\r\n{header}\r\n\r\n").as_bytes());
        body.extend_from_slice(value);
        body.extend_from_slice(b"\r\n");
    };
    push(
        "Content-Disposition: form-data; name=\"csrf_token\"".into(),
        csrf.as_bytes(),
    );
    for option in options {
        push(
            format!("Content-Disposition: form-data; name=\"{option}\""),
            b"on",
        );
    }
    push(
        "Content-Disposition: form-data; name=\"export\"; filename=\"export.zip\"\r\nContent-Type: application/zip".into(),
        bytes,
    );
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let response = app
        .router
        .clone()
        .oneshot(
            axum::http::Request::post("/import/freshrss")
                .header("cookie", client.cookie_header())
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(axum::body::Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let text = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&text).into_owned())
}

/// Waits for the user's latest import job and returns `(status, counters,
/// error)`.
async fn wait_for_job(app: &common::TestApp) -> (String, serde_json::Value, Option<String>) {
    // Up to 20 s: parallel test runs can starve the import task.
    for _ in 0..800 {
        let row: Option<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT status, counters_json, error FROM import_jobs ORDER BY id DESC LIMIT 1",
        )
        .fetch_optional(&app.state.db)
        .await
        .unwrap();
        if let Some((status, counters, error)) = row
            && status != "running"
        {
            return (status, serde_json::from_str(&counters).unwrap(), error);
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("import did not finish");
}

async fn state_of(app: &common::TestApp, user: &str, title: &str) -> Option<(bool, bool)> {
    sqlx::query_as(
        "SELECT st.is_read, st.is_starred FROM entry_states st
         JOIN entries e ON e.id = st.entry_id JOIN users u ON u.id = st.user_id
         WHERE u.username = ? AND e.title = ?",
    )
    .bind(user)
    .bind(title)
    .fetch_optional(&app.state.db)
    .await
    .unwrap()
}

async fn scalar(app: &common::TestApp, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(&app.state.db)
        .await
        .unwrap()
}

const ALL: &[&str] = &["read_state", "starred_labels", "settings"];

#[tokio::test]
async fn a_freshrss_export_brings_feeds_settings_and_reading_state() {
    let server = feed_server().await;
    let app = common::app().await;
    let mut admin = app.admin().await;
    // Bob already follows Alpha: the import must not hand him old entries.
    let mut bob = app.user(&mut admin, "bob").await;
    let bob_id: i64 = scalar(&app, "SELECT id FROM users WHERE username = 'bob'").await;
    feed::subscribe_deferred(
        &app.state,
        bob_id,
        &format!("{}/alpha.xml", server.uri()),
        None,
        None,
    )
    .await
    .unwrap();

    let (status, _) = upload_bytes(&app, &mut admin, &export(&server), ALL).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (status, counters, error) = wait_for_job(&app).await;
    assert_eq!(status, "done", "{error:?}");
    assert_eq!(counters["feeds_added"], 2);
    assert_eq!(counters["feeds_muted"], 1);
    assert_eq!(counters["entries_imported"], 5);
    // "Alpha three" is in its feed's file and in the starred file: counted once.
    assert_eq!(counters["entries_matched"], 0);
    assert_eq!(counters["starred"], 2);
    assert_eq!(counters["labelled"], 2);
    assert_eq!(counters["marked_read"], 4);
    assert_eq!(counters["filters_converted"], 1);
    assert_eq!(counters["filters_skipped"], 1);
    assert_eq!(counters["ignored_files"], 1);
    assert_eq!(counters["files"], 4);

    // Subscriptions, category and settings.
    let (category, full_content): (Option<String>, bool) = sqlx::query_as(
        "SELECT c.name, s.full_content FROM subscriptions s JOIN feeds f ON f.id = s.feed_id
         LEFT JOIN categories c ON c.id = s.category_id
         JOIN users u ON u.id = s.user_id
         WHERE u.username = 'admin' AND f.url LIKE '%/alpha.xml'",
    )
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert_eq!(category.as_deref(), Some("Tech"));
    assert!(full_content);
    let (field, pattern): (String, String) =
        sqlx::query_as("SELECT field, pattern FROM filter_rules")
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert_eq!((field.as_str(), pattern.as_str()), ("title", "sponsored"));

    // Reading state, stars and labels, for the importing user only.
    assert_eq!(
        state_of(&app, "admin", "Alpha one").await,
        Some((true, false))
    );
    assert_eq!(
        state_of(&app, "admin", "Alpha two").await,
        Some((false, false))
    );
    assert_eq!(
        state_of(&app, "admin", "Alpha three").await,
        Some((true, true))
    );
    assert_eq!(
        state_of(&app, "admin", "Gone but starred").await,
        Some((true, true))
    );
    assert_eq!(
        state_of(&app, "admin", "Beta one").await,
        Some((true, false))
    );
    assert_eq!(state_of(&app, "bob", "Alpha one").await, None);
    let labels: Vec<String> = sqlx::query_scalar("SELECT name FROM tags ORDER BY name")
        .fetch_all(&app.state.db)
        .await
        .unwrap();
    assert_eq!(labels, ["Archive", "Later"]);
    // Sanitized like fetched content; entities decoded in plain text.
    let (content, author): (String, String) =
        sqlx::query_as("SELECT content_html, author FROM entries WHERE title = 'Alpha one'")
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert!(!content.contains("<script"));
    assert_eq!(author, "Jane & John");
    // The starred entry of the vanished feed is visible under Starred.
    assert!(
        admin
            .get("/starred")
            .await
            .body
            .contains("Gone but starred")
    );
    // The upload was removed and the job card shows the summary.
    let leftovers = std::fs::read_dir(oxi_feed::freshrss::imports_dir(&app.state))
        .unwrap()
        .count();
    assert_eq!(leftovers, 0);
    let page = admin.get("/subscriptions").await;
    assert!(
        page.body.contains("FreshRSS import finished"),
        "{}",
        page.body
    );

    // Fetching the feeds now recognizes the imported entries.
    sqlx::query("UPDATE feeds SET next_fetch_at = 0, locked_at = NULL")
        .execute(&app.state.db)
        .await
        .unwrap();
    scheduler::refresh_due(&app.state).await.unwrap();
    assert_eq!(
        state_of(&app, "admin", "Alpha one").await,
        Some((true, false))
    );
    assert_eq!(
        state_of(&app, "admin", "Alpha three").await,
        Some((true, true))
    );
    assert_eq!(
        state_of(&app, "admin", "Alpha four").await,
        Some((false, false))
    );
    // Beta's entry was adopted by link: no duplicate, still read.
    assert_eq!(
        scalar(
            &app,
            "SELECT count(*) FROM entries WHERE url LIKE '%/posts/b1'"
        )
        .await,
        1
    );
    assert_eq!(
        state_of(&app, "admin", "Beta one").await,
        Some((true, false))
    );
    let (guid, imported): (String, bool) =
        sqlx::query_as("SELECT guid, imported FROM entries WHERE url LIKE '%/posts/b1'")
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert_eq!((guid.as_str(), imported), ("beta-1", false));

    // Importing the same export again changes nothing.
    let before = scalar(&app, "SELECT count(*) FROM entries").await;
    upload_bytes(&app, &mut admin, &export(&server), ALL).await;
    let (status, counters, _) = wait_for_job(&app).await;
    assert_eq!(status, "done");
    assert_eq!(counters["entries_imported"], 0);
    assert_eq!(scalar(&app, "SELECT count(*) FROM entries").await, before);
    assert_eq!(scalar(&app, "SELECT count(*) FROM filter_rules").await, 2);

    // Retention keeps the vanished feed: an entry of it is still starred.
    sqlx::query("UPDATE feeds SET created_at = created_at - 172800")
        .execute(&app.state.db)
        .await
        .unwrap();
    retention::purge(&app.state).await.unwrap();
    assert_eq!(
        state_of(&app, "admin", "Gone but starred").await,
        Some((true, true))
    );
    drop(bob.get("/").await);
}

#[tokio::test]
async fn options_limit_what_is_imported() {
    let server = feed_server().await;
    let app = common::app().await;
    let mut admin = app.admin().await;
    upload_bytes(&app, &mut admin, &export(&server), &["starred_labels"]).await;
    let (status, counters, _) = wait_for_job(&app).await;
    assert_eq!(status, "done");
    assert_eq!(counters["feeds_added"], 2);
    // Only the starred file: per-feed entries and settings are skipped.
    assert_eq!(state_of(&app, "admin", "Alpha one").await, None);
    assert_eq!(
        state_of(&app, "admin", "Alpha three")
            .await
            .map(|state| state.1),
        Some(true)
    );
    assert_eq!(scalar(&app, "SELECT count(*) FROM filter_rules").await, 0);
    assert_eq!(
        scalar(
            &app,
            "SELECT count(*) FROM subscriptions WHERE full_content = 1"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn bad_uploads_fail_cleanly() {
    let app = common::app_with(|config| config.import_max_bytes = 64 * 1024).await;
    let mut admin = app.admin().await;

    // A ZIP without export files.
    upload_bytes(
        &app,
        &mut admin,
        &zip(&[("notes.txt", "hello".into())]),
        ALL,
    )
    .await;
    let (status, _, error) = wait_for_job(&app).await;
    assert_eq!(status, "failed");
    assert!(error.unwrap().contains("no FreshRSS export files"));

    // Not an export at all.
    upload_bytes(&app, &mut admin, b"GIF89a binary", ALL).await;
    let (status, _, error) = wait_for_job(&app).await;
    assert_eq!(status, "failed");
    assert!(error.unwrap().contains("expected a FreshRSS export"));

    // Broken JSON inside an otherwise valid archive.
    upload_bytes(
        &app,
        &mut admin,
        &zip(&[("feed_x_1_1.json", "{\"items\": [".into())]),
        ALL,
    )
    .await;
    let (status, _, error) = wait_for_job(&app).await;
    assert_eq!(status, "failed");
    assert!(error.unwrap().contains("invalid FreshRSS JSON"));

    // Too large for the configured limit.
    let (status, _) = upload_bytes(&app, &mut admin, &vec![b'x'; 200 * 1024], ALL).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    // A forged request without the CSRF token writes nothing.
    let mut stranger = app.client();
    stranger.login("admin", "admin-password").await;
    stranger.csrf = Some("forged".into());
    let (status, _) = upload_bytes_without_refresh(&app, &mut stranger, b"PK").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let leftovers =
        std::fs::read_dir(oxi_feed::freshrss::imports_dir(&app.state)).map_or(0, Iterator::count);
    assert_eq!(leftovers, 0);
}

#[tokio::test]
async fn a_compressed_bomb_is_refused() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    // 300 MiB of zeros compresses to well under a megabyte.
    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .large_file(true);
        writer.start_file("feed_bomb_1_1.json", options).unwrap();
        let block = vec![b' '; 1024 * 1024];
        for _ in 0..300 {
            writer.write_all(&block).unwrap();
        }
        writer.finish().unwrap();
    }
    let bytes = buffer.into_inner();
    assert!(bytes.len() < 4 * 1024 * 1024);
    upload_bytes(&app, &mut admin, &bytes, ALL).await;
    let (status, _, error) = wait_for_job(&app).await;
    assert_eq!(status, "failed");
    assert!(error.unwrap().contains("larger than"));
}

async fn upload_bytes_without_refresh(
    app: &common::TestApp,
    client: &mut common::Client,
    bytes: &[u8],
) -> (StatusCode, String) {
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;
    let boundary = "b";
    let csrf = client.csrf.clone().unwrap_or_default();
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"csrf_token\"\r\n\r\n{csrf}\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"export\"; filename=\"x.zip\"\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let response = app
        .router
        .clone()
        .oneshot(
            axum::http::Request::post("/import/freshrss")
                .header("cookie", client.cookie_header())
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(axum::body::Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let text = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&text).into_owned())
}

#[tokio::test]
async fn large_files_import_in_batches_and_count_repeats_once() {
    // More items than one storing batch, with the starred ones listed again
    // in the starred file.
    let app = common::app().await;
    let mut admin = app.admin().await;
    let feed_url = "https://bulk.example/feed.xml";
    let feed_items: Vec<serde_json::Value> = (0..1_200)
        .map(|i| {
            let mut categories = vec![if i % 2 == 0 { READ } else { UNREAD }];
            if i % 10 == 0 {
                categories.push(STARRED);
            }
            item(
                feed_url,
                &format!("bulk-{i}"),
                &format!("https://bulk.example/{i}"),
                &format!("Bulk {i}"),
                &categories,
            )
        })
        .collect();
    let starred_items: Vec<serde_json::Value> = (0..1_200)
        .step_by(10)
        .map(|i| {
            item(
                feed_url,
                &format!("bulk-{i}"),
                &format!("https://bulk.example/{i}"),
                &format!("Bulk {i}"),
                &[STARRED],
            )
        })
        .collect();
    let archive = zip(&[
        ("feed_2026-10-27_1_1.json", articles(feed_items)),
        ("starred_2026-10-27.json", articles(starred_items)),
    ]);
    upload_bytes(&app, &mut admin, &archive, ALL).await;
    let (status, counters, error) = wait_for_job(&app).await;
    assert_eq!(status, "done", "{error:?}");
    assert_eq!(counters["entries_imported"], 1_200);
    assert_eq!(counters["entries_matched"], 0);
    assert_eq!(counters["starred"], 120);
    assert_eq!(counters["marked_read"], 600);
    assert_eq!(scalar(&app, "SELECT count(*) FROM entries").await, 1_200);
    assert_eq!(
        scalar(
            &app,
            "SELECT count(*) FROM entry_states WHERE is_starred = 1"
        )
        .await,
        120
    );
    assert_eq!(
        state_of(&app, "admin", "Bulk 1199").await,
        Some((false, false))
    );
    assert_eq!(
        state_of(&app, "admin", "Bulk 1190").await,
        Some((true, true))
    );
}
