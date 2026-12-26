use serde::{Deserialize, Serialize};

use super::RelatedInput;
use crate::cursor::PageKey;
use crate::error::Result;
use crate::hash::FieldHasher;

const PREFIX: &str = "related:";

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cursor {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub(super) requested_at: Option<i64>,
    pub(super) known_at: i64,
    pub(super) last: PageKey,
    #[serde(
        serialize_with = "crate::cursor::serialize_restore_id",
        deserialize_with = "crate::cursor::deserialize_restore_id"
    )]
    pub(super) restore_id: [u8; 16],
    pub(super) fingerprint: [u8; 32],
}

impl Cursor {
    pub(super) fn decode(encoded: &str) -> Result<Self> {
        let cursor: Self = crate::cursor::decode(PREFIX, encoded)?;
        cursor
            .last
            .validate_for_cursor(cursor.known_at, cursor.requested_at)?;
        Ok(cursor)
    }

    pub(super) fn encode(&self) -> Result<String> {
        crate::cursor::encode(PREFIX, self)
    }
}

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
