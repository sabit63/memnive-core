//! Lexical matching and excerpts for search.

use super::words::{index_tokens, index_words};
use crate::error::Result;
use std::collections::{BTreeSet, HashMap};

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

/// Scores term coverage using normalized words, or returns no lexical match.
///
/// # Errors
/// Returns an error if word extraction fails.
pub(crate) fn lex(text: &str, terms: &[String]) -> Result<Option<f64>> {
    let text = index_words(text)?.into_iter().collect::<BTreeSet<_>>();
    let found = terms.iter().filter(|t| text.contains(t.as_str())).count();
    Ok((found > 0).then_some(found as f64 / terms.len().max(1) as f64))
}

/// Splits text at sentence endings and newlines into Unicode scalar ranges.
pub(crate) fn passages(text: &str) -> Vec<(usize, usize)> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let chars = text.chars().collect::<Vec<_>>();
    for (i, c) in chars.iter().enumerate() {
        if *c == '\n'
            || *c == '。'
            || (*c == '.' && chars.get(i + 1).is_none_or(|c| c.is_whitespace()))
        {
            if i + 1 > start && !chars[start..=i].iter().all(|c| c.is_whitespace()) {
                parts.push((start, i + 1));
            }
            start = i + 1;
        }
    }
    if start < chars.len() {
        parts.push((start, chars.len()));
    }
    if parts.is_empty() {
        parts.push((0, chars.len()));
    }
    parts
}

/// Terms use the same normalization and stop words as [`lex`].
/// Equal passage scores prefer the earliest passage and its first matching token.
///
/// # Errors
/// Returns an error if word extraction fails.
pub(crate) fn best_lexical_match(text: &str, terms: &[String]) -> Result<Option<LexicalMatch>> {
    let mut best: Option<LexicalMatch> = None;
    let chars = text.chars().collect::<Vec<_>>();
    for (start, end) in passages(text) {
        let passage = chars[start..end].iter().collect::<String>();
        let Some(score) = lex(&passage, terms)? else {
            continue;
        };
        if best.as_ref().is_some_and(|m| m.score >= score) {
            continue;
        }
        // Tokens are slices of the original text, whatever their keys.
        let Some(token) = index_tokens(&passage)?
            .into_iter()
            .find(|token| terms.contains(&token.key))
            .map(|token| token.text)
        else {
            return Ok(None);
        };
        let byte = token.as_ptr() as usize - passage.as_ptr() as usize;
        let token_start = start + passage[..byte].chars().count();
        best = Some(LexicalMatch {
            score,
            start: token_start,
            end: token_start + token.chars().count(),
        });
    }
    Ok(best)
}

/// Splits text into `(char_start, slice)` passages matching [`passages`].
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

/// Scans each passage in `text` once with `index_tokens`, returning matched
/// query term indexes and the Unicode scalar range of each passage's first
/// matching token. Passages with no matching terms are omitted.
///
/// # Errors
/// Returns an error if word extraction fails.
pub(crate) fn scan_lexical_passages(
    text: &str,
    term_index: &HashMap<&str, usize>,
) -> Result<Vec<PassageMatch>> {
    if term_index.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for (passage_start, passage) in passage_slices(text) {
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
        if let Some((start, end)) = first_span {
            matched.sort_unstable();
            out.push(PassageMatch {
                term_indices: matched,
                start,
                end,
            });
        }
    }
    Ok(out)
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

    fn around(text: &str, hit: Option<&LexicalMatch>) -> Excerpt {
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
        let hit = best_lexical_match(&text, &["needle".into()])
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
        let hit = best_lexical_match(&text, &["needle".into()])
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
    fn equal_lexical_scores_prefer_the_first_passage_and_token() {
        let text = "alpha alpha. alpha.";
        let hit = best_lexical_match(text, &["alpha".into()])
            .unwrap()
            .unwrap();
        assert_eq!((hit.start, hit.end), (0, 5));
        let invalid = LexicalMatch {
            score: 1.0,
            start: usize::MAX,
            end: usize::MAX,
        };
        assert_eq!(around(text, Some(&invalid)), around(text, None));
    }

    #[test]
    fn japanese_hits_point_at_the_original_characters() {
        let hit = |text: &str, term: &str| {
            let hit = best_lexical_match(text, &[term.to_owned()])
                .unwrap()
                .unwrap();
            (hit.start, hit.end)
        };
        assert_eq!(hit("昨日は東京タワーに行った。", "タワー"), (5, 8));
        assert_eq!(hit("昨日は東京タワーに行った。", "行く"), (9, 11));
        assert_eq!(hit("ﾃﾞｰﾀﾍﾞｰｽを検索", "データベース"), (0, 8));
        assert_eq!(hit("ﾃﾞｰﾀﾍﾞｰｽを検索", "検索"), (9, 11));
    }

    #[test]
    fn joined_word_parts_point_at_the_original_characters() {
        let hit = best_lexical_match("open src/text/words.rs now", &["words".into()])
            .unwrap()
            .unwrap();
        assert_eq!((hit.start, hit.end), (14, 19));
    }

    #[test]
    fn joined_word_parts_count_toward_term_coverage() {
        assert_eq!(
            lex("src/text/words.rs", &["words".into(), "rs".into()]).unwrap(),
            Some(1.0)
        );
        // An invisible mark inside a decimal does not make its digits words.
        assert_eq!(
            lex("温度 3\u{2060}.14", &["温度".into(), "14".into()]).unwrap(),
            Some(0.5)
        );
    }

    #[test]
    fn coverage_is_the_share_of_terms_found_in_the_best_passage() {
        let terms = ["alpha".to_owned(), "beta".to_owned()];
        let hit = best_lexical_match("alpha only. alpha beta here.", &terms)
            .unwrap()
            .unwrap();
        assert_eq!(hit.score, 1.0);
        assert_eq!(lex("gamma", &terms).unwrap(), None);
    }

    #[test]
    fn scan_lexical_passages_matches_passage_boundaries_and_first_tokens() {
        let samples = [
            "",
            "   \n  ",
            "alpha only.\n   \nalpha beta here. tail  ",
            "昨日は東京タワーに行った。今日は😀で食べる。\n  ",
            "open src/text/words.rs now. Next.",
            "foo_bar.py and ﾃﾞｰﾀﾍﾞｰｽを検索",
        ];
        for text in samples {
            let chars: Vec<char> = text.chars().collect();
            let expected: Vec<(usize, String)> = passages(text)
                .into_iter()
                .map(|(s, e)| (s, chars[s..e].iter().collect()))
                .collect();
            let actual: Vec<(usize, String)> = passage_slices(text)
                .into_iter()
                .map(|(s, slice)| (s, slice.to_owned()))
                .collect();
            assert_eq!(actual, expected, "passage mismatch for {text:?}");
        }

        let term_index = HashMap::from([("alpha", 1usize), ("beta", 0usize), ("タワー", 2usize)]);
        let scanned = scan_lexical_passages(
            "今日は😀で食べる。\n   \nbeta と alpha と タワー。   ",
            &term_index,
        )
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
        let scanned = scan_lexical_passages(text, &terms).unwrap();
        assert_eq!(scanned.len(), 2);
        assert_eq!(scanned[0].term_indices, vec![0]);
        assert_eq!((scanned[0].start, scanned[0].end), (14, 19));
        assert_eq!(scanned[1].term_indices, vec![1]);
        assert_eq!((scanned[1].start, scanned[1].end), (28, 32));
        assert!(
            scan_lexical_passages("anything", &HashMap::new())
                .unwrap()
                .is_empty()
        );
    }
}
