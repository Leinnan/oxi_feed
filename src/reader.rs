//! Per-user reading model shared by the web UI and the Google Reader API:
//! entry streams, read/starred state, the subscription tree and categories.

use serde::Serialize;
use sqlx::{FromRow, QueryBuilder, Sqlite, SqlitePool};

use crate::{AppError, AppResult, db::now, search::fts_query};

/// A selection of entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stream {
    /// Every subscribed feed.
    All,
    /// Starred entries, including those of feeds since unsubscribed.
    Starred,
    /// One feed.
    Feed(i64),
    /// Every feed in one category.
    Category(i64),
    /// Full-text search over subscribed feeds.
    Search(String),
    /// Entries the user labelled with one tag.
    Tag(i64),
    /// A Google Reader label: the feeds of the category with this name plus
    /// the entries tagged with it.
    Label(String),
}

/// Read-state filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReadFilter {
    /// Read and unread entries.
    #[default]
    Any,
    /// Unread entries only.
    Unread,
    /// Read entries only.
    Read,
}

/// Paging position: the `(published_at, id)` of the last entry shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    /// Publication time of the last entry shown.
    pub published_at: i64,
    /// Id of the last entry shown.
    pub id: i64,
}

impl Cursor {
    /// Serializes the cursor for URLs.
    #[must_use]
    pub fn encode(self) -> String {
        format!("{}-{}", self.published_at, self.id)
    }

    /// Parses an encoded cursor.
    #[must_use]
    pub fn decode(raw: &str) -> Option<Self> {
        let (published_at, id) = raw.split_once('-')?;
        Some(Self {
            published_at: published_at.parse().ok()?,
            id: id.parse().ok()?,
        })
    }
}

/// Everything that narrows an entry listing.
#[derive(Debug, Clone)]
pub struct EntryFilter {
    /// Which entries.
    pub stream: Stream,
    /// Read-state filter.
    pub read: ReadFilter,
    /// Only entries the server stored at or after this time.
    pub newer_than: Option<i64>,
    /// Only entries the server stored before this time.
    pub older_than: Option<i64>,
    /// Only starred entries (in addition to the stream condition).
    pub starred_only: bool,
    /// Oldest entries first.
    pub oldest_first: bool,
    /// Continue after this entry.
    pub cursor: Option<Cursor>,
    /// Page size.
    pub limit: i64,
}

impl EntryFilter {
    /// A newest-first page of `stream`.
    #[must_use]
    pub fn new(stream: Stream, limit: i64) -> Self {
        Self {
            stream,
            read: ReadFilter::Any,
            newer_than: None,
            older_than: None,
            starred_only: false,
            oldest_first: false,
            cursor: None,
            limit,
        }
    }
}

/// An entry in a listing.
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct EntryRow {
    /// Entry id.
    pub id: i64,
    /// Feed id.
    pub feed_id: i64,
    /// Subscription title (custom title, feed title, or URL).
    pub feed_title: String,
    /// Home page of the feed's site.
    pub site_url: Option<String>,
    /// Original article link.
    pub url: Option<String>,
    /// Entry title.
    pub title: String,
    /// Author names.
    pub author: String,
    /// Plain-text excerpt.
    pub summary: String,
    /// Publication time.
    pub published_at: i64,
    /// Last update time.
    pub updated_at: Option<i64>,
    /// First time the server stored the entry.
    pub fetched_at: i64,
    /// Read by this user.
    pub is_read: bool,
    /// Starred by this user.
    pub is_starred: bool,
    /// Category of the subscription.
    pub category: Option<String>,
    /// Version (fetch time) of the stored favicon, if any.
    pub icon_version: Option<i64>,
}

/// An entry with its full content.
#[derive(Debug, Clone, Serialize)]
pub struct EntryDetail {
    /// Listing fields.
    #[serde(flatten)]
    pub row: EntryRow,
    /// The feed's own content (sanitized HTML).
    pub feed_html: String,
    /// The extracted full article, when one was fetched successfully.
    pub full_html: Option<String>,
    /// Why the last extraction failed, if it did.
    pub full_error: Option<String>,
    /// [`EntryDetail::content_html`] is the full article.
    pub showing_full: bool,
    /// The user's labels on this entry.
    pub tags: Vec<Tag>,
}

impl EntryDetail {
    /// Sanitized HTML body to show: the extracted full article when it is
    /// chosen (`showing_full`) and exists, else the feed's content.
    #[must_use]
    pub fn content_html(&self) -> &str {
        match &self.full_html {
            Some(full) if self.showing_full => full,
            _ => &self.feed_html,
        }
    }
}

/// A user label.
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Tag {
    /// Tag id.
    pub id: i64,
    /// Label name.
    pub name: String,
}

const ENTRY_COLUMNS: &str = "SELECT e.id, e.feed_id,
       COALESCE(NULLIF(s.custom_title, ''), NULLIF(f.title, ''), f.url) AS feed_title,
       f.site_url, e.url, e.title, e.author, e.summary, e.published_at, e.updated_at,
       e.fetched_at, st.is_read, st.is_starred, c.name AS category,
       (SELECT fi.fetched_at FROM feed_icons fi WHERE fi.feed_id = e.feed_id) AS icon_version";

const ENTRY_JOINS: &str = " FROM entry_states st
     JOIN entries e ON e.id = st.entry_id
     JOIN feeds f ON f.id = e.feed_id
     LEFT JOIN subscriptions s ON s.user_id = st.user_id AND s.feed_id = e.feed_id
     LEFT JOIN categories c ON c.id = s.category_id
     WHERE st.user_id = ";

/// Appends the stream condition. Returns false for a search with no
/// searchable words (the listing is then empty).
fn push_stream(query: &mut QueryBuilder<Sqlite>, user_id: i64, stream: &Stream) -> bool {
    match stream {
        Stream::All => {
            query.push(" AND s.id IS NOT NULL");
        }
        Stream::Starred => {
            query.push(" AND st.is_starred = 1");
        }
        Stream::Feed(feed_id) => {
            query.push(" AND st.feed_id = ").push_bind(*feed_id);
        }
        Stream::Category(category_id) => {
            // Narrowing `st.feed_id` (not the joined subscription) lets
            // SQLite use the per-feed state index.
            query
                .push(" AND st.feed_id IN (SELECT feed_id FROM subscriptions WHERE category_id = ")
                .push_bind(*category_id)
                .push(") AND s.category_id = ")
                .push_bind(*category_id);
        }
        Stream::Search(text) => {
            let Some(fts) = fts_query(text) else {
                return false;
            };
            // The unary `+` keeps SQLite from probing the primary key with
            // every match and sorting them all; walking the ordered state
            // index and checking membership stops after one page, which is
            // much faster for common words and as fast for rare ones.
            query
                .push(" AND s.id IS NOT NULL AND +st.entry_id IN (SELECT rowid FROM entries_fts WHERE entries_fts MATCH ")
                .push_bind(fts)
                .push(")");
        }
        Stream::Tag(tag_id) => {
            query
                .push(" AND st.entry_id IN (SELECT entry_id FROM entry_tags WHERE user_id = ")
                .push_bind(user_id)
                .push(" AND tag_id = ")
                .push_bind(*tag_id)
                .push(")");
        }
        Stream::Label(name) => {
            query
                .push(
                    " AND (s.category_id IN (SELECT id FROM categories WHERE user_id = ",
                )
                .push_bind(user_id)
                .push(" AND name = ")
                .push_bind(name.clone())
                .push(") OR st.entry_id IN (SELECT et.entry_id FROM entry_tags et JOIN tags t ON t.id = et.tag_id WHERE et.user_id = ")
                .push_bind(user_id)
                .push(" AND t.name = ")
                .push_bind(name.clone())
                .push("))");
        }
    }
    true
}

/// Lists entries for `user_id`.
///
/// # Errors
///
/// Returns a database error when the query fails.
pub async fn list_entries(
    db: &SqlitePool,
    user_id: i64,
    filter: &EntryFilter,
) -> AppResult<Vec<EntryRow>> {
    let Some(mut query) = list_query("", ENTRY_COLUMNS, user_id, filter) else {
        return Ok(Vec::new());
    };
    Ok(query.build_query_as::<EntryRow>().fetch_all(db).await?)
}

/// The identity and timestamps of a listed entry: what id listings and
/// paging need, without titles, summaries or joins for display.
#[derive(Debug, Clone, Copy, FromRow)]
pub struct EntryRef {
    /// Entry id.
    pub id: i64,
    /// Feed id.
    pub feed_id: i64,
    /// Publication time (the paging key).
    pub published_at: i64,
    /// First time the server stored the entry.
    pub fetched_at: i64,
}

impl EntryRef {
    /// Paging position after this entry.
    #[must_use]
    pub fn cursor(self) -> Cursor {
        Cursor {
            published_at: self.published_at,
            id: self.id,
        }
    }
}

/// Lists entry references for `user_id` (same selection and order as
/// [`list_entries`]).
///
/// # Errors
///
/// Returns a database error when the query fails.
pub async fn list_entry_refs(
    db: &SqlitePool,
    user_id: i64,
    filter: &EntryFilter,
) -> AppResult<Vec<EntryRef>> {
    let Some(mut query) = list_query(
        "",
        "SELECT st.entry_id AS id, st.feed_id, st.published_at, e.fetched_at",
        user_id,
        filter,
    ) else {
        return Ok(Vec::new());
    };
    Ok(query.build_query_as::<EntryRef>().fetch_all(db).await?)
}

/// The query plan of [`list_entries`], one line per step, for tests that
/// guard against listings falling back to scans and sorts.
///
/// # Errors
///
/// Returns a database error when the query fails.
#[doc(hidden)]
pub async fn explain_list_entries(
    db: &SqlitePool,
    user_id: i64,
    filter: &EntryFilter,
) -> AppResult<Vec<String>> {
    let Some(mut query) = list_query("EXPLAIN QUERY PLAN ", ENTRY_COLUMNS, user_id, filter) else {
        return Ok(Vec::new());
    };
    let rows: Vec<(i64, i64, i64, String)> = query.build_query_as().fetch_all(db).await?;
    Ok(rows.into_iter().map(|row| row.3).collect())
}

/// Builds the listing query behind `prefix`; `None` when the stream cannot
/// match anything (a search without words).
fn list_query(
    prefix: &str,
    columns: &str,
    user_id: i64,
    filter: &EntryFilter,
) -> Option<QueryBuilder<Sqlite>> {
    let mut query = QueryBuilder::<Sqlite>::new(prefix);
    query.push(columns);
    query.push(ENTRY_JOINS).push_bind(user_id);
    if !push_stream(&mut query, user_id, &filter.stream) {
        return None;
    }
    match filter.read {
        ReadFilter::Any => {}
        ReadFilter::Unread => {
            query.push(" AND st.is_read = 0");
        }
        ReadFilter::Read => {
            query.push(" AND st.is_read = 1");
        }
    }
    if filter.starred_only {
        query.push(" AND st.is_starred = 1");
    }
    if let Some(newer_than) = filter.newer_than {
        query.push(" AND e.fetched_at >= ").push_bind(newer_than);
    }
    if let Some(older_than) = filter.older_than {
        query.push(" AND e.fetched_at < ").push_bind(older_than);
    }
    let (comparison, order) = if filter.oldest_first {
        (">", "ASC")
    } else {
        ("<", "DESC")
    };
    // Ordering and paging use the copy of `published_at` on the state row,
    // so every listing walks an `entry_states` index instead of sorting.
    if let Some(cursor) = filter.cursor {
        query
            .push(" AND (st.published_at, st.entry_id) ")
            .push(comparison)
            .push(" (")
            .push_bind(cursor.published_at)
            .push(", ")
            .push_bind(cursor.id)
            .push(")");
    }
    query
        .push(" ORDER BY st.published_at ")
        .push(order)
        .push(", st.entry_id ")
        .push(order)
        .push(" LIMIT ")
        .push_bind(filter.limit.clamp(1, 10_000));
    Some(query)
}

/// Loads entries with content by id, in the order given, skipping ids the
/// user has no state for.
///
/// # Errors
///
/// Returns a database error when the query fails.
pub async fn entries_by_ids(
    db: &SqlitePool,
    user_id: i64,
    ids: &[i64],
) -> AppResult<Vec<EntryDetail>> {
    load_entries(db, user_id, ids, true).await
}

/// Joins of [`load_entries`] with the extracted articles.
static ENTRY_JOINS_WITH_EXTRACTS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    ENTRY_JOINS.replace(
        " WHERE st.user_id = ",
        " LEFT JOIN entry_extracts x ON x.entry_id = e.id WHERE st.user_id = ",
    )
});

/// Loads entries by id; without `content`, the bodies are left empty
/// (listing fields, flags and tags only).
async fn load_entries(
    db: &SqlitePool,
    user_id: i64,
    ids: &[i64],
    content: bool,
) -> AppResult<Vec<EntryDetail>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let id_list = crate::db::json_list(ids);
    let mut query = QueryBuilder::<Sqlite>::new(ENTRY_COLUMNS);
    if content {
        query.push(
            ", e.content_html, NULLIF(x.content_html, '') AS full_html, x.error AS full_error,
             COALESCE(s.full_content, 0) AS full_content",
        );
        query.push(ENTRY_JOINS_WITH_EXTRACTS.as_str());
    } else {
        query
            .push(", '' AS content_html, NULL AS full_html, NULL AS full_error, 0 AS full_content");
        query.push(ENTRY_JOINS);
    }
    query.push_bind(user_id);
    query
        .push(" AND e.id IN (SELECT value FROM json_each(")
        .push_bind(&id_list)
        .push("))");
    let rows = query.build().fetch_all(db).await?;
    let mut details = Vec::with_capacity(rows.len());
    for row in rows {
        use sqlx::Row;
        let feed_html: String = row.try_get("content_html")?;
        let full_html: Option<String> = row.try_get("full_html")?;
        let prefers_full: bool = row.try_get("full_content")?;
        let showing_full = prefers_full && full_html.is_some();
        details.push(EntryDetail {
            row: EntryRow::from_row(&row)?,
            feed_html,
            full_html,
            full_error: row.try_get("full_error")?,
            showing_full,
            tags: Vec::new(),
        });
    }
    let mut tags: std::collections::HashMap<i64, Vec<Tag>> = std::collections::HashMap::new();
    for (entry_id, id, name) in sqlx::query_as::<_, (i64, i64, String)>(
        "SELECT et.entry_id, t.id, t.name FROM entry_tags et JOIN tags t ON t.id = et.tag_id
         WHERE et.user_id = ? AND et.entry_id IN (SELECT value FROM json_each(?))
         ORDER BY t.name COLLATE NOCASE",
    )
    .bind(user_id)
    .bind(&id_list)
    .fetch_all(db)
    .await?
    {
        tags.entry(entry_id).or_default().push(Tag { id, name });
    }
    for detail in &mut details {
        detail.tags = tags.remove(&detail.row.id).unwrap_or_default();
    }
    let positions: std::collections::HashMap<i64, usize> = ids
        .iter()
        .enumerate()
        .map(|(position, id)| (*id, position))
        .rev()
        .collect();
    details.sort_by_key(|detail| positions.get(&detail.row.id).copied());
    Ok(details)
}

/// Loads one entry with content.
///
/// # Errors
///
/// Returns [`AppError::NotFound`] when the user cannot see the entry.
pub async fn entry(db: &SqlitePool, user_id: i64, entry_id: i64) -> AppResult<EntryDetail> {
    entries_by_ids(db, user_id, &[entry_id])
        .await?
        .pop()
        .ok_or(AppError::NotFound)
}

/// Loads one entry without its content: listing fields, flags and tags, for
/// responses that do not show the body.
///
/// # Errors
///
/// Returns [`AppError::NotFound`] when the user cannot see the entry.
pub async fn entry_without_content(
    db: &SqlitePool,
    user_id: i64,
    entry_id: i64,
) -> AppResult<EntryDetail> {
    load_entries(db, user_id, &[entry_id], false)
        .await?
        .pop()
        .ok_or(AppError::NotFound)
}

/// Sets the read flag of entries. Returns the number of changed rows.
///
/// # Errors
///
/// Returns a database error when the update fails.
pub async fn set_read(db: &SqlitePool, user_id: i64, ids: &[i64], read: bool) -> AppResult<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    Ok(sqlx::query(
        "UPDATE entry_states SET is_read = ?, read_at = ?
         WHERE user_id = ? AND is_read <> ? AND entry_id IN (SELECT value FROM json_each(?))",
    )
    .bind(read)
    .bind(read.then(now))
    .bind(user_id)
    .bind(read)
    .bind(crate::db::json_list(ids))
    .execute(db)
    .await?
    .rows_affected())
}

/// Sets the starred flag of entries. Returns the number of changed rows.
///
/// # Errors
///
/// Returns a database error when the update fails.
pub async fn set_starred(
    db: &SqlitePool,
    user_id: i64,
    ids: &[i64],
    starred: bool,
) -> AppResult<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    Ok(sqlx::query(
        "UPDATE entry_states SET is_starred = ?, starred_at = ?
         WHERE user_id = ? AND is_starred <> ? AND entry_id IN (SELECT value FROM json_each(?))",
    )
    .bind(starred)
    .bind(starred.then(now))
    .bind(user_id)
    .bind(starred)
    .bind(crate::db::json_list(ids))
    .execute(db)
    .await?
    .rows_affected())
}

/// Marks every unread entry of `stream` read that the server stored at or
/// before `fetched_before` (Unix seconds), so entries arriving after the
/// user looked at the list stay unread.
///
/// # Errors
///
/// Returns a database error when the update fails.
pub async fn mark_stream_read(
    db: &SqlitePool,
    user_id: i64,
    stream: &Stream,
    fetched_before: Option<i64>,
) -> AppResult<u64> {
    let mut query = QueryBuilder::<Sqlite>::new("UPDATE entry_states SET is_read = 1, read_at = ");
    query
        .push_bind(now())
        .push(" WHERE user_id = ")
        .push_bind(user_id)
        .push(" AND is_read = 0 AND entry_id IN (SELECT e.id");
    query.push(ENTRY_JOINS).push_bind(user_id);
    if !push_stream(&mut query, user_id, stream) {
        return Ok(0);
    }
    if let Some(before) = fetched_before {
        query.push(" AND e.fetched_at <= ").push_bind(before);
    }
    query.push(")");
    Ok(query.build().execute(db).await?.rows_affected())
}

/// One subscription in the sidebar or subscription list.
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct FeedNode {
    /// Feed id.
    pub feed_id: i64,
    /// Display title.
    pub title: String,
    /// Custom title, if set.
    pub custom_title: Option<String>,
    /// Feed URL.
    pub url: String,
    /// Site home page.
    pub site_url: Option<String>,
    /// Icon URL.
    pub icon_url: Option<String>,
    /// Category id.
    pub category_id: Option<i64>,
    /// Unread entries.
    pub unread: i64,
    /// Last fetch error, if the feed is failing.
    pub last_error: Option<String>,
    /// Consecutive failures.
    pub error_count: i64,
    /// Last successful fetch.
    pub last_success_at: Option<i64>,
    /// Subscription time.
    pub subscribed_at: i64,
    /// Version (fetch time) of the stored favicon, if any.
    pub icon_version: Option<i64>,
    /// The subscriber prefers full articles.
    pub full_content: bool,
}

/// A category with its subscriptions.
#[derive(Debug, Clone, Serialize)]
pub struct CategoryNode {
    /// Category id.
    pub id: i64,
    /// Category name.
    pub name: String,
    /// Unread entries across its feeds.
    pub unread: i64,
    /// Its subscriptions.
    pub feeds: Vec<FeedNode>,
}

/// The subscription tree with counts.
#[derive(Debug, Clone, Serialize)]
pub struct Sidebar {
    /// Unread entries across all subscriptions.
    pub total_unread: i64,
    /// Starred entries.
    pub starred: i64,
    /// Categories, in order.
    pub categories: Vec<CategoryNode>,
    /// Subscriptions without a category.
    pub uncategorized: Vec<FeedNode>,
    /// The user's entry labels.
    pub tags: Vec<TagNode>,
}

/// Lists the user's subscriptions with unread counts, by title.
///
/// # Errors
///
/// Returns a database error when the query fails.
pub async fn subscriptions(db: &SqlitePool, user_id: i64) -> AppResult<Vec<FeedNode>> {
    Ok(sqlx::query_as::<_, FeedNode>(
        "SELECT s.feed_id,
                COALESCE(NULLIF(s.custom_title, ''), NULLIF(f.title, ''), f.url) AS title,
                s.custom_title, f.url, f.site_url, f.icon_url, s.category_id,
                COALESCE(u.unread, 0) AS unread,
                f.last_error, f.error_count, f.last_success_at, s.created_at AS subscribed_at,
                (SELECT fi.fetched_at FROM feed_icons fi WHERE fi.feed_id = s.feed_id) AS icon_version,
                s.full_content
         FROM subscriptions s
         JOIN feeds f ON f.id = s.feed_id
         LEFT JOIN (SELECT feed_id, count(*) AS unread FROM entry_states
                    WHERE user_id = ? AND is_read = 0 GROUP BY feed_id) u ON u.feed_id = s.feed_id
         WHERE s.user_id = ?
         ORDER BY title COLLATE NOCASE",
    )
    .bind(user_id)
    .bind(user_id)
    .fetch_all(db)
    .await?)
}

/// A category without its feeds.
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Category {
    /// Category id.
    pub id: i64,
    /// Category name.
    pub name: String,
}

/// Lists the user's categories in display order.
///
/// # Errors
///
/// Returns a database error when the query fails.
pub async fn categories(db: &SqlitePool, user_id: i64) -> AppResult<Vec<Category>> {
    Ok(sqlx::query_as::<_, Category>(
        "SELECT id, name FROM categories WHERE user_id = ? ORDER BY position, name COLLATE NOCASE",
    )
    .bind(user_id)
    .fetch_all(db)
    .await?)
}

/// Builds the sidebar tree.
///
/// # Errors
///
/// Returns a database error when a query fails.
pub async fn sidebar(db: &SqlitePool, user_id: i64) -> AppResult<Sidebar> {
    let feeds = subscriptions(db, user_id).await?;
    let mut categories: Vec<CategoryNode> = categories(db, user_id)
        .await?
        .into_iter()
        .map(|category| CategoryNode {
            id: category.id,
            name: category.name,
            unread: 0,
            feeds: Vec::new(),
        })
        .collect();
    let mut uncategorized = Vec::new();
    let mut total_unread = 0;
    for feed in feeds {
        total_unread += feed.unread;
        match feed
            .category_id
            .and_then(|id| categories.iter_mut().find(|category| category.id == id))
        {
            Some(category) => {
                category.unread += feed.unread;
                category.feeds.push(feed);
            }
            None => uncategorized.push(feed),
        }
    }
    let starred: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM entry_states WHERE user_id = ? AND is_starred = 1",
    )
    .bind(user_id)
    .fetch_one(db)
    .await?;
    Ok(Sidebar {
        total_unread,
        starred,
        categories,
        uncategorized,
        tags: tags(db, user_id).await?,
    })
}

fn category_name(name: &str) -> AppResult<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 100 || name.contains('/') {
        return Err(AppError::BadRequest(
            "category names must be 1-100 characters without '/'".into(),
        ));
    }
    Ok(name.to_owned())
}

/// Creates a category, or returns the existing one with that name.
///
/// # Errors
///
/// Returns [`AppError::BadRequest`] for invalid names.
pub async fn ensure_category(db: &SqlitePool, user_id: i64, name: &str) -> AppResult<i64> {
    let name = category_name(name)?;
    Ok(sqlx::query_scalar(
        "INSERT INTO categories (user_id, name, position)
         VALUES (?, ?, (SELECT COALESCE(max(position), 0) + 1 FROM categories WHERE user_id = ?))
         ON CONFLICT(user_id, name) DO UPDATE SET name = excluded.name RETURNING id",
    )
    .bind(user_id)
    .bind(&name)
    .bind(user_id)
    .fetch_one(db)
    .await?)
}

/// Finds a category by name.
///
/// # Errors
///
/// Returns a database error when the query fails.
pub async fn category_by_name(db: &SqlitePool, user_id: i64, name: &str) -> AppResult<Option<i64>> {
    Ok(
        sqlx::query_scalar("SELECT id FROM categories WHERE user_id = ? AND name = ?")
            .bind(user_id)
            .bind(name.trim())
            .fetch_optional(db)
            .await?,
    )
}

/// Renames a category; renaming onto an existing name merges the two.
///
/// # Errors
///
/// Returns [`AppError::NotFound`] for foreign categories and
/// [`AppError::BadRequest`] for invalid names.
pub async fn rename_category(
    db: &SqlitePool,
    user_id: i64,
    category_id: i64,
    name: &str,
) -> AppResult<()> {
    let name = category_name(name)?;
    let mut tx = crate::db::write_tx(db).await?;
    let owned: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM categories WHERE id = ? AND user_id = ?)")
            .bind(category_id)
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
    if !owned {
        return Err(AppError::NotFound);
    }
    let existing: Option<i64> =
        sqlx::query_scalar("SELECT id FROM categories WHERE user_id = ? AND name = ? AND id <> ?")
            .bind(user_id)
            .bind(&name)
            .bind(category_id)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(target) = existing {
        sqlx::query("UPDATE subscriptions SET category_id = ? WHERE category_id = ?")
            .bind(target)
            .bind(category_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM categories WHERE id = ?")
            .bind(category_id)
            .execute(&mut *tx)
            .await?;
    } else {
        sqlx::query("UPDATE categories SET name = ? WHERE id = ?")
            .bind(&name)
            .bind(category_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Deletes a category; its subscriptions become uncategorized.
///
/// # Errors
///
/// Returns [`AppError::NotFound`] for foreign categories.
pub async fn delete_category(db: &SqlitePool, user_id: i64, category_id: i64) -> AppResult<()> {
    let deleted = sqlx::query("DELETE FROM categories WHERE id = ? AND user_id = ?")
        .bind(category_id)
        .bind(user_id)
        .execute(db)
        .await?
        .rows_affected();
    if deleted == 0 {
        return Err(AppError::NotFound);
    }
    Ok(())
}

/// A label with its entry counts, for the sidebar and the API.
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct TagNode {
    /// Tag id.
    pub id: i64,
    /// Label name.
    pub name: String,
    /// Labelled entries.
    pub total: i64,
    /// Labelled unread entries.
    pub unread: i64,
}

pub(crate) fn tag_name(name: &str) -> AppResult<String> {
    // Same rules as categories: they share the Google Reader label space.
    category_name(name)
}

/// Lists the user's labels with counts.
///
/// # Errors
///
/// Returns a database error when the query fails.
pub async fn tags(db: &SqlitePool, user_id: i64) -> AppResult<Vec<TagNode>> {
    Ok(sqlx::query_as::<_, TagNode>(
        "SELECT t.id, t.name, count(st.entry_id) AS total,
                COALESCE(sum(st.is_read = 0), 0) AS unread
         FROM tags t
         LEFT JOIN entry_tags et ON et.tag_id = t.id
         LEFT JOIN entry_states st ON st.user_id = et.user_id AND st.entry_id = et.entry_id
         WHERE t.user_id = ?
         GROUP BY t.id
         ORDER BY t.name COLLATE NOCASE",
    )
    .bind(user_id)
    .fetch_all(db)
    .await?)
}

/// Finds a label by name.
///
/// # Errors
///
/// Returns a database error when the query fails.
pub async fn tag_by_name(db: &SqlitePool, user_id: i64, name: &str) -> AppResult<Option<i64>> {
    Ok(
        sqlx::query_scalar("SELECT id FROM tags WHERE user_id = ? AND name = ?")
            .bind(user_id)
            .bind(name.trim())
            .fetch_optional(db)
            .await?,
    )
}

/// Labels entries (those the user can see) with `name`, creating the label.
/// Returns the tag id.
///
/// # Errors
///
/// Returns [`AppError::BadRequest`] for invalid names.
pub async fn add_tag(
    db: &SqlitePool,
    user_id: i64,
    entry_ids: &[i64],
    name: &str,
) -> AppResult<i64> {
    let name = tag_name(name)?;
    let mut tx = crate::db::write_tx(db).await?;
    let tag_id: i64 = sqlx::query_scalar(
        "INSERT INTO tags (user_id, name) VALUES (?, ?)
         ON CONFLICT(user_id, name) DO UPDATE SET name = excluded.name RETURNING id",
    )
    .bind(user_id)
    .bind(&name)
    .fetch_one(&mut *tx)
    .await?;
    for entry_id in entry_ids {
        sqlx::query(
            "INSERT OR IGNORE INTO entry_tags (user_id, entry_id, tag_id)
             SELECT user_id, entry_id, ? FROM entry_states WHERE user_id = ? AND entry_id = ?",
        )
        .bind(tag_id)
        .bind(user_id)
        .bind(entry_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(tag_id)
}

/// Removes a label from entries.
///
/// # Errors
///
/// Returns a database error when the delete fails.
pub async fn remove_tag(
    db: &SqlitePool,
    user_id: i64,
    entry_ids: &[i64],
    tag_id: i64,
) -> AppResult<()> {
    for entry_id in entry_ids {
        sqlx::query("DELETE FROM entry_tags WHERE user_id = ? AND tag_id = ? AND entry_id = ?")
            .bind(user_id)
            .bind(tag_id)
            .bind(entry_id)
            .execute(db)
            .await?;
    }
    Ok(())
}

/// Renames a label; renaming onto an existing label merges the two.
///
/// # Errors
///
/// Returns [`AppError::NotFound`] for foreign labels and
/// [`AppError::BadRequest`] for invalid names.
pub async fn rename_tag(db: &SqlitePool, user_id: i64, tag_id: i64, name: &str) -> AppResult<()> {
    let name = tag_name(name)?;
    let mut tx = crate::db::write_tx(db).await?;
    let owned: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tags WHERE id = ? AND user_id = ?)")
            .bind(tag_id)
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
    if !owned {
        return Err(AppError::NotFound);
    }
    let existing: Option<i64> =
        sqlx::query_scalar("SELECT id FROM tags WHERE user_id = ? AND name = ? AND id <> ?")
            .bind(user_id)
            .bind(&name)
            .bind(tag_id)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(target) = existing {
        sqlx::query("UPDATE OR IGNORE entry_tags SET tag_id = ? WHERE tag_id = ?")
            .bind(target)
            .bind(tag_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM tags WHERE id = ?")
            .bind(tag_id)
            .execute(&mut *tx)
            .await?;
    } else {
        sqlx::query("UPDATE tags SET name = ? WHERE id = ?")
            .bind(&name)
            .bind(tag_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Deletes a label and removes it from every entry.
///
/// # Errors
///
/// Returns [`AppError::NotFound`] for foreign labels.
pub async fn delete_tag(db: &SqlitePool, user_id: i64, tag_id: i64) -> AppResult<()> {
    let deleted = sqlx::query("DELETE FROM tags WHERE id = ? AND user_id = ?")
        .bind(tag_id)
        .bind(user_id)
        .execute(db)
        .await?
        .rows_affected();
    if deleted == 0 {
        return Err(AppError::NotFound);
    }
    Ok(())
}

/// Removes a subscription and the user's non-starred states for it.
///
/// # Errors
///
/// Returns [`AppError::NotFound`] when the user is not subscribed.
pub async fn unsubscribe(db: &SqlitePool, user_id: i64, feed_id: i64) -> AppResult<()> {
    let mut tx = crate::db::write_tx(db).await?;
    let deleted = sqlx::query("DELETE FROM subscriptions WHERE user_id = ? AND feed_id = ?")
        .bind(user_id)
        .bind(feed_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if deleted == 0 {
        return Err(AppError::NotFound);
    }
    // Starred and labelled entries stay reachable after unsubscribing.
    sqlx::query(
        "DELETE FROM entry_states WHERE user_id = ? AND feed_id = ? AND is_starred = 0
           AND NOT EXISTS (SELECT 1 FROM entry_tags et
                           WHERE et.user_id = entry_states.user_id AND et.entry_id = entry_states.entry_id)",
    )
        .bind(user_id)
        .bind(feed_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Changes a subscription's custom title (empty clears it) and category.
///
/// # Errors
///
/// Returns [`AppError::NotFound`] for unknown subscriptions or foreign
/// categories.
pub async fn update_subscription(
    db: &SqlitePool,
    user_id: i64,
    feed_id: i64,
    custom_title: Option<&str>,
    category_id: Option<Option<i64>>,
    full_content: Option<bool>,
) -> AppResult<()> {
    if let Some(Some(category_id)) = category_id {
        let owned: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM categories WHERE id = ? AND user_id = ?)",
        )
        .bind(category_id)
        .bind(user_id)
        .fetch_one(db)
        .await?;
        if !owned {
            return Err(AppError::NotFound);
        }
    }
    let title = custom_title
        .map(str::trim)
        .map(|title| title.chars().take(200).collect::<String>());
    let updated = sqlx::query(
        "UPDATE subscriptions SET
           custom_title = CASE WHEN ? THEN NULLIF(?, '') ELSE custom_title END,
           category_id = CASE WHEN ? THEN ? ELSE category_id END,
           full_content = COALESCE(?, full_content)
         WHERE user_id = ? AND feed_id = ?",
    )
    .bind(title.is_some())
    .bind(title)
    .bind(category_id.is_some())
    .bind(category_id.flatten())
    .bind(full_content)
    .bind(user_id)
    .bind(feed_id)
    .execute(db)
    .await?
    .rows_affected();
    if updated == 0 {
        return Err(AppError::NotFound);
    }
    Ok(())
}

/// True when the user is subscribed to the feed.
///
/// # Errors
///
/// Returns a database error when the query fails.
pub async fn is_subscribed(db: &SqlitePool, user_id: i64, feed_id: i64) -> AppResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM subscriptions WHERE user_id = ? AND feed_id = ?)",
    )
    .bind(user_id)
    .bind(feed_id)
    .fetch_one(db)
    .await?)
}
