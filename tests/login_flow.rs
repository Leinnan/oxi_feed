#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::similar_names,
    clippy::format_collect,
    clippy::too_many_lines,
    missing_docs
)]

mod common;

use axum::http::StatusCode;

#[tokio::test]
async fn empty_instance_redirects_to_bootstrap_and_creates_admin() {
    let app = common::app().await;
    let mut client = app.client();

    let response = client.get("/").await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.location(), Some("/login"));

    let response = client.get("/login").await;
    assert_eq!(response.location(), Some("/bootstrap"));

    client.bootstrap("admin", "admin-password").await;
    let response = client.get("/admin/users").await;
    assert_eq!(response.status, StatusCode::OK);
    assert!(response.body.contains("admin"));

    // A second bootstrap is impossible.
    let response = client.get("/bootstrap").await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn login_requires_the_double_submit_token() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    drop(admin.get("/").await);

    let mut stranger = app.client();
    let response = stranger
        .post_form(
            "/login",
            &[("username", "admin"), ("password", "admin-password")],
        )
        .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn wrong_passwords_are_rejected_and_throttled() {
    let app = common::app().await;
    let _admin = app.admin().await;
    let mut client = app.client();
    for _ in 0..5 {
        client.get("/login").await;
        let response = client
            .post_form("/login", &[("username", "admin"), ("password", "nope")])
            .await;
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
        assert!(response.body.contains("Invalid username or password"));
    }
    // Locked now, even with the right password.
    client.get("/login").await;
    let response = client
        .post_form(
            "/login",
            &[("username", "admin"), ("password", "admin-password")],
        )
        .await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn state_changes_require_the_session_csrf_token() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    admin.csrf = Some("forged".into());
    let response = admin
        .post_form(
            "/admin/users",
            &[("username", "bob"), ("password", "user-password")],
        )
        .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn admin_manages_users_and_non_admins_are_forbidden() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    let mut bob = app.user(&mut admin, "bob").await;

    let response = bob.get("/admin/users").await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    let response = admin
        .post_form(
            "/admin/users",
            &[("username", "bob"), ("password", "user-password")],
        )
        .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    let page = admin.get("/admin/users").await;
    assert!(page.body.contains("already taken"));

    // Disabling bob ends his session.
    let bob_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'bob'")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    admin.get("/admin/users").await;
    let response = admin
        .post_form(&format!("/admin/users/{bob_id}/active"), &[])
        .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    let response = bob.get("/settings").await;
    assert_eq!(response.location(), Some("/login"));
}

#[tokio::test]
async fn password_change_signs_out_other_sessions() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    let mut second = app.client();
    second.login("admin", "admin-password").await;

    let response = admin
        .post_form(
            "/settings/password",
            &[
                ("current_password", "admin-password"),
                ("new_password", "fresh-password"),
            ],
        )
        .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(admin.get("/settings").await.status, StatusCode::OK);
    assert_eq!(
        second.get("/settings").await.location(),
        Some("/login"),
        "the other browser must be signed out"
    );
}

#[tokio::test]
async fn logout_ends_the_session() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    let response = admin.post_form("/logout", &[]).await;
    assert_eq!(response.location(), Some("/login"));
    assert_eq!(admin.get("/settings").await.location(), Some("/login"));
}

#[tokio::test]
async fn health_and_static_assets_are_served() {
    let app = common::app().await;
    let mut client = app.client();
    assert_eq!(client.get("/health").await.body, "ok");
    assert_eq!(client.get("/ready").await.body, "ready");
    let css = client.get("/static/app.css").await;
    assert_eq!(css.status, StatusCode::OK);
    assert!(css.headers.contains_key("content-security-policy"));
    assert_eq!(
        client.get("/static/../Cargo.toml").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn pwa_manifest_service_worker_and_offline_page_are_served() {
    let app = common::app().await;
    let mut client = app.client();

    let manifest = client.get("/static/manifest.webmanifest").await;
    assert_eq!(manifest.status, StatusCode::OK);
    assert_eq!(
        manifest.headers["content-type"],
        "application/manifest+json"
    );
    let manifest = manifest.json();
    assert_eq!(manifest["start_url"], "/");
    assert_eq!(manifest["display"], "standalone");

    // The worker lives at the root so it controls every page, and is
    // revalidated on each visit so deploys reach installed apps.
    let worker = client.get("/sw.js").await;
    assert_eq!(worker.status, StatusCode::OK);
    assert_eq!(
        worker.headers["content-type"],
        "text/javascript; charset=utf-8"
    );
    assert_eq!(worker.headers["cache-control"], "no-cache");
    assert!(worker.body.contains("/static/app.css?v="));
    assert!(worker.body.contains("\"/offline\""));
    assert!(!worker.body.contains("__OXI_PRECACHE__"));
    // Only the filled-in copy is served.
    assert_eq!(
        client.get("/static/sw.js").await.status,
        StatusCode::NOT_FOUND
    );

    // The offline page is cached by the worker: no session data in it.
    let offline = client.get("/offline").await;
    assert_eq!(offline.status, StatusCode::OK);
    assert!(offline.body.contains("You're offline"));
    assert!(
        offline
            .body
            .contains(r#"<meta name="csrf-token" content="">"#)
    );

    let mut admin = app.admin().await;
    let page = admin.get("/").await;
    assert!(page.body.contains(r#"rel="manifest""#));
    assert!(page.body.contains(r#"name="theme-color""#));
    assert!(page.body.contains("apple-touch-icon"));
}

#[tokio::test]
async fn static_assets_are_served_precompressed() {
    use std::io::Read as _;
    let app = common::app().await;
    let mut client = app.client();
    let plain = client.get("/static/app.css").await;
    assert_eq!(plain.status, StatusCode::OK);
    assert!(plain.headers.get("content-encoding").is_none());
    assert_eq!(plain.headers["vary"], "accept-encoding");

    let br = client
        .request(
            axum::http::Method::GET,
            "/static/app.css",
            &[("accept-encoding", "gzip, deflate, br")],
            None,
        )
        .await;
    assert_eq!(br.headers["content-encoding"], "br");
    // The test client decodes bodies lossily as UTF-8; fetch raw bytes.
    let raw = raw_body(&app, "/static/app.css", "br").await;
    let mut decoded = String::new();
    brotli::Decompressor::new(raw.as_slice(), 4096)
        .read_to_string(&mut decoded)
        .unwrap();
    assert_eq!(decoded, plain.body);

    let raw = raw_body(&app, "/static/app.css", "gzip;q=1, br;q=0").await;
    let mut decoded = String::new();
    flate2::read::GzDecoder::new(raw.as_slice())
        .read_to_string(&mut decoded)
        .unwrap();
    assert_eq!(decoded, plain.body);

    // SVG is precompressed as well.
    let icon = client
        .request(
            axum::http::Method::GET,
            "/static/favicon.svg",
            &[("accept-encoding", "br")],
            None,
        )
        .await;
    assert_eq!(icon.status, StatusCode::OK);
}

async fn raw_body(app: &common::TestApp, uri: &str, encoding: &str) -> Vec<u8> {
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;
    let response = app
        .router
        .clone()
        .oneshot(
            axum::http::Request::get(uri)
                .header("accept-encoding", encoding)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec()
}
