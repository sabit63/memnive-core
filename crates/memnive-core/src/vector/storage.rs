//! Storage shared by the four Vector subjects.

use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, HashMap, hash_map::Entry};

use super::math;

use crate::db::Writer;
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::ids::{ScopeId, TargetId};
use crate::types::{VectorSubject, VectorTarget};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum EntityField {
    Name,
    Description,
}

impl EntityField {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Description => "description",
        }
    }
}

pub(super) struct SubjectStorage {
    table: &'static str,
    id: &'static str,
    text: &'static str,
    eligible: &'static str,
    vectors: &'static str,
    failures: &'static str,
    foreign_key: &'static str,
    field: Option<EntityField>,
}

const MEMORY: SubjectStorage = SubjectStorage {
    table: "memory_input",
    id: "input_id",
    text: "body",
    eligible: "1",
    vectors: "memory_vector",
    failures: "vector_failure",
    foreign_key: "input_row_id",
    field: None,
};

const CLAIM: SubjectStorage = SubjectStorage {
    table: "claim",
    id: "claim_id",
    text: "text",
    eligible: "s.known_from IS NOT NULL",
    vectors: "claim_vector",
    failures: "claim_vector_failure",
    foreign_key: "claim_row_id",
    field: None,
};

const ENTITY_NAME: SubjectStorage = SubjectStorage {
    table: "entity",
    id: "entity_id",
    text: EntityField::Name.as_str(),
    eligible: "s.known_from IS NOT NULL",
    vectors: "entity_vector",
    failures: "entity_vector_failure",
    foreign_key: "entity_row_id",
    field: Some(EntityField::Name),
};

const ENTITY_DESCRIPTION: SubjectStorage = SubjectStorage {
    text: EntityField::Description.as_str(),
    eligible: "s.known_from IS NOT NULL AND s.description IS NOT NULL",
    field: Some(EntityField::Description),
    ..ENTITY_NAME
};

impl SubjectStorage {
    pub(super) fn for_subject(subject: VectorSubject) -> Self {
        match subject {
            VectorSubject::Memory => MEMORY,
            VectorSubject::Claim => CLAIM,
            VectorSubject::EntityName => ENTITY_NAME,
            VectorSubject::EntityDescription => ENTITY_DESCRIPTION,
        }
    }

    // These fragments interpolate only schema identifiers and fixed field values.
    fn exists_sql(&self, table: &str, row_id: &str) -> String {
        let field_filter = self.field.map_or_else(String::new, |field| {
            format!(" AND field = '{}'", field.as_str())
        });
        format!(
            "EXISTS (SELECT 1 FROM {table} WHERE target_id = ?1 \
             AND {} = {row_id}{field_filter})",
            self.foreign_key
        )
    }

    pub(super) fn missing_sql(&self) -> String {
        // One bound JSON array keeps the Scope list independent of SQLite's
        // parameter count limit. unhex converts the UUIDs back to BLOBs.
        format!(
            "SELECT s.{id}, s.{text} FROM {table} AS s \
             WHERE s.scope_id IN (SELECT unhex(value, '-') FROM json_each(?2)) \
               AND {eligible} AND NOT {has_vector} AND NOT {has_failure} \
             ORDER BY s.row_id LIMIT ?3",
            id = self.id,
            text = self.text,
            table = self.table,
            eligible = self.eligible,
            has_vector = self.exists_sql(self.vectors, "s.row_id"),
            has_failure = self.exists_sql(self.failures, "s.row_id"),
        )
    }

    pub(super) fn subject_row_sql(&self) -> String {
        format!(
            "SELECT s.row_id FROM {} AS s JOIN scope ON scope.scope_id = s.scope_id \
             WHERE s.{} = ? AND scope.name IS NOT NULL AND {}",
            self.table, self.id, self.eligible
        )
    }

    pub(super) fn subject_text_sql(&self) -> String {
        let has_vector = self.exists_sql(self.vectors, "s.row_id");
        self.subject_lookup_sql(&format!(
            "CASE WHEN NOT {has_vector} THEN s.{} END",
            self.text
        ))
    }

    pub(super) fn subject_status(
        &self,
        db: &Connection,
        target: TargetId,
        subject: &[u8; 16],
    ) -> Result<Option<(i64, bool)>> {
        let has_vector = self.exists_sql(self.vectors, "s.row_id");
        Ok(db
            .prepare_cached(&self.subject_lookup_sql(&has_vector))?
            .query_row(params![target, subject.as_slice()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?)
    }

    fn subject_lookup_sql(&self, value: &str) -> String {
        format!(
            "SELECT s.row_id, {value} \
             FROM {table} AS s JOIN scope ON scope.scope_id = s.scope_id \
             WHERE s.{id} = ?2 AND scope.name IS NOT NULL AND {eligible}",
            table = self.table,
            id = self.id,
            eligible = self.eligible,
        )
    }

    fn field_columns(&self) -> (&'static str, String) {
        self.field.map_or_else(
            || ("", String::new()),
            |field| (", field", format!(", '{}'", field.as_str())),
        )
    }

    pub(super) fn insert_vector_sql(&self) -> String {
        let (field_column, field_value) = self.field_columns();
        format!(
            "INSERT INTO {}(target_id, {}{field_column}, chunk_index, \
             start_char, end_char, embedding) VALUES (?, ?{field_value}, ?, ?, ?, ?)",
            self.vectors, self.foreign_key
        )
    }

    pub(super) fn clear_failure_sql(&self) -> String {
        let field_filter = self.field.map_or_else(String::new, |field| {
            format!(" AND field = '{}'", field.as_str())
        });
        format!(
            "DELETE FROM {} WHERE target_id = ? AND {} = ?{field_filter}",
            self.failures, self.foreign_key
        )
    }

    pub(super) fn mark_failure_sql(&self) -> String {
        let (field_column, field_value) = self.field_columns();
        format!(
            "INSERT INTO {table}(target_id, {foreign_key}{field_column}, reason) \
             VALUES (?, ?{field_value}, ?) \
             ON CONFLICT(target_id, {foreign_key}{field_column}) \
             DO UPDATE SET reason = excluded.reason",
            table = self.failures,
            foreign_key = self.foreign_key,
        )
    }
}

pub(super) fn target_registered(db: &Connection, target: &VectorTarget) -> Result<bool> {
    let stored = db
        .prepare_cached("SELECT dimensions, max_chars FROM vector_target WHERE target_id = ?")?
        .query_row([target.id], |row| {
            Ok((row.get::<_, u32>(0)?, row.get::<_, u32>(1)?))
        })
        .optional()?;
    if stored.is_some_and(|stored| stored != (target.dimensions, target.max_chars)) {
        return Err(Error::VectorTargetMismatch);
    }
    for (field, value) in [
        ("dimensions", target.dimensions),
        ("max_chars", target.max_chars),
    ] {
        if value == 0 {
            return Err(Invalid::new(field, InvalidReason::OutOfRange).into());
        }
    }
    Ok(stored.is_some())
}

pub(super) fn register_target(writer: &Writer<'_>, target: &VectorTarget) -> Result<()> {
    writer
        .prepare_cached(
            "INSERT INTO vector_target(target_id, dimensions, max_chars) VALUES (?, ?, ?)",
        )?
        .execute(params![target.id, target.dimensions, target.max_chars])?;
    Ok(())
}

pub(super) fn clear_failures(writer: &Writer<'_>, target: TargetId) -> Result<u64> {
    delete_rows(
        writer,
        target,
        [MEMORY.failures, CLAIM.failures, ENTITY_NAME.failures],
    )
}

pub(super) fn delete_embeddings(writer: &Writer<'_>, target: TargetId) -> Result<u64> {
    delete_rows(
        writer,
        target,
        [MEMORY.vectors, CLAIM.vectors, ENTITY_NAME.vectors],
    )
}

fn delete_rows(writer: &Writer<'_>, target: TargetId, tables: [&str; 3]) -> Result<u64> {
    let mut count = 0;
    for table in tables {
        writer.check()?;
        count += writer
            .prepare_cached(&format!("DELETE FROM {table} WHERE target_id = ?"))?
            .execute([target])? as u64;
    }
    Ok(count)
}

type PeerVectors = BTreeMap<i64, Vec<Vec<u8>>>;

/// Caches the published peer embeddings read by one save call.
#[derive(Default)]
pub(crate) struct VectorCandidates(HashMap<(ScopeId, TargetId, VectorSubject), PeerVectors>);

impl VectorCandidates {
    /// Selects the nearest peers and includes this subject in later comparisons.
    pub(crate) fn select(
        &mut self,
        db: &Connection,
        target: TargetId,
        subject: VectorSubject,
        row_id: i64,
        query: &[impl AsRef<[f32]>],
        check: impl Fn() -> Result<()>,
    ) -> Result<Vec<i64>> {
        let limit = match subject {
            VectorSubject::Memory => return Ok(Vec::new()),
            VectorSubject::Claim => 10,
            VectorSubject::EntityName | VectorSubject::EntityDescription => 5,
        };
        let storage = SubjectStorage::for_subject(subject);
        let scope: Option<ScopeId> = db
            .prepare_cached(&format!(
                "SELECT scope_id FROM {} WHERE row_id = ? AND known_from IS NOT NULL",
                storage.table
            ))?
            .query_row([row_id], |row| row.get(0))
            .optional()?;
        let Some(scope) = scope else {
            return Ok(Vec::new());
        };

        let peers = match self.0.entry((scope, target, subject)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                entry.insert(load_peers(db, &storage, scope, target, row_id, &check)?)
            }
        };
        let mut nearest: Vec<(f64, i64)> = Vec::with_capacity(limit);
        for (&peer, chunks) in peers.iter() {
            check()?;
            let mut best = None;
            for vector in query {
                for embedding in chunks {
                    check()?;
                    if let Some(score) = math::similarity(vector.as_ref(), embedding) {
                        best = Some(best.map_or(score, |current: f64| current.max(score)));
                    }
                }
            }
            if let Some(score) = best {
                let index = nearest.partition_point(|&(prior, row)| {
                    prior.total_cmp(&score).is_gt() || (prior == score && row < peer)
                });
                if index < limit {
                    if nearest.len() == limit {
                        nearest.pop();
                    }
                    nearest.insert(index, (score, peer));
                }
            }
        }

        let mut chunks = Vec::with_capacity(query.len());
        for vector in query {
            check()?;
            chunks.push(math::encode(vector.as_ref()));
        }
        peers.insert(row_id, chunks);
        Ok(nearest.into_iter().map(|(_, peer)| peer).collect())
    }
}

pub(crate) fn write_candidate_pairs(
    writer: &Writer<'_>,
    target: TargetId,
    subject: VectorSubject,
    row_id: i64,
    peers: &[i64],
) -> Result<()> {
    if peers.is_empty() {
        return Ok(());
    }
    let (table, columns) = match subject {
        VectorSubject::Memory => return Ok(()),
        VectorSubject::Claim => (
            "claim_candidate",
            "source_claim_row_id, candidate_claim_row_id",
        ),
        VectorSubject::EntityName | VectorSubject::EntityDescription => (
            "entity_candidate",
            "left_entity_row_id, right_entity_row_id",
        ),
    };
    let storage = SubjectStorage::for_subject(subject);
    // The subject's Scope was rechecked before the insert. A peer in the
    // same Scope is still eligible if its Vector row still exists.
    let has_vector = storage.exists_sql(storage.vectors, "?2");
    let mut insert = writer.prepare_cached(&format!(
        "INSERT INTO {table}({columns}) SELECT ?3, ?4 WHERE {has_vector}
         ON CONFLICT({columns}) DO NOTHING"
    ))?;
    for &peer in peers {
        writer.check()?;
        let (older, newer) = (row_id.min(peer), row_id.max(peer));
        let (first, second) = match subject {
            VectorSubject::Claim => (newer, older),
            _ => (older, newer),
        };
        insert.execute(params![target, peer, first, second])?;
    }
    Ok(())
}

fn load_peers(
    db: &Connection,
    storage: &SubjectStorage,
    scope: ScopeId,
    target: TargetId,
    saved_row: i64,
    check: impl Fn() -> Result<()>,
) -> Result<PeerVectors> {
    let field_filter = storage.field.map_or_else(String::new, |field| {
        format!(" AND v.field = '{}'", field.as_str())
    });
    let mut select = db.prepare_cached(&format!(
        "SELECT s.row_id, v.embedding FROM {} AS v
         JOIN {} AS s ON s.row_id = v.{}
         WHERE v.target_id = ? AND s.scope_id = ? AND s.known_from IS NOT NULL
           AND s.row_id <> ?{field_filter}",
        storage.vectors, storage.table, storage.foreign_key
    ))?;
    let mut rows = select.query(params![target, scope, saved_row])?;
    let mut peers = PeerVectors::new();
    while let Some(row) = rows.next()? {
        check()?;
        peers.entry(row.get(0)?).or_default().push(row.get(1)?);
    }
    Ok(peers)
}
