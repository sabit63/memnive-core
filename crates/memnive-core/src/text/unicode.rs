//! UAX #29 word, sentence and grapheme boundaries, and `NFKC_Casefold`.
//!
//! Word boundaries use no dictionary. Kanji and hiragana split one character
//! at a time, and scripts such as Thai split into fragments close to grapheme
//! clusters.
//!
//! Character properties come from the pinned ICU4X data and not from `char`,
//! whose tables change with the compiler: one version of the index rules must
//! always give a text the same words.

mod casefold;

use icu_properties::props::{Alphabetic, GeneralCategory, SentenceBreak, WordBreak};
use icu_properties::{CodePointMapData, CodePointSetData};
use unicode_segmentation::UnicodeSegmentation;

/// The longest run of spaces and closing punctuation after a full stop that
/// the sentence rules see at once, in characters.
const MAX_SENTENCE_TAIL: usize = 64;

/// Returns the words of `text`, leaving out spaces, punctuation and symbols.
///
/// A word is a UAX #29 segment with a letter, a decimal digit or a
/// compatibility form of kanji or kana ([`is_compatibility_cjk`]).
/// Numeric symbols such as `½` and `①` do not make a word, and neither does a
/// combining mark, which can follow punctuation.
///
/// UAX #29 takes Hangul and the iteration marks `々` and `〻` for ordinary
/// letters and joins them to the Latin letters and digits they touch. A
/// segment is cut there, so `API를` gives `API` and `를`, and `色々API` ends
/// in `々` and `API`.
pub(crate) fn word_segments(text: &str) -> Vec<&str> {
    let is_word = |part: &str| {
        part.chars().any(|character| {
            is_letter(character) || is_compatibility_cjk(character) || is_decimal_digit(character)
        })
    };
    let mut words = Vec::new();
    for segment in text.split_word_bounds() {
        if !is_word(segment) {
            continue;
        }
        if has_one_script(segment) {
            words.push(segment);
            continue;
        }
        // Cut between grapheme clusters only, so a mark stays with its base.
        // A part is segmented again: the punctuation that joined `API.서버`
        // into one segment no longer stands between two letters.
        let mut start = 0;
        let mut previous = None;
        for (index, grapheme) in segment.grapheme_indices(true) {
            let script = grapheme.chars().next().map(Script::of);
            if previous.is_some() && previous != script {
                let part = &segment[start..index];
                words.extend(part.split_word_bounds().filter(|part| is_word(part)));
                start = index;
            }
            previous = script;
        }
        let part = &segment[start..];
        words.extend(part.split_word_bounds().filter(|part| is_word(part)));
    }
    words
}

/// Whether a character is alphabetic and can make a word on its own.
pub(super) fn is_letter(character: char) -> bool {
    CodePointSetData::new::<Alphabetic>().contains(character)
        && CodePointMapData::<WordBreak>::new().get(character) != WordBreak::Extend
}

/// Whether a character has the Unicode general category `Nd`.
pub(super) fn is_decimal_digit(character: char) -> bool {
    CodePointMapData::<GeneralCategory>::new().get(character) == GeneralCategory::DecimalNumber
}

/// Whether [`Script`] is the same for every character of a segment.
fn has_one_script(segment: &str) -> bool {
    let mut scripts = segment.chars().map(Script::of);
    let first = scripts.next();
    scripts.all(|script| Some(script) == first)
}

/// The scripts that [`word_segments`] keeps apart from what they touch.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Script {
    Hangul,
    IterationMark,
    Other,
}

impl Script {
    fn of(character: char) -> Self {
        match character {
            '々' | '〻' => Self::IterationMark,
            '\u{1100}'..='\u{11ff}' // Jamo
            | '\u{3130}'..='\u{318f}' // Compatibility jamo
            | '\u{a960}'..='\u{a97f}' // Jamo extended A
            | '\u{ac00}'..='\u{d7ff}' // Syllables and jamo extended B
            | '\u{ffa0}'..='\u{ffdc}' // Half-width jamo
            => Self::Hangul,
            _ => Self::Other,
        }
    }
}

/// Whether a symbol stands for kanji or kana, which NFKC writes out: `⽇` as
/// `日` and `㌔` as `キロ`.
pub(crate) fn is_compatibility_cjk(character: char) -> bool {
    matches!(character,
        '\u{2e80}'..='\u{2fdf}' // CJK and Kangxi radicals
        | '\u{32d0}'..='\u{32fe}' // Circled katakana
        | '\u{3300}'..='\u{3357}' // Squared katakana words
        | '\u{1f200}'..='\u{1f202}' // Squared ほか, ココ and サ
    )
}

/// Splits at word boundaries, retaining the entire text.
pub(crate) fn word_boundaries(text: &str) -> impl Iterator<Item = &str> {
    text.split_word_bounds()
}

/// Splits at sentence boundaries, retaining the entire text.
///
/// After a full stop, `unicode-segmentation` looks ahead through all the
/// spaces and closing punctuation that follow, once for each of them, which
/// takes quadratic time on a long run. Such a run is cut after
/// [`MAX_SENTENCE_TAIL`] characters and the rest starts a new segment.
pub(crate) fn sentence_segments(text: &str) -> Vec<&str> {
    let breaks = CodePointMapData::<SentenceBreak>::new();
    let mut segments = Vec::new();
    let mut start = 0;
    // The length of the run after the last full stop, while it lasts.
    let mut tail = None;
    for (index, character) in text.char_indices() {
        match breaks.get(character) {
            SentenceBreak::ATerm => tail = Some(0),
            SentenceBreak::Sp | SentenceBreak::Close => {
                if let Some(length) = &mut tail {
                    *length += 1;
                    if *length > MAX_SENTENCE_TAIL {
                        segments.extend(text[start..index].split_sentence_bounds());
                        start = index;
                        tail = None;
                    }
                }
            }
            // The sentence rules skip these.
            SentenceBreak::Extend | SentenceBreak::Format => {}
            _ => tail = None,
        }
    }
    segments.extend(text[start..].split_sentence_bounds());
    segments
}

/// Iterates over the extended grapheme clusters of `text` without collecting
/// them.
pub(crate) fn graphemes(text: &str) -> impl Iterator<Item = &str> {
    text.graphemes(true)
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
    fn word_segments_cut_hangul_and_iteration_marks_from_other_letters() {
        assert_eq!(word_segments("API를 사용"), ["API", "를", "사용"]);
        assert_eq!(word_segments("버전2"), ["버전", "2"]);
        assert_eq!(word_segments("서버_api"), ["서버", "_api"]);
        assert_eq!(word_segments("色々API"), ["色", "々", "API"]);
        assert_eq!(word_segments("人々2人"), ["人", "々", "2", "人"]);
        // A mark stays with the Hangul it follows.
        assert_eq!(word_segments("가\u{300}a"), ["가\u{300}", "a"]);
        // Punctuation between the scripts stays with neither.
        assert_eq!(word_segments("API.서버"), ["API", "서버"]);
        assert_eq!(word_segments("色々.API"), ["色", "々", "API"]);
        assert_eq!(word_segments("됩니다.다음"), ["됩니다", "다음"]);
        assert_eq!(word_segments("v1.2가"), ["v1.2", "가"]);
        // Katakana joins an underscore as Latin letters do.
        assert_eq!(word_segments("データ_ID"), ["データ_ID"]);
    }

    #[test]
    fn word_segments_keep_compatibility_kana_and_drop_lone_marks() {
        assert_eq!(word_segments("10㌔ ㋐ 🈀"), ["10", "㌔", "㋐", "🈀"]);
        assert_eq!(word_segments("\u{345} `ﾞ` ㈱"), [""; 0]);
    }

    #[test]
    fn sentences_cut_a_long_run_after_a_full_stop() {
        // Without the cut this takes minutes.
        let text = format!("A.{}tail. Next.", " ".repeat(200_000));
        let sentences = sentence_segments(&text);
        assert_eq!(sentences.concat(), text);
        assert_eq!(sentences[0].len(), 2 + MAX_SENTENCE_TAIL);
        assert_eq!(sentences.len(), 3);

        let short = format!("A.{}Next.", " ".repeat(MAX_SENTENCE_TAIL));
        assert_eq!(sentence_segments(&short).len(), 2);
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
    fn nfkc_casefold_maps_changed_characters_between_unchanged_ones() {
        for (text, expected) in [
            ("検索ﾃﾞｰﾀを検索", "検索データを検索"),
            ("記憶Ａと記憶ｂ", "記憶aと記憶b"),
            ("検索ΑΒ記憶", "検索αβ記憶"),
            ("検\u{2060}索", "検索"),
            ("設定API設定", "設定api設定"),
            // The mark maps to U+3099 and then joins the kana before it.
            ("カ\u{ff9e}イド", "ガイド"),
            ("か\u{3099}き", "がき"),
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
