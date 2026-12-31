use super::RelatedInput;
use crate::hash::FieldHasher;

pub(super) type Cursor = crate::cursor::RecordCursor<false>;

/// The digest of the conditions a continuation must repeat. The kinds are a
/// set: their order and repeats, and naming every kind instead of none, do
/// not change it.
pub(super) fn fingerprint(input: &RelatedInput, kinds: [bool; 4]) -> [u8; 32] {
    FieldHasher::new("related-v1")
        .bytes(input.scope_id.as_bytes())
        .bytes(&[input.record.kind() as u8])
        .bytes(input.record.id_bytes())
        .bytes(&kinds.map(u8::from))
        .optional_int(input.known_at)
        .finish()
}
