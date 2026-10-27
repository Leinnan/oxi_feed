use std::{path::Path, str::FromStr, time::Duration};

use sqlx::{
    Sqlite, SqlitePool, Transaction,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};

use crate::AppResult;

/// Directory holding the database file of `url` (the working directory for
/// relative or in-memory URLs): where data files beside the database go.
#[must_use]
pub fn data_dir(url: &str) -> std::path::PathBuf {
    url.strip_prefix("sqlite://")
        .and_then(|value| value.split('?').next())
        .filter(|path| *path != ":memory:")
        .and_then(|path| Path::new(path).parent())
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(|| std::path::PathBuf::from("."), Path::to_path_buf)
}

/// Opens the SQLite pool (WAL, full sync, foreign keys, busy timeout) and
/// applies the embedded migrations.
///
/// # Errors
///
/// Returns an error when the database cannot be opened or migrated.
pub async fn connect(url: &str) -> AppResult<SqlitePool> {
    if let Some(path) = url
        .strip_prefix("sqlite://")
        .and_then(|value| value.split('?').next())
        && path != ":memory:"
        && let Some(parent) = Path::new(path).parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    let options = SqliteConnectOptions::from_str(url)?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Full)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(5))
        // Sorts and window functions stay in memory; 8 MiB page cache per
        // connection instead of the 2 MiB default. Reads go through a shared
        // memory map (up to 1 GiB) instead of a `pread` per page miss.
        .pragma("temp_store", "memory")
        .pragma("cache_size", "-8192")
        .pragma("mmap_size", "1073741824");
    let pool = SqlitePoolOptions::new()
        .max_connections(10)
        .connect_with(options)
        .await?;
    sqlx::migrate!().run(&pool).await?;
    // Refresh planner statistics where they are missing or stale (cheap; a
    // full ANALYZE only runs on tables that need it).
    sqlx::query("PRAGMA optimize = 0x10002")
        .execute(&pool)
        .await?;
    Ok(pool)
}

/// Begins a write transaction that takes the write lock up front.
///
/// A deferred transaction that reads first and writes later fails at once
/// with `SQLITE_BUSY` when another connection committed in between (WAL
/// snapshots cannot be upgraded), and the busy timeout does not apply to
/// that case. `BEGIN IMMEDIATE` waits for the lock instead.
///
/// # Errors
///
/// Returns a database error when the lock cannot be taken in time.
pub async fn write_tx(db: &SqlitePool) -> AppResult<Transaction<'static, Sqlite>> {
    Ok(db.begin_with("BEGIN IMMEDIATE").await?)
}

/// A list of values as one JSON array bind, for `IN (SELECT value FROM
/// json_each(?))`. Unlike `IN (?, ?, …)`, the SQL text is the same for every
/// list length, so the per-connection prepared-statement cache keeps hitting.
#[must_use]
pub fn json_list<T: serde::Serialize>(values: &[T]) -> String {
    serde_json::to_string(values).unwrap_or_else(|_| "[]".to_owned())
}

/// Current Unix time in seconds.
#[must_use]
pub fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}
