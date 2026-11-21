//! The stop words and word extraction of the lexical indexes, copied from memnive.
use std::collections::HashSet;

const STOP: &[&str] = &[
    "the", "a", "an", "and", "or", "is", "are", "to", "of", "for", "with", "i", "my", "it", "this",
    "that", "は", "が", "を", "に", "の", "で", "と", "も", "です", "ます", "た", "て", "な", "だ",
    "から", "する", "し", "たい", "こと", "その", "これ", "それ", "どう", "よう", "した", "って",
    "いて", "えて",
];

/// Extracts distinct lowercase terms in encounter order, omitting stop words
/// and single hiragana characters.
///
/// # Errors
/// Returns the ICU error code if word segmentation fails.
pub(crate) fn words(text: &str) -> Result<Vec<String>, i32> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for segment in memnive_icu::word_segments(text)? {
        let mut chars = segment.chars();
        let hiragana =
            chars.next().is_some_and(|c| ('ぁ'..='ゖ').contains(&c)) && chars.next().is_none();
        let lower = lowercase(segment);
        if !hiragana && !STOP.contains(&lower.as_str()) && seen.insert(lower.clone()) {
            result.push(lower);
        }
    }
    Ok(result)
}

/// Lowercases a word so that a letter gives the same result wherever it stands.
///
/// `Σ` becomes `ς` at the end of a word and `σ` elsewhere, so the same letter
/// would otherwise compare as two. Both are written as `σ`.
pub(crate) fn lowercase(word: &str) -> String {
    word.to_lowercase().replace('ς', "σ")
}
