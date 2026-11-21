//! Lossless splitting, copied from memnive. The caller measures each piece.

/// Why a text could not be split.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SplitError {
    /// ICU failed to segment the text; carries the ICU error code.
    Segmentation(i32),
    /// No nonempty boundary fits the budget.
    DoesNotFit,
}

/// Splits text to fit the caller's budget, preferring larger linguistic boundaries.
/// Concatenating the returned slices reproduces the original text.
///
/// # Errors
/// Returns [`SplitError::Segmentation`] if ICU segmentation fails, or
/// [`SplitError::DoesNotFit`] if no nonempty boundary fits the budget.
pub(crate) fn split(text: &str, fits: impl Fn(&str) -> bool) -> Result<Vec<&str>, SplitError> {
    let mut remaining = text;
    let mut result = Vec::new();
    let mut sentences = None;
    while !remaining.is_empty() {
        if fits(remaining) {
            result.push(remaining);
            break;
        }
        let (mut low, mut high) = (0, remaining.len());
        while low + 1 < high {
            let middle = low.midpoint(high);
            if fits(&remaining[..remaining.floor_char_boundary(middle)]) {
                low = middle;
            } else {
                high = middle;
            }
        }
        let limit = remaining.floor_char_boundary(low);
        let mut end = remaining[..limit]
            .match_indices("\n\n")
            .map(|(i, _)| i + 2)
            .last();
        if end.is_none() {
            let mut iter = match sentences.take() {
                Some(iter) => iter,
                None => memnive_icu::sentence_segments(remaining)
                    .map_err(SplitError::Segmentation)?
                    .into_iter()
                    .peekable(),
            };
            let mut length = 0;
            while let Some(sentence) = iter.next_if(|s| s.len() <= limit - length) {
                length += sentence.len();
            }
            if length > 0 {
                end = Some(length);
                sentences = Some(iter);
            } else {
                end = last_end(memnive_icu::word_boundaries(remaining), limit)?;
                if end.is_none() {
                    end = last_end(memnive_icu::grapheme_segments(remaining), limit)?;
                }
            }
        } else {
            // Only reuse the iterator when the next piece starts at its sentence boundary.
            sentences = None;
        }
        let end = end.filter(|end| *end > 0).ok_or(SplitError::DoesNotFit)?;
        result.push(&remaining[..end]);
        remaining = &remaining[end..];
    }
    Ok(result)
}

fn last_end(segments: Result<Vec<&str>, i32>, limit: usize) -> Result<Option<usize>, SplitError> {
    let mut end = 0;
    Ok(segments
        .map_err(SplitError::Segmentation)?
        .into_iter()
        .map(|segment| {
            end += segment.len();
            end
        })
        .take_while(|end| *end <= limit)
        .last())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(split("👩‍👩‍👧‍👦", |s| s.len() < 10).is_err());
        assert_eq!(
            split("one two three", |s| s.len() <= 8).unwrap(),
            vec!["one two ", "three"]
        );
    }
}
