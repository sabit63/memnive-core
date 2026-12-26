//! Japanese morphological analysis with an embedded IPADIC.
//!
//! The dictionary is Lindera's build of IPADIC reduced to what `memnive-core` reads
//! (`examples/reduce_dictionary.rs`): each word keeps its part of speech,
//! whether it is non-independent (非自立) and, where it differs from the
//! surface, its base form. Everything segmentation
//! reads is kept as it was, so texts segment as with the full dictionary.
//! Particles and auxiliary verbs are function words. Symbols are function
//! words unless their nonempty surface consists entirely of Han characters.
//! Among non-independent words, only verbs and adjectives are function words.
//! The reduced files are vendored and checked against their pinned checksums
//! at build time, so building needs no network. The segmenter runs in
//! Lindera's decompose mode, which splits long compounds such as
//! `関西国際空港` into the words a search looks for.

use lindera_segmenter::mode::{Mode, Penalty};
use lindera_segmenter::segmenter::Segmenter;
use lindera_segmenter::worker::SegmentWorker;
use std::cell::RefCell;
use std::fmt;
use std::sync::OnceLock;

mod embedded {
    lindera_dictionary::embedded_dictionary!("/lindera-ipadic", Loader);
}

/// The IPADIC field that holds the part of speech (品詞).
const PART_OF_SPEECH: usize = 0;
/// The IPADIC field that holds the first subcategory (品詞細分類1).
const SUBCATEGORY: usize = 1;
/// The IPADIC field that holds the base form (原形).
const BASE_FORM: usize = 6;

/// Whether an IPADIC word only serves the words around it. Particles (助詞)
/// and auxiliary verbs (助動詞) are function words. Symbols (記号) are function
/// words unless their nonempty surface consists entirely of Han characters.
/// Of non-independent words (非自立), only verbs and adjectives are function
/// words, such as `いる` in `走っている` and `くださる` in `確認してください`.
/// `いる` in `家にいる` stands on its own.
fn function_word(part_of_speech: &str, subcategory: &str, surface: &str) -> bool {
    if matches!(part_of_speech, "助詞" | "助動詞") {
        return true;
    }
    if part_of_speech == "記号" {
        return !is_han_word(surface);
    }
    matches!(part_of_speech, "動詞" | "形容詞") && subcategory == "非自立"
}

/// Whether `surface` is nonempty and every character is in a Han block.
fn is_han_word(surface: &str) -> bool {
    !surface.is_empty()
        && surface.chars().all(|character| {
            matches!(
                character as u32,
                0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x3FFFF
            )
        })
}

/// One morpheme of an analyzed text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Morpheme {
    /// The byte offset where the morpheme starts in the analyzed text.
    pub start: usize,
    /// The byte offset where the morpheme ends in the analyzed text.
    pub end: usize,
    /// Whether the word only serves the words around it: a particle, an
    /// auxiliary verb, a symbol unless its nonempty surface consists entirely
    /// of Han characters, or a non-independent verb or adjective.
    pub function_word: bool,
    /// The base form of an inflected word, such as `食べる` for `食べ`, or
    /// `None` when the word is its own base form or the dictionary does not
    /// know it.
    pub base_form: Option<String>,
}

/// Why the dictionary could not be loaded or a text could not be analyzed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

fn segmenter() -> Result<&'static Segmenter, Error> {
    static SEGMENTER: OnceLock<Result<Segmenter, Error>> = OnceLock::new();
    SEGMENTER
        .get_or_init(|| {
            let dictionary = embedded::load().map_err(|error| Error(error.to_string()))?;
            Ok(Segmenter::new(
                Mode::Decompose(Penalty::default()),
                dictionary,
                None,
            ))
        })
        .as_ref()
        .map_err(Clone::clone)
}

thread_local! {
    /// Each thread reuses one lattice and its buffers across texts.
    static WORKER: RefCell<Result<SegmentWorker, Error>> =
        RefCell::new(segmenter().map(Segmenter::new_worker));
}

/// Splits `text` into morphemes, in order, skipping whitespace.
///
/// # Errors
/// Returns an [`Error`] if the embedded dictionary cannot be loaded or Lindera
/// fails to analyze the text.
pub fn morphemes(text: &str) -> Result<Vec<Morpheme>, Error> {
    WORKER.with(|worker| {
        let mut worker = worker.borrow_mut();
        let worker = worker.as_mut().map_err(|error| error.clone())?;
        let mut tokens = worker
            .segment(text)
            .map_err(|error| Error(error.to_string()))?;
        Ok(tokens
            .iter_mut()
            .map(|token| {
                let (start, end) = (token.byte_start, token.byte_end);
                // Reading the fields in order allocates nothing for the ones
                // in between.
                let mut details = token.details_iter();
                let part_of_speech = details.next().unwrap_or("*");
                let subcategory = details.nth(SUBCATEGORY - PART_OF_SPEECH - 1).unwrap_or("*");
                let function_word = function_word(part_of_speech, subcategory, &text[start..end]);
                let base_form = details
                    .nth(BASE_FORM - SUBCATEGORY - 1)
                    .filter(|form| *form != "*")
                    .map(str::to_owned);
                Morpheme {
                    start,
                    end,
                    function_word,
                    base_form,
                }
            })
            .collect())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn analyzed(text: &str) -> Vec<(&str, bool, Option<String>)> {
        morphemes(text)
            .unwrap()
            .into_iter()
            .map(|m| (&text[m.start..m.end], m.function_word, m.base_form))
            .collect()
    }

    fn surfaces(text: &str) -> Vec<&str> {
        analyzed(text)
            .into_iter()
            .map(|(surface, _, _)| surface)
            .collect()
    }

    fn word<'a>(
        surface: &'a str,
        function_word: bool,
        base: Option<&str>,
    ) -> (&'a str, bool, Option<String>) {
        (surface, function_word, base.map(str::to_owned))
    }

    #[test]
    fn compounds_split_and_inflections_carry_their_base_form() {
        assert_eq!(
            analyzed("東京タワーに行った"),
            [
                word("東京", false, None),
                word("タワー", false, None),
                word("に", true, None),
                word("行っ", false, Some("行く")),
                word("た", true, None),
            ]
        );
        assert_eq!(
            analyzed("食べました"),
            [
                word("食べ", false, Some("食べる")),
                word("まし", true, Some("ます")),
                word("た", true, None),
            ]
        );
        assert_eq!(surfaces("関西国際空港"), ["関西", "国際", "空港"]);
    }

    #[test]
    fn only_non_independent_verbs_and_adjectives_are_function_words() {
        assert_eq!(
            analyzed("走っている"),
            [
                word("走っ", false, Some("走る")),
                word("て", true, None),
                word("いる", true, None),
            ]
        );
        assert_eq!(
            analyzed("家にいる"),
            [
                word("家", false, None),
                word("に", true, None),
                word("いる", false, None),
            ]
        );
        assert_eq!(
            analyzed("会議の日"),
            [
                word("会議", false, None),
                word("の", true, None),
                word("日", false, None),
            ]
        );
        assert!(
            analyzed("𠮷野家")
                .iter()
                .any(|(surface, function_word, _)| *surface == "𠮷" && !function_word)
        );
    }

    #[test]
    fn unknown_words_keep_their_surface_and_offsets() {
        let text = "メムニブの設計";
        let first = &morphemes(text).unwrap()[0];
        assert_eq!(&text[first.start..first.end], "メムニブ");
        assert_eq!(
            (first.function_word, first.base_form.as_deref()),
            (false, None)
        );
        assert!(morphemes("").unwrap().is_empty());
        assert_eq!(surfaces("東京 大阪"), ["東京", "大阪"]);
    }
}
