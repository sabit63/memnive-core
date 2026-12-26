//! Continuation by last visible utterance at a fixed record time.

use crate::db::{self, Reader};
use crate::find::{deserialize_restore_id, serialize_restore_id};
use crate::hash::FieldHasher;
use crate::{Cancel, EnvironmentId, Error, Result, ScopeId};
use serde::{Deserialize, Serialize};

const PREFIX: &str = "conversations:";

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub(super) struct Key {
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

pub(super) struct Page {
    requested_at: Option<i64>,
    fingerprint: [u8; 32],
    cursor: Option<Cursor>,
}

impl Page {
    // The same sorted, distinct IDs are used for hashing and for the read.
    pub fn new(
        scopes: &[ScopeId],
        environments: Option<&[EnvironmentId]>,
        requested_at: Option<i64>,
        encoded: Option<&str>,
        cancel: &Cancel,
    ) -> Result<Self> {
        let mut hash = FieldHasher::new("conversations-v1");
        hash.bytes(&(scopes.len() as u64).to_le_bytes());
        for scope in scopes {
            cancel.check()?;
            hash.bytes(scope.as_bytes());
        }
        if let Some(ids) = environments {
            hash.text("environment_ids")
                .bytes(&(ids.len() as u64).to_le_bytes());
            for id in ids {
                cancel.check()?;
                hash.bytes(id.as_bytes());
            }
        }
        let fingerprint = hash.finish();
        let cursor = if let Some(encoded) = encoded {
            if encoded.len() > 1024 {
                return Err(Error::InvalidCursor);
            }
            let json = encoded.strip_prefix(PREFIX).ok_or(Error::InvalidCursor)?;
            let cursor: Cursor = serde_json::from_str(json).map_err(|_| Error::InvalidCursor)?;
            // Occurrence time can be in the future, even at a past snapshot.
            if cursor.known_at < 0
                || cursor.last.at < 0
                || cursor.last.row <= 0
                || cursor.requested_at.is_some_and(|at| cursor.known_at > at)
            {
                return Err(Error::InvalidCursor);
            }
            if requested_at != cursor.requested_at && requested_at != Some(cursor.known_at) {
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
            requested_at: cursor.as_ref().map_or(requested_at, |c| c.requested_at),
            fingerprint,
            cursor,
        })
    }

    pub fn after(&self) -> Option<Key> {
        self.cursor.as_ref().map(|cursor| cursor.last)
    }

    pub fn snapshot(&self, reader: &Reader<'_>) -> Result<(i64, [u8; 16])> {
        let state = db::core_state(reader)?;
        let known_at = if let Some(cursor) = &self.cursor {
            if cursor.restore_id != state.restore_id {
                return Err(Error::CursorExpired);
            }
            if cursor.known_at > state.last_write_at {
                return Err(Error::InvalidCursor);
            }
            cursor.known_at
        } else {
            self.requested_at
                .unwrap_or(state.last_write_at)
                .min(state.last_write_at)
        };
        Ok((known_at, state.restore_id))
    }

    pub fn next(&self, last: Key, known_at: i64, restore_id: [u8; 16]) -> Result<String> {
        let json = serde_json::to_string(&Cursor {
            requested_at: self.requested_at,
            known_at,
            last,
            restore_id,
            fingerprint: self.fingerprint,
        })
        .map_err(|_| Error::Corrupt("failed to encode conversation cursor"))?;
        Ok(format!("{PREFIX}{json}"))
    }
}
