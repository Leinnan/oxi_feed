//! Feed parsing (RSS 0.9x/1.0/2.0, Atom, JSON Feed via `feed-rs`) into the
//! internal model, with sanitized content and stable entry identifiers.

use feed_rs::model::{Entry, Feed, Link, Text};
use url::Url;

use super::sanitize::{Sanitizer, escape_text, excerpt, html_to_text};

/// Largest number of entries taken from one document.
const MAX_ENTRIES: usize = 500;
/// Length of the plain-text excerpt stored with every entry.
/// Length of the plain-text excerpt stored for lists and search.
pub const SUMMARY_CHARS: usize = 300;

/// A parsed feed document.
#[derive(Debug)]
pub struct ParsedFeed {
    /// Feed title as plain text.
    pub title: String,
    /// Home page of the site.
    pub site_url: Option<String>,
    /// Feed description as plain text.
    pub description: String,
    /// Icon or logo URL.
    pub icon_url: Option<String>,
    /// WebSub hub advertised with `rel="hub"`.
    pub hub_url: Option<String>,
    /// The feed's own URL (`rel="self"`), the WebSub topic.
    pub self_url: Option<String>,
    /// Entries in document order.
    pub entries: Vec<ParsedEntry>,
}

/// One parsed entry.
#[derive(Debug)]
pub struct ParsedEntry {
    /// Stable identifier (feed-provided id, else link, else a content hash).
    pub guid: String,
    /// Link to the original article.
    pub url: Option<String>,
    /// Plain-text title.
    pub title: String,
    /// Author names, comma separated.
    pub author: String,
    /// Sanitized HTML body.
    pub content_html: String,
    /// Plain-text excerpt.
    pub summary: String,
    /// Publication time (Unix seconds); fetch time when absent.
    pub published_at: i64,
    /// Last update time, when the feed provides one.
    pub updated_at: Option<i64>,
}

/// Why a document is not a feed.
#[derive(Debug, thiserror::Error)]
#[error("not a valid feed: {0}")]
pub struct ParseError(String);

/// Parses `body` fetched from `base`.
///
/// # Errors
///
/// Returns [`ParseError`] when the document is neither RSS, Atom nor JSON
/// Feed.
pub fn parse(body: &[u8], base: &Url, now: i64) -> Result<ParsedFeed, ParseError> {
    let parser = feed_rs::parser::Builder::new()
        .base_uri(Some(base.as_str()))
        .id_generator(|links, title, _| {
            // Deterministic fallback so entries without ids deduplicate.
            if let Some(link) = links.first() {
                return link.href.clone();
            }
            let title = title.as_ref().map_or("", |title| title.content.as_str());
            format!("urn:oxi-feed:{}", blake3::hash(title.as_bytes()).to_hex())
        })
        .build();
    let feed = parser
        .parse(body)
        .map_err(|error| ParseError(error.to_string()))?;
    Ok(convert(feed, base, now))
}

fn convert(feed: Feed, base: &Url, now: i64) -> ParsedFeed {
    let site_url = feed
        .links
        .iter()
        .find(|link| {
            link.rel.as_deref().is_none_or(|rel| rel == "alternate")
                && !link.media_type.as_deref().is_some_and(|kind| {
                    kind.contains("rss") || kind.contains("atom") || kind.contains("json")
                })
        })
        .and_then(|link| absolutize(base, &link.href));
    let icon_url = feed
        .icon
        .as_ref()
        .or(feed.logo.as_ref())
        .and_then(|image| absolutize(base, &image.uri));
    let rel_link = |wanted: &str| {
        feed.links
            .iter()
            .find(|link| link.rel.as_deref() == Some(wanted))
            .and_then(|link| absolutize(base, &link.href))
    };
    let hub_url = rel_link("hub");
    let self_url = rel_link("self");
    let sanitizer = Sanitizer::new(Some(base));
    let entries = feed
        .entries
        .into_iter()
        .take(MAX_ENTRIES)
        .map(|entry| convert_entry(entry, base, &sanitizer, now))
        .collect();
    ParsedFeed {
        title: feed.title.map(|title| text_of(&title)).unwrap_or_default(),
        site_url,
        description: feed
            .description
            .map(|text| excerpt(&text_of(&text), 500))
            .unwrap_or_default(),
        icon_url,
        hub_url,
        self_url,
        entries,
    }
}

fn convert_entry(entry: Entry, base: &Url, default_sanitizer: &Sanitizer, now: i64) -> ParsedEntry {
    let url = entry_link(&entry.links).and_then(|href| absolutize(base, href));
    let entry_base = entry
        .base
        .as_deref()
        .and_then(|raw| base.join(raw).ok())
        .or_else(|| url.as_deref().and_then(|raw| Url::parse(raw).ok()));
    let raw_html = entry
        .content
        .as_ref()
        .and_then(|content| {
            let body = content.body.as_deref()?;
            Some(
                if content.content_type.essence().to_string() == "text/plain" {
                    escape_text(body)
                } else {
                    body.to_owned()
                },
            )
        })
        .or_else(|| entry.summary.as_ref().map(html_of))
        .unwrap_or_default();
    // Entries from a different base need their own sanitizer for URL
    // resolution; most share the feed's.
    let content_html = match &entry_base {
        Some(entry_base) if entry_base.origin() != base.origin() => {
            Sanitizer::new(Some(entry_base)).clean(&raw_html)
        }
        _ => default_sanitizer.clean(&raw_html),
    };
    // `html_to_text` drops script and style bodies itself, so the summary
    // does not need a sanitizer pass of its own.
    let summary_source = entry.summary.as_ref().map_or_else(
        || html_to_text(&content_html),
        |summary| html_to_text(&html_of(summary)),
    );
    let title = entry.title.as_ref().map(text_of).unwrap_or_default();
    let title = if title.is_empty() {
        excerpt(&summary_source, 80)
    } else {
        title
    };
    let author = entry
        .authors
        .iter()
        .filter_map(|person| person.name.as_deref().map(str::trim))
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let updated_at = entry.updated.map(|at| at.timestamp());
    let published_at = entry
        .published
        .map(|at| at.timestamp())
        .or(updated_at)
        // Future dates (clock skew, scheduled posts) would pin entries to
        // the top of every list.
        .map_or(now, |at| at.min(now));
    ParsedEntry {
        guid: entry.id,
        url,
        title,
        author,
        content_html,
        summary: excerpt(&summary_source, SUMMARY_CHARS),
        published_at,
        updated_at,
    }
}

fn entry_link(links: &[Link]) -> Option<&str> {
    links
        .iter()
        .find(|link| link.rel.as_deref().is_none_or(|rel| rel == "alternate"))
        .or_else(|| links.first())
        .map(|link| link.href.as_str())
}

fn absolutize(base: &Url, href: &str) -> Option<String> {
    let url = base.join(href.trim()).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.to_string())
}

/// Plain text of a `Text` construct that may contain HTML.
fn text_of(text: &Text) -> String {
    if text.content_type.essence().to_string() == "text/plain" {
        text.content
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        html_to_text(&text.content)
    }
}

/// HTML of a `Text` construct, escaping plain text.
fn html_of(text: &Text) -> String {
    if text.content_type.essence().to_string() == "text/plain" {
        escape_text(&text.content)
    } else {
        text.content.clone()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use url::Url;

    use super::parse;

    const NOW: i64 = 1_800_000_000;

    fn base() -> Url {
        Url::parse("https://blog.example.com/feed.xml").unwrap()
    }

    #[test]
    fn rss_items_are_converted() {
        let xml = br#"<?xml version="1.0"?>
<rss version="2.0"><channel><title>Example &amp; Co</title><link>https://blog.example.com/</link>
<description>All the news</description>
<item><title>First</title><link>/posts/1</link><guid>post-1</guid>
<description>&lt;p&gt;Hello &lt;script&gt;x&lt;/script&gt;&lt;b&gt;world&lt;/b&gt;&lt;/p&gt;</description>
<pubDate>Tue, 10 Jun 2025 04:00:00 GMT</pubDate><author>jane@example.com (Jane)</author></item>
<item><title>No guid</title><link>https://blog.example.com/posts/2</link></item>
</channel></rss>"#;
        let feed = parse(xml, &base(), NOW).unwrap();
        assert_eq!(feed.title, "Example & Co");
        assert_eq!(feed.site_url.as_deref(), Some("https://blog.example.com/"));
        assert_eq!(feed.entries.len(), 2);
        let first = &feed.entries[0];
        assert_eq!(first.guid, "post-1");
        assert_eq!(
            first.url.as_deref(),
            Some("https://blog.example.com/posts/1")
        );
        assert!(first.content_html.contains("<b>world</b>"));
        assert!(!first.content_html.contains("script"));
        assert_eq!(first.summary, "Hello world");
        assert_eq!(first.published_at, 1_749_528_000);
        assert_eq!(feed.entries[1].guid, "https://blog.example.com/posts/2");
        assert_eq!(feed.entries[1].published_at, NOW);
    }

    #[test]
    fn atom_entries_are_converted() {
        let xml = br#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom"><title type="html">Atom &lt;i&gt;Feed&lt;/i&gt;</title>
<link href="https://atom.example.org/"/><id>urn:x</id><updated>2025-01-01T00:00:00Z</updated>
<entry><title>Entry</title><id>urn:e1</id><updated>2025-01-02T00:00:00Z</updated>
<link rel="alternate" href="https://atom.example.org/e1"/>
<author><name>Ann</name></author><author><name>Bob</name></author>
<content type="html">&lt;p&gt;Body&lt;/p&gt;</content></entry></feed>"#;
        let feed = parse(xml, &base(), NOW).unwrap();
        assert_eq!(feed.title, "Atom Feed");
        let entry = &feed.entries[0];
        assert_eq!(entry.guid, "urn:e1");
        assert_eq!(entry.author, "Ann, Bob");
        assert_eq!(entry.content_html, "<p>Body</p>");
        assert_eq!(entry.updated_at, Some(1_735_776_000));
    }

    #[test]
    fn json_feed_is_converted() {
        let json = br#"{"version":"https://jsonfeed.org/version/1.1","title":"JSON","home_page_url":"https://j.example/",
"items":[{"id":"1","url":"https://j.example/1","title":"One","content_text":"Plain <text>","date_published":"2025-03-01T10:00:00Z"}]}"#;
        let feed = parse(json, &base(), NOW).unwrap();
        assert_eq!(feed.title, "JSON");
        let entry = &feed.entries[0];
        assert_eq!(entry.guid, "1");
        assert!(
            entry.content_html.contains("Plain &lt;text&gt;"),
            "{}",
            entry.content_html
        );
    }

    #[test]
    fn non_feeds_are_rejected_and_future_dates_clamped() {
        assert!(parse(b"<html><body>hi</body></html>", &base(), NOW).is_err());
        let xml = br#"<rss version="2.0"><channel><title>t</title><item><title>x</title><guid>g</guid><pubDate>Fri, 01 Jan 2100 00:00:00 GMT</pubDate></item></channel></rss>"#;
        assert_eq!(
            parse(xml, &base(), NOW).unwrap().entries[0].published_at,
            NOW
        );
    }

    #[test]
    fn legacy_encodings_are_decoded() {
        let mut xml =
            br#"<?xml version="1.0" encoding="ISO-8859-2"?><rss version="2.0"><channel><title>"#
                .to_vec();
        xml.extend_from_slice(&[0xA3, b'o', b'd', 0xBF]); // "Łodż"-like bytes
        xml.extend_from_slice(br"</title></channel></rss>");
        let feed = parse(&xml, &base(), NOW).unwrap();
        assert!(feed.title.starts_with('\u{141}'), "{}", feed.title);
    }
}
