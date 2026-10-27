#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::similar_names,
    clippy::format_collect,
    clippy::too_many_lines,
    missing_docs
)]

mod common;

use axum::http::{Method, StatusCode};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

#[tokio::test]
async fn reader_lists_and_opens_entries() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    let (feed_id, ids) =
        common::seed_feed(&app, "admin", "https://a.example/feed", &["Alpha", "Beta"]).await;

    let page = admin.get("/").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("Alpha") && page.body.contains("Beta"));
    assert!(page.body.contains(&format!("/feeds/{feed_id}")));

    // Opening through htmx marks read, updates the list item out of band and
    // asks the sidebar to refresh its counts.
    let pane = admin.htmx_get(&format!("/entries/{}", ids[0])).await;
    assert_eq!(pane.status, StatusCode::OK);
    assert!(pane.body.contains("<p>Body of Alpha</p>"));
    assert!(pane.body.contains("hx-swap-oob"));
    assert_eq!(pane.headers.get("hx-trigger").unwrap(), "counts-changed");

    // The unread filter hides it now; "all" still shows it.
    let unread = admin.get("/").await;
    assert!(!unread.body.contains(&format!("id=\"item-{}\"", ids[0])));
    let all = admin.get("/?unread=0").await;
    assert!(all.body.contains(&format!("id=\"item-{}\"", ids[0])));

    // Direct navigation renders a full page.
    let page = admin.get(&format!("/entries/{}", ids[1])).await;
    assert!(page.body.contains("<!doctype html>"));
}

#[tokio::test]
async fn star_and_read_toggles_use_the_csrf_header() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    let (_, ids) = common::seed_feed(&app, "admin", "https://a.example/feed", &["Alpha"]).await;
    admin.get("/").await;

    let response = admin
        .htmx_post(&format!("/entries/{}/star", ids[0]), &[("value", "1")])
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    assert!(response.body.contains("★ Starred"));
    let starred = admin.get("/starred").await;
    assert!(starred.body.contains("Alpha"));

    let response = admin
        .htmx_post(&format!("/entries/{}/read", ids[0]), &[("value", "1")])
        .await;
    assert!(response.body.contains("Mark unread"));

    // Without the token the request is refused.
    let refused = admin
        .request(
            Method::POST,
            &format!("/entries/{}/read", ids[0]),
            &[
                ("content-type", "application/x-www-form-urlencoded"),
                ("hx-request", "true"),
            ],
            Some("value=0".into()),
        )
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn users_only_see_their_own_subscriptions() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    let mut bob = app.user(&mut admin, "bob").await;
    let (feed_id, ids) =
        common::seed_feed(&app, "admin", "https://a.example/feed", &["Secret"]).await;

    assert!(!bob.get("/").await.body.contains("Secret"));
    assert_eq!(
        bob.get(&format!("/feeds/{feed_id}")).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        bob.htmx_get(&format!("/entries/{}", ids[0])).await.status,
        StatusCode::NOT_FOUND
    );
    let response = bob
        .htmx_post(&format!("/entries/{}/read", ids[0]), &[("value", "1")])
        .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);

    // Both follow the same feed: read state stays per user.
    common::seed_feed(&app, "bob", "https://a.example/feed", &[]).await;
    sqlx::query("INSERT INTO entry_states (user_id, entry_id, feed_id, published_at) SELECT id, ?, ?, 0 FROM users WHERE username = 'bob'")
        .bind(ids[0])
        .bind(feed_id)
        .execute(&app.state.db)
        .await
        .unwrap();
    admin.htmx_get(&format!("/entries/{}", ids[0])).await;
    let unread_for_bob = bob.get("/").await;
    assert!(unread_for_bob.body.contains("Secret"));
}

#[tokio::test]
async fn mark_read_spares_entries_fetched_later() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    let (feed_id, _) = common::seed_feed(
        &app,
        "admin",
        "https://a.example/feed",
        &["Old one", "Old two"],
    )
    .await;
    common::seed_feed(&app, "admin", "https://b.example/feed", &["Other feed"]).await;
    sqlx::query("UPDATE entries SET fetched_at = unixepoch() - 100")
        .execute(&app.state.db)
        .await
        .unwrap();
    let (_, late) =
        common::seed_feed(&app, "admin", "https://a.example/feed", &["Late arrival"]).await;
    sqlx::query("UPDATE entries SET fetched_at = unixepoch() + 100 WHERE id = ?")
        .bind(late[0])
        .execute(&app.state.db)
        .await
        .unwrap();

    admin.get(&format!("/feeds/{feed_id}")).await;
    let now = time::OffsetDateTime::now_utc().unix_timestamp().to_string();
    let response = admin
        .post_form(
            "/mark-read",
            &[
                ("stream", &format!("feed:{feed_id}")),
                ("rendered_at", &now),
            ],
        )
        .await;
    assert_eq!(
        response.location(),
        Some(format!("/feeds/{feed_id}").as_str())
    );
    let page = admin.get("/").await;
    assert!(page.body.contains("Marked 2 entries as read"));
    assert!(!page.body.contains("Old one"));
    assert!(page.body.contains("Late arrival"));
    assert!(page.body.contains("Other feed"));
}

#[tokio::test]
async fn htmx_mark_read_returns_the_list_and_a_toast() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    let (feed_id, _) = common::seed_feed(
        &app,
        "admin",
        "https://a.example/feed",
        &["First", "Second"],
    )
    .await;
    let page = admin.get(&format!("/feeds/{feed_id}")).await;
    assert!(
        page.body.contains("(2) Feed https://a.example/feed"),
        "title carries the count"
    );
    let response = admin
        .htmx_post(
            "/mark-read",
            &[("stream", &format!("feed:{feed_id}")), ("unread", "1")],
        )
        .await;
    assert_eq!(response.status, StatusCode::OK);
    assert!(!response.body.contains("<!doctype html>"));
    assert!(response.body.contains("Nothing unread here"));
    assert!(response.body.contains(r#"id="rendered-at""#));
    assert!(response.body.contains(r#"hx-swap-oob="true""#));
    let trigger: serde_json::Value =
        serde_json::from_str(response.headers["hx-trigger"].to_str().unwrap()).unwrap();
    assert_eq!(trigger["toast"]["message"], "Marked 2 entries as read.");
    assert_eq!(trigger["counts-changed"], true);
    // No flash is left behind for the next full page.
    let page = admin.get("/").await;
    assert!(!page.body.contains("Marked 2 entries"));
}

#[tokio::test]
async fn search_finds_entries_by_words_and_prefix() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    common::seed_feed(
        &app,
        "admin",
        "https://a.example/feed",
        &["Rust async runtimes", "Gardening tips"],
    )
    .await;

    let results = admin.get("/search?q=runt").await;
    assert!(results.body.contains("Rust async runtimes"));
    assert!(!results.body.contains("Gardening tips"));
    let nothing = admin.get("/search?q=%22%29+OR+*").await;
    assert_eq!(nothing.status, StatusCode::OK);
    assert_eq!(admin.get("/search?q=").await.location(), Some("/"));
}

#[tokio::test]
async fn infinite_scroll_pages_through_entries() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    let titles: Vec<String> = (0..45).map(|i| format!("Entry number {i:02}")).collect();
    let refs: Vec<&str> = titles.iter().map(String::as_str).collect();
    common::seed_feed(&app, "admin", "https://a.example/feed", &refs).await;

    let first = admin.get("/").await;
    assert!(first.body.contains("Entry number 39"));
    assert!(!first.body.contains("Entry number 40"));
    let start = first.body.find("cursor=").unwrap() + "cursor=".len();
    let cursor: String = first.body[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    let next = admin
        .htmx_get(&format!("/?unread=1&cursor={cursor}&fragment=items"))
        .await;
    assert!(next.body.contains("Entry number 40"));
    assert!(next.body.contains("Entry number 44"));
    assert!(!next.body.contains("<!doctype html>"));
    assert!(!next.body.contains("Entry number 39"));
    // The first page ends in a sentinel that loads the next one; the last
    // page has none.
    assert!(first.body.contains("data-load-more"));
    assert!(first.body.contains(r#"hx-sync="this:drop""#));
    assert!(!next.body.contains("data-load-more"));
}

#[tokio::test]
async fn subscribing_through_the_ui() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<rss version="2.0"><channel><title>UI Feed</title><item><guid>1</guid><title>Hello from UI</title></item></channel></rss>"#,
            "application/rss+xml",
        ))
        .mount(&server)
        .await;
    let app = common::app().await;
    let mut admin = app.admin().await;
    admin.get("/subscriptions").await;
    let response = admin
        .post_form(
            "/subscriptions",
            &[
                ("url", &format!("{}/feed.xml", server.uri())),
                ("category_id", ""),
            ],
        )
        .await;
    let location = response.location().unwrap().to_owned();
    assert!(location.starts_with("/feeds/"), "{location}");
    let page = admin.get(&location).await;
    assert!(page.body.contains("Subscribed to UI Feed"));
    assert!(page.body.contains("Hello from UI"));

    // A failed subscribe re-renders the form with the address kept.
    let response = admin
        .post_form("/subscriptions", &[("url", "ftp://nope.example/x")])
        .await;
    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(response.body.contains("only http and https are supported"));
    assert!(response.body.contains(r#"value="ftp://nope.example/x""#));
}

#[tokio::test]
async fn manual_refresh_skips_a_feed_the_worker_holds() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    let (feed_id, _) = common::seed_feed(&app, "admin", "https://held.example/feed", &["A"]).await;
    sqlx::query("UPDATE feeds SET locked_at = unixepoch() WHERE id = ?")
        .bind(feed_id)
        .execute(&app.state.db)
        .await
        .unwrap();
    admin.get(&format!("/feeds/{feed_id}")).await;
    let response = admin
        .post_form(&format!("/feeds/{feed_id}/refresh"), &[])
        .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    let page = admin.get(&format!("/feeds/{feed_id}")).await;
    assert!(
        page.body.contains("being refreshed right now"),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn categories_group_and_filter_feeds() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    let (feed_id, _) =
        common::seed_feed(&app, "admin", "https://a.example/feed", &["In tech"]).await;
    common::seed_feed(&app, "admin", "https://b.example/feed", &["Elsewhere"]).await;
    admin.get("/subscriptions").await;
    admin.post_form("/categories", &[("name", "Tech")]).await;
    let category_id: i64 = sqlx::query_scalar("SELECT id FROM categories WHERE name = 'Tech'")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    admin.get("/subscriptions").await;
    admin
        .post_form(
            &format!("/subscriptions/{feed_id}"),
            &[
                ("title", "My Tech"),
                ("category_id", &category_id.to_string()),
            ],
        )
        .await;
    let page = admin.get(&format!("/categories/{category_id}")).await;
    assert!(page.body.contains("In tech"));
    assert!(!page.body.contains("Elsewhere"));
    assert!(page.body.contains("My Tech"));

    let sidebar = admin
        .htmx_get(&format!("/sidebar?stream=category:{category_id}"))
        .await;
    assert!(sidebar.body.contains("Tech"));
    assert!(sidebar.body.contains("text-accent"));

    admin.get("/subscriptions").await;
    admin
        .post_form(&format!("/categories/{category_id}/delete"), &[])
        .await;
    assert_eq!(
        admin
            .get(&format!("/categories/{category_id}"))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    // Unsubscribing removes the feed's entries from the reader.
    admin.get("/subscriptions").await;
    admin
        .post_form(&format!("/subscriptions/{feed_id}/unsubscribe"), &[])
        .await;
    assert!(!admin.get("/").await.body.contains("In tech"));
}

#[tokio::test]
async fn opml_import_and_export() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    admin.get("/subscriptions").await;
    let token = admin.csrf.clone().unwrap();
    let opml = r#"<?xml version="1.0"?><opml version="2.0"><body>
<outline text="News"><outline text="One" xmlUrl="https://one.example/feed"/></outline>
<outline text="Two" xmlUrl="https://two.example/rss"/>
<outline text="Bad" xmlUrl="javascript:alert(1)"/>
</body></opml>"#;
    let boundary = "XBOUNDARYX";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"csrf_token\"\r\n\r\n{token}\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"opml\"; filename=\"subs.opml\"\r\nContent-Type: text/xml\r\n\r\n{opml}\r\n\
         --{boundary}--\r\n"
    );
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let response = admin
        .request(
            Method::POST,
            "/import",
            &[("content-type", content_type.as_str())],
            Some(body),
        )
        .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", response.body);
    let page = admin.get("/subscriptions").await;
    assert!(
        page.body.contains("Imported 2 feeds, 1 invalid"),
        "{}",
        page.body
    );
    assert!(page.body.contains("https://one.example/feed"));

    let export = admin.get("/export.opml").await;
    assert_eq!(export.status, StatusCode::OK);
    assert!(export.body.contains(r#"xmlUrl="https://one.example/feed""#));
    assert!(
        export
            .body
            .contains(r#"<outline text="News" title="News">"#)
    );
}

#[tokio::test]
async fn id_lists_keep_order_and_ignore_duplicates_and_unknown_ids() {
    let app = common::app().await;
    let _admin = app.admin().await;
    let (_, ids) =
        common::seed_feed(&app, "admin", "https://a.example/feed", &["A", "B", "C"]).await;
    let user_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    let db = &app.state.db;
    let requested = [ids[2], 999_999, ids[0], ids[2]];
    let details = oxi_feed::reader::entries_by_ids(db, user_id, &requested)
        .await
        .unwrap();
    let titles: Vec<&str> = details
        .iter()
        .map(|detail| detail.row.title.as_str())
        .collect();
    assert_eq!(titles, ["C", "A"]);
    assert!(
        oxi_feed::reader::entries_by_ids(db, user_id, &[])
            .await
            .unwrap()
            .is_empty()
    );

    assert_eq!(
        oxi_feed::reader::set_read(db, user_id, &[], true)
            .await
            .unwrap(),
        0
    );
    let changed = oxi_feed::reader::set_read(db, user_id, &[ids[0], ids[0], ids[1]], true)
        .await
        .unwrap();
    assert_eq!(changed, 2);
    let changed = oxi_feed::reader::set_starred(db, user_id, &[ids[1], 424_242], true)
        .await
        .unwrap();
    assert_eq!(changed, 1);
}

#[tokio::test]
async fn first_page_fragments_refresh_the_mark_all_timestamp() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    common::seed_feed(&app, "admin", "https://a.example/feed", &["Alpha"]).await;

    // Pull-to-refresh reloads the first page: the mark-all form must then
    // cover everything it shows.
    let fresh = admin.htmx_get("/?unread=0&fragment=items").await;
    assert_eq!(fresh.status, StatusCode::OK);
    assert!(fresh.body.contains("Alpha"));
    assert!(fresh.body.contains(r#"id="rendered-at""#));

    // Later pages extend the list and leave it alone.
    let later = admin
        .htmx_get("/?unread=0&fragment=items&cursor=1700000000-1")
        .await;
    assert_eq!(later.status, StatusCode::OK);
    assert!(!later.body.contains(r#"id="rendered-at""#));

    // Starred has no mark-all form to update.
    let starred = admin.htmx_get("/starred?fragment=items").await;
    assert!(!starred.body.contains(r#"id="rendered-at""#));
}

#[tokio::test]
async fn standalone_entry_page_links_back_instead_of_stepping() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    let (feed_id, ids) =
        common::seed_feed(&app, "admin", "https://a.example/feed", &["Alpha"]).await;

    // Direct navigation has no list or pane: Back is a link to the feed and
    // there are no next/previous buttons.
    let page = admin.get(&format!("/entries/{}", ids[0])).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains(&format!(
        r#"<a class="icon-btn lg:hidden" href="/feeds/{feed_id}""#
    )));
    assert!(!page.body.contains("data-entry-step"));
    assert!(!page.body.contains("data-close-pane"));

    // The reader pane keeps them.
    let pane = admin.htmx_get(&format!("/entries/{}", ids[0])).await;
    assert!(pane.body.contains("data-entry-step"));
    assert!(pane.body.contains("data-close-pane"));
}
