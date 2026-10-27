//! Deterministic dataset generator for `oxi_feed` performance work, shared
//! by the `oxi_feed-seed` binary and the benchmarks (`oxi_feed-bench`).
//!
//! Entries are generated in-process and stored through the library's own
//! `store_entries`, so fan-out, the FTS index and filter rules run exactly as
//! for real feeds; only the HTTP fetch is skipped. Seeded feeds point at
//! `.invalid` hosts and are scheduled a year ahead, so a server started on the
//! database never tries to fetch them. The same options always produce the
//! same data (read and starred states included).

// Sampling arithmetic converts freely between counts, indices and floats;
// every value involved is small and non-negative.
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap
)]

use std::error::Error;
use std::fmt::Write as _;

use oxi_feed::feed::{
    parse::ParsedEntry,
    sanitize::{excerpt, html_to_text},
    store::store_entries,
};
use sqlx::SqlitePool;

/// Error type of the generator.
pub type AnyResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

/// Every seeded user signs in with this password.
pub const PASSWORD: &str = "seed-password";

const DAY: i64 = 86_400;
/// Entries are spread over this many days back from now.
const WINDOW_DAYS: i64 = 120;
const CATEGORIES: &[&str] = &[
    "Tech",
    "Rust",
    "News",
    "Science",
    "Design",
    "Security",
    "Databases",
    "Culture",
    "Video",
    "Blogs",
];
const WORDS: &[&str] = &[
    "async", "borrow", "compiler", "database", "edge", "feed", "garden", "history", "index",
    "journal", "kernel", "latency", "memory", "network", "object", "parser", "query", "release",
    "server", "thread", "update", "vector", "window", "yield", "zero", "cache", "design", "energy",
    "forest", "galaxy", "harbor", "island", "jungle", "lantern", "meadow", "ocean",
];

/// `SplitMix64`: tiny, deterministic and good enough for test data.
pub struct Rng(pub u64);

impl Rng {
    /// Next pseudo-random value.
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A value in `0..bound`.
    pub fn below(&mut self, bound: u64) -> u64 {
        self.next_u64() % bound.max(1)
    }

    /// A random word.
    pub fn word(&mut self) -> &'static str {
        WORDS[self.below(WORDS.len() as u64) as usize]
    }

    /// `words` random words separated by spaces.
    pub fn sentence(&mut self, words: usize) -> String {
        let mut text = String::new();
        for index in 0..words {
            if index > 0 {
                text.push(' ');
            }
            text.push_str(self.word());
        }
        text
    }
}

/// Size of a generated dataset.
#[derive(Debug, Clone, Copy)]
pub struct SeedOptions {
    /// Users `user1..userN`; `user1` is an administrator.
    pub users: usize,
    /// Feeds; each user follows about three quarters of them.
    pub feeds: usize,
    /// Entries per feed.
    pub entries: usize,
    /// Random seed.
    pub seed: u64,
}

impl Default for SeedOptions {
    fn default() -> Self {
        Self {
            users: 3,
            feeds: 300,
            entries: 300,
            seed: 7,
        }
    }
}

/// Counts of what was generated.
#[derive(Debug, Clone, Copy)]
pub struct Seeded {
    /// Entries stored.
    pub entries: usize,
    /// Per-user state rows.
    pub states: i64,
}

/// Generated entries of one feed, published over the last 120 days.
#[must_use]
pub fn entries_for(rng: &mut Rng, feed: usize, count: usize, now: i64) -> Vec<ParsedEntry> {
    (0..count)
        .map(|index| {
            let published_at = now - rng.below((WINDOW_DAYS * DAY) as u64) as i64;
            let title_words = 3 + rng.below(6) as usize;
            // One of a thousand rarer topic words, so searches can match a
            // realistic handful of entries instead of most of them.
            let title = format!("{} topic{}", rng.sentence(title_words), rng.below(1000));
            let mut body = String::new();
            for _ in 0..3 + rng.below(4) {
                let words = 20 + rng.below(40) as usize;
                let _ = write!(body, "<p>{}.</p>", rng.sentence(words));
            }
            ParsedEntry {
                guid: format!("seed-{feed}-{index}"),
                url: Some(format!("https://feed{feed}.invalid/posts/{index}")),
                summary: excerpt(&html_to_text(&body), 300),
                title,
                author: format!("Author {}", rng.below(20)),
                content_html: body,
                published_at,
                updated_at: None,
            }
        })
        .collect()
}

/// Fills an empty, migrated database. `progress` is called with the number
/// of feeds stored so far, every 50 feeds.
///
/// # Errors
///
/// Returns an error when hashing the password or a database write fails.
pub async fn seed(
    db: &SqlitePool,
    options: &SeedOptions,
    mut progress: impl FnMut(usize),
) -> AnyResult<Seeded> {
    let mut rng = Rng(options.seed);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;

    let password_hash = oxi_feed::auth::hash_password(PASSWORD)?;
    let mut users = Vec::new();
    for index in 1..=options.users {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, display_name, password_hash, is_admin)
             VALUES (?, ?, ?, ?) RETURNING id",
        )
        .bind(format!("user{index}"))
        .bind(format!("User {index}"))
        .bind(&password_hash)
        .bind(index == 1)
        .fetch_one(db)
        .await?;
        let mut categories = Vec::new();
        for (position, name) in CATEGORIES.iter().enumerate() {
            let category: i64 = sqlx::query_scalar(
                "INSERT INTO categories (user_id, name, position) VALUES (?, ?, ?) RETURNING id",
            )
            .bind(id)
            .bind(*name)
            .bind(position as i64)
            .fetch_one(db)
            .await?;
            categories.push(category);
        }
        users.push((id, categories));
    }

    for feed in 0..options.feeds {
        let feed_id: i64 = sqlx::query_scalar(
            "INSERT INTO feeds (url, site_url, title, next_fetch_at, last_success_at)
             VALUES (?, ?, ?, ?, ?) RETURNING id",
        )
        .bind(format!("https://feed{feed}.invalid/rss.xml"))
        .bind(format!("https://feed{feed}.invalid/"))
        .bind(format!("{} {} weekly", rng.word(), rng.word()))
        .bind(now + 365 * DAY)
        .bind(now)
        .fetch_one(db)
        .await?;
        // Each user follows about three quarters of the feeds.
        for (user_index, (user_id, categories)) in users.iter().enumerate() {
            if (feed + user_index) % 4 == 3 {
                continue;
            }
            let category = categories[feed % categories.len()];
            sqlx::query(
                "INSERT INTO subscriptions (user_id, feed_id, category_id) VALUES (?, ?, ?)",
            )
            .bind(user_id)
            .bind(feed_id)
            .bind((feed % 7 != 0).then_some(category))
            .execute(db)
            .await?;
        }
        let entries = entries_for(&mut rng, feed, options.entries, now);
        store_entries(db, feed_id, &entries, now).await?;
        if feed % 50 == 49 {
            progress(feed + 1);
        }
    }

    // Most older entries have been read; a few are starred. A hash of the
    // ids instead of random() keeps runs comparable.
    sqlx::query(
        "UPDATE entry_states SET is_read = 1, read_at = ?
         WHERE entry_id IN (SELECT id FROM entries WHERE published_at < ?)
           AND (entry_id * 2654435761 + user_id * 40503) % 100 < 90",
    )
    .bind(now)
    .bind(now - 3 * DAY)
    .execute(db)
    .await?;
    sqlx::query(
        "UPDATE entry_states SET is_starred = 1, starred_at = ?
         WHERE (entry_id * 2246822519 + user_id * 3266489917) % 100 = 0",
    )
    .bind(now)
    .execute(db)
    .await?;
    sqlx::query("PRAGMA optimize").execute(db).await?;

    let states: i64 = sqlx::query_scalar("SELECT count(*) FROM entry_states")
        .fetch_one(db)
        .await?;
    Ok(Seeded {
        entries: options.feeds * options.entries,
        states,
    })
}
