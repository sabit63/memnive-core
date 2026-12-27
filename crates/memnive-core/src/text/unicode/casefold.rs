use icu_casemap::CaseMapper;
use icu_normalizer::ComposingNormalizer;
use icu_properties::{CodePointSetData, props::DefaultIgnorableCodePoint};
use std::borrow::Cow;

/// Returns the `NFKC_Casefold` form of `text` (Unicode's `toNFKC_Casefold`).
///
/// ICU4X exposes the constituent operations but no `NFKC_Casefold` mapping.
/// The form is defined one character at a time: each character is replaced
/// by its `NFKC_CF` mapping and the result is put in NFC. Mapping the whole
/// text at once would reorder combining marks before a mapping turns one of
/// them into a letter (U+0345 becomes `ι`).
pub(super) fn nfkc_casefold(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    let mut mapped = String::with_capacity(text.len());
    let mut start = 0;
    for run in text
        .as_bytes()
        .chunk_by(|left, right| left.is_ascii() == right.is_ascii())
    {
        let end = start + run.len();
        if run[0].is_ascii() {
            mapped.push_str(&text[start..end]);
            let ascii = mapped.len() - run.len();
            mapped[ascii..].make_ascii_lowercase();
        } else {
            push_nfkc_cf(&text[start..end], &mut mapped);
        }
        start = end;
    }
    if let Cow::Owned(composed) = ComposingNormalizer::new_nfc().normalize(&mapped) {
        return composed;
    }
    mapped
}

/// Appends the `NFKC_CF` mapping of every character of `run`.
///
/// ICU4X does far less work on a whole string than on its characters one at
/// a time, so a stretch that maps to itself is recognized as a whole. A
/// character of text in NFKC is in NFKC by itself, and case folding and
/// default ignorable code points are per character, so a stretch that none of
/// the three changes is the mapping of each of its characters.
fn push_nfkc_cf(mut run: &str, mapped: &mut String) {
    let nfkc = ComposingNormalizer::new_nfkc();
    let case_mapper = CaseMapper::new();
    let ignorables = CodePointSetData::new::<DefaultIgnorableCodePoint>();
    let mut buffer = [0; 4];
    while !run.is_empty() {
        let (in_nfkc, rest) = nfkc.split_normalized(run);
        if case_mapper.fold_string(in_nfkc) == in_nfkc
            && !in_nfkc.chars().any(|c| ignorables.contains(c))
        {
            mapped.push_str(in_nfkc);
        } else {
            for character in in_nfkc.chars() {
                mapped.push_str(&nfkc_cf(character.encode_utf8(&mut buffer)));
            }
        }
        // The character that ended the stretch, if any, is mapped by itself.
        let mut characters = rest.chars();
        if let Some(character) = characters.next() {
            mapped.push_str(&nfkc_cf(character.encode_utf8(&mut buffer)));
        }
        run = characters.as_str();
    }
}

/// The `NFKC_CF` mapping of one character: compatibility normalization and case
/// folding without default ignorable code points, repeated until nothing
/// changes, since each step can expose work for the other.
fn nfkc_cf(character: &str) -> String {
    let nfkc = ComposingNormalizer::new_nfkc();
    let case_mapper = CaseMapper::new();
    let ignorables = CodePointSetData::new::<DefaultIgnorableCodePoint>();
    let mut current = character.to_owned();
    loop {
        let mut next = case_mapper
            .fold_string(&nfkc.normalize(&current))
            .into_owned();
        next.retain(|character| !ignorables.contains(character));
        let next = nfkc.normalize(&next).into_owned();
        if next == current {
            return current;
        }
        current = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The definition, one character at a time.
    fn by_character(text: &str) -> String {
        let mut buffer = [0; 4];
        let mapped: String = text
            .chars()
            .map(|character| nfkc_cf(character.encode_utf8(&mut buffer)))
            .collect();
        ComposingNormalizer::new_nfc()
            .normalize(&mapped)
            .into_owned()
    }

    #[test]
    fn stretches_map_as_their_characters_do() {
        // Characters that normalization, case folding or removal change,
        // marks that join their neighbors, and ones that stay as they are.
        let alphabet: Vec<char> = "aZ9 .検索記憶かがハバﾃﾞｰﾀﾍﾟＡｂ１　。\u{301}\u{345}\u{3099}\u{309a}\u{ad}\u{2060}\u{200d}\u{fe0f}\u{e0100}αΑᾳΣςßİǅ\u{212b}㍿①ﬁ\u{1100}\u{1161}\u{11a8}가\u{1f600}éÉ\u{300}Жж々ヶ\u{ff9e}\u{ff9f}"
            .chars()
            .collect();
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..20_000 {
            let length = next() % 12;
            let text: String = (0..length)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect();
            assert_eq!(nfkc_casefold(&text), by_character(&text), "{text:?}");
        }
    }
}
