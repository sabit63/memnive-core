use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

use super::FindInput;
use crate::cancel::Cancel;
use crate::error::{Error, Result};
use crate::hash::FieldHasher;
use crate::types::RecordKind;

const PREFIX: &str = "find:";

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

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cursor {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub(super) requested_at: Option<i64>,
    pub(super) known_at: i64,
    pub(super) memory_max: i64,
    pub(super) last: PageKey,
    #[serde(
        serialize_with = "serialize_restore_id",
        deserialize_with = "deserialize_restore_id"
    )]
    pub(super) restore_id: [u8; 16],
    pub(super) fingerprint: [u8; 32],
}

impl Cursor {
    pub(super) fn decode(encoded: &str) -> Result<Self> {
        let json = encoded.strip_prefix(PREFIX).ok_or(Error::InvalidCursor)?;
        let cursor: Self = serde_json::from_str(json).map_err(|_| Error::InvalidCursor)?;
        let kind = cursor
            .last
            .validate_for_cursor(cursor.known_at, cursor.requested_at)?;
        if cursor.memory_max < 0
            || (kind == RecordKind::Memory && cursor.last.row_id > cursor.memory_max)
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
    hash.optional_int(input.known_at);
    // Keep cursors issued before source tags could be filtered.
    if let Some(tag) = &input.source_tag {
        hash.text(tag);
    }
    if let Some(ids) = &input.environment_ids {
        let mut ids = ids.clone();
        ids.sort_unstable();
        ids.dedup();
        hash.text("environment_ids")
            .bytes(&(ids.len() as u64).to_le_bytes());
        for id in ids {
            cancel.check()?;
            hash.bytes(id.as_bytes());
        }
    }
    Ok(hash.finish())
}
