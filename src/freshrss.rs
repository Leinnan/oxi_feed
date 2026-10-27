//! Import from a FreshRSS export: the ZIP made by FreshRSS's
//! *Import/Export → Export* (an OPML file, `starred_*.json` and one
//! `feed_*.json` per feed, in Google Reader JSON as written by FreshRSS's
//! `toGReader('freshrss')`), or one of those files on its own.
//!
//! The import runs as a background job: subscriptions and categories first
//! (with FreshRSS's full-article flag and simple auto-read filters), then
//! the entries with the user's read, starred and label state. Entries are
//! stored like fetched ones and later fetches recognize them (see
//! `feed::store::import_entries`).
//!
//! The archive is untrusted input: file count, per-file and total
//! uncompressed sizes and the number of items are capped while reading,
//! never trusted from the archive's own headers.

use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    AppError, AppResult, AppState,
    db::now,
    feed::{
        self, fetch,
        parse::{ParsedEntry, SUMMARY_CHARS},
        sanitize::{Sanitizer, excerpt, html_to_text},
        store::{self, ImportedEntry},
    },
    filters, opml, reader,
};

/// Files read from one archive.
const MAX_FILES: usize = 20_000;
/// Uncompressed size of one file.
const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// Uncompressed size of the whole archive.
const MAX_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
/// Entries read from one archive.
const MAX_ITEMS: usize = 1_000_000;
/// Notes kept for the summary.
const MAX_NOTES: usize = 50;

/// What to bring over.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ImportOptions {
    /// Entries of followed feeds with their read and unread state.
    pub read_state: bool,
    /// Starred entries and labels.
    pub starred_labels: bool,
    /// Full-article preference and auto-read filters.
    pub settings: bool,
}

/// Progress and summary of an import job.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Counters {
    /// Export files processed.
    pub files: usize,
    /// Files in the archive that are not part of a FreshRSS export.
    pub ignored_files: usize,
    /// New subscriptions.
    pub feeds_added: usize,
    /// Feeds the user already followed.
    pub feeds_existing: usize,
    /// Feeds FreshRSS had muted (imported as normal subscriptions).
    pub feeds_muted: usize,
    /// Entries stored for the first time.
    pub entries_imported: usize,
    /// Entries that were already stored.
    pub entries_matched: usize,
    /// Entries marked read.
    pub marked_read: usize,
    /// Entries starred.
    pub starred: usize,
    /// Label assignments.
    pub labelled: usize,
    /// FreshRSS filters converted into filter rules.
    pub filters_converted: usize,
    /// FreshRSS filters that have no equivalent.
    pub filters_skipped: usize,
    /// Entries without a usable feed or link.
    pub items_skipped: usize,
}

/// One file of an export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Opml,
    /// `feed_*.json`: one feed's entries.
    Feed,
    /// `starred_*.json` (or another FreshRSS JSON list).
    Starred,
}

/// Where the export's files are.
#[derive(Debug, Clone)]
enum Source {
    /// A ZIP archive: `(index in the archive, kind)`.
    Zip(Vec<(usize, Kind)>),
    /// A single uploaded file.
    Single(Kind),
}

fn classify(name: &str) -> Option<Kind> {
    let file = Path::new(name.rsplit('/').next().unwrap_or(name));
    let extension = file
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    let stem = file
        .file_name()
        .and_then(|stem| stem.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match extension.as_deref() {
        // FreshRSS names it `feeds_<day>.opml.xml`.
        Some("opml" | "xml") => Some(Kind::Opml),
        Some("json") if stem.starts_with("feed_") => Some(Kind::Feed),
        Some("json") => Some(Kind::Starred),
        _ => None,
    }
}

/// Inspects the upload: a ZIP archive, or one OPML or JSON file.
fn inspect(path: &Path, counters: &mut Counters) -> AppResult<Source> {
    let mut magic = [0_u8; 4];
    let read = std::fs::File::open(path)?.read(&mut magic)?;
    if read == 4 && magic == *b"PK\x03\x04" {
        let archive = zip::ZipArchive::new(std::fs::File::open(path)?)
            .map_err(|error| AppError::BadRequest(format!("not a readable ZIP file: {error}")))?;
        if archive.len() > MAX_FILES {
            return Err(AppError::BadRequest(format!(
                "the archive holds more than {MAX_FILES} files"
            )));
        }
        let mut files = Vec::new();
        for index in 0..archive.len() {
            let Some(name) = archive.name_for_index(index) else {
                continue;
            };
            if name.ends_with('/') {
                continue;
            }
            match classify(name) {
                Some(kind) => files.push((index, kind)),
                None => counters.ignored_files += 1,
            }
        }
        if !files.iter().any(|(_, kind)| *kind == Kind::Opml)
            && !files.iter().any(|(_, kind)| *kind != Kind::Opml)
        {
            return Err(AppError::BadRequest(
                "the archive contains no FreshRSS export files (OPML or JSON)".into(),
            ));
        }
        // Subscriptions first, then each feed's entries, then starred ones.
        files.sort_by_key(|(index, kind)| {
            let rank = match kind {
                Kind::Opml => 0,
                Kind::Feed => 1,
                Kind::Starred => 2,
            };
            (rank, *index)
        });
        return Ok(Source::Zip(files));
    }
    let first = magic[..read]
        .iter()
        .find(|byte| !byte.is_ascii_whitespace())
        .copied();
    match first {
        Some(b'{') => Ok(Source::Single(Kind::Starred)),
        Some(b'<') => Ok(Source::Single(Kind::Opml)),
        _ => Err(AppError::BadRequest(
            "expected a FreshRSS export ZIP, an OPML file or a FreshRSS JSON file".into(),
        )),
    }
}

/// An open export: the ZIP archive (opened once per job), or the path of
/// a single uploaded file.
enum Opened {
    Zip(zip::ZipArchive<std::fs::File>),
    Single(PathBuf),
}

impl Opened {
    fn open(path: &Path, source: &Source) -> AppResult<Self> {
        Ok(match source {
            Source::Zip(_) => Self::Zip(
                zip::ZipArchive::new(std::fs::File::open(path)?)
                    .map_err(|error| AppError::BadRequest(error.to_string()))?,
            ),
            Source::Single(_) => Self::Single(path.to_owned()),
        })
    }

    /// Streams file `position` of `source` through `read`, enforcing the
    /// per-file and total size limits on the bytes actually read.
    fn with_file<T>(
        &mut self,
        source: &Source,
        position: usize,
        total: &mut u64,
        read: impl FnOnce(&mut dyn Read) -> AppResult<T>,
    ) -> AppResult<T> {
        let mut budget = Budget {
            read: 0,
            total,
            exceeded: None,
        };
        let outcome = match self {
            Self::Zip(archive) => {
                let index = match source {
                    Source::Zip(files) => files.get(position).map_or(0, |(index, _)| *index),
                    Source::Single(_) => 0,
                };
                let file = archive
                    .by_index(index)
                    .map_err(|error| AppError::BadRequest(error.to_string()))?;
                read(&mut budget.wrap(file))
            }
            Self::Single(path) => read(&mut budget.wrap(std::fs::File::open(&*path)?)),
        };
        // A limit error explains a parse error caused by the cut-off input.
        match budget.exceeded {
            Some(message) => Err(AppError::BadRequest(message)),
            None => outcome,
        }
    }
}

/// Counts the bytes read from export files against [`MAX_FILE_BYTES`] and
/// [`MAX_TOTAL_BYTES`].
struct Budget<'a> {
    read: u64,
    total: &'a mut u64,
    exceeded: Option<String>,
}

impl<'a> Budget<'a> {
    fn wrap<R: Read>(&mut self, inner: R) -> Budgeted<'_, 'a, R> {
        Budgeted {
            budget: self,
            inner,
        }
    }
}

struct Budgeted<'b, 'a, R> {
    budget: &'b mut Budget<'a>,
    inner: R,
}

impl<R: Read> Read for Budgeted<'_, '_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let count = self.inner.read(buf)?;
        let budget = &mut *self.budget;
        budget.read += count as u64;
        *budget.total += count as u64;
        if budget.read > MAX_FILE_BYTES {
            budget.exceeded = Some(format!(
                "a file in the export is larger than {} MiB",
                MAX_FILE_BYTES / 1024 / 1024
            ));
        } else if *budget.total > MAX_TOTAL_BYTES {
            budget.exceeded = Some(format!(
                "the export is larger than {} MiB uncompressed",
                MAX_TOTAL_BYTES / 1024 / 1024
            ));
        }
        match &budget.exceeded {
            Some(message) => Err(std::io::Error::other(message.clone())),
            None => Ok(count),
        }
    }
}

// FreshRSS JSON (Google Reader items, `toGReader('freshrss')`).

/// Deserializes an export object, handing each element of `items` to
/// `on_item` as soon as it is read, so a file is never held in memory
/// whole. Other members are skipped.
struct ExportSeed<'f, F>(&'f mut F);

impl<'de, F: FnMut(Item) -> Result<(), String>> serde::de::DeserializeSeed<'de>
    for ExportSeed<'_, F>
{
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de, F: FnMut(Item) -> Result<(), String>> serde::de::Visitor<'de> for ExportSeed<'_, F> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a FreshRSS export object")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(key) = map.next_key::<String>()? {
            if key == "items" {
                map.next_value_seed(ItemsSeed(&mut *self.0))?;
            } else {
                map.next_value::<serde::de::IgnoredAny>()?;
            }
        }
        Ok(())
    }
}

/// The `items` array of an export, element by element.
struct ItemsSeed<'f, F>(&'f mut F);

impl<'de, F: FnMut(Item) -> Result<(), String>> serde::de::DeserializeSeed<'de>
    for ItemsSeed<'_, F>
{
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de, F: FnMut(Item) -> Result<(), String>> serde::de::Visitor<'de> for ItemsSeed<'_, F> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a list of items")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while let Some(item) = seq.next_element::<Item>()? {
            (self.0)(item).map_err(serde::de::Error::custom)?;
        }
        Ok(())
    }
}

#[derive(Deserialize, Default)]
struct Link {
    #[serde(default)]
    href: String,
}

#[derive(Deserialize, Default)]
struct Body {
    #[serde(default)]
    content: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Origin {
    #[serde(default)]
    feed_url: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Item {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    guid: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    published: Option<i64>,
    #[serde(default)]
    crawl_time_msec: Option<serde_json::Value>,
    #[serde(default)]
    canonical: Vec<Link>,
    #[serde(default)]
    alternate: Vec<Link>,
    #[serde(default)]
    content: Option<Body>,
    #[serde(default)]
    summary: Option<Body>,
    #[serde(default)]
    categories: Vec<String>,
    #[serde(default)]
    origin: Origin,
}

/// An item ready to store, with the feed it belongs to.
struct Converted {
    feed_url: String,
    feed_title: Option<String>,
    entry: ImportedEntry,
}

/// The user's state from an item's categories: read (`None` when unknown
/// or not imported), starred, and labels.
fn states(categories: &[String], options: ImportOptions) -> (Option<bool>, bool, Vec<String>) {
    let mut read = None;
    let mut starred = false;
    let mut labels = Vec::new();
    for category in categories {
        if let Some((_, state)) = category.split_once("/state/com.google/") {
            match state {
                "read" => read = Some(true),
                "unread" => read = Some(false),
                "starred" => starred = true,
                _ => {}
            }
        } else if let Some((_, label)) = category.split_once("/label/") {
            labels.push(label.to_owned());
        }
    }
    if !options.read_state {
        read = None;
    }
    if !options.starred_labels {
        starred = false;
        labels.clear();
    }
    (read, starred, labels)
}

/// Items converted per batch handed to the storing side.
const ITEM_BATCH: usize = 500;

/// Streams a FreshRSS JSON file from `reader`, converting each item and
/// handing batches of [`ITEM_BATCH`] to `send` (CPU-bound: runs on the
/// blocking pool). Returns the number of items skipped for lacking a feed
/// URL or any id. `send` returns false when the storing side stopped.
fn stream_items(
    reader: &mut dyn Read,
    now: i64,
    options: ImportOptions,
    mut send: impl FnMut(Vec<Converted>) -> bool,
) -> AppResult<usize> {
    let mut batch = Vec::with_capacity(ITEM_BATCH);
    let mut skipped = 0;
    let mut on_item = |item: Item| {
        match convert_item(item, now, options) {
            Some(converted) => batch.push(converted),
            None => skipped += 1,
        }
        if batch.len() >= ITEM_BATCH
            && !send(std::mem::replace(
                &mut batch,
                Vec::with_capacity(ITEM_BATCH),
            ))
        {
            return Err(STOPPED.to_owned());
        }
        Ok(())
    };
    let mut deserializer = serde_json::Deserializer::from_reader(std::io::BufReader::new(reader));
    serde::de::DeserializeSeed::deserialize(ExportSeed(&mut on_item), &mut deserializer)
        .and_then(|()| deserializer.end())
        .map_err(|error| AppError::BadRequest(format!("invalid FreshRSS JSON: {error}")))?;
    if !batch.is_empty() {
        send(batch);
    }
    Ok(skipped)
}

/// Error text of a stream stopped because the storing side gave up.
const STOPPED: &str = "the import stopped";

/// Converts one FreshRSS item into an entry; `None` for items without a
/// feed URL or any id.
fn convert_item(item: Item, now: i64, options: ImportOptions) -> Option<Converted> {
    let feed_url = item
        .origin
        .feed_url
        .as_deref()
        .and_then(|raw| fetch::parse_url(raw).ok())
        .map(String::from)?;
    let url = item
        .canonical
        .iter()
        .chain(&item.alternate)
        .map(|link| link.href.trim())
        .find(|href| href.starts_with("http://") || href.starts_with("https://"))
        .map(str::to_owned);
    // The feed's own id, as the parser would derive it: the guid, else
    // the link.
    let guid = item
        .guid
        .clone()
        .filter(|guid| !guid.trim().is_empty())
        .or_else(|| url.clone())
        .or_else(|| item.id.clone())?;
    let (read, starred, labels) = states(&item.categories, options);
    let base = url.as_deref().and_then(|raw| Url::parse(raw).ok());
    let raw_html = item
        .content
        .or(item.summary)
        .map(|body| body.content)
        .unwrap_or_default();
    let content_html = Sanitizer::new(base.as_ref()).clean(&raw_html);
    let text = html_to_text(&content_html);
    let title = item
        .title
        .as_deref()
        .map(html_to_text)
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| excerpt(&text, 80));
    let fetched_at = item
        .crawl_time_msec
        .as_ref()
        .and_then(|value| match value {
            serde_json::Value::String(text) => text.parse::<i64>().ok(),
            serde_json::Value::Number(number) => number.as_i64(),
            _ => None,
        })
        .map(|millis| millis / 1000);
    let published_at = item.published.or(fetched_at).unwrap_or(now).min(now);
    Some(Converted {
        feed_url,
        feed_title: item.origin.title.as_deref().map(html_to_text),
        entry: ImportedEntry {
            entry: ParsedEntry {
                guid,
                url,
                title,
                author: item.author.as_deref().map(html_to_text).unwrap_or_default(),
                summary: excerpt(&text, SUMMARY_CHARS),
                content_html,
                published_at,
                updated_at: None,
            },
            fetched_at: fetched_at.unwrap_or(published_at).min(now),
            read,
            starred,
            labels,
        },
    })
}

/// Converts a FreshRSS auto-read search into a filter rule `(field,
/// phrase)`. Only searches with exactly the same meaning are converted:
/// one word or one quoted phrase, optionally with `intitle:` or `author:`.
/// FreshRSS treats several unquoted words as all-of, and supports
/// operators (`OR`, `!`, dates, URLs, tags, regular expressions) that rules
/// cannot express; those return `None`.
#[must_use]
pub fn convert_filter(search: &str) -> Option<(&'static str, String)> {
    let search = search.trim();
    let (field, rest) = if let Some(rest) = search.strip_prefix("intitle:") {
        ("title", rest)
    } else if let Some(rest) = search.strip_prefix("author:") {
        ("author", rest)
    } else {
        ("any", search)
    };
    let phrase = if let Some(quoted) = rest
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        (!quoted.contains('"')).then_some(quoted)?
    } else {
        let simple = !rest.is_empty()
            && !rest.contains(char::is_whitespace)
            && !rest.contains(':')
            && !rest.starts_with(['!', '-', '#', '/', '"', '(']);
        simple.then_some(rest)?
    };
    let phrase = phrase.trim();
    (!phrase.is_empty()).then(|| (field, phrase.to_owned()))
}

/// Directory for uploads waiting to be imported, next to the database (in
/// containers the database volume is writable; `/tmp` is small).
#[must_use]
pub fn imports_dir(state: &AppState) -> PathBuf {
    crate::db::data_dir(&state.config.database_url).join("imports")
}

/// A job's state as shown on the Feeds page.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Job {
    /// Job id.
    pub id: i64,
    /// `running`, `done` or `failed`.
    pub status: String,
    /// Counters (JSON).
    #[serde(skip)]
    pub counters_json: String,
    /// Notes (JSON array).
    #[serde(skip)]
    pub notes_json: String,
    /// Failure text.
    pub error: Option<String>,
    /// Start time.
    pub created_at: i64,
    /// End time.
    pub finished_at: Option<i64>,
}

/// The template view of a job.
#[derive(Debug, Serialize)]
pub struct JobView {
    /// The job.
    #[serde(flatten)]
    pub job: Job,
    /// Decoded counters.
    pub counters: Counters,
    /// Decoded notes.
    pub notes: Vec<String>,
}

impl From<Job> for JobView {
    fn from(job: Job) -> Self {
        Self {
            counters: serde_json::from_str(&job.counters_json).unwrap_or_default(),
            notes: serde_json::from_str(&job.notes_json).unwrap_or_default(),
            job,
        }
    }
}

/// Loads one of the user's jobs.
///
/// # Errors
///
/// Returns [`AppError::NotFound`] for jobs of other users.
pub async fn job(state: &AppState, user_id: i64, job_id: i64) -> AppResult<JobView> {
    sqlx::query_as::<_, Job>(
        "SELECT id, status, counters_json, notes_json, error, created_at, finished_at
         FROM import_jobs WHERE id = ? AND user_id = ?",
    )
    .bind(job_id)
    .bind(user_id)
    .fetch_optional(&state.db)
    .await?
    .map(JobView::from)
    .ok_or(AppError::NotFound)
}

/// The user's most recent job of the last day, for the Feeds page.
///
/// # Errors
///
/// Returns a database error when the query fails.
pub async fn latest_job(state: &AppState, user_id: i64) -> AppResult<Option<JobView>> {
    Ok(sqlx::query_as::<_, Job>(
        "SELECT id, status, counters_json, notes_json, error, created_at, finished_at
         FROM import_jobs WHERE user_id = ? AND created_at > unixepoch() - 86400
         ORDER BY id DESC LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(&state.db)
    .await?
    .map(JobView::from))
}

/// Creates a job, refusing a second concurrent import of the same user.
///
/// # Errors
///
/// Returns [`AppError::Conflict`] while another import runs.
pub async fn create_job(state: &AppState, user_id: i64) -> AppResult<i64> {
    let mut tx = crate::db::write_tx(&state.db).await?;
    let running: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM import_jobs WHERE user_id = ? AND status = 'running')",
    )
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    if running {
        return Err(AppError::Conflict("an import is already running".into()));
    }
    let id = sqlx::query_scalar(
        "INSERT INTO import_jobs (user_id, status) VALUES (?, 'running') RETURNING id",
    )
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

/// Marks jobs left running by a previous process as failed.
///
/// # Errors
///
/// Returns a database error when the update fails.
pub async fn fail_interrupted(state: &AppState) -> AppResult<()> {
    sqlx::query(
        "UPDATE import_jobs SET status = 'failed', error = 'interrupted by a restart',
           finished_at = unixepoch() WHERE status = 'running'",
    )
    .execute(&state.db)
    .await?;
    Ok(())
}

struct Progress {
    job_id: i64,
    counters: Counters,
    notes: Vec<String>,
    /// Digests of `(feed URL, guid)` of entries already counted: an entry
    /// appears in its feed's file and again in the starred file. 16 bytes
    /// each instead of two strings, for up to [`MAX_ITEMS`] entries.
    seen: std::collections::HashSet<[u8; 16]>,
}

impl Progress {
    fn note(&mut self, note: String) {
        if self.notes.len() < MAX_NOTES {
            self.notes.push(note);
        }
    }

    async fn save(&self, state: &AppState) -> AppResult<()> {
        sqlx::query("UPDATE import_jobs SET counters_json = ?, notes_json = ? WHERE id = ?")
            .bind(serde_json::to_string(&self.counters).unwrap_or_default())
            .bind(serde_json::to_string(&self.notes).unwrap_or_default())
            .bind(self.job_id)
            .execute(&state.db)
            .await?;
        Ok(())
    }
}

/// Runs an import job to completion and removes the uploaded file.
pub async fn run(
    state: AppState,
    job_id: i64,
    user_id: i64,
    path: PathBuf,
    options: ImportOptions,
) {
    let mut progress = Progress {
        job_id,
        counters: Counters::default(),
        notes: Vec::new(),
        seen: std::collections::HashSet::new(),
    };
    let outcome = import(&state, user_id, &path, options, &mut progress).await;
    let _ = tokio::fs::remove_file(&path).await;
    let (status, error) = match outcome {
        Ok(()) => ("done", None),
        Err(AppError::BadRequest(message) | AppError::Conflict(message)) => {
            ("failed", Some(message))
        }
        Err(other) => {
            tracing::error!(job_id, error = %other, "freshrss import failed");
            (
                "failed",
                Some("the import failed; see the server log".to_owned()),
            )
        }
    };
    if let Err(error) = progress.save(&state).await {
        tracing::error!(job_id, %error, "saving import progress failed");
    }
    if let Err(error) = sqlx::query(
        "UPDATE import_jobs SET status = ?, error = ?, finished_at = unixepoch() WHERE id = ?",
    )
    .bind(status)
    .bind(error)
    .bind(job_id)
    .execute(&state.db)
    .await
    {
        tracing::error!(job_id, %error, "finishing import job failed");
    }
    tracing::info!(job_id, status, "freshrss import finished");
}

async fn import(
    state: &AppState,
    user_id: i64,
    path: &Path,
    options: ImportOptions,
    progress: &mut Progress,
) -> AppResult<()> {
    let inspected = {
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut counters = Counters::default();
            inspect(&path, &mut counters).map(|source| (source, counters))
        })
        .await
        .map_err(|_| AppError::BadRequest("reading the export failed".into()))??
    };
    let (source, counters) = inspected;
    progress.counters.ignored_files = counters.ignored_files;
    let kinds: Vec<Kind> = match &source {
        Source::Zip(files) => files.iter().map(|(_, kind)| *kind).collect(),
        Source::Single(kind) => vec![*kind],
    };
    // Normalized feed URL → feed id, filled by the OPML step and on demand.
    let mut feeds: HashMap<String, i64> = HashMap::new();
    let mut total_bytes = 0_u64;
    let mut items = 0_usize;
    let source = std::sync::Arc::new(source);
    let mut opened = {
        let (path, source) = (path.to_owned(), source.clone());
        tokio::task::spawn_blocking(move || Opened::open(&path, &source))
            .await
            .map_err(|_| AppError::BadRequest("reading the export failed".into()))??
    };
    for (position, kind) in kinds.into_iter().enumerate() {
        if (kind == Kind::Feed && !options.read_state)
            || (kind == Kind::Starred && !options.starred_labels && !options.read_state)
        {
            continue;
        }
        match kind {
            Kind::Opml => {
                let source = source.clone();
                let mut total = total_bytes;
                let (bytes, back, total) = tokio::task::spawn_blocking(move || {
                    let mut bytes = Vec::new();
                    let read = opened.with_file(&source, position, &mut total, |reader| {
                        Ok(reader.read_to_end(&mut bytes)?)
                    });
                    (read.map(|_| bytes), opened, total)
                })
                .await
                .map_err(|_| AppError::BadRequest("reading the export failed".into()))?;
                opened = back;
                total_bytes = total;
                import_opml(state, user_id, &bytes?, options, &mut feeds, progress).await?;
            }
            Kind::Feed | Kind::Starred => {
                // The file is parsed on the blocking pool and stored here a
                // batch at a time; the bounded channel keeps at most a
                // couple of batches in memory.
                let (sender, mut receiver) = tokio::sync::mpsc::channel::<Vec<Converted>>(1);
                let source = source.clone();
                let mut total = total_bytes;
                let now = now();
                let reading = tokio::task::spawn_blocking(move || {
                    let skipped = opened.with_file(&source, position, &mut total, |reader| {
                        stream_items(reader, now, options, |batch| {
                            sender.blocking_send(batch).is_ok()
                        })
                    });
                    (skipped, opened, total)
                });
                while let Some(batch) = receiver.recv().await {
                    items += batch.len();
                    if items > MAX_ITEMS {
                        return Err(AppError::BadRequest(format!(
                            "the export holds more than {MAX_ITEMS} entries"
                        )));
                    }
                    import_items(state, user_id, batch, &mut feeds, progress).await?;
                }
                let (skipped, back, total) = reading
                    .await
                    .map_err(|_| AppError::BadRequest("reading the export failed".into()))?;
                opened = back;
                total_bytes = total;
                progress.counters.items_skipped += skipped?;
            }
        }
        progress.counters.files += 1;
        progress.save(state).await?;
    }
    if options.read_state || options.starred_labels {
        state.extract_signal.notify_one();
    }
    state.refresh_signal.notify_one();
    Ok(())
}

async fn import_opml(
    state: &AppState,
    user_id: i64,
    document: &[u8],
    options: ImportOptions,
    feeds: &mut HashMap<String, i64>,
    progress: &mut Progress,
) -> AppResult<()> {
    let outlines = opml::parse(document)?;
    for outline in outlines {
        let category_id = match outline.category.as_deref() {
            Some(name) => reader::ensure_category(&state.db, user_id, name).await.ok(),
            None => None,
        };
        let added = match feed::subscribe_deferred(
            state,
            user_id,
            &outline.url,
            category_id,
            outline.title.as_deref(),
        )
        .await
        {
            Ok(added) => added,
            Err(AppError::BadRequest(message)) => {
                progress.note(format!("Skipped feed {}: {message}", outline.url));
                continue;
            }
            Err(other) => return Err(other),
        };
        if added {
            progress.counters.feeds_added += 1;
        } else {
            progress.counters.feeds_existing += 1;
        }
        let Some(url) = fetch::parse_url(&outline.url).ok().map(String::from) else {
            continue;
        };
        let feed_id: i64 = sqlx::query_scalar("SELECT id FROM feeds WHERE url = ?")
            .bind(&url)
            .fetch_one(&state.db)
            .await?;
        feeds.insert(url, feed_id);
        if outline.muted {
            progress.counters.feeds_muted += 1;
        }
        if !options.settings {
            continue;
        }
        if outline.full_content {
            reader::update_subscription(&state.db, user_id, feed_id, None, None, Some(true))
                .await?;
        }
        for search in &outline.filters_read {
            let Some((field, phrase)) = convert_filter(search) else {
                progress.counters.filters_skipped += 1;
                progress.note(format!(
                    "Filter not converted for {}: {search}",
                    outline.title.as_deref().unwrap_or(&outline.url)
                ));
                continue;
            };
            let scope = format!("feed:{feed_id}");
            let rule = filters::NewRule {
                scope: &scope,
                field,
                pattern: &phrase,
                action: "mark_read",
            };
            match filters::create(&state.db, user_id, &rule).await {
                Ok(_) => progress.counters.filters_converted += 1,
                Err(AppError::BadRequest(message)) => {
                    progress.counters.filters_skipped += 1;
                    progress.note(format!("Filter not converted ({message}): {search}"));
                }
                Err(other) => return Err(other),
            }
        }
    }
    Ok(())
}

/// The feed id for `url`: known from the OPML step, stored already, or a
/// new feed row without a subscription (entries of feeds the user no
/// longer followed in FreshRSS stay reachable through their state).
async fn feed_for(
    state: &AppState,
    feeds: &mut HashMap<String, i64>,
    url: &str,
    title: Option<&str>,
) -> AppResult<i64> {
    if let Some(id) = feeds.get(url) {
        return Ok(*id);
    }
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO feeds (url, title, next_fetch_at) VALUES (?, ?, 0)
         ON CONFLICT(url) DO UPDATE SET url = excluded.url RETURNING id",
    )
    .bind(url)
    .bind(title.unwrap_or_default())
    .fetch_one(&state.db)
    .await?;
    feeds.insert(url.to_owned(), id);
    Ok(id)
}

/// Key of an entry in [`Progress::seen`].
fn seen_key(feed_url: &str, guid: &str) -> [u8; 16] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(feed_url.as_bytes());
    hasher.update(&[0]);
    hasher.update(guid.as_bytes());
    let mut key = [0; 16];
    key.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
    key
}

async fn import_items(
    state: &AppState,
    user_id: i64,
    converted: Vec<Converted>,
    feeds: &mut HashMap<String, i64>,
    progress: &mut Progress,
) -> AppResult<()> {
    // Group by feed: one write transaction per feed.
    let mut groups: Vec<(String, Option<String>, Vec<ImportedEntry>)> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    for item in converted {
        let position = *positions.entry(item.feed_url.clone()).or_insert_with(|| {
            groups.push((item.feed_url.clone(), item.feed_title.clone(), Vec::new()));
            groups.len() - 1
        });
        groups[position].2.push(item.entry);
    }
    for (url, title, entries) in groups {
        let feed_id = feed_for(state, feeds, &url, title.as_deref()).await?;
        let mut tx = crate::db::write_tx(&state.db).await?;
        let counts = store::import_entries(&mut tx, feed_id, user_id, &entries, now()).await?;
        tx.commit().await?;
        // Count each entry once per import, however many files list it
        // (repeats are still applied: they may add a star or a label).
        let mut repeats = 0;
        for item in &entries {
            if !progress.seen.insert(seen_key(&url, &item.entry.guid)) {
                repeats += 1;
                continue;
            }
            let counters = &mut progress.counters;
            counters.marked_read += usize::from(item.read == Some(true));
            counters.starred += usize::from(item.starred);
            counters.labelled += item.labels.len();
        }
        let counters = &mut progress.counters;
        counters.entries_imported += counts.inserted;
        counters.entries_matched += counts.matched.saturating_sub(repeats);
        if counts.invalid_labels > 0 {
            progress.note(format!(
                "{} label(s) skipped: names must be 1-100 characters without '/'",
                counts.invalid_labels
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Kind, classify, convert_filter};

    #[test]
    fn export_files_are_classified_by_name() {
        assert_eq!(classify("feeds_2026-10-27.opml.xml"), Some(Kind::Opml));
        assert_eq!(
            classify("export/feed_2026-10-27_3_17.json"),
            Some(Kind::Feed)
        );
        assert_eq!(classify("starred_2026-10-27.json"), Some(Kind::Starred));
        assert_eq!(classify("README.txt"), None);
    }

    #[test]
    fn only_equivalent_filters_are_converted() {
        assert_eq!(
            convert_filter("sponsored"),
            Some(("any", "sponsored".into()))
        );
        assert_eq!(
            convert_filter("intitle:Podcast"),
            Some(("title", "Podcast".into()))
        );
        assert_eq!(
            convert_filter("author:\"Jane Doe\""),
            Some(("author", "Jane Doe".into()))
        );
        assert_eq!(
            convert_filter("\"black friday\""),
            Some(("any", "black friday".into()))
        );
        for unsupported in [
            "two words",
            "intitle:two words",
            "!excluded",
            "-excluded",
            "#tag",
            "/regex/i",
            "inurl:example.com",
            "date:P1W",
            "a OR b",
            "",
        ] {
            assert_eq!(convert_filter(unsupported), None, "{unsupported}");
        }
    }
}
