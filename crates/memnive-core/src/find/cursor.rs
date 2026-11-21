use serde::{Deserialize, Serialize};

use super::FindInput;
use crate::cancel::Cancel;
use crate::error::{Error, Result};
use crate::hash::FieldHasher;
use crate::types::RecordKind;

const PREFIX: &str = "find-v1:";

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PageKey {
    pub(super) at: i64,
    pub(super) kind: u8,
    pub(super) row_id: i64,
}

impl PageKey {
    pub(super) fn kind(self) -> Result<RecordKind> {
        match self.kind {
            0 => Ok(RecordKind::Memory),
            1 => Ok(RecordKind::Claim),
            2 => Ok(RecordKind::Topic),
            3 => Ok(RecordKind::Entity),
            _ => Err(Error::InvalidCursor),
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cursor {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub(super) requested_at: Option<i64>,
    pub(super) known_at: i64,
    pub(super) memory_max: i64,
    pub(super) last: PageKey,
    pub(super) restore_count: i64,
    pub(super) fingerprint: [u8; 32],
}

impl Cursor {
    pub(super) fn decode(encoded: &str) -> Result<Self> {
        let json = encoded.strip_prefix(PREFIX).ok_or(Error::InvalidCursor)?;
        let cursor: Self = serde_json::from_str(json).map_err(|_| Error::InvalidCursor)?;
        let kind = cursor.last.kind()?;
        if cursor.memory_max < 0
            || cursor.restore_count < 0
            || cursor.last.row_id <= 0
            || cursor.last.at < 0
            || (kind == RecordKind::Memory && cursor.last.row_id > cursor.memory_max)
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
            .map_err(|_| Error::Corrupt("failed to encode find cursor"))?;
        Ok(format!("{PREFIX}{json}"))
    }
}

pub(super) fn fingerprint(input: &FindInput, cancel: &Cancel) -> Result<[u8; 32]> {
    cancel.check()?;
    let mut hash = FieldHasher::new("find-v1");
    // The Scopes are a set: their order and repeats do not change the conditions.
    let mut scopes = input.scope_ids.clone();
    scopes.sort_unstable();
    scopes.dedup();
    hash.bytes(&(scopes.len() as u64).to_le_bytes());
    for scope in &scopes {
        cancel.check()?;
        hash.bytes(scope.as_bytes());
    }
    hash.optional(input.words.as_deref().map(str::as_bytes));
    hash.bytes(&[u8::from(input.period.is_some())]);
    if let Some(period) = input.period {
        hash.optional_int(period.from).optional_int(period.to);
    }
    hash.bytes(&[
        u8::from(input.targets.memory),
        u8::from(input.targets.claim),
        u8::from(input.targets.topic),
        u8::from(input.targets.entity),
    ]);
    Ok(hash.optional_int(input.known_at).finish())
}
