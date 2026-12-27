//! Detects input-local `mN` and `cN` handles in generated prose.

use std::collections::HashSet;

/// The handle-shaped words that the whole request's source text contains.
pub(super) struct SourceHandles<'a>(HashSet<&'a str>);

impl<'a> SourceHandles<'a> {
    pub(super) fn new(source: impl IntoIterator<Item = &'a str>) -> Self {
        Self(source.into_iter().flat_map(handles).collect())
    }

    /// Whether a generated field has a handle-shaped word the source text lacks.
    pub(super) fn lacks_any<'b>(&self, fields: impl IntoIterator<Item = &'b str>) -> bool {
        fields
            .into_iter()
            .flat_map(handles)
            .any(|handle| !self.0.contains(handle))
    }
}

fn handles(text: &str) -> impl Iterator<Item = &str> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if matches!(bytes[index], b'm' | b'c') && (index == 0 || !word_byte(bytes[index - 1])) {
            let mut end = index + 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > index + 1 && (end == bytes.len() || !word_byte(bytes[end])) {
                found.push(&text[index..end]);
                index = end;
                continue;
            }
        }
        index += 1;
    }
    found.into_iter()
}

fn word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

#[cfg(test)]
mod tests {
    use super::SourceHandles;

    #[test]
    fn detects_only_ascii_bounded_handles_and_compares_the_full_source() {
        let none = SourceHandles::new(["source"]);
        assert!(none.lacks_any(["案は m2の方"]));
        assert!(!none.lacks_any(["item12 m2x am2 M2"]));
        assert!(none.lacks_any(["c6 が採用"]));
        let source = SourceHandles::new(["装置 m123", "機種は c6。"]);
        assert!(!source.lacks_any(["採用は m123", "c6 へ切り替える"]));
        assert!(source.lacks_any(["採用は m123", "m12 の案"]));
    }
}
