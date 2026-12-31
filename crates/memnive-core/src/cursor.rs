//! Shared cursor encoding, snapshot checks and record ordering.

use crate::db::CoreState;
use crate::{Error, RecordKind, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use uuid::Uuid;

const MAX_CURSOR_BYTES: usize = 1024;

pub(crate) fn decode<T: DeserializeOwned>(prefix: &str, encoded: &str) -> Result<T> {
    if encoded.len() > MAX_CURSOR_BYTES {
        return Err(Error::InvalidCursor);
    }
    let json = encoded.strip_prefix(prefix).ok_or(Error::InvalidCursor)?;
    serde_json::from_str(json).map_err(|_| Error::InvalidCursor)
}

pub(crate) fn encode(prefix: &str, cursor: &impl Serialize) -> Result<String> {
    let json =
        serde_json::to_string(cursor).map_err(|_| Error::Corrupt("failed to encode cursor"))?;
    if prefix.len() + json.len() > MAX_CURSOR_BYTES {
        return Err(Error::Corrupt("encoded cursor exceeds limit"));
    }
    Ok(format!("{prefix}{json}"))
}

pub(crate) fn validate_snapshot(
    state: &CoreState,
    restore_id: [u8; 16],
    known_at: i64,
) -> Result<()> {
    if restore_id != state.restore_id {
        return Err(Error::CursorExpired);
    }
    if known_at > state.last_write_at {
        return Err(Error::InvalidCursor);
    }
    Ok(())
}

pub(crate) fn serialize_restore_id<S: Serializer>(
    id: &[u8; 16],
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.collect_str(&Uuid::from_bytes(*id).simple())
}

pub(crate) fn deserialize_restore_id<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<[u8; 16], D::Error> {
    let text = String::deserialize(deserializer)?;
    if text.len() != 32
        || !text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(serde::de::Error::custom("expected 32 lowercase hex digits"));
    }
    Uuid::parse_str(&text)
        .map(Uuid::into_bytes)
        .map_err(serde::de::Error::custom)
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PageKey {
    pub(crate) at: i64,
    pub(crate) kind: u8,
    pub(crate) row_id: i64,
}

impl PageKey {
    pub(crate) fn validate_for_cursor(
        self,
        known_at: i64,
        requested_at: Option<i64>,
    ) -> Result<RecordKind> {
        let kind = self.kind()?;
        if known_at < 0
            || self.row_id <= 0
            || self.at < 0
            || requested_at.is_some_and(|requested| known_at > requested)
        {
            return Err(Error::InvalidCursor);
        }
        Ok(kind)
    }

    pub(crate) fn kind(self) -> Result<RecordKind> {
        match self.kind {
            0 => Ok(RecordKind::Memory),
            1 => Ok(RecordKind::Claim),
            2 => Ok(RecordKind::Topic),
            3 => Ok(RecordKind::Entity),
            _ => Err(Error::InvalidCursor),
        }
    }
}

/// Record cursors share a wire format except for find's required Memory cutoff.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordCursor<const FIND: bool> {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub requested_at: Option<i64>,
    pub known_at: i64,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "memory_cutoff"
    )]
    pub memory_max: Option<i64>,
    pub last: PageKey,
    #[serde(
        serialize_with = "serialize_restore_id",
        deserialize_with = "deserialize_restore_id"
    )]
    pub restore_id: [u8; 16],
    pub fingerprint: [u8; 32],
}

// Missing on related cursors. Explicit null is invalid on either route.
fn memory_cutoff<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<Option<i64>, D::Error> {
    i64::deserialize(de).map(Some)
}

impl<const FIND: bool> RecordCursor<FIND> {
    const PREFIX: &'static str = if FIND { "find:" } else { "related:" };

    pub fn decode(encoded: &str) -> Result<Self> {
        let cursor: Self = decode(Self::PREFIX, encoded)?;
        let kind = cursor
            .last
            .validate_for_cursor(cursor.known_at, cursor.requested_at)?;
        if cursor.memory_max.is_some() != FIND
            || cursor.memory_max.is_some_and(|max| {
                max < 0 || (kind == RecordKind::Memory && cursor.last.row_id > max)
            })
        {
            return Err(Error::InvalidCursor);
        }
        Ok(cursor)
    }

    pub fn encode(&self) -> Result<String> {
        encode(Self::PREFIX, self)
    }

    pub fn validate_input(&self, requested_at: Option<i64>, fingerprint: [u8; 32]) -> Result<()> {
        if self.requested_at != requested_at {
            return Err(Error::KnownAtMismatch);
        }
        if self.fingerprint != fingerprint {
            return Err(Error::InvalidCursor);
        }
        Ok(())
    }
}

/// The table of `kind` and the SQL of the time its hits are ordered by, for
/// its row `r`. The time is NULL for a Claim without evidence in its Scope.
pub(crate) const fn ordered_by(kind: RecordKind) -> (&'static str, &'static str) {
    match kind {
        RecordKind::Memory => ("memory_input", "coalesce(r.occurred_at, r.saved_at)"),
        // CROSS JOIN fixes the order: the evidence of the Claim first. Left
        // to choose, SQLite walks every Memory of the Scope for each Claim.
        RecordKind::Claim => (
            "claim",
            "(SELECT max(coalesce(m.occurred_at, m.saved_at))
                FROM claim_evidence AS e CROSS JOIN memory_input AS m ON m.row_id = e.input_row_id
                WHERE e.claim_row_id = r.row_id AND m.scope_id = r.scope_id
                  AND m.saved_at <= :known_at)",
        ),
        RecordKind::Topic => ("topic", "r.known_from"),
        RecordKind::Entity => ("entity", "r.known_from"),
    }
}
