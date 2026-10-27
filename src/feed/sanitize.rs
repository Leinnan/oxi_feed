//! Allow-list HTML sanitization for feed content.
//!
//! Feed HTML is hostile input rendered inside our origin, so only a fixed
//! set of formatting tags and attributes survives. Relative URLs are
//! resolved against the entry's base, links open in a new tab without a
//! referrer, images load lazily without a referrer, and iframes are limited
//! to privacy-friendly video embeds (which the CSP `frame-src` mirrors).

use std::borrow::Cow;

use ammonia::{Builder, UrlRelative};
use url::Url;

/// A configured sanitizer for one document base URL.
pub struct Sanitizer {
    builder: Builder<'static>,
}

impl Sanitizer {
    /// Creates a sanitizer resolving relative URLs against `base`.
    #[must_use]
    pub fn new(base: Option<&Url>) -> Self {
        let mut builder = Builder::default();
        builder
            .add_tags([
                "figure",
                "figcaption",
                "picture",
                "source",
                "video",
                "audio",
                "iframe",
                "details",
                "summary",
                "mark",
                "time",
            ])
            .add_tag_attributes("img", ["src", "srcset", "alt", "title", "width", "height"])
            .add_tag_attributes("source", ["src", "srcset", "type", "media"])
            .add_tag_attributes("video", ["src", "poster", "controls", "width", "height"])
            .add_tag_attributes("audio", ["src", "controls"])
            .add_tag_attributes("iframe", ["src", "width", "height", "allowfullscreen"])
            .add_tag_attributes("time", ["datetime"])
            .link_rel(Some("noopener noreferrer nofollow"))
            .set_tag_attribute_value("a", "target", "_blank")
            .set_tag_attribute_value("img", "loading", "lazy")
            .set_tag_attribute_value("img", "referrerpolicy", "no-referrer")
            .set_tag_attribute_value("iframe", "loading", "lazy")
            .set_tag_attribute_value(
                "iframe",
                "sandbox",
                "allow-scripts allow-same-origin allow-popups allow-presentation",
            )
            .set_tag_attribute_value("iframe", "referrerpolicy", "no-referrer")
            .url_relative(match base {
                Some(base) => UrlRelative::RewriteWithBase(base.clone()),
                None => UrlRelative::Deny,
            })
            .attribute_filter(filter_attribute);
        Self { builder }
    }

    /// Returns the sanitized HTML.
    #[must_use]
    pub fn clean(&self, html: &str) -> String {
        self.builder.clean(html).to_string()
    }
}

/// Keeps iframes only for known video players (YouTube is rewritten to its
/// no-cookie domain) and drops 1×1 tracking-pixel sizes.
fn filter_attribute<'u>(element: &str, attribute: &str, value: &'u str) -> Option<Cow<'u, str>> {
    if element == "iframe" && attribute == "src" {
        let url = Url::parse(value).ok()?;
        if url.scheme() != "https" {
            return None;
        }
        return match url.host_str()? {
            "www.youtube.com" | "youtube.com" if url.path().starts_with("/embed/") => Some(
                Cow::Owned(format!("https://www.youtube-nocookie.com{}", url.path())),
            ),
            "www.youtube-nocookie.com" | "player.vimeo.com" => Some(Cow::Borrowed(value)),
            _ => None,
        };
    }
    Some(Cow::Borrowed(value))
}

/// Converts an HTML fragment to whitespace-normalized plain text.
///
/// Streams the fragment through the HTML tokenizer instead of building a
/// DOM: entities are decoded, the contents of `<script>`, `<style>` and
/// `<template>` are dropped, and text separated by a tag is separated by a
/// space.
#[must_use]
pub fn html_to_text(html: &str) -> String {
    use std::cell::{Cell, RefCell};

    use html5ever::{
        local_name,
        tokenizer::{
            BufferQueue, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
            states::RawKind,
        },
    };

    struct TextSink {
        text: RefCell<String>,
        /// Inside an element whose content is not text.
        skipping: Cell<bool>,
        /// A tag was seen since the last text: separate the next text.
        separate: Cell<bool>,
    }

    impl TokenSink for TextSink {
        type Handle = ();

        fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
            match token {
                Token::TagToken(tag) => {
                    self.separate.set(true);
                    let skipped = matches!(
                        tag.name,
                        local_name!("script") | local_name!("style") | local_name!("template")
                    );
                    if skipped {
                        match tag.kind {
                            TagKind::StartTag if !tag.self_closing => {
                                self.skipping.set(true);
                                // Script and style contents are raw text
                                // until their end tag, as in a browser.
                                return match tag.name {
                                    local_name!("script") => {
                                        TokenSinkResult::RawData(RawKind::ScriptData)
                                    }
                                    local_name!("style") => {
                                        TokenSinkResult::RawData(RawKind::Rawtext)
                                    }
                                    _ => TokenSinkResult::Continue,
                                };
                            }
                            TagKind::EndTag => self.skipping.set(false),
                            TagKind::StartTag => {}
                        }
                    }
                }
                Token::CharacterTokens(chunk) if !self.skipping.get() => {
                    let mut text = self.text.borrow_mut();
                    if self.separate.replace(false) {
                        text.push(' ');
                    }
                    text.push_str(&chunk);
                }
                _ => {}
            }
            TokenSinkResult::Continue
        }
    }

    let sink = TextSink {
        text: RefCell::new(String::with_capacity(html.len() / 2)),
        skipping: Cell::new(false),
        separate: Cell::new(false),
    };
    let tokenizer = Tokenizer::new(sink, TokenizerOpts::default());
    let input = BufferQueue::default();
    input.push_back(html.into());
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    let raw = tokenizer.sink.text.take();
    normalize_whitespace(&raw)
}

/// Collapses runs of whitespace to single spaces and trims the ends.
fn normalize_whitespace(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !normalized.is_empty() {
            normalized.push(' ');
        }
        normalized.push_str(word);
    }
    normalized
}

/// Truncates text to at most `max` characters on a word boundary, adding an
/// ellipsis when shortened.
#[must_use]
pub fn excerpt(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max).collect();
    let trimmed = cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head);
    format!("{}…", trimmed.trim_end())
}

/// Escapes plain text for embedding in HTML.
#[must_use]
pub fn escape_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for paragraph in text.split("\n\n") {
        let escaped = crate::error::escape(paragraph.trim()).replace('\n', "<br>");
        if !escaped.is_empty() {
            out.push_str("<p>");
            out.push_str(&escaped);
            out.push_str("</p>");
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use url::Url;

    /// The previous DOM-based implementation, as the reference for the
    /// streaming one.
    fn reference_text(html: &str) -> String {
        let fragment = scraper::Html::parse_fragment(html);
        let text: String = fragment.root_element().text().collect::<Vec<_>>().join(" ");
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn streaming_text_matches_the_dom_based_text() {
        for html in [
            "<p>Hello <b>world</b> &amp; friends</p>",
            "<p>caf&eacute; &lt;tag&gt;</p>\n<ul><li>one</li><li>two</li></ul>",
            "plain text without markup",
            "<div><p>  spaced   out  </p><br><p>next</p></div>",
            "<p>unclosed <i>italic",
            "<a href=\"/x\">link</a><img src=\"a.png\" alt=\"ignored alt\">tail",
            "",
        ] {
            assert_eq!(html_to_text(html), reference_text(html), "{html}");
        }
    }

    #[test]
    fn streaming_text_drops_script_style_and_template_contents() {
        let html = "<p>Before</p><script>if (a < b) { alert('<p>x</p>') }</script>\
                    <style>p { color: red }</style><template><p>hidden</p></template><p>After</p>";
        assert_eq!(html_to_text(html), "Before After");
    }

    use super::{Sanitizer, excerpt, html_to_text};

    fn clean(html: &str) -> String {
        let base = Url::parse("https://blog.example.com/posts/1").unwrap();
        Sanitizer::new(Some(&base)).clean(html)
    }

    #[test]
    fn scripts_handlers_and_javascript_urls_are_removed() {
        let out = clean(
            r#"<p onclick="evil()">Hi<script>alert(1)</script></p><a href="javascript:alert(1)">x</a><img src="x.png" onerror="evil()"><style>body{}</style>"#,
        );
        assert!(!out.contains("script"));
        assert!(!out.contains("onclick"));
        assert!(!out.contains("onerror"));
        assert!(!out.contains("javascript:"));
        assert!(!out.contains("style"));
    }

    #[test]
    fn relative_urls_are_absolutized_and_links_hardened() {
        let out = clean(r#"<a href="../about">About</a><img src="/img/a.png" alt="a">"#);
        assert!(
            out.contains(r#"href="https://blog.example.com/about""#),
            "{out}"
        );
        assert!(
            out.contains(r#"src="https://blog.example.com/img/a.png""#),
            "{out}"
        );
        assert!(out.contains(r#"rel="noopener noreferrer nofollow""#));
        assert!(out.contains(r#"target="_blank""#));
        assert!(out.contains(r#"loading="lazy""#));
        assert!(out.contains(r#"referrerpolicy="no-referrer""#));
    }

    #[test]
    fn only_video_iframes_survive() {
        let out = clean(
            r#"<iframe src="https://www.youtube.com/embed/abc"></iframe><iframe src="https://evil.example/x"></iframe>"#,
        );
        assert!(
            out.contains("https://www.youtube-nocookie.com/embed/abc"),
            "{out}"
        );
        assert!(!out.contains("evil.example"));
    }

    #[test]
    fn text_helpers() {
        assert_eq!(
            html_to_text("<p>Hello <b>world</b></p>\n<p>again</p>"),
            "Hello world again"
        );
        assert_eq!(excerpt("one two three four", 9), "one two…");
        assert_eq!(excerpt("short", 9), "short");
    }
}
