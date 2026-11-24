//! The stop words and word extraction of the lexical indexes.
use std::collections::HashSet;

const STOP: &[&str] = &[
    "the", "a", "an", "and", "or", "is", "are", "to", "of", "for", "with", "i", "my", "it", "this",
    "that", "は", "が", "を", "に", "の", "で", "と", "も", "です", "ます", "た", "て", "な", "だ",
    "から", "する", "し", "たい", "こと", "その", "これ", "それ", "どう", "よう", "した", "って",
    "いて", "えて",
];

/// Extracts distinct normalized terms in encounter order, omitting stop words
/// and single hiragana characters.
///
/// # Errors
/// Returns the ICU error code if word segmentation or normalization fails.
pub(crate) fn words(text: &str) -> Result<Vec<String>, i32> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for segment in memnive_icu::word_segments(text)? {
        let word = normalize(segment)?;
        let mut chars = word.chars();
        let hiragana =
            chars.next().is_some_and(|c| ('ぁ'..='ゖ').contains(&c)) && chars.next().is_none();
        if !word.is_empty()
            && !hiragana
            && !STOP.contains(&word.as_str())
            && seen.insert(word.clone())
        {
            result.push(word);
        }
    }
    Ok(result)
}

/// Normalizes a word so that the forms a reader takes as the same compare equal.
///
/// The word is put in NFKC_Casefold form: full-width and half-width forms
/// become their ordinary forms (`ＡＢＣ` and `ﾃﾞｰﾀ` to `abc` and `データ`),
/// case is folded, and `Σ`, `σ` and `ς` all become `σ`. ICU segments every
/// width the same way, so normalizing each word gives the words of the
/// normalized text while each word stays a slice of the original.
///
/// # Errors
/// Returns the ICU error code if normalization fails.
pub(crate) fn normalize(word: &str) -> Result<String, i32> {
    memnive_icu::nfkc_casefold(word)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_width_gives_the_same_words() {
        for (text, expected) in [
            ("ＡＰＩキーを設定", ["api", "キー", "設定"].as_slice()),
            ("APIキーを設定", &["api", "キー", "設定"]),
            ("ﾃﾞｰﾀﾍﾞｰｽを検索", &["データベース", "検索"]),
            ("データベースを検索", &["データベース", "検索"]),
            ("ｉＰｈｏｎｅ１５を買った", &["iphone15", "買"]),
            ("iPhone15を買った", &["iphone15", "買"]),
            ("２０２６年１１月", &["2026", "年", "11", "月"]),
            ("ｖ１．２", &["v1.2"]),
            ("東京　大阪", &["東京", "大阪"]),
        ] {
            assert_eq!(words(text).unwrap(), expected, "{text:?}");
        }
    }

    #[test]
    fn stop_words_and_single_hiragana_are_dropped_in_any_width_or_case() {
        assert_eq!(words("ＴＨＥ The the cat").unwrap(), ["cat"]);
        assert_eq!(words("猫が好き").unwrap(), ["猫", "好き"]);
        assert!(words("").unwrap().is_empty());
    }
}
