use icu_segmenter::options::WordBreakInvariantOptions;
use icu_segmenter::{
    GraphemeClusterSegmenter, GraphemeClusterSegmenterBorrowed, SentenceSegmenter,
    SentenceSegmenterBorrowed, WordSegmenter, WordSegmenterBorrowed,
};
use std::sync::OnceLock;

static AUTO: OnceLock<WordSegmenterBorrowed<'static>> = OnceLock::new();
static DICTIONARY: OnceLock<WordSegmenterBorrowed<'static>> = OnceLock::new();
static SENTENCES: OnceLock<SentenceSegmenterBorrowed<'static>> = OnceLock::new();
static GRAPHEMES: GraphemeClusterSegmenterBorrowed<'static> = GraphemeClusterSegmenter::new();

pub(super) fn auto() -> WordSegmenterBorrowed<'static> {
    *AUTO.get_or_init(|| WordSegmenter::new_auto(WordBreakInvariantOptions::default()))
}

pub(super) fn dictionary() -> WordSegmenterBorrowed<'static> {
    *DICTIONARY.get_or_init(|| WordSegmenter::new_dictionary(WordBreakInvariantOptions::default()))
}

pub(super) fn word_segments<'text>(
    text: &'text str,
    segmenter: WordSegmenterBorrowed<'_>,
) -> Vec<&'text str> {
    let mut start = 0;
    let mut words = Vec::new();
    for (end, kind) in segmenter.segment_str(text).iter_with_word_type().skip(1) {
        if kind.is_word_like() {
            words.push(&text[start..end]);
        }
        start = end;
    }
    words
}

/// The word boundaries, keeping the parts that contain a letter or a number.
/// ICU4X's word type leaves out a word that ends in a combining mark.
pub(super) fn alphanumeric_segments<'text>(
    text: &'text str,
    segmenter: WordSegmenterBorrowed<'_>,
) -> Vec<&'text str> {
    slices(text, segmenter.segment_str(text))
        .into_iter()
        .filter(|part| part.chars().any(char::is_alphanumeric))
        .collect()
}

pub(super) fn word_boundaries<'text>(
    text: &'text str,
    segmenter: WordSegmenterBorrowed<'_>,
) -> Vec<&'text str> {
    slices(text, segmenter.segment_str(text))
}

pub(super) fn sentence_segments(text: &str) -> Vec<&str> {
    let segmenter = SENTENCES.get_or_init(|| SentenceSegmenter::new(Default::default()));
    slices(text, segmenter.segment_str(text))
}

pub(super) fn grapheme_segments(text: &str) -> Vec<&str> {
    slices(text, GRAPHEMES.segment_str(text))
}

fn slices(text: &str, boundaries: impl Iterator<Item = usize>) -> Vec<&str> {
    let mut start = 0;
    // ICU4X includes the initial boundary at zero.
    boundaries
        .skip(1)
        .map(|end| {
            let part = &text[start..end];
            start = end;
            part
        })
        .collect()
}
