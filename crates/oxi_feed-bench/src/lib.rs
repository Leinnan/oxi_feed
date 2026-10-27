//! Shared fixtures for the `oxi_feed` benchmarks, the load test and the
//! allocation profiles: deterministic synthetic documents and a seeded,
//! signed-in application.
//!
//! Every input is generated, not copied from real sites, and the same call
//! always produces the same bytes, so runs stay comparable.

// Fixture arithmetic converts freely between small counts and indices.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::missing_panics_doc,
    clippy::missing_errors_doc,
    clippy::expect_used
)]

use std::{fmt::Write as _, path::PathBuf};

use axum::{
    Router,
    body::Body,
    http::{Request, header},
};
use http_body_util::BodyExt;
use oxi_feed::{AppState, Config};
use oxi_feed_seed::{AnyResult, Rng, SeedOptions};
use tower::ServiceExt;

/// An HTML fragment of about `paragraphs × 600` bytes with the constructs
/// feeds really contain: links, images, emphasis, code, entities, an embed,
/// a tracking pixel and a script the sanitizer must drop.
#[must_use]
pub fn rich_html(rng: &mut Rng, paragraphs: usize) -> String {
    let mut html = String::new();
    for index in 0..paragraphs {
        let _ = write!(
            html,
            "<p>{} <a href=\"/posts/{}\">{}</a> &amp; <strong>{}</strong> {} <code>{}()</code> {}.</p>",
            rng.sentence(25),
            rng.below(10_000),
            rng.sentence(3),
            rng.sentence(2),
            rng.sentence(30),
            rng.word(),
            rng.sentence(20),
        );
        match index % 4 {
            0 => {
                let _ = write!(
                    html,
                    "<figure><img src=\"/img/{}.jpg\" alt=\"{}\" width=\"640\" height=\"360\"><figcaption>{}</figcaption></figure>",
                    rng.below(1000),
                    rng.sentence(3),
                    rng.sentence(6)
                );
            }
            1 => html.push_str(
                "<script>track('view')</script><img src=\"https://t.example/p.gif\" width=\"1\" height=\"1\">",
            ),
            2 => html.push_str(
                "<iframe src=\"https://www.youtube.com/embed/abc123\" width=\"560\" height=\"315\"></iframe>",
            ),
            _ => {
                let _ = write!(
                    html,
                    "<blockquote><p>{}</p></blockquote><ul><li>{}</li><li>{}</li></ul>",
                    rng.sentence(18),
                    rng.sentence(5),
                    rng.sentence(5)
                );
            }
        }
    }
    html
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// An RSS 2.0 document with `entries` items of about 4 KB HTML each.
#[must_use]
pub fn rss_document(entries: usize, seed: u64) -> String {
    let mut rng = Rng(seed);
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\" \
         xmlns:content=\"http://purl.org/rss/1.0/modules/content/\" \
         xmlns:atom=\"http://www.w3.org/2005/Atom\"><channel><title>Bench Feed</title>\
         <link>https://bench.example/</link><description>Synthetic feed</description>",
    );
    for index in 0..entries {
        let _ = write!(
            xml,
            "<item><guid>https://bench.example/posts/{index}</guid><title>{}</title>\
             <link>https://bench.example/posts/{index}</link><author>{}</author>\
             <pubDate>Tue, 10 Jun 2025 04:{:02}:00 GMT</pubDate>\
             <description>{}</description><content:encoded>{}</content:encoded></item>",
            rng.sentence(7),
            rng.sentence(2),
            index % 60,
            xml_escape(&format!("<p>{}</p>", rng.sentence(40))),
            xml_escape(&rich_html(&mut rng, 6)),
        );
    }
    xml.push_str("</channel></rss>");
    xml
}

/// An Atom document with `entries` entries of about 4 KB HTML each.
#[must_use]
pub fn atom_document(entries: usize, seed: u64) -> String {
    let mut rng = Rng(seed);
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><feed xmlns=\"http://www.w3.org/2005/Atom\">\
         <title>Bench Atom</title><id>https://bench.example/</id>\
         <link href=\"https://bench.example/\"/><updated>2025-06-10T04:00:00Z</updated>",
    );
    for index in 0..entries {
        let _ = write!(
            xml,
            "<entry><id>https://bench.example/atom/{index}</id><title>{}</title>\
             <link href=\"https://bench.example/atom/{index}\"/><author><name>{}</name></author>\
             <updated>2025-06-10T04:{:02}:00Z</updated>\
             <content type=\"html\">{}</content></entry>",
            rng.sentence(7),
            rng.sentence(2),
            index % 60,
            xml_escape(&rich_html(&mut rng, 6)),
        );
    }
    xml.push_str("</feed>");
    xml
}

/// A JSON Feed with `entries` items.
#[must_use]
pub fn json_feed_document(entries: usize, seed: u64) -> String {
    let mut rng = Rng(seed);
    let items: Vec<String> = (0..entries)
        .map(|index| {
            let html = rich_html(&mut rng, 6)
                .replace('\\', "\\\\")
                .replace('"', "\\\"");
            format!(
                "{{\"id\":\"{index}\",\"url\":\"https://bench.example/j/{index}\",\"title\":\"{}\",\
                 \"content_html\":\"{html}\",\"date_published\":\"2025-06-10T04:00:00Z\"}}",
                rng.sentence(6)
            )
        })
        .collect();
    format!(
        "{{\"version\":\"https://jsonfeed.org/version/1.1\",\"title\":\"Bench JSON\",\
         \"home_page_url\":\"https://bench.example/\",\"items\":[{}]}}",
        items.join(",")
    )
}

/// A FreshRSS JSON export (`toGReader('freshrss')` shape) with `items`
/// entries of about 4 KB HTML each, spread over `feeds` feeds; every tenth
/// entry is starred and every other one read.
#[must_use]
pub fn freshrss_export(items: usize, feeds: usize, seed: u64) -> String {
    let mut rng = Rng(seed);
    let mut json = String::from(
        "{\"id\":\"user/admin/state/org.freshrss/all\",\"title\":\"List of articles\",\"items\":[",
    );
    for index in 0..items {
        if index > 0 {
            json.push(',');
        }
        let feed = index % feeds.max(1);
        let mut categories = vec!["\"user/-/state/com.google/reading-list\""];
        categories.push(if index % 2 == 0 {
            "\"user/-/state/com.google/read\""
        } else {
            "\"user/-/state/com.google/unread\""
        });
        if index % 10 == 0 {
            categories.push("\"user/-/state/com.google/starred\"");
        }
        let html = rich_html(&mut rng, 6)
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let _ = write!(
            json,
            "{{\"guid\":\"https://feed{feed}.example/posts/{index}\",\
             \"crawlTimeMsec\":\"1760000000000\",\"published\":{},\"title\":\"{}\",\
             \"author\":\"{}\",\"canonical\":[{{\"href\":\"https://feed{feed}.example/posts/{index}\"}}],\
             \"categories\":[{}],\"origin\":{{\"title\":\"Feed {feed}\",\
             \"feedUrl\":\"https://feed{feed}.example/feed.xml\"}},\"content\":{{\"content\":\"{html}\"}}}}",
            1_759_000_000 + index as i64,
            rng.sentence(6),
            rng.sentence(2),
            categories.join(","),
        );
    }
    json.push_str("]}");
    json
}

/// A web page of about 150 KB: navigation, an article and a long footer.
#[must_use]
pub fn article_page(seed: u64) -> String {
    let mut rng = Rng(seed);
    let mut page = String::from(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Bench article</title>\
         <style>body{font:16px serif}</style><script>window.analytics=1</script></head><body>\
         <header><nav>",
    );
    for index in 0..60 {
        let _ = write!(
            page,
            "<a href=\"/section/{index}\">{}</a> ",
            rng.sentence(2)
        );
    }
    page.push_str("</nav></header><main><article><h1>Bench article</h1>");
    page.push_str(&rich_html(&mut rng, 120));
    page.push_str("</article><aside>");
    for _ in 0..40 {
        let _ = write!(
            page,
            "<div class=\"related\"><a href=\"/r\">{}</a></div>",
            rng.sentence(6)
        );
    }
    page.push_str("</aside></main><footer>");
    for _ in 0..30 {
        let _ = write!(page, "<p>{}</p>", rng.sentence(12));
    }
    page.push_str("</footer></body></html>");
    page
}

/// Base URL the fixtures resolve against.
#[must_use]
pub fn base_url() -> url::Url {
    url::Url::parse("https://bench.example/feed.xml").expect("static URL")
}

/// A seeded application with a signed-in browser session and an API token.
pub struct BenchApp {
    /// Application state (background workers off, private feeds allowed so
    /// local mock servers work).
    pub state: AppState,
    /// The full router.
    pub router: Router,
    /// `Cookie` header value of a `user1` session.
    pub cookie: String,
    /// CSRF token of that session.
    pub csrf: String,
    /// `Authorization` header value of a Google Reader token for `user1`.
    pub api_auth: String,
    /// `user1`'s id.
    pub user_id: i64,
    /// A feed `user1` follows.
    pub feed_id: i64,
    /// A category of `user1`.
    pub category_id: i64,
    /// An entry `user1` can see.
    pub entry_id: i64,
    /// Cursor of the 2000th entry of the "all" list (deep paging).
    pub deep_cursor: String,
    _dir: tempfile_dir::TempDir,
}

/// Minimal self-cleaning temporary directory (avoids another dependency).
mod tempfile_dir {
    use std::path::{Path, PathBuf};

    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new(name: &str) -> std::io::Result<Self> {
            let path = std::env::temp_dir().join(format!(
                "oxi_feed-bench-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |at| at.as_nanos())
            ));
            std::fs::create_dir_all(&path)?;
            Ok(Self(path))
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// Cached seeded database for `options`, keyed by the options and the
/// migrations, so repeated benchmark runs skip the ~10 s generation.
async fn seeded_template(options: &SeedOptions) -> AnyResult<PathBuf> {
    let mut hasher = blake3::Hasher::new();
    let migrations = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../migrations");
    let mut names: Vec<PathBuf> = std::fs::read_dir(&migrations)?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    names.sort();
    for name in &names {
        hasher.update(&std::fs::read(name)?);
    }
    hasher.update(
        format!(
            "{}-{}-{}-{}-v1",
            options.users, options.feeds, options.entries, options.seed
        )
        .as_bytes(),
    );
    let key = &hasher.finalize().to_hex()[..16];
    let path = std::env::temp_dir().join(format!("oxi_feed-bench-seed-{key}.db"));
    if path.exists() {
        return Ok(path);
    }
    let building = path.with_extension("building");
    let _ = std::fs::remove_file(&building);
    let db = oxi_feed::connect(&format!("sqlite://{}?mode=rwc", building.display())).await?;
    eprintln!("seeding benchmark database ({options:?}) …");
    oxi_feed_seed::seed(&db, options, |_| {}).await?;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&db)
        .await?;
    db.close().await;
    std::fs::rename(&building, &path)?;
    Ok(path)
}

/// The default [`oxi_feed::DbTuning`], overridden by the server's
/// `OXI_FEED_DB_*` variables, so the load test can compare settings.
fn db_tuning_from_env() -> AnyResult<oxi_feed::DbTuning> {
    let mut tuning = oxi_feed::DbTuning::default();
    if let Ok(value) = std::env::var("OXI_FEED_DB_MAX_CONNECTIONS") {
        tuning.max_connections = value.parse()?;
    }
    if let Ok(value) = std::env::var("OXI_FEED_DB_CACHE_KIB") {
        tuning.cache_kib = value.parse()?;
    }
    if let Ok(value) = std::env::var("OXI_FEED_DB_MMAP_BYTES") {
        tuning.mmap_bytes = value.parse()?;
    }
    Ok(tuning)
}

/// Builds a seeded, signed-in application on a private copy of the cached
/// dataset.
pub async fn bench_app(options: &SeedOptions) -> AnyResult<BenchApp> {
    let template = seeded_template(options).await?;
    let dir = tempfile_dir::TempDir::new("app")?;
    let db_path = dir.path().join("bench.db");
    std::fs::copy(&template, &db_path)?;
    let config = Config {
        database_url: format!("sqlite://{}", db_path.display()),
        background_workers: false,
        allow_private_feeds: true,
        db: db_tuning_from_env()?,
        ..Config::default()
    };
    let db = oxi_feed::connect_with(&config.database_url, &config.db).await?;
    let state = AppState::new(config, db).await?;
    let router = oxi_feed::router(state.clone());

    let user_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'user1'")
        .fetch_one(&state.db)
        .await?;
    let session = "bench-session-token";
    let csrf = "bench-csrf-token".to_owned();
    sqlx::query(
        "INSERT OR REPLACE INTO sessions (token_hash, user_id, csrf_token, expires_at)
         VALUES (?, ?, ?, unixepoch() + 86400)",
    )
    .bind(oxi_feed::auth::token_hash(session))
    .bind(user_id)
    .bind(&csrf)
    .execute(&state.db)
    .await?;
    let api_token = format!("{user_id}/bench-api-token");
    sqlx::query("INSERT OR REPLACE INTO api_tokens (token_hash, user_id) VALUES (?, ?)")
        .bind(oxi_feed::auth::token_hash(&api_token))
        .bind(user_id)
        .execute(&state.db)
        .await?;
    let (feed_id, category_id): (i64, i64) = sqlx::query_as(
        "SELECT feed_id, category_id FROM subscriptions
         WHERE user_id = ? AND category_id IS NOT NULL ORDER BY feed_id LIMIT 1",
    )
    .bind(user_id)
    .fetch_one(&state.db)
    .await?;
    let entry_id: i64 = sqlx::query_scalar(
        "SELECT entry_id FROM entry_states WHERE user_id = ? AND feed_id = ? LIMIT 1",
    )
    .bind(user_id)
    .bind(feed_id)
    .fetch_one(&state.db)
    .await?;
    let deep_cursor: String = sqlx::query_scalar(
        "SELECT published_at || '-' || entry_id FROM entry_states WHERE user_id = ?
         ORDER BY published_at DESC, entry_id DESC LIMIT 1 OFFSET 2000",
    )
    .bind(user_id)
    .fetch_one(&state.db)
    .await?;
    Ok(BenchApp {
        state,
        router,
        cookie: format!("{}={session}", oxi_feed::auth::SESSION_COOKIE),
        csrf,
        api_auth: format!("GoogleLogin auth={api_token}"),
        user_id,
        feed_id,
        category_id,
        entry_id,
        deep_cursor,
        _dir: dir,
    })
}

impl BenchApp {
    /// Sends one request through the router and returns the status and
    /// body length (the body is fully read, as a client would).
    pub async fn send(&self, request: Request<Body>) -> (u16, usize) {
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("router is infallible");
        let status = response.status().as_u16();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (status, body.len())
    }

    /// A signed-in browser GET (`htmx` adds `HX-Request`).
    #[must_use]
    pub fn get(&self, uri: &str, htmx: bool) -> Request<Body> {
        let mut builder = Request::get(uri).header(header::COOKIE, &self.cookie);
        if htmx {
            builder = builder.header("hx-request", "true");
        }
        builder.body(Body::empty()).expect("request")
    }

    /// A signed-in htmx form POST.
    #[must_use]
    pub fn post(&self, uri: &str, form: &str) -> Request<Body> {
        Request::post(uri)
            .header(header::COOKIE, &self.cookie)
            .header("hx-request", "true")
            .header("x-csrf-token", &self.csrf)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form.to_owned()))
            .expect("request")
    }

    /// A Google Reader API GET.
    #[must_use]
    pub fn api(&self, uri: &str) -> Request<Body> {
        Request::get(format!("/api/greader{uri}"))
            .header(header::AUTHORIZATION, &self.api_auth)
            .body(Body::empty())
            .expect("request")
    }
}

/// A local mock server always answering `/feed.xml` with `body` (no
/// validators, like the many servers without conditional GET), and a feed
/// row pointing at it that `user1` follows.
pub async fn unchanged_feed(
    app: &BenchApp,
    body: String,
) -> AnyResult<(wiremock::MockServer, i64)> {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    let server = MockServer::start().await;
    Mock::given(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/rss+xml"))
        .mount(&server)
        .await;
    let feed_id: i64 = sqlx::query_scalar(
        "INSERT INTO feeds (url, next_fetch_at) VALUES (?, unixepoch() + 31536000) RETURNING id",
    )
    .bind(format!("{}/feed.xml", server.uri()))
    .fetch_one(&app.state.db)
    .await?;
    sqlx::query("INSERT INTO subscriptions (user_id, feed_id) VALUES (?, ?)")
        .bind(app.user_id)
        .bind(feed_id)
        .execute(&app.state.db)
        .await?;
    // First fetch stores everything; benchmarks then measure re-fetches.
    oxi_feed::feed::refresh_feed(&app.state, feed_id).await?;
    Ok((server, feed_id))
}
