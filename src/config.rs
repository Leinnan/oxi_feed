use std::{
    env,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    str::FromStr,
};

use url::Url;

use crate::{AppError, AppResult};

/// Where a class of runtime assets (templates, static files) is loaded from.
///
/// Assets are embedded in the binary by default; a filesystem directory is
/// only used when the matching environment variable names an existing one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetSource {
    /// Assets embedded in the binary at build time.
    Embedded,
    /// A filesystem directory overriding the embedded assets.
    Directory(PathBuf),
}

impl AssetSource {
    /// Short human-readable description safe for startup logs.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Embedded => "embedded".into(),
            Self::Directory(path) => format!("directory {}", path.display()),
        }
    }
}

/// Runtime configuration, loaded from `OXI_FEED_*` environment variables by
/// [`Config::from_env`]. [`Config::default`] carries the documented defaults.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // independent on/off settings
pub struct Config {
    /// Address the HTTP server binds to (`OXI_FEED_LISTEN_ADDR`).
    pub bind: SocketAddr,
    /// SQLite connection URL (`OXI_FEED_DATABASE_URL`).
    pub database_url: String,
    /// Whether cookies are marked `Secure` (`OXI_FEED_COOKIE_SECURE`).
    pub cookie_secure: bool,
    /// Session lifetime in days (`OXI_FEED_SESSION_DAYS`, 1-365).
    pub session_days: i64,
    /// Where static assets are loaded from (`OXI_FEED_STATIC_DIR`).
    pub static_dir: AssetSource,
    /// Where Tera templates are loaded from (`OXI_FEED_TEMPLATE_DIR`).
    pub template_dir: AssetSource,
    /// Public base URL of this deployment (`OXI_FEED_PUBLIC_URL`).
    pub public_url: Option<Url>,
    /// Reverse proxies whose `X-Forwarded-For` is honoured
    /// (`OXI_FEED_TRUSTED_PROXIES`, comma separated).
    pub trusted_proxies: Vec<IpAddr>,
    /// Default seconds between two fetches of one feed
    /// (`OXI_FEED_REFRESH_INTERVAL_MINUTES`, minimum 5).
    pub refresh_interval_secs: i64,
    /// Upper bound of feeds fetched in parallel (`OXI_FEED_MAX_CONCURRENT_FETCHES`).
    pub max_concurrent_fetches: usize,
    /// Timeout of one feed request in seconds (`OXI_FEED_FETCH_TIMEOUT_SECS`).
    pub fetch_timeout_secs: u64,
    /// Largest accepted feed document in bytes (`OXI_FEED_MAX_FEED_BYTES`).
    pub max_feed_bytes: usize,
    /// Days after which read, unstarred entries are purged
    /// (`OXI_FEED_RETENTION_DAYS`).
    pub retention_days: i64,
    /// Allows feeds on loopback and private networks
    /// (`OXI_FEED_ALLOW_PRIVATE_FEEDS`).
    pub allow_private_feeds: bool,
    /// `User-Agent` sent with feed requests (`OXI_FEED_USER_AGENT`).
    pub user_agent: String,
    /// Allows anyone to create an account on `/register`
    /// (`OXI_FEED_REGISTRATION_ENABLED`).
    pub registration_enabled: bool,
    /// Runs the background refresh and retention workers. Always true for
    /// the binary; tests switch it off to drive refreshes explicitly.
    pub background_workers: bool,
    /// Bearer token enabling `/metrics` (`OXI_FEED_METRICS_TOKEN`); the
    /// endpoint is off when unset.
    pub metrics_token: Option<String>,
    /// Largest accepted FreshRSS export upload in bytes
    /// (`OXI_FEED_IMPORT_MAX_BYTES`).
    pub import_max_bytes: usize,
    /// SQLite pool size, page cache and memory map.
    pub db: crate::db::DbTuning,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 8080)),
            database_url: "sqlite://data/oxi_feed.db?mode=rwc".into(),
            cookie_secure: false,
            session_days: 30,
            static_dir: AssetSource::Embedded,
            template_dir: AssetSource::Embedded,
            public_url: None,
            trusted_proxies: Vec::new(),
            refresh_interval_secs: 30 * 60,
            max_concurrent_fetches: 8,
            fetch_timeout_secs: 20,
            max_feed_bytes: 10 * 1024 * 1024,
            retention_days: 90,
            allow_private_feeds: false,
            user_agent: format!(
                "oxi_feed/{} (+https://github.com/; self-hosted feed reader)",
                env!("CARGO_PKG_VERSION")
            ),
            registration_enabled: false,
            background_workers: true,
            metrics_token: None,
            import_max_bytes: 256 * 1024 * 1024,
            db: crate::db::DbTuning::default(),
        }
    }
}

impl Config {
    /// Loads the configuration from environment variables, applying
    /// defaults for anything unset.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Config`] when a variable has an unparseable or
    /// out-of-range value.
    pub fn from_env() -> AppResult<Self> {
        let defaults = Self::default();
        let database_url = match var("OXI_FEED_DATABASE_URL")? {
            Some(url) => normalize_database_url(url, Path::new("/data").is_dir()),
            None => defaults.database_url,
        };
        if !database_url.starts_with("sqlite:") {
            return Err(AppError::Config(
                "OXI_FEED_DATABASE_URL must be a SQLite URL".into(),
            ));
        }
        let session_days = parse("OXI_FEED_SESSION_DAYS", defaults.session_days)?;
        if !(1..=365).contains(&session_days) {
            return Err(AppError::Config(
                "OXI_FEED_SESSION_DAYS must be between 1 and 365".into(),
            ));
        }
        let refresh_minutes: i64 = parse(
            "OXI_FEED_REFRESH_INTERVAL_MINUTES",
            defaults.refresh_interval_secs / 60,
        )?;
        if refresh_minutes < 5 {
            return Err(AppError::Config(
                "OXI_FEED_REFRESH_INTERVAL_MINUTES must be at least 5".into(),
            ));
        }
        let max_concurrent_fetches = parse(
            "OXI_FEED_MAX_CONCURRENT_FETCHES",
            defaults.max_concurrent_fetches,
        )?;
        if max_concurrent_fetches == 0 {
            return Err(AppError::Config(
                "OXI_FEED_MAX_CONCURRENT_FETCHES must be positive".into(),
            ));
        }
        let retention_days = parse("OXI_FEED_RETENTION_DAYS", defaults.retention_days)?;
        if retention_days < 1 {
            return Err(AppError::Config(
                "OXI_FEED_RETENTION_DAYS must be at least 1".into(),
            ));
        }
        let db = crate::db::DbTuning {
            max_connections: parse("OXI_FEED_DB_MAX_CONNECTIONS", defaults.db.max_connections)?,
            cache_kib: parse("OXI_FEED_DB_CACHE_KIB", defaults.db.cache_kib)?,
            mmap_bytes: parse("OXI_FEED_DB_MMAP_BYTES", defaults.db.mmap_bytes)?,
        };
        if db.max_connections == 0 {
            return Err(AppError::Config(
                "OXI_FEED_DB_MAX_CONNECTIONS must be positive".into(),
            ));
        }
        Ok(Self {
            bind: parse("OXI_FEED_LISTEN_ADDR", defaults.bind)?,
            database_url,
            cookie_secure: parse_bool("OXI_FEED_COOKIE_SECURE", defaults.cookie_secure)?,
            session_days,
            static_dir: resolve_asset_dir("OXI_FEED_STATIC_DIR"),
            template_dir: resolve_asset_dir("OXI_FEED_TEMPLATE_DIR"),
            public_url: parse_public_url(var("OXI_FEED_PUBLIC_URL")?)?,
            trusted_proxies: parse_proxies(var("OXI_FEED_TRUSTED_PROXIES")?.as_deref())?,
            refresh_interval_secs: refresh_minutes * 60,
            max_concurrent_fetches,
            fetch_timeout_secs: parse("OXI_FEED_FETCH_TIMEOUT_SECS", defaults.fetch_timeout_secs)?,
            max_feed_bytes: parse("OXI_FEED_MAX_FEED_BYTES", defaults.max_feed_bytes)?,
            retention_days,
            allow_private_feeds: parse_bool(
                "OXI_FEED_ALLOW_PRIVATE_FEEDS",
                defaults.allow_private_feeds,
            )?,
            user_agent: var("OXI_FEED_USER_AGENT")?.unwrap_or(defaults.user_agent),
            registration_enabled: parse_bool(
                "OXI_FEED_REGISTRATION_ENABLED",
                defaults.registration_enabled,
            )?,
            background_workers: true,
            metrics_token: var("OXI_FEED_METRICS_TOKEN")?,
            import_max_bytes: parse("OXI_FEED_IMPORT_MAX_BYTES", defaults.import_max_bytes)?,
            db,
        })
    }

    /// One-line, secret-free description of the effective configuration for
    /// startup logs.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "version {}, listen {}, database {}, cookie_secure {}, session_days {}, templates: {}, static: {}, refresh_interval {}s, max_concurrent_fetches {}, retention_days {}, allow_private_feeds {}, registration_enabled {}, trusted_proxies {}, websub {}, metrics {}, db connections {} cache {} KiB mmap {} bytes",
            env!("CARGO_PKG_VERSION"),
            self.bind,
            self.database_url,
            self.cookie_secure,
            self.session_days,
            self.template_dir.describe(),
            self.static_dir.describe(),
            self.refresh_interval_secs,
            self.max_concurrent_fetches,
            self.retention_days,
            self.allow_private_feeds,
            self.registration_enabled,
            self.trusted_proxies.len(),
            if self.public_url.is_some() {
                "on"
            } else {
                "off (no public URL)"
            },
            if self.metrics_token.is_some() {
                "on"
            } else {
                "off"
            },
            self.db.max_connections,
            self.db.cache_kib,
            self.db.mmap_bytes,
        )
    }
}

fn var(name: &str) -> AppResult<Option<String>> {
    match env::var(name) {
        Ok(value) if value.trim().is_empty() => Ok(None),
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(AppError::Config(format!("invalid {name}: {error}"))),
    }
}

fn parse<T>(name: &str, default: T) -> AppResult<T>
where
    T: FromStr,
    T::Err: std::fmt::Display,
{
    match var(name)? {
        Some(raw) => raw
            .trim()
            .parse()
            .map_err(|error| AppError::Config(format!("invalid {name}: {error}"))),
        None => Ok(default),
    }
}

fn parse_bool(name: &str, default: bool) -> AppResult<bool> {
    match var(name)? {
        Some(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" => Ok(true),
            "0" | "false" | "no" => Ok(false),
            _ => Err(AppError::Config(format!("{name} must be true or false"))),
        },
        None => Ok(default),
    }
}

fn parse_public_url(value: Option<String>) -> AppResult<Option<Url>> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let url = Url::parse(&raw)
        .map_err(|error| AppError::Config(format!("invalid OXI_FEED_PUBLIC_URL: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(AppError::Config(
            "OXI_FEED_PUBLIC_URL must be an absolute http(s) URL".into(),
        ));
    }
    Ok(Some(url))
}

fn parse_proxies(value: Option<&str>) -> AppResult<Vec<IpAddr>> {
    value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(|item| {
            item.parse().map_err(|error| {
                AppError::Config(format!(
                    "invalid OXI_FEED_TRUSTED_PROXIES entry {item}: {error}"
                ))
            })
        })
        .collect()
}

/// The container `.env` points SQLite at the `/data` volume. Source runs on
/// hosts without that directory must not fail trying to create it, so they
/// fall back to `./data`.
fn normalize_database_url(url: String, data_dir_present: bool) -> String {
    match url.strip_prefix("sqlite:///data/") {
        Some(rest) if !data_dir_present => format!("sqlite://data/{rest}"),
        _ => url,
    }
}

/// Resolves an asset source: the configured directory when the variable names
/// an existing one, embedded assets otherwise (with a warning).
fn resolve_asset_dir(variable: &str) -> AssetSource {
    match env::var(variable) {
        Ok(value) if Path::new(&value).is_dir() => AssetSource::Directory(PathBuf::from(value)),
        Ok(value) => {
            tracing::warn!(
                variable,
                path = %value,
                "environment variable names a missing directory; falling back to embedded assets"
            );
            AssetSource::Embedded
        }
        Err(_) => AssetSource::Embedded,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{Config, normalize_database_url, parse_proxies, parse_public_url};

    #[test]
    fn container_data_url_falls_back_without_data_dir() {
        assert_eq!(
            normalize_database_url("sqlite:///data/oxi_feed.db?mode=rwc".into(), false),
            "sqlite://data/oxi_feed.db?mode=rwc"
        );
        assert_eq!(
            normalize_database_url("sqlite:///data/oxi_feed.db?mode=rwc".into(), true),
            "sqlite:///data/oxi_feed.db?mode=rwc"
        );
    }

    #[test]
    fn proxies_parse_and_reject_garbage() {
        assert!(parse_proxies(None).unwrap().is_empty());
        assert_eq!(parse_proxies(Some("10.0.0.1, ::1")).unwrap().len(), 2);
        assert!(parse_proxies(Some("nope")).is_err());
    }

    #[test]
    fn public_url_requires_http() {
        assert!(
            parse_public_url(Some("https://rss.example.com".into()))
                .unwrap()
                .is_some()
        );
        assert!(parse_public_url(Some("ftp://example.com".into())).is_err());
        assert!(parse_public_url(None).unwrap().is_none());
    }

    #[test]
    fn summary_names_relevant_settings() {
        let summary = Config::default().summary();
        for needle in [
            "127.0.0.1:8080",
            "refresh_interval 1800s",
            "retention_days 90",
        ] {
            assert!(summary.contains(needle), "{needle} missing: {summary}");
        }
    }
}
