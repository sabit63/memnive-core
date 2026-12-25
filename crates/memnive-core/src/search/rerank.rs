//! Passage-level Memory ranking within a verification group.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::QueryVector;
use super::candidates::{Candidate, Snapshot};
use super::conditions::Filters;
use super::rank::{self, Channel};
use crate::error::{Error, Result};
use crate::text::words::rerank_tokens;
use crate::types::RecordKind;
use crate::vector::math;

/// Controls the first-stage pool, chunk scoring and conversation propagation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RerankParams {
    /// Number of first-stage Memories used to fit chunk statistics.
    pub pool: usize,
    /// BM25 term-frequency saturation.
    pub k1: f64,
    /// BM25 length normalization.
    pub b: f64,
    /// Number of population standard deviations on either side of the mean.
    pub sigma: f64,
    /// Weight of normalized semantic similarity.
    pub w_sem: f64,
    /// Weight of normalized BM25.
    pub w_bm25: f64,
    /// Weight of lexical proximity.
    pub w_prox: f64,
    /// Weight of same-chunk semantic and BM25 agreement.
    pub w_syn: f64,
    /// Fraction of the source score propagated to its successor.
    pub propagation: f64,
    /// Successor length in Unicode scalars that receives full propagation.
    pub full_length: usize,
    /// Contribution weight of the Memory rank in Memory-only RRF.
    pub channel_weight: f64,
}

impl RerankParams {
    #[cfg(any(test, feature = "testing"))]
    pub(super) fn validate(self) -> Result<()> {
        use crate::error::{Invalid, InvalidReason};
        for (field, valid) in [
            ("pool", self.pool > 0),
            ("k1", self.k1.is_finite() && self.k1 >= 0.0),
            ("b", (0.0..=1.0).contains(&self.b)),
            ("sigma", self.sigma.is_finite() && self.sigma > 0.0),
            ("full_length", self.full_length > 0),
        ] {
            if !valid {
                return Err(Invalid::new(field, InvalidReason::OutOfRange).into());
            }
        }
        for (field, value) in [
            ("w_sem", self.w_sem),
            ("w_bm25", self.w_bm25),
            ("w_prox", self.w_prox),
            ("w_syn", self.w_syn),
            ("propagation", self.propagation),
            ("channel_weight", self.channel_weight),
        ] {
            if !value.is_finite() || value < 0.0 {
                return Err(Invalid::new(field, InvalidReason::OutOfRange).into());
            }
        }
        Ok(())
    }

    /// Parameters used by normal searches.
    pub const DEFAULT: Self = Self {
        pool: 60,
        k1: 1.2,
        b: 0.75,
        sigma: 3.0,
        w_sem: 1.0,
        w_bm25: 1.0,
        w_prox: 0.5,
        w_syn: 0.5,
        propagation: 0.5,
        full_length: 80,
        channel_weight: 2.0,
    };
}

#[derive(Clone, Copy)]
pub(super) struct BestChunk {
    pub(super) score: f64,
    pub(super) anchor: (usize, usize),
}

struct QueryTerms {
    ids: HashMap<String, usize>,
    pairs: HashSet<(usize, usize)>,
}

impl QueryTerms {
    fn parse(text: &str) -> Result<Self> {
        let (tokens, _) = rerank_tokens(text)?;
        let mut ids = HashMap::new();
        let mut pairs = HashSet::new();
        let mut previous = None;
        for token in tokens {
            let next_id = ids.len();
            let id = *ids.entry(token.key).or_insert(next_id);
            if let Some(left) = previous.replace(id)
                && left != id
            {
                pairs.insert((left, id));
            }
        }
        Ok(Self { ids, pairs })
    }
}

struct Chunk {
    sem: Option<f64>,
    // Store only present terms in query order, including for reproducible BM25 sums.
    tf: BTreeMap<usize, usize>,
    dl: usize,
    window_len: usize,
    bigram: Option<f64>,
    anchor: (usize, usize),
}

impl Chunk {
    fn extract(text: &str, start: usize, sem: Option<f64>, terms: &QueryTerms) -> Result<Self> {
        let (tokens, dl) = rerank_tokens(text)?;
        let mut tf = BTreeMap::new();
        // Intervening searchable words count even when they do not match the query.
        let matches: Vec<_> = tokens
            .iter()
            .enumerate()
            .filter_map(|(pos, token)| {
                let &term = terms.ids.get(&token.key)?;
                *tf.entry(term).or_default() += 1;
                Some((pos, term))
            })
            .collect();
        let distinct = tf.len();
        let mut chunk = Self {
            sem,
            tf,
            dl,
            window_len: 0,
            bigram: None,
            anchor: (start, start + 1),
        };
        if distinct == 0 {
            return Ok(chunk);
        }
        let best = shortest_window(&matches, distinct, terms.ids.len(), tokens.len());
        chunk.window_len = best.len();
        chunk.bigram = bigram_coverage(&matches, &terms.pairs);
        // A joined token and its parts may overlap in the source text.
        let (lo, hi) = tokens[best]
            .iter()
            .fold((text.len(), 0), |(lo, hi), token| {
                let byte = token.text.as_ptr() as usize - text.as_ptr() as usize;
                (lo.min(byte), hi.max(byte + token.text.len()))
            });
        let first = start + text[..lo].chars().count();
        chunk.anchor = (first, first + text[lo..hi].chars().count());
        Ok(chunk)
    }
}

/// Sliding window over the matching tokens, measured in searchable term positions.
fn shortest_window(
    matches: &[(usize, usize)],
    distinct: usize,
    query_len: usize,
    token_count: usize,
) -> std::ops::Range<usize> {
    let mut counts = vec![0; query_len];
    let (mut covered, mut left) = (0, 0);
    let mut best = 0..token_count;
    for &(right, term) in matches {
        if counts[term] == 0 {
            covered += 1;
        }
        counts[term] += 1;
        while covered == distinct {
            let (pos, term) = matches[left];
            let window = pos..right + 1;
            if window.len() < best.len() {
                best = window;
            }
            left += 1;
            counts[term] -= 1;
            if counts[term] == 0 {
                covered -= 1;
            }
        }
    }
    best
}

fn bigram_coverage(
    matches: &[(usize, usize)],
    query_pairs: &HashSet<(usize, usize)>,
) -> Option<f64> {
    if query_pairs.is_empty() {
        return None;
    }
    let mut seen = HashSet::new();
    for adjacent in matches.windows(2) {
        let (position, term) = adjacent[0];
        let (next_position, next_term) = adjacent[1];
        let pair = (term, next_term);
        if next_position == position + 1 && query_pairs.contains(&pair) {
            seen.insert(pair);
        }
    }
    Some(seen.len() as f64 / query_pairs.len() as f64)
}

struct Document {
    len: usize,
    chunks: Vec<Chunk>,
}

impl Snapshot<'_> {
    fn rerank_document(
        &self,
        row: i64,
        query: Option<&QueryVector>,
        terms: &QueryTerms,
    ) -> Result<Document> {
        self.reader.check()?;
        let body: String = self
            .reader
            .prepare_cached("SELECT body FROM memory_input WHERE row_id = ?")?
            .query_row([row], |r| r.get(0))?;
        let mut chunks = Vec::new();
        let len = body.chars().count();
        if let Some(query) = query {
            let mut statement = self.reader.prepare_cached(
                "SELECT start_char, end_char, embedding FROM memory_vector
                 WHERE input_row_id = ? AND target_id = ? ORDER BY chunk_index",
            )?;
            let mut rows = statement.query(rusqlite::params![row, query.target.id])?;
            // Walk disjoint scalar ranges once, including whitespace between chunks.
            let mut remaining = body.as_str();
            let mut previous = 0;
            while let Some(r) = rows.next()? {
                self.reader.check()?;
                let (start, end) = (r.get::<_, u32>(0)? as usize, r.get::<_, u32>(1)? as usize);
                if start < previous || end <= start {
                    return Err(Error::Corrupt("invalid Memory Vector chunk range"));
                }
                let (lo, hi) =
                    crate::text::scalar_range(remaining, start - previous, end - previous)
                        .ok_or(Error::Corrupt("invalid Memory Vector chunk range"))?;
                let text = &remaining[lo..hi];
                remaining = &remaining[hi..];
                previous = end;
                let blob = r.get_ref(2)?.as_blob().map_err(rusqlite::Error::from)?;
                let sem = math::similarity(&query.vector, blob)
                    .ok_or(Error::Corrupt("incomparable stored Vector"))?;
                chunks.push(Chunk::extract(text, start, Some(sem), terms)?);
            }
        }
        if chunks.is_empty() {
            chunks.push(Chunk::extract(&body, 0, None, terms)?);
        }
        Ok(Document { len, chunks })
    }

    /// Preserve the first-stage positions of knowledge hits, even when propagation grows the group.
    pub(super) fn rerank_memory_slots(
        &self,
        group: &mut Vec<Candidate>,
        query: Option<&QueryVector>,
        filters: &Filters<'_>,
        params: RerankParams,
    ) -> Result<()> {
        if !group.iter().any(|c| c.key.kind == RecordKind::Memory) {
            return Ok(());
        }
        let mut fixed = Vec::new();
        let mut memories = Vec::new();
        for (position, candidate) in group.drain(..).enumerate() {
            if candidate.key.kind == RecordKind::Memory {
                memories.push(candidate);
            } else {
                fixed.push((position, candidate));
            }
        }
        self.rerank_memories(&mut memories, query, filters, params)?;
        self.temporal_ranks(&mut memories)?;
        let weights = Channel::ALL.map(|ch| ch.weight(params.channel_weight));
        rank::fuse_and_sort(self.reader, &mut memories, |m| m.fuse_with(weights))?;

        let mut memories = memories.into_iter();
        for (position, knowledge) in fixed {
            group.extend(memories.by_ref().take(position - group.len()));
            group.push(knowledge);
        }
        group.extend(memories);
        Ok(())
    }

    /// Memories arrive in first-stage order. Only the original pool can send a bonus.
    fn rerank_memories(
        &self,
        memories: &mut Vec<Candidate>,
        query: Option<&QueryVector>,
        filters: &Filters<'_>,
        params: RerankParams,
    ) -> Result<()> {
        let pool = params.pool.min(memories.len());
        let terms = QueryTerms::parse(&self.input.query)?;
        let docs = memories[..pool]
            .iter()
            .map(|m| self.rerank_document(m.key.row, query, &terms))
            .collect::<Result<Vec<_>>>()?;
        let scorer = Scorer::fit(&docs, terms.ids.len(), params);
        let mut successors = Vec::new();
        for (memory, doc) in memories.iter_mut().zip(&docs) {
            let best = scorer.best(doc);
            memory.rerank = Some(best);
            let bonus = best.score * params.propagation;
            if bonus > 0.0
                && let Some(mut next) = self.successor(memory, filters)?
            {
                let source_weak = memory.weak_lexical;
                next.weak_lexical = source_weak;
                successors.push((next, bonus, source_weak));
            }
        }
        let mut indices: HashMap<_, _> = memories
            .iter()
            .enumerate()
            .map(|(i, m)| (m.key.row, i))
            .collect();
        for (next, bonus, source_weak) in successors {
            let index = *indices.entry(next.key.row).or_insert_with(|| {
                memories.push(next);
                memories.len() - 1
            });
            let memory = &mut memories[index];
            memory.weak_lexical &= source_weak;
            let len = if let Some(doc) = docs.get(index) {
                doc.len
            } else {
                let doc = self.rerank_document(memory.key.row, query, &terms)?;
                memory.rerank = Some(scorer.best(&doc));
                doc.len
            };
            if let Some(best) = &mut memory.rerank {
                best.score += bonus * (len as f64 / params.full_length as f64).min(1.0);
            }
        }
        // Scored records precede the tail, which retains its first-stage order and ties.
        let key = |m: &Candidate| {
            (
                m.rerank.is_some(),
                m.rerank.map_or(m.fused, |best| best.score),
            )
        };
        let compare = |(ap, av): (bool, f64), (bp, bv): (bool, f64)| {
            bp.cmp(&ap).then_with(|| bv.total_cmp(&av))
        };
        memories.sort_unstable_by(|a, b| {
            compare(key(a), key(b)).then_with(|| a.tie_key().cmp(&b.tie_key()))
        });
        let mut previous = None;
        let mut rank = 0;
        for (i, memory) in memories.iter_mut().enumerate() {
            self.reader.check()?;
            let current = key(memory);
            if previous.is_none_or(|prior| !compare(prior, current).is_eq()) {
                rank = i + 1;
                previous = Some(current);
            }
            memory.ranks.fill(None);
            memory.ranks[Channel::Rerank.index()] = Some(rank);
        }
        Ok(())
    }
}

#[derive(Default)]
struct Distribution {
    count: usize,
    mean: f64,
    m2: f64,
}

impl Distribution {
    fn add(&mut self, x: f64) {
        self.count += 1;
        let delta = x - self.mean;
        self.mean += delta / self.count as f64;
        self.m2 += delta * (x - self.mean);
    }

    fn normalize(&self, x: Option<f64>, sigma: f64) -> f64 {
        let Some(x) = x else { return 0.0 };
        let std_dev = (self.m2 / self.count.max(1) as f64).sqrt();
        if self.count < 2 || std_dev <= 1e-12 {
            0.5
        } else {
            let scale = 2.0 * sigma * std_dev;
            let delta = x - self.mean;
            let offset = if scale == 0.0 || !scale.is_finite() {
                // Scale a standardized difference when the product exceeds floating-point range.
                (delta / std_dev * 0.5) / sigma
            } else {
                delta / scale
            };
            (0.5 + offset).clamp(0.0, 1.0)
        }
    }
}

struct Scorer {
    params: RerankParams,
    avgdl: f64,
    idf: Vec<f64>,
    total_idf: f64,
    semantic: Distribution,
    lexical: Distribution,
}

impl Scorer {
    fn fit(docs: &[Document], terms: usize, params: RerankParams) -> Self {
        let chunks = || docs.iter().flat_map(|doc| &doc.chunks);
        let mut df = vec![0; terms];
        let (mut count, mut length) = (0usize, 0usize);
        for chunk in chunks() {
            count += 1;
            length += chunk.dl;
            for &term in chunk.tf.keys() {
                df[term] += 1;
            }
        }
        let idf: Vec<_> = df
            .into_iter()
            .map(|n| (((count - n) as f64 + 0.5) / (n as f64 + 0.5)).ln_1p())
            .collect();
        let mut scorer = Self {
            params,
            avgdl: length as f64 / count.max(1) as f64,
            total_idf: idf.iter().sum(),
            idf,
            semantic: Distribution::default(),
            lexical: Distribution::default(),
        };
        for chunk in chunks() {
            if let Some(sem) = chunk.sem {
                scorer.semantic.add(sem);
            }
            let score = scorer.bm25(chunk).unwrap_or(0.0);
            scorer.lexical.add(score);
        }
        scorer
    }

    fn bm25(&self, chunk: &Chunk) -> Option<f64> {
        let p = self.params;
        let dl_ratio = if self.avgdl > 0.0 {
            chunk.dl as f64 / self.avgdl
        } else {
            0.0
        };
        let norm = p.k1 * (1.0 - p.b + p.b * dl_ratio);
        let score: f64 = chunk
            .tf
            .iter()
            .map(|(&term, &tf)| self.idf[term] * (tf as f64 * (p.k1 + 1.0)) / (tf as f64 + norm))
            .sum();
        (score > 0.0).then_some(score)
    }

    fn proximity(&self, chunk: &Chunk) -> f64 {
        if chunk.window_len == 0 {
            return 0.0;
        }
        // The shortest window covers every distinct matched term in tf.
        let matched_idf: f64 = chunk.tf.keys().map(|&term| self.idf[term]).sum();
        let span = matched_idf / self.total_idf * (chunk.tf.len() as f64 / chunk.window_len as f64);
        chunk
            .bigram
            .map_or(span, |bigram| f64::midpoint(span, bigram))
    }

    fn best(&self, doc: &Document) -> BestChunk {
        let p = self.params;
        doc.chunks
            .iter()
            .map(|chunk| {
                let sem = self.semantic.normalize(chunk.sem, p.sigma);
                let bm25 = self.lexical.normalize(self.bm25(chunk), p.sigma);
                BestChunk {
                    anchor: chunk.anchor,
                    score: p.w_sem * sem
                        + p.w_bm25 * bm25
                        + p.w_prox * self.proximity(chunk)
                        + p.w_syn * sem * bm25,
                }
            })
            .reduce(|first, next| {
                if next.score > first.score {
                    next
                } else {
                    first
                }
            })
            .expect("a Memory without vectors has a whole-body chunk")
    }
}

#[cfg(test)]
mod tests {
    use super::Distribution;

    #[test]
    fn normalization_preserves_the_mean_and_order_with_a_subnormal_sigma() {
        let mut distribution = Distribution::default();
        for value in [-1e-9, 0.0, 1e-9] {
            distribution.add(value);
        }
        let sigma = f64::from_bits(1);
        for (value, expected) in [(-1e-9, 0.0), (distribution.mean, 0.5), (1e-9, 1.0)] {
            assert_eq!(distribution.normalize(Some(value), sigma), expected);
        }
    }
}
