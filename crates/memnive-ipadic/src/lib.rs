//! Japanese morphological analysis with an embedded IPADIC.
//!
//! The dictionary is Lindera's build of IPADIC reduced to what memnive reads
//! (`examples/reduce_dictionary.rs`): each word keeps its part of speech and,
//! where it differs from the surface, its base form. Everything segmentation
//! reads is kept as it was, so texts segment as with the full dictionary.
//! The reduced files are vendored and checked against their pinned checksums
//! like the ICU data, so building needs no network. The segmenter runs in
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
/// The IPADIC field that holds the base form (原形).
const BASE_FORM: usize = 6;

/// One morpheme of an analyzed text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Morpheme {
    /// The byte offset where the morpheme starts in the analyzed text.
    pub start: usize,
    /// The byte offset where the morpheme ends in the analyzed text.
    pub end: usize,
    /// The part of speech, such as `名詞`, `動詞` or `助詞`.
    pub part_of_speech: String,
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
                let part_of_speech = details.next().unwrap_or("*").to_owned();
                let base_form = details
                    .nth(BASE_FORM - PART_OF_SPEECH - 1)
                    .filter(|form| *form != "*")
                    .map(str::to_owned);
                Morpheme {
                    start,
                    end,
                    part_of_speech,
                    base_form,
                }
            })
            .collect())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn analyzed(text: &str) -> Vec<(&str, String, Option<String>)> {
        morphemes(text)
            .unwrap()
            .into_iter()
            .map(|m| (&text[m.start..m.end], m.part_of_speech, m.base_form))
            .collect()
    }

    fn surfaces(text: &str) -> Vec<&str> {
        analyzed(text)
            .into_iter()
            .map(|(surface, _, _)| surface)
            .collect()
    }

    #[test]
    fn compounds_split_and_inflections_carry_their_base_form() {
        let word = |surface, part: &str, base: Option<&str>| {
            (surface, part.to_owned(), base.map(str::to_owned))
        };
        assert_eq!(
            analyzed("東京タワーに行った"),
            [
                word("東京", "名詞", None),
                word("タワー", "名詞", None),
                word("に", "助詞", None),
                word("行っ", "動詞", Some("行く")),
                word("た", "助動詞", None),
            ]
        );
        assert_eq!(
            analyzed("食べました"),
            [
                word("食べ", "動詞", Some("食べる")),
                word("まし", "助動詞", Some("ます")),
                word("た", "助動詞", None),
            ]
        );
        assert_eq!(surfaces("関西国際空港"), ["関西", "国際", "空港"]);
    }

    #[test]
    fn unknown_words_keep_their_surface_and_offsets() {
        let text = "メムニブの設計";
        let first = &morphemes(text).unwrap()[0];
        assert_eq!(&text[first.start..first.end], "メムニブ");
        assert_eq!(first.base_form, None);
        assert!(morphemes("").unwrap().is_empty());
        assert_eq!(surfaces("東京 大阪"), ["東京", "大阪"]);
    }
}
