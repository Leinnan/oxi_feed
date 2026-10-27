#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::similar_names,
    clippy::format_collect,
    clippy::too_many_lines,
    missing_docs
)]

//! Filter rules, full articles, favicons, labels in the web UI, WebSub,
//! metrics, mark-read-on-scroll and prefetching.

mod common;

use axum::http::{Method, StatusCode};
use hmac::{Hmac, KeyInit, Mac};
use oxi_feed::{feed, scheduler, websub};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_string_contains, method, path},
};

fn rss(base: &str, items: &[(&str, &str)]) -> String {
    let items: String = items
        .iter()
        .map(|(guid, title)| {
            format!(
                "<item><guid>{guid}</guid><title>{title}</title><link>{base}/posts/{guid}</link>\
                 <description>Short excerpt of {title}.</description>\
                 <pubDate>Tue, 10 Jun 2025 04:00:00 GMT</pubDate></item>"
            )
        })
        .collect();
    format!(
        r#"<?xml version="1.0"?><rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom"><channel>
        <title>Extras Feed</title><link>{base}/</link>
        <atom:link rel="hub" href="{base}/hub"/><atom:link rel="self" href="{base}/feed.xml"/>
        {items}</channel></rss>"#
    )
}

fn article_page(title: &str) -> String {
    let paragraph = format!(
        "{title} is explained here in depth, with enough real sentences for the readability \
         extractor to recognise an article body rather than navigation or boilerplate. "
    );
    format!(
        "<html><head><title>{title}</title></head><body><nav><a href=\"/\">Home</a></nav>\
         <article><h1>{title}</h1><p>{0}</p><p>{0}</p><p>{0}</p></article>\
         <footer>Footer text</footer></body></html>",
        paragraph.repeat(2)
    )
}

async fn feed_server(items: &[(&str, &str)]) -> MockServer {
    let server = MockServer::start().await;
    let body = rss(&server.uri(), items);
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/rss+xml"))
        .mount(&server)
        .await;
    server
}

async fn subscribe_ui(admin: &mut common::Client, server: &MockServer) -> i64 {
    admin.get("/subscriptions").await;
    let response = admin
        .post_form(
            "/subscriptions",
            &[("url", &format!("{}/feed.xml", server.uri()))],
        )
        .await;
    let location = response.location().unwrap().to_owned();
    location.trim_start_matches("/feeds/").parse().unwrap()
}

async fn entry_id(app: &common::TestApp, title: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM entries WHERE title = ?")
        .bind(title)
        .fetch_one(&app.state.db)
        .await
        .unwrap()
}

async fn state_of(app: &common::TestApp, title: &str) -> (bool, bool) {
    sqlx::query_as(
        "SELECT st.is_read, st.is_starred FROM entry_states st
         JOIN entries e ON e.id = st.entry_id WHERE e.title = ?",
    )
    .bind(title)
    .fetch_one(&app.state.db)
    .await
    .unwrap()
}

#[tokio::test]
async fn filter_rules_apply_to_unread_and_new_entries() {
    let server = MockServer::start().await;
    let base = server.uri();
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            rss(&base, &[("a", "Sponsored: buy this"), ("b", "Real news")]),
            "application/rss+xml",
        ))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            rss(
                &base,
                &[
                    ("a", "Sponsored: buy this"),
                    ("b", "Real news"),
                    ("c", "More news today"),
                    ("d", "Another SPONSORED post"),
                ],
            ),
            "application/rss+xml",
        ))
        .mount(&server)
        .await;
    let app = common::app().await;
    let mut admin = app.admin().await;
    subscribe_ui(&mut admin, &server).await;

    // A rule applied right away to current unread entries.
    admin.get("/subscriptions").await;
    let response = admin
        .post_form(
            "/filters",
            &[
                ("scope", "all"),
                ("field", "title"),
                ("pattern", "sponsored"),
                ("action", "mark_read"),
                ("apply_now", "on"),
            ],
        )
        .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    let page = admin.get("/subscriptions").await;
    assert!(
        page.body.contains("matched 1 unread entry"),
        "{}",
        page.body
    );
    assert!(
        page.body
            .contains("“<span class=\"break-words\">sponsored</span>”")
    );
    assert_eq!(state_of(&app, "Sponsored: buy this").await, (true, false));
    assert_eq!(state_of(&app, "Real news").await, (false, false));

    // A rule for new entries only.
    admin
        .post_form(
            "/filters",
            &[
                ("scope", "all"),
                ("field", "any"),
                ("pattern", "news"),
                ("action", "star"),
            ],
        )
        .await;
    assert_eq!(state_of(&app, "Real news").await, (false, false));

    sqlx::query("UPDATE feeds SET next_fetch_at = 0")
        .execute(&app.state.db)
        .await
        .unwrap();
    scheduler::refresh_due(&app.state).await.unwrap();
    assert_eq!(state_of(&app, "More news today").await, (false, true));
    assert_eq!(
        state_of(&app, "Another SPONSORED post").await,
        (true, false)
    );

    // Invalid rules are refused; rules can be removed.
    admin.get("/subscriptions").await;
    admin
        .post_form(
            "/filters",
            &[
                ("scope", "feed:999"),
                ("field", "any"),
                ("pattern", "x"),
                ("action", "star"),
            ],
        )
        .await;
    let rule_id: i64 = sqlx::query_scalar("SELECT min(id) FROM filter_rules")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    admin.get("/subscriptions").await;
    let response = admin
        .post_form(&format!("/filters/{rule_id}/delete"), &[])
        .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM filter_rules")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn full_articles_are_extracted_for_subscribers_who_want_them() {
    let server = feed_server(&[("a", "Deep dive")]).await;
    Mock::given(method("GET"))
        .and(path("/posts/a"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(article_page("Deep dive"), "text/html"),
        )
        .mount(&server)
        .await;
    let app = common::app().await;
    let mut admin = app.admin().await;
    let feed_id = subscribe_ui(&mut admin, &server).await;
    let id = entry_id(&app, "Deep dive").await;

    // Nothing is extracted until a subscriber asks for full articles.
    assert_eq!(feed::extract::extract_pending(&app.state).await.unwrap(), 0);
    admin.get("/subscriptions").await;
    admin
        .post_form(
            &format!("/subscriptions/{feed_id}"),
            &[("title", ""), ("category_id", ""), ("full_content", "on")],
        )
        .await;
    assert_eq!(feed::extract::extract_pending(&app.state).await.unwrap(), 1);

    let pane = admin.htmx_get(&format!("/entries/{id}")).await;
    assert!(
        pane.body.contains("explained here in depth"),
        "{}",
        pane.body
    );
    assert!(pane.body.contains("Feed version"));
    assert!(!pane.body.contains("Footer text"));
    let feed_view = admin.htmx_get(&format!("/entries/{id}?view=feed")).await;
    assert!(feed_view.body.contains("Short excerpt of Deep dive"));
    assert!(feed_view.body.contains("Full article"));

    // Another user loads the article on demand.
    let mut bob = app.user(&mut admin, "bob").await;
    sqlx::query(
        "INSERT INTO subscriptions (user_id, feed_id) SELECT id, ? FROM users WHERE username = 'bob'",
    )
    .bind(feed_id)
    .execute(&app.state.db)
    .await
    .unwrap();
    feed::store::backfill_states(
        &app.state.db,
        sqlx::query_scalar("SELECT id FROM users WHERE username = 'bob'")
            .fetch_one(&app.state.db)
            .await
            .unwrap(),
        feed_id,
        50,
    )
    .await
    .unwrap();
    let plain = bob.htmx_get(&format!("/entries/{id}")).await;
    assert!(plain.body.contains("Short excerpt of Deep dive"));
    let full = bob.htmx_post(&format!("/entries/{id}/full"), &[]).await;
    assert_eq!(full.status, StatusCode::OK);
    assert!(full.body.contains("explained here in depth"));
    // The page was fetched once: the extract is shared.
    let fetches = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == "/posts/a")
        .count();
    assert_eq!(fetches, 1);
}

#[tokio::test]
async fn favicons_are_found_stored_and_served() {
    let server = feed_server(&[("a", "Iconic")]).await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<html><head><link rel="icon" type="image/png" href="/icon.png"></head></html>"#,
            "text/html",
        ))
        .mount(&server)
        .await;
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR fake image".to_vec();
    Mock::given(method("GET"))
        .and(path("/icon.png"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(png.clone(), "image/png"))
        .mount(&server)
        .await;
    let app = common::app().await;
    let mut admin = app.admin().await;
    let feed_id = subscribe_ui(&mut admin, &server).await;
    assert!(
        feed::icons::refresh_icon(&app.state, feed_id)
            .await
            .unwrap()
    );

    let page = admin.get("/").await;
    assert!(page.body.contains(&format!("/feeds/{feed_id}/icon?v=")));
    let icon = admin.get(&format!("/feeds/{feed_id}/icon")).await;
    assert_eq!(icon.status, StatusCode::OK);
    assert_eq!(icon.headers["content-type"], "image/png");
    assert!(
        icon.headers["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("sandbox")
    );
    // Non-subscribers get nothing.
    let mut bob = app.user(&mut admin, "bob").await;
    assert_eq!(
        bob.get(&format!("/feeds/{feed_id}/icon")).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn labels_in_the_web_reader() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    let (feed_id, ids) = common::seed_feed(
        &app,
        "admin",
        "https://a.example/feed",
        &["Keep me", "Other"],
    )
    .await;
    admin.get("/").await;
    let response = admin
        .htmx_post(
            &format!("/entries/{}/tags", ids[0]),
            &[("name", "Reading list")],
        )
        .await;
    assert_eq!(response.status, StatusCode::OK);
    assert!(response.body.contains("Reading list"));
    let tag_id: i64 = sqlx::query_scalar("SELECT id FROM tags")
        .fetch_one(&app.state.db)
        .await
        .unwrap();

    let stream = admin.get(&format!("/tags/{tag_id}")).await;
    assert!(stream.body.contains("Keep me"));
    assert!(!stream.body.contains(">Other<"));
    assert!(stream.body.contains(&format!("href=\"/tags/{tag_id}\"")));

    // Unsubscribing keeps labelled entries reachable.
    admin.get("/subscriptions").await;
    admin
        .post_form(&format!("/subscriptions/{feed_id}/unsubscribe"), &[])
        .await;
    let stream = admin.get(&format!("/tags/{tag_id}")).await;
    assert!(stream.body.contains("Keep me"));

    // Removing the label, then deleting it.
    admin
        .htmx_post(&format!("/entries/{}/tags/{tag_id}/delete", ids[0]), &[])
        .await;
    assert!(
        !admin
            .get(&format!("/tags/{tag_id}"))
            .await
            .body
            .contains("Keep me")
    );
    let response = admin
        .post_form(&format!("/tags/{tag_id}/delete"), &[])
        .await;
    assert_eq!(response.location(), Some("/"));
    assert_eq!(
        admin.get(&format!("/tags/{tag_id}")).await.status,
        StatusCode::NOT_FOUND
    );
}

fn sign(secret: &str, body: &str) -> String {
    let mut mac = <Hmac<sha2::Sha256> as KeyInit>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body.as_bytes());
    let hex: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("sha256={hex}")
}

#[tokio::test]
async fn websub_subscribes_verifies_and_accepts_signed_deliveries() {
    let server = feed_server(&[("a", "Polled entry")]).await;
    Mock::given(method("POST"))
        .and(path("/hub"))
        .and(body_string_contains("hub.mode=subscribe"))
        .respond_with(ResponseTemplate::new(202))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/hub"))
        .and(body_string_contains("hub.mode=unsubscribe"))
        .respond_with(ResponseTemplate::new(202))
        .mount(&server)
        .await;
    let app = common::app_with(|config| {
        config.public_url = Some("https://reader.example".parse().unwrap());
    })
    .await;
    let mut admin = app.admin().await;
    let feed_id = subscribe_ui(&mut admin, &server).await;

    // The hub gets a subscription request with our callback.
    assert_eq!(websub::maintain(&app.state).await.unwrap(), 1);
    let (secret, topic, state): (String, String, String) =
        sqlx::query_as("SELECT websub_secret, websub_topic, websub_state FROM feeds WHERE id = ?")
            .bind(feed_id)
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert_eq!(state, "pending");
    assert_eq!(topic, format!("{}/feed.xml", server.uri()));
    let hub_request = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .find(|request| request.url.path() == "/hub")
        .unwrap();
    let form: Vec<(String, String)> = serde_urlencoded::from_bytes(&hub_request.body).unwrap();
    assert!(form.contains(&(
        "hub.callback".into(),
        format!("https://reader.example/websub/{feed_id}/{secret}")
    )));
    assert!(form.contains(&("hub.secret".into(), secret.clone())));

    // Verification: wrong secret or topic is refused, the right one echoes.
    let mut hub = app.client();
    let query = |secret: &str, topic: &str| {
        format!(
            "/websub/{feed_id}/{secret}?hub.mode=subscribe&hub.topic={}&hub.challenge=c123&hub.lease_seconds=3600",
            serde_urlencoded::to_string([("t", topic)])
                .unwrap()
                .trim_start_matches("t=")
        )
    };
    assert_eq!(
        hub.get(&query("wrong", &topic)).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        hub.get(&query(&secret, "https://other.example/feed"))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let verified = hub.get(&query(&secret, &topic)).await;
    assert_eq!(verified.status, StatusCode::OK);
    assert_eq!(verified.body, "c123");
    let state: String = sqlx::query_scalar("SELECT websub_state FROM feeds WHERE id = ?")
        .bind(feed_id)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(state, "active");

    // A signed delivery is stored; a forged one is acknowledged and ignored.
    let delivery = rss(&server.uri(), &[("p", "Pushed entry")]);
    let callback = format!("/websub/{feed_id}/{secret}");
    let response = hub
        .request(
            Method::POST,
            &callback,
            &[
                ("content-type", "application/rss+xml"),
                ("x-hub-signature", &sign(&secret, &delivery)),
            ],
            Some(delivery.clone()),
        )
        .await;
    assert_eq!(response.status, StatusCode::ACCEPTED);
    assert_eq!(state_of(&app, "Pushed entry").await, (false, false));
    let forged = rss(&server.uri(), &[("f", "Forged entry")]);
    let response = hub
        .request(
            Method::POST,
            &callback,
            &[("x-hub-signature", &sign("guess", &forged))],
            Some(forged),
        )
        .await;
    assert_eq!(response.status, StatusCode::ACCEPTED);
    let forged_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM entries WHERE title = 'Forged entry'")
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert_eq!(forged_count, 0);
    assert_eq!(
        hub.request(Method::POST, "/websub/999/nope", &[], Some(delivery))
            .await
            .status,
        StatusCode::GONE
    );

    // Pushed feeds are polled less often.
    feed::refresh_feed(&app.state, feed_id).await.unwrap();
    let wait: i64 =
        sqlx::query_scalar("SELECT next_fetch_at - last_fetched_at FROM feeds WHERE id = ?")
            .bind(feed_id)
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert_eq!(wait, app.state.config.refresh_interval_secs * 6);

    // Once nobody follows the feed, the hub is told to stop.
    admin.get("/subscriptions").await;
    admin
        .post_form(&format!("/subscriptions/{feed_id}/unsubscribe"), &[])
        .await;
    assert_eq!(websub::maintain(&app.state).await.unwrap(), 1);
    let unsubscribe = format!(
        "/websub/{feed_id}/{secret}?hub.mode=unsubscribe&hub.topic={}&hub.challenge=bye",
        serde_urlencoded::to_string([("t", topic.as_str())])
            .unwrap()
            .trim_start_matches("t=")
    );
    assert_eq!(hub.get(&unsubscribe).await.body, "bye");
    let secret_left: Option<String> =
        sqlx::query_scalar("SELECT websub_secret FROM feeds WHERE id = ?")
            .bind(feed_id)
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert!(secret_left.is_none());
}

#[tokio::test]
async fn websub_and_metrics_are_off_without_configuration() {
    let app = common::app().await;
    assert_eq!(websub::maintain(&app.state).await.unwrap(), 0);
    let mut client = app.client();
    assert_eq!(client.get("/metrics").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn metrics_require_the_token() {
    let server = feed_server(&[("a", "Counted")]).await;
    let app = common::app_with(|config| config.metrics_token = Some("scrape-token".into())).await;
    let mut admin = app.admin().await;
    subscribe_ui(&mut admin, &server).await;
    sqlx::query("UPDATE feeds SET next_fetch_at = 0")
        .execute(&app.state.db)
        .await
        .unwrap();
    scheduler::refresh_due(&app.state).await.unwrap();

    let mut scraper = app.client();
    assert_eq!(
        scraper.get("/metrics").await.status,
        StatusCode::UNAUTHORIZED
    );
    let wrong = scraper
        .request(
            Method::GET,
            "/metrics",
            &[("authorization", "Bearer nope")],
            None,
        )
        .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    let metrics = scraper
        .request(
            Method::GET,
            "/metrics",
            &[("authorization", "Bearer scrape-token")],
            None,
        )
        .await;
    assert_eq!(metrics.status, StatusCode::OK);
    assert!(
        metrics
            .body
            .contains("oxi_feed_fetches_total{outcome=\"ok\"} 1"),
        "{}",
        metrics.body
    );
    assert!(metrics.body.contains("oxi_feed_feeds 1"));
    assert!(metrics.body.contains("oxi_feed_entries_new_total 0"));
    assert!(
        metrics
            .body
            .contains("oxi_feed_fetch_duration_seconds_count 1")
    );
    assert!(
        metrics
            .body
            .contains("oxi_feed_http_responses_total{class=\"3xx\"}")
    );
}

#[tokio::test]
async fn prefetch_has_no_side_effects_and_scrolling_marks_read() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    let (_, ids) = common::seed_feed(
        &app,
        "admin",
        "https://a.example/feed",
        &["First", "Second", "Third"],
    )
    .await;
    admin.get("/").await;
    let prefetched = admin
        .htmx_get(&format!("/entries/{}?prefetch=1", ids[0]))
        .await;
    assert!(prefetched.body.contains("Body of First"));
    assert!(!prefetched.body.contains("hx-swap-oob"));
    assert_eq!(state_of(&app, "First").await, (false, false));

    let ids_field = format!("{},{}", ids[0], ids[1]);
    let response = admin
        .htmx_post("/entries/mark-read", &[("ids", &ids_field)])
        .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    assert_eq!(response.headers["hx-trigger"], "counts-changed");
    assert_eq!(state_of(&app, "First").await, (true, false));
    assert_eq!(state_of(&app, "Second").await, (true, false));
    assert_eq!(state_of(&app, "Third").await, (false, false));

    // The preference is saved and exposed to the list.
    admin.get("/settings").await;
    admin
        .post_form(
            "/settings/preferences",
            &[("display_name", "Admin"), ("mark_read_on_scroll", "on")],
        )
        .await;
    assert!(
        admin
            .get("/")
            .await
            .body
            .contains("data-mark-on-scroll=\"1\"")
    );
}

#[tokio::test]
async fn applying_a_rule_now_reaches_every_unread_entry_past_one_page() {
    // More unread entries than one page of `apply_to_unread`.
    let app = common::app().await;
    app.admin().await;
    let titles: Vec<String> = (0..1_250)
        .map(|i| {
            if i % 5 == 0 {
                format!("Sponsored post {i}")
            } else {
                format!("Post {i}")
            }
        })
        .collect();
    let refs: Vec<&str> = titles.iter().map(String::as_str).collect();
    common::seed_feed(&app, "admin", "https://many.example/feed", &refs).await;
    let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    let rule = oxi_feed::filters::create(
        &app.state.db,
        admin_id,
        &oxi_feed::filters::NewRule {
            scope: "all",
            field: "title",
            pattern: "sponsored",
            action: "star",
        },
    )
    .await
    .unwrap();
    let changed = oxi_feed::filters::apply_to_unread(&app.state.db, &rule, 1_760_000_000)
        .await
        .unwrap();
    assert_eq!(changed, 250);
    let starred: i64 = sqlx::query_scalar("SELECT count(*) FROM entry_states WHERE is_starred = 1")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(starred, 250);
}
