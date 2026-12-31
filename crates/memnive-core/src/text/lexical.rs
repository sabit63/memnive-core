//! Lexical matching and excerpts for search.

use super::words::index_tokens;
use crate::error::Result;
use std::collections::HashMap;

/// The first matching token in the best-scoring passage, in Unicode scalars.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LexicalMatch {
    /// The term coverage score of the selected passage.
    pub score: f64,
    /// The inclusive token offset in the full text.
    pub start: usize,
    /// The exclusive token offset in the full text.
    pub end: usize,
}

/// One passage in a document with its matched query term indexes and the
/// Unicode scalar range of its first matching token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PassageMatch {
    /// Sorted unique indexes into the query's normalized terms.
    pub term_indices: Vec<usize>,
    /// The inclusive token offset in the full text.
    pub start: usize,
    /// The exclusive token offset in the full text.
    pub end: usize,
}

/// Splits text at sentence endings and newlines, retaining scalar offsets.
fn passage_slices(text: &str) -> Vec<(usize, &str)> {
    let mut parts = Vec::new();
    let mut start_byte = 0usize;
    let mut start_char = 0usize;
    let mut has_non_ws = false;
    let mut iter = text.char_indices().peekable();
    let mut char_idx = 0usize;
    while let Some((byte_idx, c)) = iter.next() {
        if !c.is_whitespace() {
            has_non_ws = true;
        }
        let is_end = c == '\n'
            || c == '。'
            || (c == '.' && iter.peek().is_none_or(|&(_, next)| next.is_whitespace()));
        if is_end {
            let next_byte = byte_idx + c.len_utf8();
            if has_non_ws {
                parts.push((start_char, &text[start_byte..next_byte]));
            }
            start_byte = next_byte;
            start_char = char_idx + 1;
            has_non_ws = false;
        }
        char_idx += 1;
    }
    if start_byte < text.len() {
        parts.push((start_char, &text[start_byte..]));
    }
    if parts.is_empty() {
        parts.push((0, text));
    }
    parts
}

/// Yields matching passages in text order. Callers can stop at the first match.
pub(crate) fn scan_lexical_passages<'a>(
    text: &'a str,
    term_index: &'a HashMap<&str, usize>,
    check: impl Fn() -> Result<()> + 'a,
) -> impl Iterator<Item = Result<PassageMatch>> + 'a {
    passage_slices(text)
        .into_iter()
        .filter_map(move |(start, passage)| {
            check()
                .and_then(|()| match_passage(start, passage, term_index))
                .transpose()
        })
}

fn match_passage(
    passage_start: usize,
    passage: &str,
    term_index: &HashMap<&str, usize>,
) -> Result<Option<PassageMatch>> {
    let mut first_span = None;
    let mut matched = Vec::new();
    for token in index_tokens(passage)? {
        let Some(&idx) = term_index.get(token.key.as_str()) else {
            continue;
        };
        if first_span.is_none() {
            let byte = token.text.as_ptr() as usize - passage.as_ptr() as usize;
            let token_start = passage_start + passage[..byte].chars().count();
            let token_end = token_start + token.text.chars().count();
            first_span = Some((token_start, token_end));
        }
        if !matched.contains(&idx) {
            matched.push(idx);
        }
    }
    Ok(first_span.map(|(start, end)| {
        matched.sort_unstable();
        PassageMatch {
            term_indices: matched,
            start,
            end,
        }
    }))
}

/// A displayed text window and its position in the full Unicode scalar sequence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Excerpt {
    /// The content inside the selected window.
    pub text: String,
    /// The inclusive window offset in the full text.
    pub start: usize,
    /// The exclusive window offset in the full text.
    pub end: usize,
    /// The full text length in Unicode scalars.
    pub total: usize,
    /// Whether content precedes the window.
    pub omitted_before: bool,
    /// Whether content follows the window.
    pub omitted_after: bool,
}

/// The maximum excerpt length for `search` and `find`, in Unicode scalars.
pub(crate) const EXCERPT_LIMIT: usize = 1_000;

/// The maximum excerpt length for both ends of `recent_conversations`, in Unicode scalars.
pub(crate) const RECENT_EXCERPT_LIMIT: usize = 150;

/// A continuous window of at most `limit` scalars, centered on a hit.
/// Invalid hit ranges fall back to the beginning; oversized tokens start there.
pub(crate) fn excerpt(text: &str, hit: Option<(usize, usize)>, limit: usize) -> Excerpt {
    let chars = text.chars().collect::<Vec<_>>();
    let total = chars.len();
    let start = hit
        .filter(|(start, end)| start < end && *end <= total)
        .map_or(0, |(start, end)| {
            let context = limit.saturating_sub(end - start) / 2;
            start
                .saturating_sub(context)
                .min(total.saturating_sub(limit))
        });
    let end = start.saturating_add(limit).min(total);
    Excerpt {
        text: chars[start..end].iter().collect(),
        start,
        end,
        total,
        omitted_before: start > 0,
        omitted_after: end < total,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn around(text: &str, hit: Option<&PassageMatch>) -> Excerpt {
        excerpt(text, hit.map(|hit| (hit.start, hit.end)), EXCERPT_LIMIT)
    }

    #[test]
    fn excerpts_keep_short_text_and_use_scalar_offsets_for_emoji() {
        for text in [String::new(), "short 😀 text".into(), "😀".repeat(1_000)] {
            let output = around(&text, None);
            assert_eq!(output.text, text);
            assert_eq!(
                (output.start, output.end, output.total),
                (0, text.chars().count(), text.chars().count())
            );
            assert!(!output.omitted_before && !output.omitted_after);
        }
        let text = format!("{}needle{}", "😀".repeat(1_200), "界".repeat(1_200));
        let hit = scan_lexical_passages(&text, &HashMap::from([("needle", 0)]), || Ok(()))
            .next()
            .unwrap()
            .unwrap();
        assert_eq!((hit.start, hit.end), (1_200, 1_206));
        let output = around(&text, Some(&hit));
        assert_eq!(
            (output.start, output.end, output.total),
            (703, 1_703, 2_406)
        );
        assert!(output.omitted_before && output.omitted_after);
        assert_eq!(output.text.chars().count(), 1_000);
        assert!(output.text.contains("needle"));
        assert_eq!(
            output.text,
            text.chars()
                .skip(output.start)
                .take(output.end - output.start)
                .collect::<String>()
        );
    }

    #[test]
    fn excerpts_find_late_hits_even_in_a_single_long_sentence() {
        let text = format!("{}Needle.", "padding ".repeat(300));
        let hit = scan_lexical_passages(&text, &HashMap::from([("needle", 0)]), || Ok(()))
            .next()
            .unwrap()
            .unwrap();
        let output = around(&text, Some(&hit));
        assert!(output.text.contains("Needle"));
        assert_eq!(output.end, output.total);
        assert!(output.omitted_before && !output.omitted_after);
        let first = around(&text, None);
        assert_eq!((first.start, first.end), (0, 1_000));
        assert!(!first.omitted_before && first.omitted_after);
    }

    #[test]
    fn normalized_hits_keep_original_scalar_offsets() {
        for (text, term, range) in [
            ("昨日は東京タワーに行った。", "タワー", (5, 8)),
            ("昨日は東京タワーに行った。", "行く", (9, 11)),
            ("ﾃﾞｰﾀﾍﾞｰｽを検索", "データベース", (0, 8)),
            ("ﾃﾞｰﾀﾍﾞｰｽを検索", "検索", (9, 11)),
            ("温度 3\u{2060}.14", "3.14", (3, 8)),
        ] {
            let hit = scan_lexical_passages(text, &HashMap::from([(term, 0)]), || Ok(()))
                .next()
                .unwrap()
                .unwrap();
            assert_eq!((hit.start, hit.end), range, "{term}");
        }
        let terms = HashMap::from([("温度", 0), ("14", 1)]);
        let hit = scan_lexical_passages("温度 3\u{2060}.14", &terms, || Ok(()))
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(hit.term_indices, [0]);
    }

    #[test]
    fn scan_lexical_passages_matches_passage_boundaries_and_first_tokens() {
        let term_index = HashMap::from([("alpha", 1usize), ("beta", 0usize), ("タワー", 2usize)]);
        let scanned = scan_lexical_passages(
            "今日は😀で食べる。\n   \nbeta と alpha と タワー。   ",
            &term_index,
            || Ok(()),
        )
        .collect::<Result<Vec<_>>>()
        .unwrap();
        assert_eq!(
            scanned,
            vec![PassageMatch {
                term_indices: vec![0, 1, 2],
                start: 14,
                end: 18,
            }]
        );
        let text = "open src/text/words.rs now. beta here.";
        let terms = HashMap::from([("words", 0usize), ("beta", 1usize)]);
        let scanned = scan_lexical_passages(text, &terms, || Ok(()))
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(scanned.len(), 2);
        assert_eq!(scanned[0].term_indices, vec![0]);
        assert_eq!((scanned[0].start, scanned[0].end), (14, 19));
        assert_eq!(scanned[1].term_indices, vec![1]);
        assert_eq!((scanned[1].start, scanned[1].end), (28, 32));
        assert!(
            scan_lexical_passages("anything", &HashMap::new(), || Ok(()))
                .next()
                .is_none()
        );
    }
}
