//! The two profile reads page by (membership start, Entity row) at a fixed snapshot.

use crate::db::{self, Reader};
use crate::find::{deserialize_restore_id, serialize_restore_id};
use crate::{DEFAULT_LIMIT, Error, Invalid, InvalidReason, LIMIT_RANGE, Result, ScopeId};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Key {
    pub at: i64,
    pub row: i64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    requested_at: Option<i64>,
    known_at: i64,
    last: Key,
    #[serde(
        serialize_with = "serialize_restore_id",
        deserialize_with = "deserialize_restore_id"
    )]
    restore_id: [u8; 16],
    fingerprint: [u8; 32],
}

pub(crate) fn limit(value: Option<u32>) -> Result<u32> {
    let value = value.unwrap_or(DEFAULT_LIMIT);
    if !LIMIT_RANGE.contains(&value) {
        return Err(Invalid::new("limit", InvalidReason::OutOfRange).into());
    }
    Ok(value)
}

pub(crate) struct Page {
    prefix: &'static str,
    requested_at: Option<i64>,
    fingerprint: [u8; 32],
    cursor: Option<Cursor>,
}

impl Page {
    pub fn new(
        prefix: &'static str,
        requested_at: Option<i64>,
        fingerprint: [u8; 32],
        encoded: Option<&str>,
    ) -> Result<Self> {
        let cursor = if let Some(encoded) = encoded {
            let json = encoded.strip_prefix(prefix).ok_or(Error::InvalidCursor)?;
            let cursor: Cursor = serde_json::from_str(json).map_err(|_| Error::InvalidCursor)?;
            if cursor.last.row <= 0
                || cursor.last.at < 0
                || cursor.last.at > cursor.known_at
                || cursor.requested_at.is_some_and(|at| cursor.known_at > at)
            {
                return Err(Error::InvalidCursor);
            }
            if cursor.requested_at != requested_at {
                return Err(Error::KnownAtMismatch);
            }
            if cursor.fingerprint != fingerprint {
                return Err(Error::InvalidCursor);
            }
            Some(cursor)
        } else {
            None
        };
        Ok(Self {
            prefix,
            requested_at,
            fingerprint,
            cursor,
        })
    }

    pub fn after(&self) -> Option<Key> {
        self.cursor.as_ref().map(|cursor| cursor.last)
    }

    pub fn snapshot(&self, reader: &Reader<'_>, scopes: &[ScopeId]) -> Result<(i64, [u8; 16])> {
        let state = db::core_state(reader)?;
        let at = if let Some(cursor) = &self.cursor {
            if cursor.restore_id != state.restore_id {
                return Err(Error::CursorExpired);
            }
            if cursor.known_at > state.last_write_at {
                return Err(Error::InvalidCursor);
            }
            cursor.known_at
        } else {
            for &scope in scopes {
                reader.check()?;
                db::require_scope(reader, scope)?;
            }
            db::known_at(reader, self.requested_at)?
        };
        Ok((at, state.restore_id))
    }

    pub fn next(&self, last: Key, known_at: i64, restore_id: [u8; 16]) -> Result<String> {
        let json = serde_json::to_string(&Cursor {
            requested_at: self.requested_at,
            known_at,
            last,
            restore_id,
            fingerprint: self.fingerprint,
        })
        .map_err(|_| Error::Corrupt("failed to encode profile cursor"))?;
        Ok(format!("{}{json}", self.prefix))
    }
}
