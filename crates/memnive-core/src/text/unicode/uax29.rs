use icu_properties::{CodePointMapData, props::GeneralCategory};
use unicode_segmentation::UnicodeSegmentation;

pub(super) fn word_segments(text: &str) -> Vec<&str> {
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

pub(super) fn word_boundaries(text: &str) -> Vec<&str> {
    text.split_word_bound_indices()
        .map(|(_, part)| part)
        .collect()
}

pub(super) fn sentence_segments(text: &str) -> Vec<&str> {
    text.split_sentence_bound_indices()
        .map(|(_, part)| part)
        .collect()
}

pub(super) fn grapheme_segments(text: &str) -> Vec<&str> {
    text.grapheme_indices(true).map(|(_, part)| part).collect()
}
