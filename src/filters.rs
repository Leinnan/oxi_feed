//! Per-user filter rules: when a new entry's title, author or text contains
//! a phrase, mark it read or star it for that user. Rules apply as entries
//! are stored (inside the storing transaction) and, on request, to the
//! user's current unread entries.

use serde::Serialize;
use sqlx::{FromRow, SqliteConnection, SqlitePool};

use crate::{AppError, AppResult, feed::parse::ParsedEntry, feed::sanitize::html_to_text};

/// Longest accepted phrase.
const MAX_PATTERN: usize = 200;
/// Rules per user.
const MAX_RULES: i64 = 200;
/// Unread entries matched per query by [`apply_to_unread`].
const APPLY_PAGE: i64 = 500;

/// A stored rule.
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Rule {
    /// Rule id.
    pub id: i64,
    /// Owner.
    pub user_id: i64,
    /// Only this feed, when set.
    pub feed_id: Option<i64>,
    /// Only feeds in this category, when set.
    pub category_id: Option<i64>,
    /// `any`, `title`, `author` or `content`.
    pub field: String,
    /// Case-insensitive phrase.
    pub pattern: String,
    /// `mark_read` or `star`.
    pub action: String,
}

/// The text of one entry, lower-cased on demand.
struct EntryText<'a> {
    title: String,
    author: String,
    html: &'a str,
    content: Option<String>,
}

impl<'a> EntryText<'a> {
    fn new(title: &str, author: &str, html: &'a str) -> Self {
        Self {
            title: title.to_lowercase(),
            author: author.to_lowercase(),
            html,
            content: None,
        }
    }

    fn content(&mut self) -> &str {
        let html = self.html;
        self.content
            .get_or_insert_with(|| html_to_text(html).to_lowercase())
    }
}

impl Rule {
    /// Whether the entry matches; `needle` is the rule's lower-cased
    /// pattern (computed once per batch, not per entry).
    fn matches(&self, needle: &str, text: &mut EntryText<'_>) -> bool {
        match self.field.as_str() {
            "title" => text.title.contains(needle),
            "author" => text.author.contains(needle),
            "content" => text.content().contains(needle),
            _ => {
                text.title.contains(needle)
                    || text.author.contains(needle)
                    || text.content().contains(needle)
            }
        }
    }
}

/// `(user_id, entry_id)` pairs to mark read and to star.
#[derive(Default)]
struct Actions {
    read: Vec<(i64, i64)>,
    star: Vec<(i64, i64)>,
}

async fn execute(conn: &mut SqliteConnection, actions: &Actions, now: i64) -> AppResult<u64> {
    let mut changed = 0;
    for (user_id, entry_id) in &actions.read {
        changed += sqlx::query(
            "UPDATE entry_states SET is_read = 1, read_at = ?
             WHERE user_id = ? AND entry_id = ? AND is_read = 0",
        )
        .bind(now)
        .bind(user_id)
        .bind(entry_id)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    }
    for (user_id, entry_id) in &actions.star {
        changed += sqlx::query(
            "UPDATE entry_states SET is_starred = 1, starred_at = ?
             WHERE user_id = ? AND entry_id = ? AND is_starred = 0",
        )
        .bind(now)
        .bind(user_id)
        .bind(entry_id)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    }
    Ok(changed)
}

/// Applies the rules of every subscriber of `feed_id` to freshly stored
/// entries (`(entry_id, parsed entry)` pairs), on the storing connection.
///
/// # Errors
///
/// Returns a database error when a statement fails.
pub async fn apply_to_new(
    conn: &mut SqliteConnection,
    feed_id: i64,
    entries: &[(i64, &ParsedEntry)],
    now: i64,
) -> AppResult<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let rules = sqlx::query_as::<_, Rule>(
        "SELECT r.id, r.user_id, r.feed_id, r.category_id, r.field, r.pattern, r.action
         FROM filter_rules r
         JOIN subscriptions s ON s.user_id = r.user_id AND s.feed_id = ?
         WHERE r.feed_id = s.feed_id
            OR (r.feed_id IS NULL AND r.category_id = s.category_id)
            OR (r.feed_id IS NULL AND r.category_id IS NULL)",
    )
    .bind(feed_id)
    .fetch_all(&mut *conn)
    .await?;
    if rules.is_empty() {
        return Ok(());
    }
    let needles: Vec<String> = rules
        .iter()
        .map(|rule| rule.pattern.to_lowercase())
        .collect();
    let mut actions = Actions::default();
    for (entry_id, entry) in entries {
        let mut text = EntryText::new(&entry.title, &entry.author, &entry.content_html);
        for (rule, needle) in rules.iter().zip(&needles) {
            if rule.matches(needle, &mut text) {
                let target = if rule.action == "star" {
                    &mut actions.star
                } else {
                    &mut actions.read
                };
                target.push((rule.user_id, *entry_id));
            }
        }
    }
    execute(conn, &actions, now).await?;
    Ok(())
}

/// Applies one rule to the owner's current unread entries in its scope.
/// Returns the number of entries changed.
///
/// # Errors
///
/// Returns a database error when a query fails.
pub async fn apply_to_unread(db: &SqlitePool, rule: &Rule, now: i64) -> AppResult<u64> {
    let needle = rule.pattern.to_lowercase();
    let mut actions = Actions::default();
    // Entries are matched a page at a time (keyset on the entry id), so
    // memory stays at one page of contents however many are unread; only
    // the matching ids are kept.
    let mut after = 0_i64;
    loop {
        let rows = sqlx::query_as::<_, (i64, String, String, String)>(
            "SELECT st.entry_id, e.title, e.author, e.content_html
             FROM entry_states st
             JOIN entries e ON e.id = st.entry_id
             JOIN subscriptions s ON s.user_id = st.user_id AND s.feed_id = st.feed_id
             WHERE st.user_id = ? AND st.is_read = 0 AND st.entry_id > ?
               AND (? IS NULL OR st.feed_id = ?)
               AND (? IS NULL OR s.category_id = ?)
             ORDER BY st.entry_id
             LIMIT ?",
        )
        .bind(rule.user_id)
        .bind(after)
        .bind(rule.feed_id)
        .bind(rule.feed_id)
        .bind(rule.category_id)
        .bind(rule.category_id)
        .bind(APPLY_PAGE)
        .fetch_all(db)
        .await?;
        let Some(last) = rows.last() else {
            break;
        };
        after = last.0;
        for (entry_id, title, author, html) in &rows {
            let mut text = EntryText::new(title, author, html);
            if rule.matches(&needle, &mut text) {
                if rule.action == "star" {
                    actions.star.push((rule.user_id, *entry_id));
                } else {
                    actions.read.push((rule.user_id, *entry_id));
                }
            }
        }
        if i64::try_from(rows.len()).unwrap_or(i64::MAX) < APPLY_PAGE {
            break;
        }
    }
    let mut tx = crate::db::write_tx(db).await?;
    let changed = execute(&mut tx, &actions, now).await?;
    tx.commit().await?;
    Ok(changed)
}

/// What a user asks for when creating a rule.
pub struct NewRule<'a> {
    /// `all`, `feed:<id>` or `category:<id>`.
    pub scope: &'a str,
    /// `any`, `title`, `author` or `content`.
    pub field: &'a str,
    /// Phrase to look for.
    pub pattern: &'a str,
    /// `mark_read` or `star`.
    pub action: &'a str,
}

/// Validates and stores a rule.
///
/// # Errors
///
/// Returns [`AppError::BadRequest`] for invalid input and
/// [`AppError::NotFound`] for feeds or categories the user does not own.
pub async fn create(db: &SqlitePool, user_id: i64, new: &NewRule<'_>) -> AppResult<Rule> {
    let pattern = new.pattern.trim();
    if pattern.is_empty() || pattern.chars().count() > MAX_PATTERN {
        return Err(AppError::BadRequest(format!(
            "the phrase must be 1-{MAX_PATTERN} characters"
        )));
    }
    if !matches!(new.field, "any" | "title" | "author" | "content") {
        return Err(AppError::BadRequest("unknown field".into()));
    }
    if !matches!(new.action, "mark_read" | "star") {
        return Err(AppError::BadRequest("unknown action".into()));
    }
    let invalid = || AppError::BadRequest("unknown scope".into());
    let (feed_id, category_id) = match new.scope.split_once(':') {
        None if new.scope == "all" => (None, None),
        Some(("feed", id)) => {
            let id: i64 = id.parse().map_err(|_| invalid())?;
            if !crate::reader::is_subscribed(db, user_id, id).await? {
                return Err(AppError::NotFound);
            }
            (Some(id), None)
        }
        Some(("category", id)) => {
            let id: i64 = id.parse().map_err(|_| invalid())?;
            let owned: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM categories WHERE id = ? AND user_id = ?)",
            )
            .bind(id)
            .bind(user_id)
            .fetch_one(db)
            .await?;
            if !owned {
                return Err(AppError::NotFound);
            }
            (None, Some(id))
        }
        _ => return Err(invalid()),
    };
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM filter_rules WHERE user_id = ?")
        .bind(user_id)
        .fetch_one(db)
        .await?;
    if count >= MAX_RULES {
        return Err(AppError::BadRequest(format!(
            "at most {MAX_RULES} filter rules"
        )));
    }
    Ok(sqlx::query_as::<_, Rule>(
        "INSERT INTO filter_rules (user_id, feed_id, category_id, field, pattern, action)
         VALUES (?, ?, ?, ?, ?, ?)
         RETURNING id, user_id, feed_id, category_id, field, pattern, action",
    )
    .bind(user_id)
    .bind(feed_id)
    .bind(category_id)
    .bind(new.field)
    .bind(pattern)
    .bind(new.action)
    .fetch_one(db)
    .await?)
}

/// Deletes a rule.
///
/// # Errors
///
/// Returns [`AppError::NotFound`] for rules of other users.
pub async fn delete(db: &SqlitePool, user_id: i64, rule_id: i64) -> AppResult<()> {
    let deleted = sqlx::query("DELETE FROM filter_rules WHERE id = ? AND user_id = ?")
        .bind(rule_id)
        .bind(user_id)
        .execute(db)
        .await?
        .rows_affected();
    if deleted == 0 {
        return Err(AppError::NotFound);
    }
    Ok(())
}

/// A rule with its scope described, for the settings list.
#[derive(Debug, Serialize, FromRow)]
pub struct RuleView {
    /// Rule id.
    pub id: i64,
    /// `any`, `title`, `author` or `content`.
    pub field: String,
    /// Phrase.
    pub pattern: String,
    /// `mark_read` or `star`.
    pub action: String,
    /// Feed or category name; `None` for all feeds.
    pub scope: Option<String>,
}

/// Lists the user's rules, newest first.
///
/// # Errors
///
/// Returns a database error when the query fails.
pub async fn list(db: &SqlitePool, user_id: i64) -> AppResult<Vec<RuleView>> {
    Ok(sqlx::query_as::<_, RuleView>(
        "SELECT r.id, r.field, r.pattern, r.action,
                COALESCE(NULLIF(s.custom_title, ''), NULLIF(f.title, ''), f.url, c.name) AS scope
         FROM filter_rules r
         LEFT JOIN feeds f ON f.id = r.feed_id
         LEFT JOIN subscriptions s ON s.feed_id = r.feed_id AND s.user_id = r.user_id
         LEFT JOIN categories c ON c.id = r.category_id
         WHERE r.user_id = ?
         ORDER BY r.id DESC",
    )
    .bind(user_id)
    .fetch_all(db)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::{EntryText, Rule};

    fn rule(field: &str, pattern: &str) -> Rule {
        Rule {
            id: 1,
            user_id: 1,
            feed_id: None,
            category_id: None,
            field: field.into(),
            pattern: pattern.into(),
            action: "mark_read".into(),
        }
    }

    #[test]
    fn rules_match_case_insensitively_by_field() {
        let html = "<p>This post is <b>Sponsored</b> by ACME.</p>";
        let mut text = EntryText::new("Weekly Roundup", "Jane Doe", html);
        let check = |field: &str, pattern: &str, text: &mut EntryText<'_>| {
            rule(field, pattern).matches(&pattern.to_lowercase(), text)
        };
        assert!(check("title", "roundup", &mut text));
        assert!(!check("title", "sponsored", &mut text));
        assert!(check("content", "sponsored by", &mut text));
        assert!(check("author", "JANE", &mut text));
        assert!(check("any", "acme", &mut text));
        assert!(!check("any", "<b>", &mut text));
    }
}
