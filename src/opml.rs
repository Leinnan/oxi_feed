//! OPML import and export.

use quick_xml::{
    Reader, Writer, XmlVersion,
    events::{BytesDecl, BytesEnd, BytesStart, Event},
};

use crate::{AppError, AppResult};

/// Largest number of feeds accepted from one OPML file.
pub const MAX_FEEDS: usize = 2_000;

/// A feed outline from an OPML document.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OpmlFeed {
    /// `xmlUrl`.
    pub url: String,
    /// `title` or `text`.
    pub title: Option<String>,
    /// Name of the enclosing folder outline, if any.
    pub category: Option<String>,
    /// FreshRSS fetched full articles for this feed (`frss:cssFullContent`).
    pub full_content: bool,
    /// FreshRSS auto-mark-read searches (`frss:filtersActionRead`, one per
    /// line).
    pub filters_read: Vec<String>,
    /// FreshRSS had the feed muted (`frss:ttl` below zero).
    pub muted: bool,
}

fn attribute(element: &BytesStart<'_>, name: &[u8]) -> Option<String> {
    element
        .attributes()
        .flatten()
        .find(|attribute| attribute.key.as_ref().eq_ignore_ascii_case(name))
        .and_then(|attribute| attribute.normalized_value(XmlVersion::Implicit1_0).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Parses feed outlines; nested folders are flattened to their outermost
/// named folder.
///
/// # Errors
///
/// Returns [`AppError::BadRequest`] for malformed XML or too many feeds.
pub fn parse(document: &[u8]) -> AppResult<Vec<OpmlFeed>> {
    let mut reader = Reader::from_reader(document);
    reader.config_mut().trim_text(true);
    let mut feeds = Vec::new();
    // Folder names of the currently open non-feed outlines.
    let mut folders: Vec<Option<String>> = Vec::new();
    let mut buffer = Vec::new();
    loop {
        let event = reader
            .read_event_into(&mut buffer)
            .map_err(|error| AppError::BadRequest(format!("invalid OPML: {error}")))?;
        let is_start = matches!(event, Event::Start(_));
        match event {
            Event::Start(element) | Event::Empty(element)
                if element
                    .local_name()
                    .as_ref()
                    .eq_ignore_ascii_case(b"outline") =>
            {
                if let Some(url) = attribute(&element, b"xmlUrl") {
                    feeds.push(OpmlFeed {
                        url,
                        title: attribute(&element, b"title")
                            .or_else(|| attribute(&element, b"text")),
                        category: folders.iter().flatten().next().cloned(),
                        full_content: attribute(&element, b"frss:cssFullContent").is_some(),
                        filters_read: attribute(&element, b"frss:filtersActionRead")
                            .map(|filters| {
                                filters
                                    .lines()
                                    .map(str::trim)
                                    .filter(|line| !line.is_empty())
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default(),
                        muted: attribute(&element, b"frss:ttl")
                            .and_then(|ttl| ttl.parse::<i64>().ok())
                            .is_some_and(|ttl| ttl < 0),
                    });
                    if feeds.len() > MAX_FEEDS {
                        return Err(AppError::BadRequest(format!(
                            "OPML files may contain at most {MAX_FEEDS} feeds"
                        )));
                    }
                }
                if is_start {
                    let name = attribute(&element, b"xmlUrl")
                        .is_none()
                        .then(|| {
                            attribute(&element, b"title").or_else(|| attribute(&element, b"text"))
                        })
                        .flatten();
                    folders.push(name);
                }
            }
            Event::End(element)
                if element
                    .local_name()
                    .as_ref()
                    .eq_ignore_ascii_case(b"outline") =>
            {
                folders.pop();
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }
    Ok(feeds)
}

/// A subscription to export.
pub struct ExportFeed<'a> {
    /// Feed URL.
    pub url: &'a str,
    /// Display title.
    pub title: &'a str,
    /// Site home page.
    pub site_url: Option<&'a str>,
    /// Category name.
    pub category: Option<&'a str>,
}

/// Writes an OPML 2.0 document with one folder outline per category.
///
/// # Errors
///
/// Returns an internal error if XML serialization fails.
pub fn export(owner: &str, feeds: &[ExportFeed<'_>]) -> AppResult<String> {
    let io_error = |error: std::io::Error| AppError::Io(error);
    let mut writer = Writer::new_with_indent(Vec::new(), b' ', 2);
    writer
        .write_event(Event::Decl(BytesDecl::new("1.0", Some("UTF-8"), None)))
        .map_err(io_error)?;
    writer
        .write_event(Event::Start(
            BytesStart::new("opml").with_attributes([("version", "2.0")]),
        ))
        .map_err(io_error)?;
    writer
        .create_element("head")
        .write_inner_content(|writer| {
            writer.create_element("title").write_text_content(
                quick_xml::events::BytesText::new(&format!("oxi_feed subscriptions of {owner}")),
            )?;
            Ok(())
        })
        .map_err(io_error)?;
    writer
        .write_event(Event::Start(BytesStart::new("body")))
        .map_err(io_error)?;

    let outline = |feed: &ExportFeed<'_>| {
        let mut element = BytesStart::new("outline");
        element.push_attribute(("type", "rss"));
        element.push_attribute(("text", feed.title));
        element.push_attribute(("title", feed.title));
        element.push_attribute(("xmlUrl", feed.url));
        if let Some(site) = feed.site_url {
            element.push_attribute(("htmlUrl", site));
        }
        element
    };
    let mut categories: Vec<&str> = feeds.iter().filter_map(|feed| feed.category).collect();
    categories.sort_unstable();
    categories.dedup();
    for category in categories {
        writer
            .write_event(Event::Start(
                BytesStart::new("outline")
                    .with_attributes([("text", category), ("title", category)]),
            ))
            .map_err(io_error)?;
        for feed in feeds.iter().filter(|feed| feed.category == Some(category)) {
            writer
                .write_event(Event::Empty(outline(feed)))
                .map_err(io_error)?;
        }
        writer
            .write_event(Event::End(BytesEnd::new("outline")))
            .map_err(io_error)?;
    }
    for feed in feeds.iter().filter(|feed| feed.category.is_none()) {
        writer
            .write_event(Event::Empty(outline(feed)))
            .map_err(io_error)?;
    }
    writer
        .write_event(Event::End(BytesEnd::new("body")))
        .map_err(io_error)?;
    writer
        .write_event(Event::End(BytesEnd::new("opml")))
        .map_err(io_error)?;
    String::from_utf8(writer.into_inner())
        .map_err(|error| AppError::Config(format!("OPML is not UTF-8: {error}")))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{ExportFeed, OpmlFeed, export, parse};

    #[test]
    fn nested_outlines_keep_their_folder() {
        let document = br#"<?xml version="1.0"?>
<opml version="1.0"><head><title>x</title></head><body>
  <outline text="Tech"><outline text="Rust Blog" type="rss" xmlUrl="https://blog.rust-lang.org/feed.xml"/>
    <outline text="Deeper"><outline title="Nested" xmlUrl="https://n.example/feed"/></outline>
  </outline>
  <outline text="Loose" xmlUrl="https://loose.example/rss"/>
  <outline text="Empty folder"></outline>
</body></opml>"#;
        let feeds = parse(document).unwrap();
        assert_eq!(
            feeds,
            vec![
                OpmlFeed {
                    url: "https://blog.rust-lang.org/feed.xml".into(),
                    title: Some("Rust Blog".into()),
                    category: Some("Tech".into()),
                    ..OpmlFeed::default()
                },
                OpmlFeed {
                    url: "https://n.example/feed".into(),
                    title: Some("Nested".into()),
                    category: Some("Tech".into()),
                    ..OpmlFeed::default()
                },
                OpmlFeed {
                    url: "https://loose.example/rss".into(),
                    title: Some("Loose".into()),
                    category: None,
                    ..OpmlFeed::default()
                },
            ]
        );
    }

    #[test]
    fn freshrss_attributes_are_read() {
        let document = br#"<?xml version="1.0"?>
<opml version="2.0" xmlns:frss="https://freshrss.org/opml"><body>
  <outline text="News">
    <outline text="Site" type="rss" xmlUrl="https://site.example/feed"
      frss:cssFullContent="article .body" frss:ttl="-3600"
      frss:filtersActionRead="intitle:sponsored&#10;author:bot&#10;"/>
  </outline>
</body></opml>"#;
        let feeds = parse(document).unwrap();
        assert_eq!(feeds.len(), 1);
        assert!(feeds[0].full_content);
        assert!(feeds[0].muted);
        assert_eq!(feeds[0].filters_read, ["intitle:sponsored", "author:bot"]);
        assert_eq!(feeds[0].category.as_deref(), Some("News"));
    }

    #[test]
    fn export_round_trips() {
        let feeds = [
            ExportFeed {
                url: "https://a.example/feed?x=1&y=2",
                title: "A & B",
                site_url: Some("https://a.example/"),
                category: Some("News"),
            },
            ExportFeed {
                url: "https://b.example/rss",
                title: "B",
                site_url: None,
                category: None,
            },
        ];
        let document = export("alice", &feeds).unwrap();
        assert!(document.contains("&amp;"));
        let parsed = parse(document.as_bytes()).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].url, "https://a.example/feed?x=1&y=2");
        assert_eq!(parsed[0].category.as_deref(), Some("News"));
        assert_eq!(parsed[1].category, None);
    }

    #[test]
    fn malformed_documents_are_rejected() {
        assert!(parse(b"<opml><body><outline xmlUrl=\"x\"></body>").is_err());
    }
}
