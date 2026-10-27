//! `oxi_feed`: a self-hosted, multi-user RSS/Atom feed reader.
//!
//! The binary serves a server-rendered web reader and a Google Reader
//! compatible API (`/api/greader`), backed by SQLite. Feeds are shared and
//! deduplicated across users; a background worker refreshes them with
//! conditional requests, sanitizes their content, and fans new entries out
//! to every subscriber's read state.
//!
//! The re-exported items ([`Config`], [`AppState`], [`AppError`], the router
//! and the refresh entry points) support embedding the server, testing, and
//! operational tooling.

mod assets;
pub mod auth;
mod config;
mod db;
mod error;
mod extractors;
pub mod feed;
pub mod filters;
mod flash;
pub mod freshrss;
pub mod greader;
pub mod metrics;
mod middleware;
pub mod net_policy;
mod opml;
pub mod reader;
pub mod retention;
pub mod scheduler;
mod search;
mod web;
pub mod websub;

/// Internals re-exported for the benchmarks in `crates/oxi_feed-bench`; not
/// a stable API.
#[doc(hidden)]
pub mod bench_support {
    pub use crate::search::fts_query;
    pub use crate::web::relative_age;
}

use std::{env, future::Future, sync::Arc};

use axum::{
    Router, extract::DefaultBodyLimit, middleware::from_fn, middleware::from_fn_with_state,
    routing::get,
};
use sqlx::SqlitePool;
use tera::Tera;
use tokio::{net::TcpListener, sync::Notify, sync::watch};
use tower_cookies::CookieManagerLayer;
use tower_http::compression::CompressionLayer;

pub use config::{AssetSource, Config};
pub use db::{DbTuning, connect, connect_with};
pub use error::{AppError, AppResult};
pub use net_policy::{Resolver, SystemResolver};

/// Shared request state handed to every handler and background worker.
///
/// Every field is a cheap handle, so cloning `AppState` per request copies
/// only pointers.
#[derive(Clone)]
pub struct AppState {
    /// Runtime configuration loaded from the environment.
    pub config: Arc<Config>,
    /// SQLite connection pool with migrations already applied.
    pub db: SqlitePool,
    /// Compiled web UI templates.
    pub templates: Arc<Tera>,
    /// DNS strategy for outbound feed requests; injectable for tests.
    pub resolver: Arc<dyn Resolver>,
    /// Shared feed HTTP client (pooled connections), resolving through
    /// `resolver` under the destination policy.
    pub http: reqwest::Client,
    /// Wakes the refresh worker when a feed should be fetched right away.
    pub refresh_signal: Arc<Notify>,
    /// Wakes the article extraction worker (new entries, a subscriber
    /// enabling full articles).
    pub extract_signal: Arc<Notify>,
    /// In-memory counters exported at `/metrics`.
    pub metrics: Arc<metrics::Metrics>,
    /// Instance secret deriving Google Reader write tokens.
    pub instance_key: Arc<[u8; 32]>,
    /// Permits for work that holds a downloaded document in memory (feed
    /// refreshes, subscribing, WebSub deliveries, icons), whatever starts
    /// it: `max_concurrent_fetches` bounds that memory, not just the
    /// refresh worker. See [`AppState::heavy_permit`].
    pub heavy_work: Arc<tokio::sync::Semaphore>,
}

impl AppState {
    /// Builds the state from a configuration and a migrated pool, loading
    /// templates and the instance secret.
    ///
    /// # Errors
    ///
    /// Returns an error when templates fail to load or the instance secret
    /// cannot be read or created.
    pub async fn new(config: Config, db: SqlitePool) -> AppResult<Self> {
        let templates = web::load_templates(&config.template_dir)?;
        let config_fetches = config.max_concurrent_fetches.max(1);
        let instance_key = instance_key(&db).await?;
        let resolver: Arc<dyn Resolver> = Arc::new(SystemResolver);
        let http =
            feed::fetch::build_client(&config, resolver.clone()).map_err(AppError::Config)?;
        Ok(Self {
            config: Arc::new(config),
            db,
            templates: Arc::new(templates),
            resolver,
            http,
            refresh_signal: Arc::new(Notify::new()),
            extract_signal: Arc::new(Notify::new()),
            metrics: Arc::new(metrics::Metrics::default()),
            instance_key: Arc::new(instance_key),
            heavy_work: Arc::new(tokio::sync::Semaphore::new(config_fetches)),
        })
    }

    /// Waits for a [`AppState::heavy_work`] permit. Taken only by
    /// top-level operations, never while holding one, so it cannot
    /// deadlock.
    pub async fn heavy_permit(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        // The semaphore is never closed, so this only fails in theory; the
        // work then runs unthrottled rather than not at all.
        self.heavy_work.clone().acquire_owned().await.ok()
    }

    /// Replaces the DNS resolver (tests pin addresses with it) and rebuilds
    /// the feed client around it.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Config`] when the client cannot be built.
    pub fn with_resolver(mut self, resolver: Arc<dyn Resolver>) -> AppResult<Self> {
        self.http =
            feed::fetch::build_client(&self.config, resolver.clone()).map_err(AppError::Config)?;
        self.resolver = resolver;
        Ok(self)
    }
}

/// Loads the instance secret, generating and storing it on first start.
async fn instance_key(db: &SqlitePool) -> AppResult<[u8; 32]> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let fresh = STANDARD.encode(rand::random::<[u8; 32]>());
    sqlx::query("INSERT OR IGNORE INTO instance_settings (key, value) VALUES ('instance_key', ?)")
        .bind(&fresh)
        .execute(db)
        .await?;
    let stored: String =
        sqlx::query_scalar("SELECT value FROM instance_settings WHERE key = 'instance_key'")
            .fetch_one(db)
            .await?;
    STANDARD
        .decode(stored)
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .ok_or_else(|| AppError::Config("stored instance key is malformed".into()))
}

/// Builds the complete application router.
///
/// The web UI (cookies, CSRF), the Google Reader API (token auth, no
/// cookies), the system endpoints, and the static assets each live in their
/// own subrouter so cookie handling and compression are scoped per surface.
pub fn router(state: AppState) -> Router {
    Router::new()
        .merge(
            web::router(state.config.import_max_bytes)
                .layer(from_fn(middleware::security_headers))
                .layer(CookieManagerLayer::new()),
        )
        // Token-authenticated API: no cookies, so no CSRF surface.
        .nest(
            "/api/greader",
            greader::router().layer(from_fn(middleware::security_headers)),
        )
        .nest(
            "/api/greader.php",
            greader::router().layer(from_fn(middleware::security_headers)),
        )
        .merge(
            Router::new()
                .route("/health", get(web::health))
                .route("/ready", get(web::ready))
                .route("/metrics", get(metrics::handler))
                .layer(from_fn(middleware::security_headers)),
        )
        // WebSub hub callbacks: no cookies; the path secret authenticates.
        .merge(
            Router::new()
                .route(
                    "/websub/{feed_id}/{secret}",
                    get(websub::verify).post(websub::deliver),
                )
                .layer(DefaultBodyLimit::max(state.config.max_feed_bytes))
                .layer(from_fn(middleware::security_headers)),
        )
        // Only static assets are compressed: rendered pages carry CSRF tokens
        // next to reflected query input, which compression would expose to
        // length-based (BREACH-style) attacks.
        .merge(
            Router::new()
                .route("/static/{*path}", get(web::static_asset))
                .route("/sw.js", get(web::service_worker))
                .layer(CompressionLayer::new())
                .layer(from_fn(middleware::security_headers)),
        )
        .fallback(web::not_found)
        .layer(from_fn_with_state(state.clone(), middleware::access_log))
        .with_state(state)
}

/// Installs the process-wide tracing subscriber.
///
/// Reads `RUST_LOG` (`EnvFilter` syntax); a missing or invalid value selects
/// `oxi_feed=info`, and an invalid one is reported on stderr.
pub fn init_logging() {
    let default_filter = tracing_subscriber::EnvFilter::new("oxi_feed=info");
    let filter = match env::var("RUST_LOG") {
        Err(_) => default_filter,
        Ok(raw) => match tracing_subscriber::EnvFilter::try_new(raw) {
            Ok(filter) => filter,
            Err(error) => {
                eprintln!(
                    "oxi_feed: ignoring invalid RUST_LOG ({error}); using default oxi_feed=info"
                );
                default_filter
            }
        },
    };
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

/// Runs the server binary: loads configuration, connects to the database,
/// starts the background workers, and serves until shutdown.
///
/// # Errors
///
/// Returns an error when the configuration is invalid, the database cannot
/// be reached or migrated, templates are missing, or the listener cannot be
/// bound.
pub async fn run() -> AppResult<()> {
    dotenvy::dotenv().ok();
    tracing::info!("starting oxi_feed {}", env!("CARGO_PKG_VERSION"));

    let config = Config::from_env()?;
    tracing::info!(summary = %config.summary(), "configuration loaded");

    tracing::info!(database = %config.database_url, "connecting to database");
    let db = db::connect_with(&config.database_url, &config.db).await?;
    tracing::info!("database ready (migrations applied)");

    let bind = config.bind;
    let state = AppState::new(config, db).await?;
    freshrss::fail_interrupted(&state).await?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let workers = spawn_workers(&state, &shutdown_rx);

    let listener = TcpListener::bind(bind).await?;
    tracing::info!(address = %bind, "server listening");
    let terminate = install_terminate_signal()?;
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(terminate))
    .await?;
    tracing::info!("shutdown requested; stopping workers");
    let _ = shutdown_tx.send(true);
    for worker in workers {
        let _ = worker.await;
    }
    tracing::info!("shutdown complete");
    Ok(())
}

fn spawn_workers(
    state: &AppState,
    shutdown: &watch::Receiver<bool>,
) -> Vec<tokio::task::JoinHandle<()>> {
    if !state.config.background_workers {
        return Vec::new();
    }
    vec![
        tokio::spawn(scheduler::run(state.clone(), shutdown.clone())),
        tokio::spawn(retention::run(state.clone(), shutdown.clone())),
        tokio::spawn(feed::extract::run(state.clone(), shutdown.clone())),
        tokio::spawn(websub::run(state.clone(), shutdown.clone())),
    ]
}

/// Future completing when the terminate signal fires.
type BoxShutdownSignal = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

/// Registers the SIGTERM handler before serving so registration failures
/// abort startup instead of panicking mid-request.
#[cfg(unix)]
fn install_terminate_signal() -> AppResult<BoxShutdownSignal> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate()).map_err(AppError::Io)?;
    Ok(Box::pin(async move {
        terminate.recv().await;
    }))
}

#[cfg(not(unix))]
fn install_terminate_signal() -> AppResult<BoxShutdownSignal> {
    Ok(Box::pin(std::future::pending()))
}

/// Completes on Ctrl-C or SIGTERM, which triggers graceful shutdown.
async fn shutdown_signal(terminate: BoxShutdownSignal) {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };
    tokio::select! { () = ctrl_c => {}, () = terminate => {} }
}
