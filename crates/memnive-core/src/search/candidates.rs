use std::collections::HashMap;

use rusqlite::types::ToSql;
use rusqlite::{OptionalExtension, Params, Row, named_params};

use super::conditions::Filters;
use super::rank::{self, SemanticMatch};
use super::{DEFAULT_SIMILARITY, QueryVector, SearchInput, SearchOutput};
use crate::db::Reader;
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::ids::ScopeId;
use crate::knowledge::visibility::{open_at, published_at};
use crate::text::index::KnowledgeText;
use crate::text::lexical::LexicalMatch;
use crate::text::lexical::best_lexical_match;
use crate::types::RecordKind::{self, Claim, Entity, Memory, Topic};
use crate::vector::math;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Key {
    pub(super) kind: RecordKind,
    pub(super) row: i64,
}

impl Key {
    pub(super) const fn new(kind: RecordKind, row: i64) -> Self {
        Self { kind, row }
    }
}

#[derive(Default)]
struct Matches {
    lexical: Option<LexicalMatch>,
    semantic: Option<SemanticMatch>,
}

enum DirectEvidence<'a> {
    Text(&'a str),
    Vector {
        query: &'a [f32],
        embedding: &'a [u8],
        start: usize,
    },
}

pub(super) struct Candidate {
    pub(super) key: Key,
    pub(super) scope: ScopeId,
    pub(super) at: i64,
    pub(super) lexical: Option<LexicalMatch>,
    pub(super) semantic: Option<SemanticMatch>,
    pub(super) ranks: [Option<usize>; 3],
    pub(super) fused: f64,
    pub(super) unverified: bool,
}

pub(super) struct Snapshot<'a> {
    pub(super) reader: &'a Reader<'a>,
    pub(super) scopes: &'a str,
    pub(super) known_at: i64,
    pub(super) input: &'a SearchInput,
}

impl Snapshot<'_> {
    pub(super) fn search(
        &self,
        terms: &[String],
        expression: Option<&str>,
        limit: usize,
    ) -> Result<SearchOutput> {
        let query = self.input.query_vector.as_ref();
        let minimum = query
            .and_then(|q| q.min_similarity)
            .unwrap_or(DEFAULT_SIMILARITY);
        let query = query
            .map(|query| {
                self.target_registered(query)
                    .map(|registered| registered.then_some(query))
            })
            .transpose()?
            .flatten();
        let candidates = self.collect_candidates(terms, expression, query, minimum)?;
        let count = candidates.len() as u64;
        let mut hits = Vec::with_capacity(limit.min(candidates.len()));
        for candidate in candidates.into_iter().take(limit) {
            self.reader.check()?;
            hits.push(self.hit(candidate)?);
        }
        Ok(SearchOutput {
            hits,
            candidates: count,
            known_at: self.known_at,
        })
    }

    fn collect_candidates(
        &self,
        terms: &[String],
        expression: Option<&str>,
        query: Option<&QueryVector>,
        minimum: f64,
    ) -> Result<Vec<Candidate>> {
        let mut matches: HashMap<Key, Matches> = HashMap::new();
        let kinds = &self.input.scope.kinds;
        let mut accept = |key, evidence: DirectEvidence<'_>| {
            // All direct candidates pass here before lexical or Vector scoring.
            match evidence {
                DirectEvidence::Text(text) => {
                    if let Some(hit) = best_lexical_match(text, terms) {
                        let current = &mut matches.entry(key).or_default().lexical;
                        if current.as_ref().is_none_or(|old| old.score < hit.score) {
                            *current = Some(hit);
                        }
                    }
                }
                DirectEvidence::Vector {
                    query,
                    embedding,
                    start,
                } => {
                    let score = math::similarity(query, embedding)
                        .ok_or(Error::Corrupt("incomparable stored Vector"))?;
                    // A lexical hit can still report its measured similarity
                    // when the score is too low to earn a semantic rank.
                    if score >= minimum || matches.contains_key(&key) {
                        let current = &mut matches.entry(key).or_default().semantic;
                        if current.is_none_or(|old| {
                            score > old.score || (score == old.score && start < old.start)
                        }) {
                            *current = Some(SemanticMatch { score, start });
                        }
                    }
                }
            }
            Ok(())
        };
        for kind in [Memory, Claim, Topic, Entity] {
            self.reader.check()?;
            let is_entry = matches!(kind, Topic | Entity) && kinds.contains(&Claim);
            if !kinds.contains(&kind) && !is_entry {
                continue;
            }
            if let Some(expression) = expression {
                self.lexical(kind, expression, &mut accept)?;
            }
            if let Some(query) = query {
                self.semantic(kind, query, &mut accept)?;
            }
        }
        let related = if kinds.contains(&Claim) {
            let mut entries = Vec::new();
            for (&key, scores) in &matches {
                self.reader.check()?;
                if matches!(key.kind, Topic | Entity)
                    && let Some(entry) =
                        self.candidate(key, scores.lexical.clone(), scores.semantic)?
                {
                    entries.push(entry);
                }
            }
            rank::direct_ranks(self.reader, &mut entries, minimum)?;
            for entry in &mut entries {
                self.reader.check()?;
                entry.fuse();
            }
            rank::sort(&mut entries);
            self.related_claim_entry_ranks(&entries)?
        } else {
            HashMap::new()
        };
        for &key in related.keys() {
            self.reader.check()?;
            matches.entry(key).or_default();
        }

        let filters = Filters::new(self)?;
        let mut verified = Vec::new();
        let mut unverified = Vec::new();
        let period = self.input.period.unwrap_or_default();
        for (key, scores) in matches {
            self.reader.check()?;
            if !kinds.contains(&key.kind) || !filters.allows_relation(key) {
                continue;
            }
            let Some(mut candidate) = self.candidate(key, scores.lexical, scores.semantic)? else {
                continue;
            };
            if !period.contains(candidate.at)
                || (key.kind == Claim
                    && !self.input.scope.include_changed_claims
                    && !self.changes(key.row)?.is_empty())
            {
                continue;
            }
            let Some(is_unverified) = filters.unverified(self, key)? else {
                continue;
            };
            candidate.unverified = is_unverified;
            candidate.ranks[2] = related.get(&key).copied();
            if is_unverified {
                unverified.push(candidate);
            } else {
                verified.push(candidate);
            }
        }
        for group in [&mut verified, &mut unverified] {
            rank::direct_ranks(self.reader, group, minimum)?;
            if !related.is_empty() {
                rank::relation_ranks(self.reader, group)?;
            }
            for candidate in group.iter_mut() {
                self.reader.check()?;
                candidate.fuse();
            }
            rank::sort(group);
        }
        verified.append(&mut unverified);
        Ok(verified)
    }

    fn candidate(
        &self,
        key: Key,
        lexical: Option<LexicalMatch>,
        semantic: Option<SemanticMatch>,
    ) -> Result<Option<Candidate>> {
        let at = match key.kind {
            Memory => "coalesce(r.occurred_at, r.saved_at)",
            // CROSS JOIN fixes the order: the evidence of the Claim first. Left
            // to choose, SQLite walks every Memory of the Scope for each Claim.
            Claim => {
                "(SELECT max(coalesce(m.occurred_at, m.saved_at))
                       FROM claim_evidence AS e CROSS JOIN memory_input AS m ON m.row_id = e.input_row_id
                       WHERE e.claim_row_id = r.row_id AND m.scope_id = r.scope_id
                         AND m.saved_at <= :known_at)"
            }
            Topic | Entity => "r.known_from",
        };
        let sql = format!(
            "SELECT r.scope_id, {at} FROM {} AS r WHERE r.row_id = :row AND {}",
            table(key.kind),
            visible("r", key.kind)
        );
        let (scope, at): (_, Option<i64>) = self.reader.prepare_cached(&sql)?.query_row(
            named_params! { ":row": key.row, ":known_at": self.known_at },
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(at.map(|at| Candidate {
            key,
            scope,
            at,
            lexical,
            semantic,
            ranks: [None; 3],
            fused: 0.0,
            unverified: false,
        }))
    }

    fn target_registered(&self, query: &QueryVector) -> Result<bool> {
        let target = query.target;
        let stored: Option<(u32, u32)> = self
            .reader
            .prepare_cached("SELECT dimensions, max_chars FROM vector_target WHERE target_id = ?")?
            .query_row([target.id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        if stored.is_some_and(|stored| stored != (target.dimensions, target.max_chars)) {
            return Err(Error::VectorTargetMismatch);
        }
        if target.max_chars == 0 {
            return Err(Invalid::new("max_chars", InvalidReason::OutOfRange).into());
        }
        Ok(stored.is_some())
    }

    fn conditions_sql(&self, kind: RecordKind) -> String {
        let visible = visible("r", kind);
        let mut conditions = format!("{visible} AND {}", readable("r"));
        if kind == Memory {
            conditions.push_str(
                " AND (:from IS NULL OR coalesce(r.occurred_at, r.saved_at) >= :from)
                  AND (:to IS NULL OR coalesce(r.occurred_at, r.saved_at) < :to)",
            );
            if !self.input.scope.include_represented {
                use std::fmt::Write;
                write!(conditions,
                    " AND NOT EXISTS (
                        SELECT 1 FROM claim_evidence AS ce JOIN claim AS c ON c.row_id = ce.claim_row_id
                        WHERE ce.input_row_id = r.row_id AND c.scope_id = r.scope_id AND {}
                    )", published_at("c")
                ).expect("writing to a String cannot fail");
            }
        }
        conditions
    }

    fn lexical(
        &self,
        kind: RecordKind,
        expression: &str,
        accept: &mut impl FnMut(Key, DirectEvidence<'_>) -> Result<()>,
    ) -> Result<()> {
        let conditions = self.conditions_sql(kind);
        let index = "knowledge_fts JOIN knowledge_text AS k ON k.row_id = knowledge_fts.rowid";
        let by_index = |text: &str, fields: &str| {
            format!("SELECT r.row_id, {text} FROM {index}
                     JOIN {} AS r ON r.row_id = k.record_row_id
                     WHERE knowledge_fts MATCH :expression AND k.kind IN ({fields}) AND {conditions}",
                    table(kind))
        };
        let sql = match kind {
            Memory => format!(
                "SELECT r.row_id, r.body FROM memory_fts
                 JOIN memory_input AS r ON r.row_id = memory_fts.rowid
                 WHERE memory_fts MATCH :expression AND {conditions}"
            ),
            Claim => by_index("r.text", &format!("'{}'", KnowledgeText::Claim.as_str())),
            Topic => by_index(
                "r.title",
                &format!("'{}'", KnowledgeText::TopicTitle.as_str()),
            ),
            Entity => {
                let [name, desc, profile_name, profile_desc] = [
                    KnowledgeText::EntityName,
                    KnowledgeText::EntityDescription,
                    KnowledgeText::ProfileName,
                    KnowledgeText::ProfileDescription,
                ]
                .map(KnowledgeText::as_str);
                let entities = by_index(
                    &format!("CASE k.kind WHEN '{name}' THEN r.name ELSE r.description END"),
                    &format!("'{name}', '{desc}'"),
                );
                format!(
                    "{entities}
                     UNION ALL
                     SELECT r.row_id, CASE k.kind WHEN '{profile_name}' THEN p.name ELSE p.description END
                     FROM {index}
                     JOIN entity_profile AS p ON p.row_id = k.record_row_id
                     JOIN entity_profile_member AS m ON m.profile_row_id = p.row_id
                     JOIN entity AS r ON r.row_id = m.entity_row_id AND r.scope_id = p.scope_id
                     WHERE knowledge_fts MATCH :expression AND k.kind IN ('{profile_name}', '{profile_desc}')
                       AND {} AND {conditions}",
                    open_at("p")
                )
            }
        };
        let period = self.input.period.unwrap_or_default();
        let mut bindings = self.candidate_params(kind, &period);
        bindings.push((":expression", &expression));
        let mut statement = self.reader.prepare_cached(&sql)?;
        let mut rows = statement.query(bindings.as_slice())?;
        while let Some(row) = rows.next()? {
            self.reader.check()?;
            let text: String = row.get(1)?;
            accept(Key::new(kind, row.get(0)?), DirectEvidence::Text(&text))?;
        }
        Ok(())
    }

    fn semantic(
        &self,
        kind: RecordKind,
        query: &QueryVector,
        accept: &mut impl FnMut(Key, DirectEvidence<'_>) -> Result<()>,
    ) -> Result<()> {
        let (vector_table, foreign_key) = match kind {
            Memory => ("memory_vector", "input_row_id"),
            Claim => ("claim_vector", "claim_row_id"),
            Entity => ("entity_vector", "entity_row_id"),
            Topic => return Ok(()),
        };
        let sql = format!(
            "SELECT r.row_id, v.start_char, v.embedding
             FROM {vector_table} AS v JOIN {} AS r ON r.row_id = v.{foreign_key}
             WHERE v.target_id = :target AND {}",
            table(kind),
            self.conditions_sql(kind)
        );
        let period = self.input.period.unwrap_or_default();
        let mut bindings = self.candidate_params(kind, &period);
        bindings.push((":target", &query.target.id));
        let mut statement = self.reader.prepare_cached(&sql)?;
        let mut rows = statement.query(bindings.as_slice())?;
        while let Some(row) = rows.next()? {
            self.reader.check()?;
            let embedding: Vec<u8> = row.get(2)?;
            accept(
                Key::new(kind, row.get(0)?),
                DirectEvidence::Vector {
                    query: &query.vector,
                    embedding: &embedding,
                    start: row.get::<_, u32>(1)? as usize,
                },
            )?;
        }
        Ok(())
    }

    fn candidate_params<'a>(
        &'a self,
        kind: RecordKind,
        period: &'a crate::types::Period,
    ) -> Vec<(&'static str, &'a dyn ToSql)> {
        let mut params: Vec<(&str, &dyn ToSql)> =
            vec![(":known_at", &self.known_at), (":scopes", &self.scopes)];
        if kind == Memory {
            params.extend([(":from", &period.from as &dyn ToSql), (":to", &period.to)]);
        }
        params
    }

    pub(super) fn collect<T>(
        &self,
        sql: &str,
        params: impl Params,
        read: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        let mut statement = self.reader.prepare_cached(sql)?;
        let mut values = Vec::new();
        for row in statement.query_map(params, read)? {
            self.reader.check()?;
            values.push(row?);
        }
        Ok(values)
    }
}

pub(super) fn readable(alias: &str) -> String {
    format!("{alias}.scope_id IN (SELECT unhex(value, '-') FROM json_each(:scopes))")
}

pub(super) fn visible(alias: &str, kind: RecordKind) -> String {
    match kind {
        Memory => format!("{alias}.saved_at <= :known_at"),
        Claim | Entity | Topic => published_at(alias),
    }
}

pub(super) const fn table(kind: RecordKind) -> &'static str {
    match kind {
        Memory => "memory_input",
        Claim => "claim",
        Topic => "topic",
        Entity => "entity",
    }
}
