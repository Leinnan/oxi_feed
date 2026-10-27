//! Feed autodiscovery: finds feed URLs advertised by an HTML page.

use scraper::{Html, Selector};
use url::Url;

/// Paths tried when a page advertises no feed.
const GUESSES: &[&str] = &[
    "/feed",
    "/rss",
    "/feed.xml",
    "/atom.xml",
    "/rss.xml",
    "/index.xml",
];

/// True when the response looks like an HTML page rather than a feed.
#[must_use]
pub fn looks_like_html(content_type: Option<&str>, body: &[u8]) -> bool {
    if content_type.is_some_and(|kind| kind.to_ascii_lowercase().contains("text/html")) {
        return true;
    }
    let head = String::from_utf8_lossy(&body[..body.len().min(512)]).to_ascii_lowercase();
    let head = head.trim_start_matches('\u{feff}').trim_start();
    head.starts_with("<!doctype html") || head.starts_with("<html")
}

/// Feed URLs advertised by `<link rel="alternate">` in an HTML page, in
/// document order and without duplicates. When none are advertised, a few
/// conventional paths on the same site are suggested instead.
#[must_use]
pub fn candidates(html: &[u8], page: &Url) -> Vec<Url> {
    let document = Html::parse_document(&String::from_utf8_lossy(html));
    let mut found: Vec<Url> = Vec::new();
    if let Ok(selector) = Selector::parse("link[href]") {
        for element in document.select(&selector) {
            let attributes = element.value();
            let rel = attributes
                .attr("rel")
                .unwrap_or_default()
                .to_ascii_lowercase();
            let kind = attributes
                .attr("type")
                .unwrap_or_default()
                .to_ascii_lowercase();
            let is_feed = rel.split_whitespace().any(|token| token == "alternate")
                && (kind.contains("rss")
                    || kind.contains("atom")
                    || kind.contains("feed+json")
                    || kind == "application/json");
            if !is_feed {
                continue;
            }
            if let Some(url) = attributes
                .attr("href")
                .and_then(|href| page.join(href.trim()).ok())
                .filter(|url| matches!(url.scheme(), "http" | "https"))
                && !found.contains(&url)
            {
                found.push(url);
            }
        }
    }
    if found.is_empty() {
        found = GUESSES
            .iter()
            .filter_map(|path| page.join(path).ok())
            .collect();
    }
    found
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use url::Url;

    use super::{candidates, looks_like_html};

    #[test]
    fn alternate_links_are_found_and_resolved() {
        let page = Url::parse("https://site.example/blog/").unwrap();
        let html = br#"<!doctype html><html><head>
<link rel="stylesheet" href="/s.css">
<link rel="alternate" type="application/rss+xml" title="RSS" href="feed.xml">
<link rel="alternate" type="application/atom+xml" href="https://site.example/atom">
<link rel="alternate" type="application/rss+xml" href="feed.xml">
</head></html>"#;
        let found = candidates(html, &page);
        assert_eq!(
            found.iter().map(Url::as_str).collect::<Vec<_>>(),
            vec![
                "https://site.example/blog/feed.xml",
                "https://site.example/atom"
            ]
        );
        assert!(looks_like_html(None, html));
        assert!(!looks_like_html(Some("application/rss+xml"), b"<rss/>"));
    }

    #[test]
    fn conventional_paths_are_guessed() {
        let page = Url::parse("https://site.example/x").unwrap();
        let found = candidates(b"<html></html>", &page);
        assert_eq!(found[0].as_str(), "https://site.example/feed");
    }
}
