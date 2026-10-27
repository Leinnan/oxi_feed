//! Full-text search query building for the `entries_fts` FTS5 index.

/// Turns free-form user input into a safe FTS5 query: every word becomes a
/// quoted phrase (so FTS operators and syntax errors cannot be injected) and
/// the last word matches as a prefix, giving search-as-you-type behaviour.
/// Returns `None` when the input contains no searchable words.
#[must_use]
pub fn fts_query(input: &str) -> Option<String> {
    let words: Vec<String> = input
        .split_whitespace()
        .map(|word| {
            word.chars()
                .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '\'' | '.'))
                .collect::<String>()
        })
        .filter(|word| !word.is_empty())
        .take(12)
        .collect();
    let (last, rest) = words.split_last()?;
    let mut query: Vec<String> = rest
        .iter()
        .map(|word| format!("\"{}\"", word.replace('"', "")))
        .collect();
    query.push(format!("\"{}\"*", last.replace('"', "")));
    Some(query.join(" "))
}

#[cfg(test)]
mod tests {
    use super::fts_query;

    #[test]
    fn words_are_quoted_and_the_last_is_a_prefix() {
        assert_eq!(
            fts_query("rust async").as_deref(),
            Some("\"rust\" \"async\"*")
        );
        assert_eq!(fts_query("  ").as_deref(), None);
        assert_eq!(
            fts_query("title:\"x\" OR (y)").as_deref(),
            Some("\"titlex\" \"OR\" \"y\"*")
        );
        assert_eq!(fts_query("zażółć").as_deref(), Some("\"zażółć\"*"));
    }
}
