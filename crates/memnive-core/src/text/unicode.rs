//! UAX #29 word, sentence and grapheme boundaries, and NFKC_Casefold.
//!
//! Word boundaries use no dictionary. Kanji and hiragana split one character
//! at a time, and scripts such as Thai split into fragments close to grapheme
//! clusters.

mod casefold;

use icu_properties::{CodePointMapData, props::GeneralCategory};
use unicode_segmentation::UnicodeSegmentation;

/// Returns segments containing an alphabetic character, a CJK radical or
/// a decimal digit. Numeric symbols such as `½` and `①` do not count as words.
/// Radicals such as `⽇` count because NFKC maps them to Han ideographs.
pub(crate) fn word_segments(text: &str) -> Vec<&str> {
    let categories = CodePointMapData::<GeneralCategory>::new();
    text.split_word_bound_indices()
        .map(|(_, part)| part)
        .filter(|part| {
            part.chars().any(|character| {
                character.is_alphabetic()
                    || matches!(character, '\u{2e80}'..='\u{2fdf}')
                    || categories.get(character) == GeneralCategory::DecimalNumber
            })
        })
        .collect()
}

/// Splits at word boundaries, retaining the entire text.
pub(crate) fn word_boundaries(text: &str) -> Vec<&str> {
    text.split_word_bound_indices()
        .map(|(_, part)| part)
        .collect()
}

/// Splits at sentence boundaries, retaining the entire text.
pub(crate) fn sentence_segments(text: &str) -> Vec<&str> {
    text.split_sentence_bound_indices()
        .map(|(_, part)| part)
        .collect()
}

/// Splits into extended grapheme clusters, retaining the entire text.
pub(crate) fn grapheme_segments(text: &str) -> Vec<&str> {
    text.grapheme_indices(true).map(|(_, part)| part).collect()
}

/// Returns the compatibility-normalized, case-folded form of the text.
pub(crate) fn nfkc_casefold(text: &str) -> String {
    casefold::nfkc_casefold(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_segments_keep_letters_decimal_digits_and_radicals() {
        assert_eq!(word_segments("3rd ½ Ⅳ ① x_y _ 🙂"), ["3rd", "Ⅳ", "x_y"]);
        assert_eq!(word_segments("⽇本"), ["⽇", "本"]);
        assert_eq!(word_segments("cafe\u{301}"), ["cafe\u{301}"]);
    }

    #[test]
    fn sentences_keep_punctuation_whitespace_and_utf8() {
        let text = "「本番は30日です。」 検証は7日です。\nA is 3.14. B is 2.";
        let sentences = sentence_segments(text);
        assert_eq!(sentences.concat(), text);
        assert_eq!(
            sentences,
            [
                "「本番は30日です。」 ",
                "検証は7日です。\n",
                "A is 3.14. ",
                "B is 2."
            ]
        );
    }

    #[test]
    fn nfkc_casefold_unifies_widths_and_case() {
        for (text, expected) in [
            ("", ""),
            ("ＡＢＣ１２３", "abc123"),
            ("ﾃﾞｰﾀﾍﾞｰｽ", "データベース"),
            ("ｶﾞｲﾄﾞ", "ガイド"),
            ("Ｒｕｓｔ", "rust"),
            ("東京　大阪", "東京 大阪"),
            ("ΟΔΟΣ ς", "οδοσ σ"),
            ("Straße", "strasse"),
            ("①㈱", "1(株)"),
            ("ﬁle", "file"),
            ("a\u{200d}b", "ab"),
            ("データ", "データ"),
            ("\u{fdfa}", "صلى الله عليه وسلم"),
            ("ΣσςＡＢＣﾃﾞｰﾀ", "σσσabcデータ"),
        ] {
            assert_eq!(nfkc_casefold(text), expected, "{text:?}");
        }
    }

    #[test]
    fn nfkc_casefold_applies_each_mapping_before_nfc() {
        // Mapping each character first turns U+0345 into iota, then NFC
        // composes the acute accent with that iota.
        assert_eq!(nfkc_casefold("\u{3b1}\u{345}\u{301}"), "αί");
    }

    #[test]
    fn nfkc_casefold_removes_soft_hyphens() {
        assert_eq!(nfkc_casefold("a\u{ad}b"), "ab");
    }
}
