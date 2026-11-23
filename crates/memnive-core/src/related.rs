//! `related`: every record one step from a record, newest first, without words.

use std::cmp::Reverse;

use rusqlite::{OptionalExtension, named_params};

use crate::cancel::Cancel;
use crate::db::{self, Core, Reader};
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::find::{FindHit, PageKey, ordered_by};
use crate::ids::ScopeId;
use crate::search::{SearchRef, neighbors_sql, record_table, require_membership, visible_at};
use crate::types::{DEFAULT_LIMIT, LIMIT_RANGE, RecordKind};

mod cursor;

#[cfg(test)]
mod tests;

/// Every kind, in the fixed order used to break ties.
const KINDS: [RecordKind; 4] = [
    RecordKind::Memory,
    RecordKind::Claim,
    RecordKind::Topic,
    RecordKind::Entity,
];

/// The input of `related`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelatedInput {
    /// The Scope of the record. The records one step away are in it too.
    pub scope_id: ScopeId,
    /// The record to take one step from.
    pub record: SearchRef,
    /// The kinds of records to return; every kind when absent.
    pub kinds: Option<Vec<RecordKind>>,
    /// The record time; the time of the last write when absent.
    /// Pass the same option on continuation, even when it was clamped.
    pub known_at: Option<i64>,
    /// The most results (1 to 100; 20 when absent).
    pub limit: Option<u32>,
    /// The cursor of the previous page.
    pub cursor: Option<String>,
}

impl RelatedInput {
    /// Every kind one step from `record` at the time of the last write, on
    /// a first page of the default size.
    #[must_use]
    pub const fn new(scope_id: ScopeId, record: SearchRef) -> Self {
        Self {
            scope_id,
            record,
            kinds: None,
            known_at: None,
            limit: None,
            cursor: None,
        }
    }
}

/// One page of `related`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelatedOutput {
    /// The records one step away, newest first. Each excerpt starts at the
    /// beginning of the text.
    pub hits: Vec<FindHit>,
    /// The record time that was used; put it into references.
    pub known_at: i64,
    /// The cursor of the next page, if there is one.
    pub next_cursor: Option<String>,
}

impl Core {
    /// Returns every record one step from a record, newest first, page by
    /// page and without omissions. The steps are those of
    /// [`crate::SearchConditions::related_to`]. A record of another Scope, a
    /// record that does not exist and a record not visible at the record
    /// time all give an empty page.
    ///
    /// # Errors
    /// - [`crate::Error::UnknownScope`] for an unknown Scope on a first page.
    /// - [`crate::Error::Invalid`] for an input out of range or an empty list
    ///   of kinds.
    /// - [`crate::Error::InvalidCursor`], [`crate::Error::CursorExpired`] or
    ///   [`crate::Error::KnownAtMismatch`] for a cursor that cannot continue.
    /// - [`crate::Error::Corrupt`] for a published Entity that belongs to no
    ///   profile at the record time.
    pub fn related(&self, input: &RelatedInput, cancel: &Cancel) -> Result<RelatedOutput> {
        cancel.check()?;
        let limit = input.limit.unwrap_or(DEFAULT_LIMIT);
        if !LIMIT_RANGE.contains(&limit) {
            return Err(Invalid::new("limit", InvalidReason::OutOfRange).into());
        }
        let kinds = requested_kinds(input.kinds.as_deref())?;
        let cursor = input
            .cursor
            .as_deref()
            .map(cursor::Cursor::decode)
            .transpose()?;
        let fingerprint = cursor::fingerprint(input, kinds);
        if let Some(cursor) = &cursor {
            if cursor.requested_at != input.known_at {
                return Err(Error::KnownAtMismatch);
            }
            if cursor.fingerprint != fingerprint {
                return Err(Error::InvalidCursor);
            }
        }

        self.read(cancel, |reader| {
            let state = db::core_state(reader)?;
            let known_at = if let Some(cursor) = &cursor {
                if cursor.restore_id != state.restore_id {
                    return Err(Error::CursorExpired);
                }
                if cursor.known_at > state.last_write_at {
                    return Err(Error::InvalidCursor);
                }
                cursor.known_at
            } else {
                db::require_scope(reader, input.scope_id)?;
                db::known_at(reader, input.known_at)?
            };
            let empty = RelatedOutput {
                hits: Vec::new(),
                known_at,
                next_cursor: None,
            };
            // As in `find`, a Scope deleted after the first page reads as empty.
            if cursor.is_some() && !db::scope_exists(reader, input.scope_id)? {
                return Ok(empty);
            }
            let Some(root) = resolve(reader, input.scope_id, &input.record, known_at)? else {
                return Ok(empty);
            };
            if input.record.kind() == RecordKind::Entity {
                require_membership(reader, root, known_at)?;
            }
            let step = Step {
                reader,
                root,
                known_at,
                after: cursor.as_ref().map(|cursor| cursor.last),
                take: limit + 1,
            };
            let mut keys = Vec::new();
            for (peer, wanted) in KINDS.into_iter().zip(kinds) {
                reader.check()?;
                if !wanted {
                    continue;
                }
                if let Some(neighbors) = neighbors_sql(input.record.kind(), peer)? {
                    step.read_kind(peer, &neighbors, &mut keys)?;
                }
            }
            keys.sort_unstable_by_key(|key| (Reverse(key.at), key.kind, Reverse(key.row_id)));
            let next_cursor = if keys.len() > limit as usize {
                keys.truncate(limit as usize);
                Some(
                    cursor::Cursor {
                        requested_at: input.known_at,
                        known_at,
                        last: keys[limit as usize - 1],
                        restore_id: state.restore_id,
                        fingerprint,
                    }
                    .encode()?,
                )
            } else {
                None
            };
            let hits = keys
                .into_iter()
                .map(|key| key.read(reader, &[]))
                .collect::<Result<Vec<_>>>()?;
            Ok(RelatedOutput {
                hits,
                known_at,
                next_cursor,
            })
        })
    }
}

/// The requested kinds, one flag per kind in [`KINDS`] order.
fn requested_kinds(kinds: Option<&[RecordKind]>) -> Result<[bool; 4]> {
    let Some(kinds) = kinds else {
        return Ok([true; 4]);
    };
    if kinds.is_empty() {
        return Err(Invalid::new("kinds", InvalidReason::Empty).into());
    }
    Ok(KINDS.map(|kind| kinds.contains(&kind)))
}

/// The row of the record in the Scope, if it is visible at the record time.
fn resolve(
    reader: &Reader<'_>,
    scope: ScopeId,
    record: &SearchRef,
    known_at: i64,
) -> Result<Option<i64>> {
    let kind = record.kind();
    let sql = format!(
        "SELECT r.row_id FROM {} AS r WHERE r.{} = :id AND r.scope_id = :scope AND {}",
        record_table(kind),
        record.id_column(),
        visible_at("r", kind),
    );
    Ok(reader
        .prepare_cached(&sql)?
        .query_row(
            named_params! {
                ":id": record.id_bytes().as_slice(),
                ":scope": scope,
                ":known_at": known_at,
            },
            |row| row.get(0),
        )
        .optional()?)
}

/// One page of steps from the root row.
struct Step<'a> {
    reader: &'a Reader<'a>,
    root: i64,
    known_at: i64,
    after: Option<PageKey>,
    take: u32,
}

impl Step<'_> {
    /// Adds the first `take` keys of `peer` after the cursor, in page order.
    /// No kind can contribute more than that to the page or its extra row.
    fn read_kind(&self, peer: RecordKind, neighbors: &str, keys: &mut Vec<PageKey>) -> Result<()> {
        let kind = peer as u8;
        let mut statement = self.reader.prepare_cached(&page_sql(peer, neighbors))?;
        let mut rows = statement.query(named_params! {
            ":row": self.root,
            ":known_at": self.known_at,
            ":last_at": self.after.map(|key| key.at),
            ":last_kind": self.after.map(|key| key.kind),
            ":last_row": self.after.map(|key| key.row_id),
            ":kind": kind,
            ":take": self.take,
        })?;
        while let Some(row) = rows.next()? {
            self.reader.check()?;
            keys.push(PageKey {
                row_id: row.get(0)?,
                at: row.get(1)?,
                kind,
            });
        }
        Ok(())
    }
}

/// Selects, in page order, the first `:take` rows of `peer` among
/// `neighbors` after the key `:last_at`, `:last_kind`, `:last_row`.
fn page_sql(peer: RecordKind, neighbors: &str) -> String {
    let (table, at) = ordered_by(peer);
    // The neighbors are an uncorrelated list, so SQLite reads each one by its
    // row ID instead of walking the table.
    format!(
        "SELECT row_id, at FROM (
             SELECT r.row_id, {at} AS at FROM {table} AS r WHERE r.row_id IN ({neighbors})
         )
         WHERE at IS NOT NULL
           AND (:last_at IS NULL OR (at, -:kind, row_id) < (:last_at, -:last_kind, :last_row))
         ORDER BY at DESC, row_id DESC LIMIT :take"
    )
}
