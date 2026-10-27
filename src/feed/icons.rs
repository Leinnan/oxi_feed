//! Feed favicons: found on the feed's site, fetched under the same
//! destination policy as feeds, validated by content and stored in SQLite, so
//! the reader shows icons without loading anything from third parties.

use scraper::{Html, Selector};
use url::Url;

use super::fetch::{self, Outcome, Validators};
use crate::{AppResult, AppState, db::now};

/// Largest accepted icon.
const MAX_ICON_BYTES: usize = 256 * 1024;
/// Largest site page read to find `<link rel="icon">`.
const MAX_PAGE_BYTES: usize = 1024 * 1024;
/// Icons (and failed attempts) are refreshed after a week.
pub const ICON_MAX_AGE_SECS: i64 = 7 * 86_400;

/// Image formats accepted as icons, recognized by their first bytes (the
/// server's `Content-Type` is not trusted).
#[must_use]
pub fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(&[0, 0, 1, 0]) {
        Some("image/x-icon")
    } else if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_ascii_lowercase();
        let head = head.trim_start_matches('\u{feff}').trim_start();
        (head.starts_with("<svg") || (head.starts_with("<?xml") && head.contains("<svg")))
            .then_some("image/svg+xml")
    }
}

/// Icon URLs advertised by a page, best first: explicit `icon` links (PNG
/// and SVG before others, larger before smaller), then Apple touch icons.
#[must_use]
pub fn page_icons(html: &[u8], page: &Url) -> Vec<Url> {
    let document = Html::parse_document(&String::from_utf8_lossy(html));
    let Ok(selector) = Selector::parse("link[href][rel]") else {
        return Vec::new();
    };
    let mut ranked: Vec<(i64, Url)> = Vec::new();
    for element in document.select(&selector) {
        let attributes = element.value();
        let rel = attributes
            .attr("rel")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let tokens: Vec<&str> = rel.split_whitespace().collect();
        let base = if tokens.contains(&"icon") {
            100
        } else if tokens
            .iter()
            .any(|token| token.starts_with("apple-touch-icon"))
        {
            50
        } else {
            continue;
        };
        let Some(url) = attributes
            .attr("href")
            .and_then(|href| page.join(href.trim()).ok())
            .filter(|url| matches!(url.scheme(), "http" | "https"))
        else {
            continue;
        };
        let kind = attributes
            .attr("type")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let extension = std::path::Path::new(url.path())
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let format_bonus = if kind.contains("svg") || extension == "svg" {
            30
        } else if kind.contains("png") || extension == "png" {
            20
        } else {
            0
        };
        // `sizes="32x32"`: prefer about 32-64 px; huge images waste bytes.
        let size: i64 = attributes
            .attr("sizes")
            .and_then(|sizes| sizes.split(['x', 'X']).next())
            .and_then(|width| width.trim().parse().ok())
            .unwrap_or(32);
        let size_bonus = if (32..=96).contains(&size) { 10 } else { 0 };
        ranked.push((base + format_bonus + size_bonus, url));
    }
    ranked.sort_by_key(|(score, _)| -score);
    let mut urls: Vec<Url> = Vec::new();
    for (_, url) in ranked {
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls
}

async fn download(state: &AppState, url: &Url, limit: usize) -> Option<fetch::Fetched> {
    match fetch::fetch_limited(state, url, &Validators::default(), limit).await {
        Ok(Outcome::Fetched(fetched)) => Some(fetched),
        _ => None,
    }
}

/// Finds, downloads and stores the icon of `feed_id`. Returns whether an
/// icon was stored. Failures are not errors: the attempt time is recorded
/// and the next try waits [`ICON_MAX_AGE_SECS`].
///
/// # Errors
///
/// Returns a database error when the feed cannot be read or updated.
pub async fn refresh_icon(state: &AppState, feed_id: i64) -> AppResult<bool> {
    let Some((feed_url, site_url, icon_url)) =
        sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
            "SELECT url, site_url, icon_url FROM feeds WHERE id = ?",
        )
        .bind(feed_id)
        .fetch_optional(&state.db)
        .await?
    else {
        return Ok(false);
    };
    sqlx::query("UPDATE feeds SET icon_checked_at = ? WHERE id = ?")
        .bind(now())
        .bind(feed_id)
        .execute(&state.db)
        .await?;

    let site = site_url
        .as_deref()
        .and_then(|raw| fetch::parse_url(raw).ok())
        .or_else(|| fetch::parse_url(&feed_url).ok());
    let mut candidates: Vec<Url> = Vec::new();
    if let Some(site) = &site
        && let Some(page) = download(state, site, MAX_PAGE_BYTES).await
    {
        candidates.extend(page_icons(&page.body, &page.final_url));
    }
    if let Some(site) = &site
        && let Ok(favicon) = site.join("/favicon.ico")
    {
        candidates.push(favicon);
    }
    // The feed's own image is often a large logo: last resort.
    if let Some(icon) = icon_url
        .as_deref()
        .and_then(|raw| fetch::parse_url(raw).ok())
    {
        candidates.push(icon);
    }

    for candidate in candidates.into_iter().take(4) {
        let Some(found) = download(state, &candidate, MAX_ICON_BYTES).await else {
            continue;
        };
        let Some(content_type) = sniff_image(&found.body) else {
            continue;
        };
        sqlx::query(
            "INSERT INTO feed_icons (feed_id, content_type, data, fetched_at) VALUES (?, ?, ?, ?)
             ON CONFLICT(feed_id) DO UPDATE SET content_type = excluded.content_type,
               data = excluded.data, fetched_at = excluded.fetched_at",
        )
        .bind(feed_id)
        .bind(content_type)
        .bind(&found.body)
        .bind(now())
        .execute(&state.db)
        .await?;
        return Ok(true);
    }
    Ok(false)
}

/// Refreshes the icon in the background when it is missing or older than
/// [`ICON_MAX_AGE_SECS`] (only with background workers enabled).
pub fn refresh_icon_if_stale(state: &AppState, feed_id: i64, checked_at: Option<i64>) {
    if !state.config.background_workers
        || checked_at.is_some_and(|at| at > now() - ICON_MAX_AGE_SECS)
    {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let _permit = state.heavy_permit().await;
        if let Err(error) = refresh_icon(&state, feed_id).await {
            tracing::warn!(feed_id, %error, "icon refresh failed");
        }
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{page_icons, sniff_image};
    use url::Url;

    #[test]
    fn images_are_recognized_by_content() {
        assert_eq!(sniff_image(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(sniff_image(&[0, 0, 1, 0, 1, 0]), Some("image/x-icon"));
        assert_eq!(sniff_image(b"GIF89a.."), Some("image/gif"));
        assert_eq!(
            sniff_image(br#"<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg"/>"#),
            Some("image/svg+xml")
        );
        assert_eq!(sniff_image(b"<!doctype html><html>"), None);
        assert_eq!(sniff_image(b""), None);
    }

    #[test]
    fn page_icons_are_ranked() {
        let page = Url::parse("https://example.com/blog/").unwrap();
        let html = br#"<html><head>
            <link rel="apple-touch-icon" href="/touch.png">
            <link rel="shortcut icon" href="favicon.ico">
            <link rel="icon" type="image/png" sizes="32x32" href="/icon-32.png">
            <link rel="stylesheet" href="/style.css">
        </head></html>"#;
        let icons: Vec<String> = page_icons(html, &page)
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            icons,
            [
                "https://example.com/icon-32.png",
                "https://example.com/blog/favicon.ico",
                "https://example.com/touch.png"
            ]
        );
    }
}
