//! Full-article extraction for feeds that only publish excerpts: the entry's
//! web page is fetched under the feed destination policy, reduced to its
//! readable content (a port of Mozilla's Readability), sanitized like feed
//! content and stored once for every subscriber.

use std::{sync::Arc, time::Duration};

use dom_smoothie::{Config, Readability};
use tokio::{sync::Semaphore, sync::watch, task::JoinSet};
use url::Url;

use super::{
    discover::looks_like_html,
    fetch::{self, Outcome, Validators},
    sanitize::{Sanitizer, html_to_text},
};
use crate::{AppResult, AppState, db::now};

/// Largest article page read.
const MAX_PAGE_BYTES: usize = 5 * 1024 * 1024;
/// Shorter extractions are treated as failures (navigation, cookie walls).
const MIN_TEXT_CHARS: usize = 200;
/// The worker only extracts entries stored within this window.
const RECENT_SECS: i64 = 3 * 86_400;
/// Parallel page fetches of the worker.
const CONCURRENCY: usize = 3;
/// Poll interval when nothing is waiting.
const IDLE_POLL: Duration = Duration::from_secs(60);

/// Decodes an HTML page: charset from the `Content-Type` header, else from a
/// `<meta>` declaration, else UTF-8 (lossy). The body's buffer is reused
/// when it is already valid text in that encoding.
#[must_use]
pub fn decode_html(body: Vec<u8>, content_type: Option<&str>) -> String {
    fn charset_after(text: &str, marker: &str) -> Option<String> {
        let start = text.find(marker)? + marker.len();
        let rest = text[start..].trim_start_matches(['"', '\'', ' ']);
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(rest.len());
        (end > 0).then(|| rest[..end].to_owned())
    }
    let declared = content_type
        .map(str::to_ascii_lowercase)
        .and_then(|kind| charset_after(&kind, "charset="))
        .or_else(|| {
            let head = String::from_utf8_lossy(&body[..body.len().min(4096)]).to_ascii_lowercase();
            charset_after(&head, "charset=")
        });
    let encoding = declared
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);
    // Without a byte order mark (which decoding honours over the label),
    // UTF-8, or ASCII in an ASCII-compatible encoding, is already the text.
    let reusable = if encoding == encoding_rs::UTF_8 {
        !body.starts_with(b"\xef\xbb\xbf")
    } else {
        encoding.is_ascii_compatible() && body.is_ascii()
    };
    let body = if reusable {
        match String::from_utf8(body) {
            Ok(text) => return text,
            Err(error) => error.into_bytes(),
        }
    } else {
        body
    };
    let (text, _, _) = encoding.decode(&body);
    text.into_owned()
}

/// Extracts and sanitizes the readable article of an HTML page.
///
/// # Errors
///
/// Returns a description when no article could be found.
pub fn readable_article(html: &str, page: &Url) -> Result<String, String> {
    let config = Config {
        max_elements_to_parse: 20_000,
        ..Config::default()
    };
    let article = Readability::new(html, Some(page.as_str()), Some(config))
        .and_then(|mut readability| readability.parse())
        .map_err(|error| format!("no readable article found ({error})"))?;
    let clean = Sanitizer::new(Some(page)).clean(&article.content);
    if html_to_text(&clean).chars().count() < MIN_TEXT_CHARS {
        return Err("no readable article found on the page".into());
    }
    Ok(clean)
}

/// Fetches the page of `entry_id`, extracts its article and stores the
/// result (or the failure). Returns the stored outcome.
///
/// # Errors
///
/// Returns a database error when the entry cannot be read or the result
/// cannot be stored; fetch and extraction failures are stored instead.
pub async fn extract_entry(state: &AppState, entry_id: i64) -> AppResult<Result<String, String>> {
    let url: Option<String> = sqlx::query_scalar("SELECT url FROM entries WHERE id = ?")
        .bind(entry_id)
        .fetch_optional(&state.db)
        .await?
        .flatten();
    let outcome = match url {
        None => Err("the entry has no link to its article".to_owned()),
        Some(url) => fetch_article(state, &url).await,
    };
    let (html, error) = match &outcome {
        Ok(html) => {
            state.metrics.extract_ok.inc();
            (html.as_str(), None)
        }
        Err(error) => {
            state.metrics.extract_failed.inc();
            ("", Some(error.as_str()))
        }
    };
    sqlx::query(
        "INSERT INTO entry_extracts (entry_id, content_html, error, fetched_at) VALUES (?, ?, ?, ?)
         ON CONFLICT(entry_id) DO UPDATE SET content_html = excluded.content_html,
           error = excluded.error, fetched_at = excluded.fetched_at",
    )
    .bind(entry_id)
    .bind(html)
    .bind(error)
    .bind(now())
    .execute(&state.db)
    .await?;
    Ok(outcome)
}

async fn fetch_article(state: &AppState, raw_url: &str) -> Result<String, String> {
    let url = fetch::parse_url(raw_url).map_err(|error| error.to_string())?;
    let mut fetched =
        match fetch::fetch_limited(state, &url, &Validators::default(), MAX_PAGE_BYTES)
            .await
            .map_err(|error| error.to_string())?
        {
            Outcome::Fetched(fetched) => fetched,
            Outcome::NotModified { .. } => return Err("the server sent no content".into()),
        };
    if !looks_like_html(fetched.content_type.as_deref(), &fetched.body) {
        return Err("the article link is not a web page".into());
    }
    tokio::task::spawn_blocking(move || {
        let html = decode_html(
            std::mem::take(&mut fetched.body),
            fetched.content_type.as_deref(),
        );
        readable_article(&html, &fetched.final_url)
    })
    .await
    .unwrap_or_else(|_| Err("the article extractor failed".into()))
}

/// Recently stored entries of feeds with a full-article subscriber that
/// have not been extracted yet.
async fn pending(state: &AppState, limit: i64) -> AppResult<Vec<i64>> {
    Ok(sqlx::query_scalar(
        "SELECT e.id FROM entries e
         WHERE e.fetched_at > ? AND e.url IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM entry_extracts x WHERE x.entry_id = e.id)
           AND EXISTS (SELECT 1 FROM subscriptions s WHERE s.feed_id = e.feed_id AND s.full_content = 1)
         ORDER BY e.fetched_at DESC, e.id DESC LIMIT ?",
    )
    .bind(now() - RECENT_SECS)
    .bind(limit)
    .fetch_all(&state.db)
    .await?)
}

/// Extracts every pending entry once. Used by tests and the worker loop.
///
/// # Errors
///
/// Returns a database error when listing pending entries fails.
pub async fn extract_pending(state: &AppState) -> AppResult<usize> {
    let ids = pending(state, 50).await?;
    let semaphore = Arc::new(Semaphore::new(CONCURRENCY));
    let mut tasks = JoinSet::new();
    for id in &ids {
        let (state, semaphore, id) = (state.clone(), semaphore.clone(), *id);
        tasks.spawn(async move {
            let _permit = semaphore.acquire_owned().await;
            if let Err(error) = extract_entry(&state, id).await {
                tracing::warn!(entry_id = id, %error, "article extraction failed");
            }
        });
    }
    while tasks.join_next().await.is_some() {}
    Ok(ids.len())
}

/// Runs the extraction worker until `shutdown` flips to true. It wakes on
/// `extract_signal` (new entries, a subscriber enabling full articles) or
/// every minute.
pub async fn run(state: AppState, mut shutdown: watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow() {
            break;
        }
        let worked = match extract_pending(&state).await {
            Ok(count) => count > 0,
            Err(error) => {
                tracing::error!(%error, "listing entries to extract failed");
                false
            }
        };
        if !worked {
            tokio::select! {
                () = tokio::time::sleep(IDLE_POLL) => {},
                () = state.extract_signal.notified() => {},
                _ = shutdown.changed() => {},
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{decode_html, readable_article};
    use url::Url;

    #[test]
    fn pages_are_decoded_by_declared_charset() {
        let latin2 =
            b"<html><head><meta charset=\"iso-8859-2\"></head><body>\xb1\xe6</body></html>";
        assert!(decode_html(latin2.to_vec(), None).contains("ąć"));
        let header = decode_html(
            b"\xe9t\xe9".to_vec(),
            Some("text/html; charset=windows-1252"),
        );
        assert_eq!(header, "été");
        assert_eq!(
            decode_html("żółw".as_bytes().to_vec(), Some("text/html")),
            "żółw"
        );
        // A byte order mark is dropped; invalid UTF-8 is replaced.
        assert_eq!(decode_html(b"\xef\xbb\xbfok".to_vec(), None), "ok");
        assert_eq!(decode_html(b"a\xffb".to_vec(), None), "a\u{fffd}b");
    }

    #[test]
    fn articles_are_extracted_and_sanitized() {
        let paragraph = "Rust is a systems programming language focused on safety, speed and \
                         concurrency, and this paragraph exists to give the extractor real text. ";
        let html = format!(
            "<html><head><title>Post</title></head><body>\
             <nav><a href=\"/\">Home</a> <a href=\"/about\">About</a></nav>\
             <article><h1>Post</h1><p>{0}</p><p>{0}</p><p>{0}<img src=\"/pic.png\"></p>\
             <script>alert(1)</script></article>\
             <footer>Copyright</footer></body></html>",
            paragraph.repeat(2)
        );
        let page = Url::parse("https://blog.example/posts/1").unwrap();
        let article = readable_article(&html, &page).unwrap();
        assert!(article.contains("systems programming language"));
        assert!(!article.contains("<script"));
        assert!(!article.contains("About"));
        assert!(article.contains("https://blog.example/pic.png"));

        let empty = readable_article("<html><body><nav>Menu</nav></body></html>", &page);
        assert!(empty.is_err());
    }
}
