//! The stop words and word extraction of the lexical indexes.
//!
//! Unicode word boundaries split kanji and hiragana one character at a time
//! and keep consecutive katakana together. Adjacent segments of Japanese
//! script form a run that IPADIC analyzes. It splits compounds such as
//! `東京タワー` and gives inflected words their base form (`食べる` for
//! `食べた`). Particles, auxiliary verbs, symbols unless their nonempty
//! surfaces consist entirely of Han characters, and non-independent verbs
//! and adjectives (`いる` in `走っている`) are left out. The stop word `こと`
//! is also omitted. Segments outside Japanese runs are normalized individually.
//! Text in kanji alone, such as Chinese, is analyzed as Japanese too.
//!
//! Spaces and punctuation end a run, so a run never crosses the end of a
//! passage and a passage gives the words it gives inside the whole text.

use super::unicode;
use crate::error::{Error, Result};
use std::collections::HashSet;

/// Keys that never become terms. Japanese function words are left out by the
/// morphological analysis and single hiragana characters by [`is_term`], so
/// only the Japanese words that still come out of the analysis are listed,
/// as the keys they come out as. `こと` is a non-independent noun, which the
/// analysis keeps.
const STOP: &[&str] = &[
    "the", "a", "an", "and", "or", "is", "are", "to", "of", "for", "with", "i", "my", "it", "this",
    "that", "する", "こと", "たい", "その", "これ", "それ", "どう", "よう", "えて",
];

/// One word of a text as the lexical rules see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Token<'a> {
    /// Where the word stands, as a slice of the text.
    pub text: &'a str,
    /// The normalized form the word is indexed and matched under.
    pub key: String,
}

/// Extracts distinct normalized terms in encounter order, omitting stop words
/// and single hiragana characters.
///
/// # Errors
/// Returns [`Error::Analysis`] if the morphological analysis fails.
pub(crate) fn words(text: &str) -> Result<Vec<String>> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for token in tokens(text)? {
        if is_term(&token.key) && seen.insert(token.key.clone()) {
            result.push(token.key);
        }
    }
    Ok(result)
}

/// Whether a key can be a term: not empty, not a stop word and not a single
/// hiragana character.
fn is_term(key: &str) -> bool {
    let mut chars = key.chars();
    let hiragana =
        chars.next().is_some_and(|c| ('ぁ'..='ゖ').contains(&c)) && chars.next().is_none();
    !key.is_empty() && !hiragana && !STOP.contains(&key)
}

/// Every word of `text` in order, as slices of the text with their keys.
///
/// Stop words and single hiragana characters are still here; [`words`]
/// leaves them out.
///
/// # Errors
/// Returns [`Error::Analysis`] if the morphological analysis fails.
pub(crate) fn tokens(text: &str) -> Result<Vec<Token<'_>>> {
    let segments = unicode::word_segments(text);
    let mut tokens = Vec::with_capacity(segments.len());
    let mut index = 0;
    while index < segments.len() {
        let segment = segments[index];
        index += 1;
        if !is_japanese(segment) {
            tokens.push(Token {
                text: segment,
                key: normalize(segment),
            });
            continue;
        }
        let start = offset(text, segment);
        let mut end = start + segment.len();
        while let Some(next) = segments.get(index).copied()
            && is_japanese(next)
            && offset(text, next) == end
        {
            end += next.len();
            index += 1;
        }
        japanese_tokens(&text[start..end], &mut tokens)?;
    }
    Ok(tokens)
}

/// Appends the tokens of a run of Japanese script.
fn japanese_tokens<'a>(run: &'a str, tokens: &mut Vec<Token<'a>>) -> Result<()> {
    let normalized = NormalizedRun::new(run);
    let morphemes = memnive_ipadic::morphemes(&normalized.text)
        .map_err(|error| Error::Analysis(error.to_string()))?;
    for morpheme in morphemes {
        if morpheme.function_word {
            continue;
        }
        let surface = &normalized.text[morpheme.start..morpheme.end];
        // The surface is part of normalized text; a base form comes from the
        // dictionary and is normalized like any other word.
        let key = match morpheme.base_form {
            Some(base) if base != surface => normalize(&base),
            _ => surface.to_owned(),
        };
        let (start, end) = normalized.original(morpheme.start, morpheme.end);
        tokens.push(Token {
            text: &run[start..end],
            key,
        });
    }
    Ok(())
}

/// A run in NFKC_Casefold form, so that IPADIC also knows half-width kana
/// (`ﾃﾞｰﾀ` as `データ`), with the way back to the original offsets.
struct NormalizedRun {
    text: String,
    /// For each grapheme, where it starts in `text` and in the run, then the
    /// two ends. Empty when normalizing changed nothing.
    bounds: Vec<(usize, usize)>,
}

impl NormalizedRun {
    fn new(run: &str) -> Self {
        let text = normalize(run);
        if text == run {
            return Self {
                text,
                bounds: Vec::new(),
            };
        }
        // Normalizing one grapheme at a time keeps every boundary in place.
        // In Japanese script a composition such as `ﾃ` with `ﾞ` stays
        // inside one grapheme.
        let mut text = String::with_capacity(run.len());
        let mut bounds = Vec::new();
        for grapheme in unicode::grapheme_segments(run) {
            bounds.push((text.len(), offset(run, grapheme)));
            text.push_str(&normalize(grapheme));
        }
        bounds.push((text.len(), run.len()));
        Self { text, bounds }
    }

    /// The byte range in the run of the graphemes that a range of `text`
    /// touches.
    fn original(&self, start: usize, end: usize) -> (usize, usize) {
        if self.bounds.is_empty() {
            return (start, end);
        }
        let first = self
            .bounds
            .partition_point(|&(normalized, _)| normalized <= start)
            - 1;
        let last = self
            .bounds
            .partition_point(|&(normalized, _)| normalized < end);
        (self.bounds[first].1, self.bounds[last].1)
    }
}

/// Whether a segment consists entirely of kana, kanji, their compatibility
/// forms and the marks written with them.
fn is_japanese(word: &str) -> bool {
    word.chars().all(|c| {
        unicode::is_compatibility_cjk(c)
            || matches!(c,
                '\u{3005}'..='\u{3007}' // 々 〆 〇
                | '\u{303b}' // 〻
                | '\u{3031}'..='\u{3035}' // Vertical kana repeat marks
                | '\u{3041}'..='\u{309f}' // Hiragana
                | '\u{30a0}'..='\u{30ff}' // Katakana
                | '\u{31f0}'..='\u{31ff}' // Katakana phonetic extensions
                | '\u{3400}'..='\u{4dbf}' // CJK unified ideographs extension A
                | '\u{4e00}'..='\u{9fff}' // CJK unified ideographs
                | '\u{f900}'..='\u{faff}' // CJK compatibility ideographs
                | '\u{fe00}'..='\u{fe0f}' // Variation selectors
                | '\u{ff66}'..='\u{ff9f}' // Half-width katakana
                | '\u{20000}'..='\u{3ffff}' // Supplementary and tertiary ideographs
                | '\u{e0100}'..='\u{e01ef}' // Ideographic variation selectors
            )
    })
}

/// The byte offset of `part`, a slice of `text`, within it.
fn offset(text: &str, part: &str) -> usize {
    part.as_ptr() as usize - text.as_ptr() as usize
}

/// Normalizes a word so that the forms a reader takes as the same compare equal.
///
/// The word is put in NFKC_Casefold form: full-width and half-width forms
/// become their ordinary forms (`ＡＢＣ` and `ﾃﾞｰﾀ` to `abc` and `データ`),
/// case is folded, and `Σ`, `σ` and `ς` all become `σ`. Tokens keep their
/// slices of the original text alongside the normalized keys.
pub(crate) fn normalize(word: &str) -> String {
    unicode::nfkc_casefold(word)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kangxi_radicals_join_japanese_runs() {
        assert_eq!(words("⽇本").unwrap(), ["日本"]);
    }

    #[test]
    fn numeric_symbols_do_not_become_terms() {
        assert_eq!(words("½ ① 3rd").unwrap(), ["3rd"]);
    }

    #[test]
    fn compatibility_kana_is_analyzed_as_kana() {
        assert_eq!(words("10㌔走った").unwrap(), ["10", "キロ", "走る"]);
        assert_eq!(words("㌔").unwrap(), words("キロ").unwrap());
        assert_eq!(words("🈀").unwrap(), ["ほか"]);
    }

    #[test]
    fn japanese_and_hangul_leave_the_latin_words_they_touch() {
        assert_eq!(words("色々API").unwrap(), ["色々", "api"]);
        assert_eq!(words("API를 사용").unwrap(), ["api", "를", "사용"]);
        assert_eq!(words("버전2").unwrap(), ["버전", "2"]);
    }

    #[test]
    fn every_width_gives_the_same_words() {
        for (text, expected) in [
            ("ＡＰＩキーを設定", ["api", "キー", "設定"].as_slice()),
            ("APIキーを設定", &["api", "キー", "設定"]),
            ("ﾃﾞｰﾀﾍﾞｰｽを検索", &["データベース", "検索"]),
            ("データベースを検索", &["データベース", "検索"]),
            ("ｉＰｈｏｎｅ１５を買った", &["iphone15", "買う"]),
            ("iPhone15を買った", &["iphone15", "買う"]),
            ("２０２６年１１月", &["2026", "年", "11", "月"]),
            ("ｖ１．２", &["v1.2"]),
            ("東京　大阪", &["東京", "大阪"]),
        ] {
            assert_eq!(words(text).unwrap(), expected, "{text:?}");
        }
    }

    #[test]
    fn japanese_compounds_split_and_inflections_meet_at_their_base_form() {
        for (text, expected) in [
            ("東京タワーに行った", ["東京", "タワー", "行く"].as_slice()),
            ("食べた", &["食べる"]),
            ("食べました", &["食べる"]),
            ("食べない", &["食べる"]),
            ("食べる", &["食べる"]),
            ("スシを食べた", &["スシ", "食べる"]),
            ("全文検索エンジン", &["全文", "検索", "エンジン"]),
            ("関西国際空港", &["関西", "国際", "空港"]),
            (
                "明日の打ち合わせは15時から",
                &["明日", "打ち合わせ", "15", "時"],
            ),
            ("会議の日", &["会議", "日"]),
            ("部屋の中", &["部屋", "中"]),
            (
                "𠮷野家で牛丼を食べた",
                &["𠮷", "野家", "牛", "丼", "食べる"],
            ),
            ("𠮟る", &["𠮟"]),
            ("Rustで書く", &["rust", "書く"]),
            ("走っている", &["走る"]),
            ("確認してください", &["確認"]),
            ("食べてほしい", &["食べる"]),
            ("読みやすい", &["読む"]),
            ("使うことができる", &["使う", "できる"]),
            ("家にいる", &["家", "いる"]),
            ("The quick brown fox", &["quick", "brown", "fox"]),
        ] {
            assert_eq!(words(text).unwrap(), expected, "{text:?}");
        }
    }

    #[test]
    fn japanese_tokens_are_slices_of_the_original_text() {
        let pairs = |text| -> Vec<(&str, String)> {
            tokens(text)
                .unwrap()
                .into_iter()
                .map(|token| (token.text, token.key))
                .collect()
        };
        assert_eq!(
            pairs("ﾃﾞｰﾀﾍﾞｰｽを検索"),
            [
                ("ﾃﾞｰﾀﾍﾞｰｽ", "データベース".to_owned()),
                ("検索", "検索".to_owned())
            ]
        );
        assert_eq!(
            pairs("ＡＰＩキーを設定した"),
            [
                ("ＡＰＩ", "api".to_owned()),
                ("キー", "キー".to_owned()),
                ("設定", "設定".to_owned()),
                ("し", "する".to_owned())
            ]
        );
    }

    #[test]
    fn a_passage_gives_the_words_it_gives_inside_the_whole_text() {
        let passages = [
            "東京タワーに行った。",
            "\n明日は京都で食べます。",
            "Then home.",
        ];
        let mut expected = Vec::new();
        for passage in passages {
            for word in words(passage).unwrap() {
                if !expected.contains(&word) {
                    expected.push(word);
                }
            }
        }
        assert_eq!(words(&passages.concat()).unwrap(), expected);
    }

    #[test]
    fn stop_words_and_single_hiragana_are_dropped_in_any_width_or_case() {
        assert_eq!(words("ＴＨＥ The the cat").unwrap(), ["cat"]);
        assert_eq!(words("猫が好き").unwrap(), ["猫", "好き"]);
        assert!(words("").unwrap().is_empty());
    }
}
