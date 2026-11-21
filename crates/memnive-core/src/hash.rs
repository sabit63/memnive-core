//! SHA-256 over a sequence of fields whose boundaries cannot be confused.

use sha2::{Digest, Sha256};

/// Hashes fields so that a missing field, an empty field and a shifted
/// boundary all give different digests.
///
/// Each field is written as a presence byte, then (when present) its length
/// as eight little-endian bytes, then its bytes.
pub(crate) struct FieldHasher(Sha256);

impl FieldHasher {
    /// Starts a digest in its own domain, so digests of different kinds of
    /// records never collide.
    pub(crate) fn new(domain: &str) -> Self {
        let mut hasher = Self(Sha256::new());
        hasher.bytes(domain.as_bytes());
        hasher
    }

    /// Appends a field that is always present.
    pub(crate) fn bytes(&mut self, value: &[u8]) -> &mut Self {
        self.0.update([1]);
        self.0.update((value.len() as u64).to_le_bytes());
        self.0.update(value);
        self
    }

    /// Appends a field that may be absent.
    pub(crate) fn optional(&mut self, value: Option<&[u8]>) -> &mut Self {
        if let Some(value) = value {
            return self.bytes(value);
        }
        self.0.update([0]);
        self
    }

    /// Appends a text field.
    pub(crate) fn text(&mut self, value: &str) -> &mut Self {
        self.bytes(value.as_bytes())
    }

    /// Appends an integer field.
    pub(crate) fn int(&mut self, value: i64) -> &mut Self {
        self.bytes(&value.to_le_bytes())
    }

    /// Appends an integer field that may be absent.
    pub(crate) fn optional_int(&mut self, value: Option<i64>) -> &mut Self {
        self.optional(
            value
                .map(i64::to_le_bytes)
                .as_ref()
                .map(<[u8; 8]>::as_slice),
        )
    }

    /// The digest of everything appended.
    pub(crate) fn finish(&mut self) -> [u8; 32] {
        std::mem::take(&mut self.0).finalize().into()
    }
}

/// The SHA-256 of one byte string.
pub(crate) fn sha256(value: &[u8]) -> [u8; 32] {
    Sha256::digest(value).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_boundaries_and_absence_change_the_digest() {
        let digest = |build: &dyn Fn(&mut FieldHasher)| {
            let mut hasher = FieldHasher::new("test");
            build(&mut hasher);
            hasher.finish()
        };
        let joined = digest(&|h| {
            h.text("ab").text("c");
        });
        let shifted = digest(&|h| {
            h.text("a").text("bc");
        });
        let absent = digest(&|h| {
            h.optional(None);
        });
        let empty = digest(&|h| {
            h.optional(Some(b""));
        });
        assert_ne!(joined, shifted);
        assert_ne!(absent, empty);
    }
}
