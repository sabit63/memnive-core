//! Storage shared by the four Vector subjects.

use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, HashMap, hash_map::Entry};

use super::{ChunkVector, math};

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

    fn peer_order_columns(&self) -> &'static str {
        self.claim_order.unwrap_or("0, NULL, s.row_id")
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
        // The Memory subquery can read candidates from memory_input_by_time.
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
        let field_filter = self.field.map_or_else(String::new, |field| {
            format!(" AND field = '{}'", field.as_str())
        });
        format!(
            "DELETE FROM {} WHERE target_id = ? AND {} = ?{field_filter}",
            self.failures, self.foreign_key
        )
    }

    pub(super) fn mark_failure(
        &self,
        writer: &Writer<'_>,
        target: &VectorTarget,
        row_id: i64,
        registered: &mut bool,
    ) -> Result<()> {
        if !*registered {
            register_target(writer, target)?;
            *registered = true;
        }
        let (field_column, field_value) = self.field_columns();
        let sql = format!(
            "INSERT INTO {table}(target_id, {foreign_key}{field_column}) \
             VALUES (?, ?{field_value}) \
             ON CONFLICT(target_id, {foreign_key}{field_column}) DO NOTHING",
            table = self.failures,
            foreign_key = self.foreign_key,
        );
        writer
            .prepare_cached(&sql)?
            .execute(params![target.id, row_id])?;
        Ok(())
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
    // Entity name and description share the same tables.
    for storage in [MEMORY, CLAIM, ENTITY_NAME] {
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
    profile: Option<i64>,
    chunks: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PeerOrder {
    published_at: i64,
    chunk_index: Option<i64>,
    row_id: i64,
}

impl PeerOrder {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            published_at: row.get(0)?,
            chunk_index: row.get(1)?,
            row_id: row.get(2)?,
        })
    }
}

type PeerVectors = BTreeMap<PeerOrder, Peer>;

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
        let limit = match subject {
            VectorSubject::Memory => return Ok(Vec::new()),
            VectorSubject::Claim => 10,
            VectorSubject::EntityName | VectorSubject::EntityDescription => 5,
        };
        let storage = SubjectStorage::for_subject(subject);
        let (profile_column, membership) = profile_join(&storage);
        let order = storage.peer_order_columns();
        let source: Option<(PeerOrder, ScopeId, Option<i64>)> = db
            .prepare_cached(&format!(
                "SELECT {order}, s.scope_id, {profile_column} FROM {} AS s {membership}
                 WHERE s.row_id = ? AND s.known_from IS NOT NULL",
                storage.table
            ))?
            .query_row([row_id], |row| {
                Ok((PeerOrder::read(row)?, row.get(3)?, row.get(4)?))
            })
            .optional()?;
        let Some((source_order, scope, profile)) = source else {
            return Ok(Vec::new());
        };

        let peers = match self.peers.entry((scope, target, subject)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                entry.insert(load_peers(db, &storage, scope, target, row_id, &check)?)
            }
        };
        let mut nearest: Vec<(f64, i64, Option<i64>)> = Vec::with_capacity(limit);
        for (order, info) in peers.iter() {
            let peer = order.row_id;
            check()?;
            if peer == row_id || (profile.is_some() && info.profile == profile) {
                continue;
            }
            let mut best = None;
            for chunk in query {
                for embedding in &info.chunks {
                    check()?;
                    if let Some(score) = math::similarity(&chunk.vector, embedding) {
                        best = Some(best.map_or(score, |current: f64| current.max(score)));
                    }
                }
            }
            let Some(score) = best else {
                continue;
            };
            if info.profile.is_some() {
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
        peers.insert(source_order, Peer { profile, chunks });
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
    let sql = match subject {
        VectorSubject::Memory => return Ok(()),
        VectorSubject::Claim => format!(
            "WITH pair AS (
                 SELECT c.scope_id, c.row_id AS source_id,
                        CASE c.row_id WHEN ?2 THEN ?3 ELSE ?2 END AS candidate_id
                 FROM claim AS c
                 LEFT JOIN claim_evidence AS e ON e.claim_row_id = c.row_id
                 LEFT JOIN memory_input AS m ON m.row_id = e.input_row_id
                 WHERE c.row_id IN (?2, ?3) AND {has_vector}
                 ORDER BY coalesce(m.occurred_at, m.saved_at, 0) DESC,
                          m.row_id DESC, e.start_char DESC, c.row_id DESC
                 LIMIT 1
             )
             INSERT INTO claim_candidate(scope_id, source_claim_row_id, candidate_claim_row_id,
                 judged_mark)
             SELECT scope_id, source_id, candidate_id, NULL FROM pair
             WHERE NOT EXISTS (
                 SELECT 1 FROM claim_candidate
                 WHERE source_claim_row_id = pair.candidate_id
                   AND candidate_claim_row_id = pair.source_id
             )
             ON CONFLICT(source_claim_row_id, candidate_claim_row_id) DO NOTHING"
        ),
        VectorSubject::EntityName | VectorSubject::EntityDescription => {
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
            return Ok(());
        }
    };
    let mut insert = writer.prepare_cached(&sql)?;
    for &peer in peers {
        writer.check()?;
        insert.execute(params![target, peer, row_id])?;
    }
    Ok(())
}

fn profile_join(storage: &SubjectStorage) -> (&'static str, &'static str) {
    if storage.field.is_some() {
        (
            "m.profile_row_id",
            "CROSS JOIN entity_profile_member AS m ON m.entity_row_id = s.row_id AND m.known_to IS NULL",
        )
    } else {
        ("NULL", "")
    }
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
    let (profile_column, membership) = profile_join(storage);
    let order = storage.peer_order_columns();
    let mut select = db.prepare_cached(&format!(
        "SELECT {order}, {profile_column}, v.embedding FROM {} AS v
         JOIN {} AS s ON s.row_id = v.{} {membership}
         WHERE v.target_id = ? AND s.scope_id = ? AND s.known_from IS NOT NULL
           AND s.row_id <> ?{field_filter}",
        storage.vectors, storage.table, storage.foreign_key
    ))?;
    let mut rows = select.query(params![target, scope, saved_row])?;
    let mut peers = PeerVectors::new();
    while let Some(row) = rows.next()? {
        check()?;
        let peer = peers.entry(PeerOrder::read(row)?).or_insert(Peer {
            profile: row.get(3)?,
            chunks: Vec::new(),
        });
        peer.chunks.push(row.get(4)?);
    }
    Ok(peers)
}
