//! Storage shared by all Vector subjects.

use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, HashMap, hash_map::Entry};

use super::{ChunkVector, VectorMark, math};

use crate::db::Writer;
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::ids::{ScopeId, TargetId};
use crate::types::{VectorSubject, VectorTarget};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum EntityField {
    Name,
    Description,
}

impl EntityField {
    const fn as_str(self) -> &'static str {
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
    /// For Claims, the stable publication, extraction chunk and within-chunk order.
    claim_order: Option<&'static str>,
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
    claim_order: None,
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
    claim_order: Some("s.known_from, s.chunk_index, s.row_id"),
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
    claim_order: None,
};

// Aliases inherit both publication and Scope from the parent, including moves
// into a hidden Scope. Only fields of entity participate in peer selection.
const ENTITY_ALIAS: SubjectStorage = SubjectStorage {
    table: "(SELECT a.row_id, a.alias_id, a.name, e.scope_id, e.known_from
             FROM entity_alias AS a JOIN entity AS e ON e.row_id = a.entity_row_id)",
    id: "alias_id",
    text: "name",
    eligible: "s.known_from IS NOT NULL",
    vectors: "entity_alias_vector",
    failures: "entity_alias_vector_failure",
    foreign_key: "alias_row_id",
    field: None,
    claim_order: None,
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
            VectorSubject::EntityAlias => ENTITY_ALIAS,
            VectorSubject::EntityName => ENTITY_NAME,
            VectorSubject::EntityDescription => ENTITY_DESCRIPTION,
        }
    }

    // These fragments interpolate only schema identifiers and fixed field values.
    fn field_filter(&self) -> String {
        self.field.map_or_else(String::new, |field| {
            format!(" AND field = '{}'", field.as_str())
        })
    }

    pub(super) fn failure_summary_from(&self) -> String {
        // Start with marks for this target, so a healthy Scope with many records
        // does not require probing for a mark on every record in the Scope.
        format!(
            "{} AS f CROSS JOIN {} AS s ON s.row_id = f.{} WHERE f.target_id = ? AND s.scope_id = ?{}",
            self.failures,
            self.table,
            self.foreign_key,
            self.field_filter()
        )
    }

    fn exists_sql(&self, table: &str, row_id: &str) -> String {
        format!(
            "EXISTS (SELECT 1 FROM {table} WHERE target_id = ?1 \
             AND {} = {row_id}{})",
            self.foreign_key,
            self.field_filter()
        )
    }

    fn missing_predicate_sql(&self) -> String {
        format!(
            "{eligible} AND NOT {has_vector} AND NOT {has_failure}",
            eligible = self.eligible,
            has_vector = self.exists_sql(self.vectors, "s.row_id"),
            has_failure = self.exists_sql(self.failures, "s.row_id"),
        )
    }

    pub(super) fn missing_sql(&self) -> String {
        // One bound JSON array keeps the Scope list independent of SQLite's
        // parameter count limit. unhex converts the UUIDs back to BLOBs.
        // Limiting row IDs before loading text keeps the temporary sort small.
        // The Memory subquery can select candidates using only an index on the Scope.
        format!(
            "SELECT s.{id}, s.{text} FROM {table} AS s \
             WHERE s.row_id IN ( \
                 SELECT s.row_id FROM {table} AS s \
                 WHERE s.scope_id IN (SELECT unhex(value, '-') FROM json_each(?2)) \
                   AND {missing} \
                 ORDER BY {order} LIMIT ?3 \
             ) \
             ORDER BY {order}",
            id = self.id,
            text = self.text,
            table = self.table,
            missing = self.missing_predicate_sql(),
            order = self.claim_order.unwrap_or("s.row_id"),
        )
    }

    pub(super) fn count_missing_sql(&self) -> String {
        format!(
            "SELECT count(*) FROM ( \
                 SELECT 1 FROM {table} AS s \
                 WHERE s.scope_id IN (SELECT unhex(value, '-') FROM json_each(?2)) \
                   AND {missing} \
                 LIMIT ?3 \
             )",
            table = self.table,
            missing = self.missing_predicate_sql(),
        )
    }

    pub(super) fn has_missing_sql(&self) -> String {
        format!(
            "SELECT EXISTS (SELECT 1 FROM {table} AS s WHERE s.scope_id = ?2 AND {missing})",
            table = self.table,
            missing = self.missing_predicate_sql(),
        )
    }

    #[cfg(any(test, feature = "testing"))]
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
        format!(
            "DELETE FROM {} WHERE target_id = ? AND {} = ?{}",
            self.failures,
            self.foreign_key,
            self.field_filter()
        )
    }

    pub(super) fn mark_failure(
        &self,
        writer: &Writer<'_>,
        target: &VectorTarget,
        row_id: i64,
        reason: VectorMark,
        registered: &mut bool,
    ) -> Result<bool> {
        if !*registered {
            register_target(writer, target)?;
            *registered = true;
        }
        let (field_column, field_value) = self.field_columns();
        let sql = format!(
            "INSERT INTO {table}(target_id, {foreign_key}{field_column}, reason) \
             VALUES (?, ?{field_value}, ?) \
             ON CONFLICT(target_id, {foreign_key}{field_column}) DO NOTHING",
            table = self.failures,
            foreign_key = self.foreign_key,
        );
        let inserted =
            writer
                .prepare_cached(&sql)?
                .execute(params![target.id, row_id, reason.code()])?;
        Ok(inserted != 0)
    }
}

pub(crate) fn target_registered(db: &Connection, target: &VectorTarget) -> Result<bool> {
    for (field, value) in [
        ("dimensions", target.dimensions),
        ("max_chars", target.max_chars),
    ] {
        if value == 0 {
            return Err(Invalid::new(field, InvalidReason::OutOfRange).into());
        }
    }
    let stored = db
        .prepare_cached("SELECT dimensions, max_chars FROM vector_target WHERE target_id = ?")?
        .query_row([target.id], |row| {
            Ok((row.get::<_, u32>(0)?, row.get::<_, u32>(1)?))
        })
        .optional()?;
    if stored.is_some_and(|stored| stored != (target.dimensions, target.max_chars)) {
        return Err(Error::VectorTargetMismatch);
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
    delete_rows(writer, target, |storage| storage.failures)
}

pub(super) fn delete_embeddings(writer: &Writer<'_>, target: TargetId) -> Result<u64> {
    delete_rows(writer, target, |storage| storage.vectors)
}

fn delete_rows(
    writer: &Writer<'_>,
    target: TargetId,
    table_for: impl Fn(&SubjectStorage) -> &'static str,
) -> Result<u64> {
    let mut count = 0;
    // Entity names and descriptions share tables. Aliases have their own.
    for storage in [MEMORY, CLAIM, ENTITY_NAME, ENTITY_ALIAS] {
        writer.check()?;
        let table = table_for(&storage);
        count += writer
            .prepare_cached(&format!(
                "SELECT count(*) FROM {table} AS v
                 JOIN {} AS s ON s.row_id = v.{}
                 JOIN scope ON scope.scope_id = s.scope_id
                 WHERE v.target_id = ? AND scope.name IS NOT NULL",
                storage.table, storage.foreign_key
            ))?
            .query_row([target], |row| row.get::<_, i64>(0))?
            .unsigned_abs();
        writer
            .prepare_cached(&format!("DELETE FROM {table} WHERE target_id = ?"))?
            .execute([target])?;
    }
    Ok(count)
}

struct Peer {
    profile: i64,
    chunks: Vec<Vec<u8>>,
}

type PeerVectors = BTreeMap<i64, Peer>;

/// Caches the published peer embeddings read by one save call.
pub(super) struct VectorCandidates {
    entity_min_similarity: f64,
    peers: HashMap<(ScopeId, TargetId, VectorSubject), PeerVectors>,
}

impl VectorCandidates {
    pub(super) fn new(entity_min_similarity: f64) -> Self {
        Self {
            entity_min_similarity,
            peers: HashMap::new(),
        }
    }

    /// Selects the nearest peers and includes this subject in later comparisons.
    pub(super) fn select(
        &mut self,
        db: &Connection,
        target: TargetId,
        subject: VectorSubject,
        row_id: i64,
        query: &[&ChunkVector],
        check: impl Fn() -> Result<()>,
    ) -> Result<Vec<i64>> {
        let storage = SubjectStorage::for_subject(subject);
        let Some(field) = storage.field else {
            return Ok(Vec::new());
        };
        let source: Option<(ScopeId, i64)> = db.prepare_cached(
            "SELECT s.scope_id, m.profile_row_id FROM entity AS s
             CROSS JOIN entity_profile_member AS m ON m.entity_row_id = s.row_id AND m.known_to IS NULL
             WHERE s.row_id = ? AND s.known_from IS NOT NULL",
        )?.query_row([row_id], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
        let Some((scope, profile)) = source else {
            return Ok(Vec::new());
        };

        let peers = match self.peers.entry((scope, target, subject)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                entry.insert(load_peers(db, field, scope, target, row_id, &check)?)
            }
        };
        let limit = 5;
        let mut nearest: Vec<(f64, i64, i64)> = Vec::with_capacity(limit);
        for (&peer, info) in peers.iter() {
            check()?;
            if peer == row_id || info.profile == profile {
                continue;
            }
            let mut best = None;
            for chunk in query {
                for embedding in &info.chunks {
                    check()?;
                    let score = math::similarity(&chunk.vector, embedding)
                        .ok_or(Error::Corrupt("incomparable stored Vector"))?;
                    best = Some(best.map_or(score, |current: f64| current.max(score)));
                }
            }
            let Some(score) = best else {
                continue;
            };
            if score < self.entity_min_similarity {
                continue;
            }
            if let Some(index) = nearest
                .iter()
                .position(|&(_, _, group)| group == info.profile)
            {
                let (prior, _, _) = nearest[index];
                if prior >= score {
                    continue;
                }
                nearest.remove(index);
            }
            // Peers are visited in tie-break order; earlier equal scores stay ahead.
            let index = nearest.partition_point(|&(prior, _, _)| prior.total_cmp(&score).is_ge());
            if index < limit {
                if nearest.len() == limit {
                    nearest.pop();
                }
                nearest.insert(index, (score, peer, info.profile));
            }
        }

        let mut chunks = Vec::with_capacity(query.len());
        for chunk in query {
            check()?;
            chunks.push(math::encode(&chunk.vector));
        }
        peers.insert(row_id, Peer { profile, chunks });
        Ok(nearest.into_iter().map(|(_, peer, _)| peer).collect())
    }
}

pub(super) fn write_candidate_pairs(
    writer: &Writer<'_>,
    target: TargetId,
    subject: VectorSubject,
    row_id: i64,
    peers: &[i64],
) -> Result<()> {
    if peers.is_empty() {
        return Ok(());
    }
    let storage = SubjectStorage::for_subject(subject);
    // The subject's Scope was rechecked before the insert. A peer in the
    // same Scope is still eligible if its Vector row still exists.
    let has_vector = storage.exists_sql(storage.vectors, "?2");
    let scope = writer
        .prepare_cached("SELECT scope_id FROM entity WHERE row_id = ?")?
        .query_row([row_id], |row| row.get(0))?;
    let mut eligible = writer.prepare_cached(&format!("SELECT {has_vector}"))?;
    for &peer in peers {
        writer.check()?;
        if eligible.query_row(params![target, peer], |row| row.get::<_, bool>(0))? {
            crate::llm::insert_entity_candidate(writer, scope, row_id, peer)?;
        }
    }
    Ok(())
}

fn load_peers(
    db: &Connection,
    field: EntityField,
    scope: ScopeId,
    target: TargetId,
    saved_row: i64,
    check: impl Fn() -> Result<()>,
) -> Result<PeerVectors> {
    let mut select = db.prepare_cached(
        "SELECT s.row_id, m.profile_row_id, v.embedding FROM entity_vector AS v
         JOIN entity AS s ON s.row_id = v.entity_row_id
         CROSS JOIN entity_profile_member AS m ON m.entity_row_id = s.row_id AND m.known_to IS NULL
         WHERE v.target_id = ? AND s.scope_id = ? AND s.known_from IS NOT NULL
           AND s.row_id <> ? AND v.field = ?",
    )?;
    let mut rows = select.query(params![target, scope, saved_row, field.as_str()])?;
    let mut peers = PeerVectors::new();
    while let Some(row) = rows.next()? {
        check()?;
        let peer = peers.entry(row.get(0)?).or_insert(Peer {
            profile: row.get(1)?,
            chunks: Vec::new(),
        });
        peer.chunks.push(row.get(2)?);
    }
    Ok(peers)
}
