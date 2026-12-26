use icu_casemap::CaseMapper;
use icu_normalizer::ComposingNormalizer;
use icu_properties::{CodePointSetData, props::DefaultIgnorableCodePoint};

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
    let mut buffer = [0; 4];
    for character in text.chars() {
        if character.is_ascii() {
            mapped.push(character.to_ascii_lowercase());
        } else {
            mapped.push_str(&nfkc_cf(character.encode_utf8(&mut buffer)));
        }
    }
    ComposingNormalizer::new_nfc()
        .normalize(&mapped)
        .into_owned()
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
