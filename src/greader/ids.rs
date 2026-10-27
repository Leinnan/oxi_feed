//! Google Reader stream and item identifiers.

/// The `reading-list` state stream (every subscription).
pub const READING_LIST: &str = "user/-/state/com.google/reading-list";
/// The `starred` state stream.
pub const STARRED: &str = "user/-/state/com.google/starred";
/// The `read` state tag.
pub const READ: &str = "user/-/state/com.google/read";
/// Tag some clients add to keep an entry unread.
pub const KEPT_UNREAD: &str = "user/-/state/com.google/kept-unread";
/// Prefix of label (folder) streams.
pub const LABEL_PREFIX: &str = "user/-/label/";
/// Prefix of long-form item ids.
pub const ITEM_PREFIX: &str = "tag:google.com,2005:reader/item/";

/// A parsed stream id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamId {
    /// `user/-/state/com.google/reading-list`.
    ReadingList,
    /// `user/-/state/com.google/starred`.
    Starred,
    /// `user/-/state/com.google/read`.
    Read,
    /// `feed/<id>`.
    FeedId(i64),
    /// `feed/<url>` (as FreshRSS and some clients send for subscribing).
    FeedUrl(String),
    /// `user/-/label/<name>`.
    Label(String),
    /// Any other state stream (unsupported, empty).
    Other(String),
}

/// Rewrites `user/<id>/…` to `user/-/…`; clients echo either form.
fn normalize(raw: &str) -> String {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix("user/")
        && let Some((_, tail)) = rest.split_once('/')
    {
        return format!("user/-/{tail}");
    }
    raw.to_owned()
}

impl StreamId {
    /// Parses a stream id.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        let normalized = normalize(raw);
        if let Some(feed) = normalized.strip_prefix("feed/") {
            return feed
                .parse()
                .map_or_else(|_| Self::FeedUrl(feed.to_owned()), Self::FeedId);
        }
        if let Some(label) = normalized.strip_prefix(LABEL_PREFIX) {
            return Self::Label(label.to_owned());
        }
        match normalized.as_str() {
            READING_LIST => Self::ReadingList,
            STARRED => Self::Starred,
            READ => Self::Read,
            _ => Self::Other(normalized),
        }
    }
}

/// Stream id of a feed.
#[must_use]
pub fn feed_stream(feed_id: i64) -> String {
    format!("feed/{feed_id}")
}

/// Stream id of a label.
#[must_use]
pub fn label_stream(name: &str) -> String {
    format!("{LABEL_PREFIX}{name}")
}

/// Long-form item id: the entry id as 16 hex digits.
#[must_use]
pub fn long_item_id(id: i64) -> String {
    format!("{ITEM_PREFIX}{:016x}", id.cast_unsigned())
}

/// Parses an item id in long form, 16-digit hex, or (signed) decimal.
#[must_use]
pub fn parse_item_id(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if let Some(hex) = raw.strip_prefix(ITEM_PREFIX) {
        return u64::from_str_radix(hex, 16).ok().map(u64::cast_signed);
    }
    if raw.len() == 16
        && raw.chars().all(|c| c.is_ascii_hexdigit())
        && !raw.chars().all(|c| c.is_ascii_digit())
    {
        return u64::from_str_radix(raw, 16).ok().map(u64::cast_signed);
    }
    raw.parse::<i64>()
        .ok()
        .or_else(|| raw.parse::<u64>().ok().map(u64::cast_signed))
}

#[cfg(test)]
mod tests {
    use super::{StreamId, long_item_id, parse_item_id};

    #[test]
    fn item_ids_round_trip_in_every_form() {
        assert_eq!(
            long_item_id(31),
            "tag:google.com,2005:reader/item/000000000000001f"
        );
        assert_eq!(parse_item_id(&long_item_id(31)), Some(31));
        assert_eq!(parse_item_id("31"), Some(31));
        assert_eq!(parse_item_id("000000000000001f"), Some(31));
        assert_eq!(
            parse_item_id(&long_item_id(1_234_567_890)),
            Some(1_234_567_890)
        );
        assert_eq!(parse_item_id("garbage"), None);
    }

    #[test]
    fn stream_ids_parse_and_normalize_user_ids() {
        assert_eq!(
            StreamId::parse("user/-/state/com.google/reading-list"),
            StreamId::ReadingList
        );
        assert_eq!(
            StreamId::parse("user/1234/state/com.google/starred"),
            StreamId::Starred
        );
        assert_eq!(StreamId::parse("feed/42"), StreamId::FeedId(42));
        assert_eq!(
            StreamId::parse("feed/https://example.com/rss"),
            StreamId::FeedUrl("https://example.com/rss".into())
        );
        assert_eq!(
            StreamId::parse("user/-/label/Tech News"),
            StreamId::Label("Tech News".into())
        );
        assert!(matches!(
            StreamId::parse("user/-/state/com.google/broadcast"),
            StreamId::Other(_)
        ));
    }
}
