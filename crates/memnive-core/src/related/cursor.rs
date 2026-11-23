use serde::{Deserialize, Serialize};

use super::RelatedInput;
use crate::error::{Error, Result};
use crate::find::PageKey;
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
        serialize_with = "crate::find::serialize_restore_id",
        deserialize_with = "crate::find::deserialize_restore_id"
    )]
    pub(super) restore_id: [u8; 16],
    pub(super) fingerprint: [u8; 32],
}

impl Cursor {
    pub(super) fn decode(encoded: &str) -> Result<Self> {
        let json = encoded.strip_prefix(PREFIX).ok_or(Error::InvalidCursor)?;
        let cursor: Self = serde_json::from_str(json).map_err(|_| Error::InvalidCursor)?;
        cursor.last.kind()?;
        if cursor.known_at < 0
            || cursor.last.row_id <= 0
            || cursor.last.at < 0
            || cursor
                .requested_at
                .is_some_and(|requested| cursor.known_at > requested)
        {
            return Err(Error::InvalidCursor);
        }
        Ok(cursor)
    }

    pub(super) fn encode(&self) -> Result<String> {
        let json = serde_json::to_string(self)
            .map_err(|_| Error::Corrupt("failed to encode related cursor"))?;
        Ok(format!("{PREFIX}{json}"))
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
