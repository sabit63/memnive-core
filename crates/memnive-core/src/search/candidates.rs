use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use rusqlite::types::ToSql;
use rusqlite::{OptionalExtension, Params, Row, named_params};

use super::conditions::Filters;
use super::hits::ClaimTimes;
use super::rank::{self, Channel, OverlapScore, ProximityScore, SemanticMatch};
use super::relations::RelationEntry;
use super::{
    DEFAULT_SIMILARITY, LexicalFilter, QueryVector, RankOptions, RecencyAxis, SearchInput,
    SearchOutput, SearchValidity, SemanticSearch,
};
use crate::db::Reader;
use crate::error::{Error, Result};
use crate::find::source_tag_sql;
use crate::ids::ScopeId;
use crate::knowledge::ProfileView;
use crate::knowledge::visibility::{open_at, published_at};
use crate::text::index::{Combine, KnowledgeText, match_expression};
use crate::text::lexical::{LexicalMatch, PassageMatch, scan_lexical_passages};
use crate::types::Period;
use crate::types::RecordKind::{self, Claim, Entity, Memory, Topic};
use crate::vector::math;

// Start with this Claim's evidence so SQLite need not scan every Memory in its Scope.
const VISIBLE_CLAIM_EVIDENCE: &str =
    "FROM claim_evidence AS e CROSS JOIN memory_input AS m ON m.row_id = e.input_row_id
     WHERE e.claim_row_id = r.row_id AND m.scope_id = r.scope_id AND m.saved_at <= :known_at";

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

#[derive(Clone, Default)]
struct Matches {
    lexical: Option<LexicalMatch>,
    weak_lexical: bool,
    semantic: Option<SemanticMatch>,
    // An Entity matched by its name, an alias or its profile's name, not only by its description.
    profile_wide_entry: bool,
}

#[derive(Default)]
struct DocLexical {
    matched_terms: Vec<usize>,
    passages: Vec<PassageMatch>,
}

impl DocLexical {
    fn add(&mut self, passage: PassageMatch) {
        for &idx in &passage.term_indices {
            if !self.matched_terms.contains(&idx) {
                self.matched_terms.push(idx);
            }
        }
        if !self
            .passages
            .iter()
            .any(|p| p.term_indices == passage.term_indices)
        {
            self.passages.push(passage);
        }
    }

    fn count_terms(&self, df: &mut [usize]) {
        for &idx in &self.matched_terms {
            df[idx] += 1;
        }
    }
}

struct CollectedMatches {
    direct: HashMap<Key, Matches>,
    // None when every candidate passes the lexical filter, including successors.
    covered: Option<HashSet<Key>>,
}

const SMALL_CORPUS_MAX: i64 = 10;
const HIGH_IDF_RATIO: f64 = 0.85;

struct ObservedIdf {
    total: f64,
    max: f64,
}

impl ObservedIdf {
    fn new(weights: &[f64], df: &[usize]) -> Option<Self> {
        // Unseen terms still affect passage scores, but cannot distinguish documents.
        let mut observed: Vec<_> = weights
            .iter()
            .zip(df)
            .filter_map(|(&weight, &count)| (count > 0).then_some(weight))
            .collect();
        let total = sum_idf_weights(&mut observed);
        let max = *observed.last()?;
        (observed.len() >= 2).then_some(Self { total, max })
    }

    fn is_weak(&self, matched_weights: &mut [f64]) -> bool {
        let matched_weight = sum_idf_weights(matched_weights);
        let has_high_idf = matched_weights
            .last()
            .is_some_and(|&w| w >= self.max * HIGH_IDF_RATIO);
        matched_weight < self.total * 0.5 && !has_high_idf
    }
}

pub(super) struct Candidate {
    pub(super) key: Key,
    pub(super) scope: ScopeId,
    pub(super) at: i64,
    pub(super) known_from: i64,
    pub(super) lexical: Option<LexicalMatch>,
    pub(super) weak_lexical: bool,
    pub(super) profile_wide_entry: bool,
    pub(super) relation: Option<RelationEntry>,
    pub(super) semantic: Option<SemanticMatch>,
    pub(super) rerank: Option<super::rerank::BestChunk>,
    pub(super) claim_times: Option<ClaimTimes>,
    pub(super) overlap: Option<OverlapScore>,
    pub(super) recency: Option<u128>,
    pub(super) proximity: Option<ProximityScore>,
    pub(super) ranks: [Option<usize>; Channel::COUNT],
    pub(super) fused: f64,
    pub(super) unverified: bool,
}

pub(super) struct Snapshot<'a> {
    pub(super) reader: &'a Reader<'a>,
    pub(super) scopes: &'a str,
    pub(super) environments: Option<&'a str>,
    pub(super) conversations: Option<&'a str>,
    pub(super) known_at: i64,
    pub(super) input: &'a SearchInput,
    pub(super) query_vector: Option<&'a QueryVector>,
    pub(super) lexical_filter: Option<LexicalFilter>,
    pub(super) options: RankOptions,
}

impl Snapshot<'_> {
    pub(super) fn search(
        &self,
        terms: &[String],
        expression: Option<&str>,
        limit: usize,
        semantic: SemanticSearch,
    ) -> Result<SearchOutput> {
        let (hits, candidates) =
            self.search_hits(terms, expression, limit, |candidate, profiles| {
                self.hit(candidate, profiles)
            })?;
        Ok(SearchOutput {
            hits,
            candidates,
            known_at: self.known_at,
            semantic,
        })
    }

    #[cfg(any(test, feature = "testing"))]
    pub(super) fn search_explain(
        &self,
        terms: &[String],
        expression: Option<&str>,
        limit: usize,
        semantic: SemanticSearch,
    ) -> Result<super::SearchExplainOutput> {
        let weights =
            Channel::ALL.map(|ch| ch.weight(self.options.rerank.map_or(0.0, |p| p.channel_weight)));
        let (hits, candidates) =
            self.search_hits(terms, expression, limit, |candidate, profiles| {
                let fused = candidate.fused;
                let channels = explain_channels(&candidate, weights);
                let hit = self.hit(candidate, profiles)?;
                Ok(super::SearchExplainHit {
                    hit,
                    fused,
                    channels,
                })
            })?;
        Ok(super::SearchExplainOutput {
            hits,
            candidates,
            known_at: self.known_at,
            semantic,
        })
    }

    fn search_hits<T>(
        &self,
        terms: &[String],
        expression: Option<&str>,
        limit: usize,
        mut make_hit: impl FnMut(Candidate, &mut HashMap<i64, ProfileView>) -> Result<T>,
    ) -> Result<(Vec<T>, u64)> {
        let candidates = self.search_candidates(terms, expression)?;
        let count = candidates.len() as u64;
        let mut profiles = HashMap::new();
        let mut hits = Vec::with_capacity(limit.min(candidates.len()));
        for candidate in candidates.into_iter().take(limit) {
            self.reader.check()?;
            hits.push(make_hit(candidate, &mut profiles)?);
        }
        Ok((hits, count))
    }

    fn search_candidates(
        &self,
        terms: &[String],
        expression: Option<&str>,
    ) -> Result<Vec<Candidate>> {
        let minimum = self.input.min_similarity.unwrap_or(DEFAULT_SIMILARITY);
        let query = self
            .query_vector
            .map(|query| {
                crate::vector::target_registered(self.reader, &query.target)
                    .map(|registered| registered.then_some(query))
            })
            .transpose()?
            .flatten();
        if self
            .input
            .known_since
            .is_some_and(|since| since >= self.known_at)
        {
            return Ok(Vec::new());
        }
        let matches = self.collect_matches(terms, expression, query, minimum)?;
        let entry_ranks = self.claim_entry_ranks(&matches.direct, minimum)?;
        let mut ranked = self.rank_candidates(matches.direct, &entry_ranks, minimum, query)?;
        // Preserve the full pool for ranking and conversation propagation.
        if let Some(covered) = matches.covered {
            ranked.retain(|candidate| {
                covered.contains(&candidate.key)
                    || (query.is_some()
                        && candidate.semantic.is_some_and(|hit| hit.score >= minimum))
            });
        }
        Ok(ranked)
    }

    fn covered_memories(
        &self,
        docs: &HashMap<Key, DocLexical>,
        terms: &[String],
    ) -> Result<Option<HashSet<Key>>> {
        let Some(filter) = self.lexical_filter.filter(|f| f.min_coverage > 0.0) else {
            return Ok(None);
        };
        if docs.is_empty() {
            return Ok(Some(HashSet::new()));
        }
        // Count each visible Memory once per term, without reading excluded bodies.
        let mut count = self.reader.prepare_cached(&format!(
            "SELECT COUNT(*) FROM memory_fts
             JOIN memory_input AS r ON r.row_id = memory_fts.rowid
             WHERE memory_fts MATCH :term AND {}",
            scope_conditions(Memory)
        ))?;
        let mut df = Vec::with_capacity(terms.len());
        for term in terms {
            self.reader.check()?;
            let expression = match_expression(std::slice::from_ref(term), Combine::Any);
            df.push(count.query_row(
                named_params! { ":scopes": self.scopes, ":known_at": self.known_at, ":term": expression },
                |row| row.get::<_, i64>(0),
            )?);
        }
        if df.iter().all(|&count| count == 0) {
            return Ok(Some(HashSet::new()));
        }
        let sql = format!(
            "SELECT COUNT(*) FROM memory_input AS r WHERE {}",
            scope_conditions(Memory)
        );
        let population: i64 = self.reader.prepare_cached(&sql)?.query_row(
            named_params! { ":scopes": self.scopes, ":known_at": self.known_at },
            |row| row.get(0),
        )?;
        let selective: Vec<_> = df
            .iter()
            .map(|&count| {
                count > 0
                    && (population <= SMALL_CORPUS_MAX
                        || (count - 1) as f64 / (population - 1) as f64 <= filter.max_prevalence)
            })
            .collect();
        let mut covered = HashSet::new();
        for (&key, doc) in docs {
            self.reader.check()?;
            // The passage with maximum selective coverage can differ from the IDF winner.
            if doc.passages.iter().any(|passage| {
                let count = passage
                    .term_indices
                    .iter()
                    .filter(|&&idx| selective[idx])
                    .count();
                count as f64 / terms.len() as f64 >= filter.min_coverage
            }) {
                covered.insert(key);
            }
        }
        Ok(Some(covered))
    }

    fn collect_matches(
        &self,
        terms: &[String],
        expression: Option<&str>,
        query: Option<&QueryVector>,
        minimum: f64,
    ) -> Result<CollectedMatches> {
        let mut matches: HashMap<Key, Matches> = HashMap::new();
        let mut lexical_docs: HashMap<Key, DocLexical> = HashMap::new();
        let term_index: HashMap<&str, usize> = terms
            .iter()
            .enumerate()
            .map(|(idx, term)| (term.as_str(), idx))
            .collect();
        let kinds = &self.input.scope.kinds;

        for kind in [Memory, Claim, Topic, Entity] {
            self.reader.check()?;
            if self.conversations.is_some() && kind != Memory {
                continue;
            }
            let is_entry = matches!(kind, Topic | Entity) && kinds.contains(&Claim);
            if !kinds.contains(&kind) && !is_entry {
                continue;
            }
            if let Some(expression) = expression {
                self.lexical(kind, expression, &mut |key, text, profile_wide| {
                    for passage in scan_lexical_passages(text, &term_index, || self.reader.check())
                    {
                        lexical_docs.entry(key).or_default().add(passage?);
                        if profile_wide {
                            matches.entry(key).or_default().profile_wide_entry = true;
                        }
                    }
                    Ok(())
                })?;
            }
            if let Some(query) = query {
                self.collect_semantic(kind, query, minimum, &lexical_docs, &mut matches)?;
            }
        }

        // Keep IDF local to candidates even when the prevalence corpus is larger.
        let mut df = vec![0; terms.len()];
        if self.options.idf && terms.len() > 1 {
            for doc in lexical_docs.values() {
                self.reader.check()?;
                doc.count_terms(&mut df);
            }
        }
        let covered = self.covered_memories(&lexical_docs, terms)?;
        self.score_lexical(lexical_docs, &df, &mut matches)?;
        Ok(CollectedMatches {
            direct: matches,
            covered,
        })
    }

    fn collect_semantic(
        &self,
        kind: RecordKind,
        query: &QueryVector,
        minimum: f64,
        lexical_docs: &HashMap<Key, DocLexical>,
        matches: &mut HashMap<Key, Matches>,
    ) -> Result<()> {
        self.semantic(kind, query, &mut |key, embedding, start, name_field| {
            let score = math::similarity(&query.vector, embedding)
                .ok_or(Error::Corrupt("incomparable stored Vector"))?;
            // A lexical hit can still report its measured similarity
            // when the score is too low to earn a semantic rank.
            if score >= minimum || lexical_docs.contains_key(&key) || matches.contains_key(&key) {
                if name_field && score >= minimum {
                    matches.entry(key).or_default().profile_wide_entry = true;
                }
                let current = &mut matches.entry(key).or_default().semantic;
                if current.is_none_or(|old| {
                    score > old.score || (score == old.score && start < old.start)
                }) {
                    *current = Some(SemanticMatch { score, start });
                }
            }
            Ok(())
        })
    }

    fn score_lexical(
        &self,
        lexical_docs: HashMap<Key, DocLexical>,
        df: &[usize],
        matches: &mut HashMap<Key, Matches>,
    ) -> Result<()> {
        let n_matched = lexical_docs.len();
        let use_idf = self.options.idf && df.len() > 1 && n_matched > 0;
        let (term_weights, observed) = if use_idf {
            let weights: Vec<_> = df
                .iter()
                .map(|&count| ((n_matched + 1) as f64 / (count + 1) as f64).ln() + 1.0)
                .collect();
            let observed = ObservedIdf::new(&weights, df);
            (weights, observed)
        } else {
            (vec![1.0; df.len()], None)
        };
        let mut weights_to_sum = term_weights.clone();
        let total_weight = sum_idf_weights(&mut weights_to_sum);

        for (key, doc) in lexical_docs {
            self.reader.check()?;
            let mut best: Option<LexicalMatch> = None;
            for passage in doc.passages {
                let score = if passage.term_indices.len() == df.len() {
                    1.0
                } else {
                    weights_to_sum.clear();
                    weights_to_sum
                        .extend(passage.term_indices.iter().map(|&idx| term_weights[idx]));
                    let matched_weight = sum_idf_weights(&mut weights_to_sum);
                    (matched_weight / total_weight).min(1.0)
                };
                if best.as_ref().is_none_or(|old| score > old.score) {
                    best = Some(LexicalMatch {
                        score,
                        start: passage.start,
                        end: passage.end,
                    });
                }
            }
            if let Some(hit) = best {
                let scores = matches.entry(key).or_default();
                scores.lexical = Some(hit);
                if let Some(observed) = &observed {
                    // Every term in the document contributed to df, across all passages.
                    weights_to_sum.clear();
                    weights_to_sum.extend(doc.matched_terms.iter().map(|&idx| term_weights[idx]));
                    scores.weak_lexical = observed.is_weak(&mut weights_to_sum);
                }
            }
        }

        Ok(())
    }

    fn claim_entry_ranks(
        &self,
        matches: &HashMap<Key, Matches>,
        minimum: f64,
    ) -> Result<HashMap<Key, RelationEntry>> {
        if !self.input.scope.kinds.contains(&Claim) {
            return Ok(HashMap::new());
        }
        let mut topic_entity_entries = Vec::new();
        for (&key, scores) in matches {
            self.reader.check()?;
            if matches!(key.kind, Topic | Entity)
                && let Some(entry) = self.candidate(key, scores.clone(), None)?
            {
                topic_entity_entries.push(entry);
            }
        }

        rank::direct_ranks(
            self.reader,
            &mut topic_entity_entries,
            minimum,
            self.options.tied_direct_ranks,
        )?;
        rank::fuse_and_sort(self.reader, &mut topic_entity_entries, Candidate::fuse)?;
        self.related_claim_entry_ranks(&topic_entity_entries)
    }

    fn rank_candidates(
        &self,
        mut matches: HashMap<Key, Matches>,
        related: &HashMap<Key, RelationEntry>,
        minimum: f64,
        query: Option<&QueryVector>,
    ) -> Result<Vec<Candidate>> {
        for &key in related.keys() {
            self.reader.check()?;
            matches.entry(key).or_default();
        }

        let filters = Filters::new(self)?;
        let mut verified = Vec::new();
        let mut unverified = Vec::new();
        let period = self.input.period.unwrap_or_default();
        let overlap_spec = match self.input.conditions.validity {
            Some(SearchValidity::Period { range, mode }) if self.options.period_overlap => {
                Some((range, mode))
            }
            _ => None,
        };
        let (recency_axis, near_time) = if self.options.temporal_ranking {
            (self.input.ranking.recency, self.input.ranking.near_time)
        } else {
            (None, None)
        };
        let needs_claim_times = matches!(
            recency_axis,
            Some(RecencyAxis::ValidFrom | RecencyAxis::Expiry)
        ) || near_time.is_some();
        for (key, scores) in matches {
            self.reader.check()?;
            let Some(mut candidate) = self.filtered_candidate(key, scores, &filters, &period)?
            else {
                continue;
            };
            if key.kind == Claim && needs_claim_times && candidate.claim_times.is_none() {
                candidate.claim_times = Some(self.claim_times(key.row, candidate.scope)?);
            }
            candidate.relation = related.get(&key).copied();
            if let Some((range, mode)) = overlap_spec
                && let Some(times) = &candidate.claim_times
            {
                candidate.overlap =
                    rank::compute_overlap(range, mode, &times.valid_from, &times.valid_to);
            }
            if candidate.unverified {
                unverified.push(candidate);
            } else {
                verified.push(candidate);
            }
        }
        for group in [&mut verified, &mut unverified] {
            rank::direct_ranks(self.reader, group, minimum, self.options.tied_direct_ranks)?;
            if !related.is_empty() {
                rank::relation_ranks(self.reader, group)?;
            }
            if overlap_spec.is_some() {
                rank::overlap_ranks(self.reader, group)?;
            }
            self.temporal_ranks(group)?;
            rank::fuse_and_sort(self.reader, group, Candidate::fuse)?;
            if let Some(params) = self.options.rerank {
                self.rerank_memory_slots(group, query, &filters, params)?;
            }
        }
        verified.append(&mut unverified);
        Ok(verified)
    }

    /// Rank time preferences within the supplied group, including any newly added successors.
    pub(super) fn temporal_ranks(&self, group: &mut [Candidate]) -> Result<()> {
        if !self.options.temporal_ranking {
            return Ok(());
        }
        if let Some(axis) = self.input.ranking.recency {
            for candidate in &mut *group {
                candidate.recency = rank::compute_recency(
                    axis,
                    self.known_at,
                    self.input.conditions.validity,
                    candidate,
                );
            }
            rank::recency_ranks(self.reader, group)?;
        }
        if let Some(target) = self.input.ranking.near_time {
            for candidate in &mut *group {
                candidate.proximity = rank::compute_proximity(target, candidate);
            }
            rank::proximity_ranks(self.reader, group)?;
        }
        Ok(())
    }

    /// Select the immediate visible successor before applying eligibility filters.
    pub(super) fn successor(
        &self,
        source: &Candidate,
        filters: &Filters<'_>,
    ) -> Result<Option<Candidate>> {
        let sql = format!(
            "SELECT r.row_id FROM memory_input AS r WHERE r.row_id = (
                SELECT n.row_id FROM memory_input AS n
                WHERE n.scope_id = :scope AND n.conversation_id =
                    (SELECT conversation_id FROM memory_input WHERE row_id = :row)
                  AND n.saved_at <= :known_at
                  AND coalesce(n.occurred_at, n.saved_at) >= :at
                  AND (coalesce(n.occurred_at, n.saved_at), n.row_id) > (:at, :row)
                ORDER BY coalesce(n.occurred_at, n.saved_at), n.row_id LIMIT 1
            ) AND {}",
            self.conditions_sql(Memory)
        );
        let period = self.input.period.unwrap_or_default();
        let mut bindings = self.candidate_params(Memory);
        bindings.extend([
            (":scope", &source.scope as &dyn ToSql),
            (":row", &source.key.row),
            (":at", &source.at),
        ]);
        let row = self
            .reader
            .prepare_cached(&sql)?
            .query_row(bindings.as_slice(), |row| row.get(0))
            .optional()?;
        match row {
            Some(row) => {
                self.filtered_candidate(Key::new(Memory, row), Matches::default(), filters, &period)
            }
            None => Ok(None),
        }
    }

    fn filtered_candidate(
        &self,
        key: Key,
        scores: Matches,
        filters: &Filters<'_>,
        period: &Period,
    ) -> Result<Option<Candidate>> {
        if !self.input.scope.kinds.contains(&key.kind) || !filters.allows_relation(key) {
            return Ok(None);
        }
        if let Some(tag) = &self.input.source_tag {
            let sql = format!(
                "SELECT EXISTS (SELECT 1 FROM {} AS r WHERE r.row_id = :row AND {} AND {})",
                table(key.kind),
                visible("r", key.kind),
                source_tag_sql(key.kind, "r")
            );
            let matches: bool = self.reader.prepare_cached(&sql)?.query_row(
                named_params! { ":row": key.row, ":source_tag": tag, ":known_at": self.known_at },
                |row| row.get(0),
            )?;
            if !matches {
                return Ok(None);
            }
        }
        let Some(mut candidate) = self.candidate(key, scores, self.environments)? else {
            return Ok(None);
        };
        if self
            .input
            .known_since
            .is_some_and(|since| candidate.known_from <= since)
            || !period.contains(candidate.at)
        {
            return Ok(None);
        }
        let Some(unverified) = filters.unverified(self, &mut candidate)? else {
            return Ok(None);
        };
        candidate.unverified = unverified;
        Ok(Some(candidate))
    }

    fn candidate(
        &self,
        key: Key,
        scores: Matches,
        environments: Option<&str>,
    ) -> Result<Option<Candidate>> {
        let at = match key.kind {
            Memory => format_args!("coalesce(r.occurred_at, r.saved_at)"),
            Claim => format_args!(
                "(SELECT max(coalesce(m.occurred_at, m.saved_at)) {VISIBLE_CLAIM_EVIDENCE})"
            ),
            Topic | Entity => format_args!("r.known_from"),
        };
        let known_from = match key.kind {
            Memory => "r.saved_at",
            Claim | Topic | Entity => "r.known_from",
        };
        let mut params: Vec<(&str, &dyn ToSql)> =
            vec![(":row", &key.row), (":known_at", &self.known_at)];
        // Profile traversal can add a Claim that bypassed the direct match filters.
        let (filter, binding) = crate::environment::bind_filter(environments);
        if let Some((name, ref ids)) = binding {
            params.push((name, ids));
        }
        let sql = format!(
            "SELECT r.scope_id, {at}, {known_from} FROM {} AS r WHERE r.row_id = :row AND {}{filter}",
            table(key.kind),
            visible("r", key.kind)
        );
        let Some((scope, at, known_from)) = self
            .reader
            .prepare_cached(&sql)?
            .query_row(params.as_slice(), |row| {
                Ok((row.get(0)?, row.get::<_, Option<i64>>(1)?, row.get(2)?))
            })
            .optional()?
        else {
            return Ok(None);
        };
        Ok(at.map(|at| Candidate {
            key,
            scope,
            at,
            known_from,
            lexical: scores.lexical,
            weak_lexical: scores.weak_lexical,
            profile_wide_entry: scores.profile_wide_entry,
            relation: None,
            semantic: scores.semantic,
            rerank: None,
            claim_times: None,
            overlap: None,
            recency: None,
            proximity: None,
            ranks: [None; Channel::COUNT],
            fused: 0.0,
            unverified: false,
        }))
    }

    fn conditions_sql(&self, kind: RecordKind) -> String {
        let mut conditions = scope_conditions(kind);
        if matches!(kind, Memory | Claim) && self.environments.is_some() {
            conditions.push_str(crate::environment::FILTER_SQL);
        }
        if kind == Memory {
            conditions.push_str(
                " AND (:from IS NULL OR coalesce(r.occurred_at, r.saved_at) >= :from)
                  AND (:to IS NULL OR coalesce(r.occurred_at, r.saved_at) < :to)",
            );
            if self.conversations.is_some() {
                conditions.push_str(
                    " AND (r.scope_id, r.conversation_id) IN (
                        SELECT unhex(json_extract(value, '$[0]'), '-'),
                               unhex(json_extract(value, '$[1]'), '-')
                        FROM json_each(:conversations)
                    )",
                );
            }
            if !self.input.scope.include_represented {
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
        accept: &mut impl FnMut(Key, &str, bool) -> Result<()>,
    ) -> Result<()> {
        let conditions = self.conditions_sql(kind);
        let index = "knowledge_fts JOIN knowledge_text AS k ON k.row_id = knowledge_fts.rowid";
        let by_index = |text: &str, fields: &str, wide: &str| {
            format!("SELECT r.row_id, {text}, {wide} FROM {index}
                     JOIN {} AS r ON r.row_id = k.record_row_id
                     WHERE knowledge_fts MATCH :expression AND k.kind IN ({fields}) AND {conditions}",
                    table(kind))
        };
        let sql = match kind {
            Memory => format!(
                "SELECT r.row_id, r.body, 0 FROM memory_fts
                 JOIN memory_input AS r ON r.row_id = memory_fts.rowid
                 WHERE memory_fts MATCH :expression AND {conditions}"
            ),
            Claim => by_index(
                "r.text",
                &format!("'{}'", KnowledgeText::Claim.as_str()),
                "0",
            ),
            Topic => by_index(
                "r.title",
                &format!("'{}'", KnowledgeText::TopicTitle.as_str()),
                "0",
            ),
            Entity => {
                let [name, desc, alias, profile_name] = [
                    KnowledgeText::EntityName,
                    KnowledgeText::EntityDescription,
                    KnowledgeText::EntityAlias,
                    KnowledgeText::ProfileName,
                ]
                .map(KnowledgeText::as_str);
                let entities = by_index(
                    &format!("CASE k.kind WHEN '{name}' THEN r.name ELSE r.description END"),
                    &format!("'{name}', '{desc}'"),
                    &format!("k.kind = '{name}'"),
                );
                format!(
                    "{entities}
                     UNION ALL
                     SELECT r.row_id, a.name, 1
                     FROM {index}
                     JOIN entity_alias AS a ON a.row_id = k.record_row_id
                     JOIN entity AS r ON r.row_id = a.entity_row_id
                     WHERE knowledge_fts MATCH :expression AND k.kind = '{alias}' AND {conditions}
                     UNION ALL
                     SELECT r.row_id, n.name, 1
                     FROM {index}
                     CROSS JOIN entity_profile_name AS n ON n.row_id = k.record_row_id
                     CROSS JOIN entity_profile AS p ON p.row_id = n.profile_row_id
                     CROSS JOIN entity_profile_member AS m ON m.profile_row_id = p.row_id
                     CROSS JOIN entity AS r ON r.row_id = m.entity_row_id AND r.scope_id = p.scope_id
                     WHERE knowledge_fts MATCH :expression AND k.kind = '{profile_name}'
                       AND {} AND {} AND {conditions}",
                    open_at("n"), open_at("m"),
                )
            }
        };
        let mut bindings = self.candidate_params(kind);
        bindings.push((":expression", &expression));
        let mut statement = self.reader.prepare_cached(&sql)?;
        let mut rows = statement.query(bindings.as_slice())?;
        while let Some(row) = rows.next()? {
            self.reader.check()?;
            let text: String = row.get(1)?;
            accept(Key::new(kind, row.get(0)?), &text, row.get(2)?)?;
        }
        Ok(())
    }

    fn semantic(
        &self,
        kind: RecordKind,
        query: &QueryVector,
        accept: &mut impl FnMut(Key, &[u8], usize, bool) -> Result<()>,
    ) -> Result<()> {
        let (vector_table, foreign_key) = match kind {
            Memory => ("memory_vector", "input_row_id"),
            Claim => ("claim_vector", "claim_row_id"),
            Entity => ("entity_vector", "entity_row_id"),
            Topic => return Ok(()),
        };
        let named = if kind == Entity {
            "v.field = 'name'"
        } else {
            "0"
        };
        let conditions = self.conditions_sql(kind);
        let mut sql = format!(
            "SELECT r.row_id, v.start_char, v.embedding, {named}
             FROM {vector_table} AS v JOIN {} AS r ON r.row_id = v.{foreign_key}
             WHERE v.target_id = :target AND {conditions}",
            table(kind)
        );
        if kind == Entity {
            write!(
                sql,
                " UNION ALL
                  SELECT r.row_id, v.start_char, v.embedding, 1
                  FROM entity_alias_vector AS v
                  JOIN entity_alias AS a ON a.row_id = v.alias_row_id
                  JOIN entity AS r ON r.row_id = a.entity_row_id
                  WHERE v.target_id = :target AND {conditions}"
            )
            .expect("writing to a String cannot fail");
        }
        let mut bindings = self.candidate_params(kind);
        bindings.push((":target", &query.target.id));
        let mut statement = self.reader.prepare_cached(&sql)?;
        let mut rows = statement.query(bindings.as_slice())?;
        while let Some(row) = rows.next()? {
            self.reader.check()?;
            let embedding = row.get_ref(2)?.as_blob().map_err(rusqlite::Error::from)?;
            accept(
                Key::new(kind, row.get(0)?),
                embedding,
                row.get::<_, u32>(1)? as usize,
                row.get(3)?,
            )?;
        }
        Ok(())
    }

    fn candidate_params(&self, kind: RecordKind) -> Vec<(&'static str, &dyn ToSql)> {
        let mut params: Vec<(&str, &dyn ToSql)> =
            vec![(":known_at", &self.known_at), (":scopes", &self.scopes)];
        if matches!(kind, Memory | Claim)
            && let Some(ids) = &self.environments
        {
            params.push((":environments", ids));
        }
        if kind == Memory {
            if let Some(conversations) = &self.conversations {
                params.push((":conversations", conversations));
            }
            let period = self.input.period.as_ref().unwrap_or(&Period {
                from: None,
                to: None,
            });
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

fn scope_conditions(kind: RecordKind) -> String {
    format!("{} AND {}", visible("r", kind), readable("r"))
}

// Equal weight multisets must tie regardless of query term order.
fn sum_idf_weights(weights: &mut [f64]) -> f64 {
    weights.sort_unstable_by(f64::total_cmp);
    weights.iter().sum()
}

#[cfg(any(test, feature = "testing"))]
fn explain_channels(
    candidate: &Candidate,
    base_weights: [f64; Channel::COUNT],
) -> Vec<super::ChannelContribution> {
    let weights = candidate.effective_weights(base_weights);
    let mut contributions = Vec::new();
    for channel in Channel::ALL {
        let idx = channel.index();
        let weight = weights[idx];
        if weight <= 0.0 {
            continue;
        }
        let Some(rank) = candidate.ranks[idx] else {
            continue;
        };
        let (raw_score, secondary_score) = match channel {
            Channel::Lexical => (candidate.lexical.as_ref().map(|hit| hit.score), None),
            Channel::Semantic => (candidate.semantic.map(|hit| hit.score), None),
            Channel::Relation => (None, None),
            Channel::Rerank => (candidate.rerank.map(|best| best.score), None),
            Channel::Overlap => match candidate.overlap {
                Some(overlap) => match overlap.mode {
                    super::ValidPeriodMode::Overlap => {
                        (Some(overlap.coverage()), Some(overlap.tightness()))
                    }
                    super::ValidPeriodMode::Covers => (Some(overlap.tightness()), None),
                },
                None => (None, None),
            },
            Channel::Recency => (candidate.recency.map(rank::recency_decay), None),
            Channel::Proximity => match candidate.proximity {
                Some(proximity) => (
                    Some(proximity.distance as f64),
                    proximity.occurred_distance.map(|d| d as f64),
                ),
                None => (None, None),
            },
        };
        contributions.push(super::ChannelContribution {
            channel: channel.to_explain(),
            rank,
            weight,
            contribution: if channel == Channel::Recency {
                candidate.fusion_terms(base_weights).1
            } else {
                weight / (rank::RRF_K + rank as f64)
            },
            raw_score,
            secondary_score,
        });
    }
    contributions
}

pub(super) fn readable(alias: &str) -> String {
    format!("{alias}.scope_id IN (SELECT unhex(value, '-') FROM json_each(:scopes))")
}

pub(super) fn has_knowledge(
    reader: &Reader<'_>,
    scopes: &str,
    kinds: &[RecordKind],
    known_at: i64,
) -> Result<bool> {
    for kind in [Claim, Topic, Entity] {
        if !kinds.contains(&kind) {
            continue;
        }
        reader.check()?;
        let evidence = if kind == Claim {
            format!(" AND EXISTS (SELECT 1 {VISIBLE_CLAIM_EVIDENCE})")
        } else {
            String::new()
        };
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM {} AS r WHERE {} AND {}{evidence})",
            table(kind),
            readable("r"),
            visible("r", kind)
        );
        if reader.prepare_cached(&sql)?.query_row(
            named_params! { ":scopes": scopes, ":known_at": known_at },
            |row| row.get(0),
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn visible(alias: &str, kind: RecordKind) -> String {
    match kind {
        Memory => format!("{alias}.saved_at <= :known_at"),
        Claim | Entity | Topic => published_at(alias),
    }
}

pub(crate) const fn table(kind: RecordKind) -> &'static str {
    match kind {
        Memory => "memory_input",
        Claim => "claim",
        Topic => "topic",
        Entity => "entity",
    }
}
