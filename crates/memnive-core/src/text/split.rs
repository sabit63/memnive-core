//! Lossless splitting within a caller-provided budget.

use super::unicode;

const SEGMENTATION_LOOKAHEAD: usize = 256;

/// Why a text could not be split.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SplitError {
    /// Not even one scalar fits the budget.
    DoesNotFit,
}

/// Splits text to fit the caller's budget, preferring larger linguistic boundaries.
/// Concatenating the returned slices reproduces the original text.
/// Once `fits` rejects a prefix, it must also reject every longer prefix of the same text.
///
/// Boundaries are tried in order: blank lines, sentences, words, graphemes and
/// last Unicode scalars. Scalars are used only when the grapheme at the start
/// of a piece does not fit by itself, so only that grapheme is broken.
///
/// # Errors
/// Returns [`SplitError::DoesNotFit`] if not even one scalar fits the budget.
pub(crate) fn split(text: &str, fits: impl Fn(&str) -> bool) -> Result<Vec<&str>, SplitError> {
    let mut remaining = text;
    let mut result = Vec::new();
    while !remaining.is_empty() {
        let limit = fitting_prefix(remaining, &fits);
        if limit == 0 {
            return Err(SplitError::DoesNotFit);
        }
        if limit == remaining.len() {
            result.push(remaining);
            break;
        }
        let mut end = remaining[..limit]
            .match_indices("\n\n")
            .map(|(i, _)| i + 2)
            .last();
        if end.is_none() {
            // Give the boundary rules some right context. The window ends past
            // limit, so last_end excludes any boundary created at the truncated end.
            let window_end =
                remaining.ceil_char_boundary(limit.saturating_add(SEGMENTATION_LOOKAHEAD));
            let window = &remaining[..window_end];
            end = last_end(unicode::sentence_segments(window), limit);
            if end.is_none() {
                end = last_end(unicode::word_boundaries(window), limit);
            }
            if end.is_none() {
                end = last_end(unicode::graphemes(window), limit);
            }
        }
        // A grapheme longer than the budget is cut at the longest fitting
        // scalar prefix; `limit` is a nonzero character boundary.
        let end = end.filter(|end| *end > 0).unwrap_or(limit);
        result.push(&remaining[..end]);
        remaining = &remaining[end..];
    }
    Ok(result)
}

fn fitting_prefix(text: &str, fits: impl Fn(&str) -> bool) -> usize {
    // Bracket the limit before binary search so fits only measures short prefixes.
    let mut low = 0;
    let mut high = 1.min(text.len());
    while fits(&text[..text.floor_char_boundary(high)]) {
        if high == text.len() {
            return high;
        }
        low = high;
        high = high.saturating_mul(2).min(text.len());
    }
    while low + 1 < high {
        let middle = low.midpoint(high);
        if fits(&text[..text.floor_char_boundary(middle)]) {
            low = middle;
        } else {
            high = middle;
        }
    }
    text.floor_char_boundary(low)
}

fn last_end<'a>(segments: impl IntoIterator<Item = &'a str>, limit: usize) -> Option<usize> {
    let mut end = 0;
    segments
        .into_iter()
        .map(|segment| {
            end += segment.len();
            end
        })
        .take_while(|end| *end <= limit)
        .last()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::scalar_len;
    use std::cell::Cell;

    #[test]
    fn successive_pieces_keep_sentence_word_and_grapheme_boundaries() {
        for (limit, text, expected) in [
            (
                13,
                "日本語。次の文。\n\nAlpha. Next. 1.3 ok.",
                &["日本語。", "次の文。\n", "\nAlpha. ", "Next. 1.3 ok."][..],
            ),
            (
                28,
                "A. One. 終。次。\n\n👩‍👩‍👧‍👦 OK! A word. Done.",
                &["A. One. 終。次。\n\n", "👩‍👩‍👧‍👦 OK", "! A word. Done."][..],
            ),
            (
                10,
                "🇯🇵a\u{301}b\n\n\nlongword final!",
                &["🇯🇵", "a\u{301}b\n\n", "\n", "longword ", "final!"][..],
            ),
        ] {
            assert_eq!(split(text, |s| s.len() <= limit).unwrap(), expected);
        }
    }

    #[test]
    fn multilingual_lossless_and_grapheme_fallback() {
        for text in [
            "日本語です。次の文です。",
            "First sentence. Next sentence.",
            "中文句子。下一句。",
            "مرحبا بالعالم. نص آخر.",
            "한글 문장입니다. 다음 문장입니다.",
            "ภาษาไทยมีคำหลายคำและประโยคต่อไป",
            "हिन्दी का वाक्य। अगला वाक्य।",
            "a\u{301}👩‍👩‍👧‍👦🇯🇵",
        ] {
            let pieces = split(text, |s| s.len() <= 32).unwrap();
            assert_eq!(pieces.concat(), text);
            assert!(pieces.iter().all(|s| s.len() <= 32));
        }
        assert_eq!(
            split("a\u{301}b", |s| s.len() <= 3).unwrap(),
            vec!["a\u{301}", "b"]
        );
        assert_eq!(
            split("👩‍👩‍👧‍👦", |s| s.len() < 10).unwrap(),
            ["👩\u{200d}", "👩\u{200d}", "👧\u{200d}", "👦"]
        );
        assert_eq!(
            split("one two three", |s| s.len() <= 8).unwrap(),
            vec!["one two ", "three"]
        );
    }

    #[test]
    fn unbroken_letters_fill_each_piece() {
        let text = "a".repeat(200_000);
        let limit = 2_000;
        let fits = |s: &str| scalar_len(s) <= limit;
        let pieces = split(&text, fits).unwrap();

        assert_eq!(pieces.concat(), text);
        assert!(pieces.iter().all(|s| fits(s)));
        let (_, full_pieces) = pieces.split_last().unwrap();
        assert!(full_pieces.iter().all(|s| scalar_len(s) == limit));
    }

    #[test]
    fn unbroken_letters_bound_the_work_done_by_fits() {
        let text = "a".repeat(200_000);
        let measured_bytes = Cell::new(0);
        split(&text, |s| {
            measured_bytes.set(measured_bytes.get() + s.len());
            scalar_len(s) <= 2_000
        })
        .unwrap();

        assert!(
            measured_bytes.get() <= 40 * text.len(),
            "fits measured {} bytes for a {}-byte input",
            measured_bytes.get(),
            text.len()
        );
    }

    #[test]
    fn long_mixed_text_splits_losslessly_within_budget() {
        let text = "日本語の文。 Next sentence! 👩‍👩‍👧‍👦a\u{301}🇯🇵 loose words.\n\n".repeat(1_000);
        let fits = |s: &str| scalar_len(s) <= 32;
        let pieces = split(&text, fits).unwrap();

        assert_eq!(pieces.concat(), text);
        assert!(pieces.iter().all(|s| fits(s)));
    }

    #[test]
    fn word_crossing_the_window_preserves_the_boundary_after_the_space() {
        let prefix = "a".repeat(1_998) + " ";
        let text = prefix.clone() + &"b".repeat(3_000);
        let pieces = split(&text, |s| scalar_len(s) <= 2_000).unwrap();

        assert_eq!(pieces[0], prefix);
        assert_eq!(pieces.concat(), text);
    }

    #[test]
    fn an_oversized_grapheme_is_cut_at_scalars_and_only_it_is_broken() {
        // The family emoji is one grapheme of seven scalars.
        let family = "👨\u{200d}👩\u{200d}👧\u{200d}👦";
        let text = format!("ab {family} cd ef");
        let pieces = split(&text, |s| scalar_len(s) <= 3).unwrap();

        assert_eq!(
            pieces,
            // The rest of a broken grapheme is segmented again on its own.
            [
                "ab ",
                "👨\u{200d}👩",
                "\u{200d}",
                "👧\u{200d}👦",
                " cd",
                " ef"
            ]
        );
        assert_eq!(pieces.concat(), text);

        let zalgo = format!("z{}", "\u{301}".repeat(500));
        let pieces = split(&zalgo, |s| scalar_len(s) <= 100).unwrap();
        assert_eq!(pieces.concat(), zalgo);
        assert_eq!(pieces.len(), 6);
        assert!(pieces.iter().all(|s| scalar_len(s) <= 100));
    }

    #[test]
    fn a_budget_without_room_for_one_scalar_does_not_fit() {
        assert_eq!(split("abc", |_| false), Err(SplitError::DoesNotFit));
        assert_eq!(split("日本", |s| s.len() < 3), Err(SplitError::DoesNotFit));
    }
}
