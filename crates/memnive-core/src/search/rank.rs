use std::cmp::{Ordering, Reverse};

use super::candidates::Candidate;
use super::{RecencyAxis, SearchTimeRange, SearchValidity, ValidPeriodMode};
use crate::db::Reader;
use crate::error::Result;
use crate::model::TimeBound;
use crate::types::RecordKind;

// The smoothing constant used by search's reciprocal rank fusion.
pub(super) const RRF_K: f64 = 60.0;
const HALF_LIFE_MS: f64 = 86_400_000.0;
const RECENCY_BOOST: f64 = 3.0;

pub(super) fn recency_decay(elapsed_ms: u128) -> f64 {
    1.0 / (1.0 + elapsed_ms as f64 / HALF_LIFE_MS)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(usize)]
pub(super) enum Channel {
    Lexical = 0,
    Semantic = 1,
    Relation = 2,
    Overlap = 3,
    Recency = 4,
    Proximity = 5,
    Rerank = 6,
}

impl Channel {
    pub(super) const COUNT: usize = 7;
    pub(super) const ALL: [Self; Self::COUNT] = [
        Self::Lexical,
        Self::Semantic,
        Self::Relation,
        Self::Overlap,
        Self::Recency,
        Self::Proximity,
        Self::Rerank,
    ];

    pub(super) const fn index(self) -> usize {
        self as usize
    }

    pub(super) const fn weight(self, rerank_weight: f64) -> f64 {
        match self {
            Self::Lexical | Self::Semantic | Self::Relation | Self::Overlap => 1.0,
            Self::Recency => RECENCY_BOOST,
            Self::Proximity => 0.5,
            Self::Rerank => rerank_weight,
        }
    }

    #[cfg(any(test, feature = "testing"))]
    pub(super) const fn to_explain(self) -> super::ExplainChannel {
        match self {
            Self::Rerank => super::ExplainChannel::Rerank,
            Self::Lexical => super::ExplainChannel::Lexical,
            Self::Semantic => super::ExplainChannel::Semantic,
            Self::Relation => super::ExplainChannel::Relation,
            Self::Overlap => super::ExplainChannel::Overlap,
            Self::Recency => super::ExplainChannel::Recency,
            Self::Proximity => super::ExplainChannel::Proximity,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OverlapScore {
    pub(super) overlap_len: u64,
    #[cfg(any(test, feature = "testing"))]
    pub(super) query_len: u64,
    pub(super) claim_len: Option<u64>,
    pub(super) mode: ValidPeriodMode,
}

impl OverlapScore {
    /// Compares two overlap scores, returning `Greater` when `self` ranks higher.
    pub(super) fn cmp_quality(&self, other: &Self) -> Ordering {
        let (an, ad) = self.claim_len.map_or((0, 1), |len| (self.overlap_len, len));
        let (bn, bd) = other
            .claim_len
            .map_or((0, 1), |len| (other.overlap_len, len));
        // Each term is <= u64::MAX, so products fit comfortably in u128.
        let tight = (u128::from(an) * u128::from(bd)).cmp(&(u128::from(bn) * u128::from(ad)));
        match self.mode {
            ValidPeriodMode::Overlap => self.overlap_len.cmp(&other.overlap_len).then(tight),
            ValidPeriodMode::Covers => tight,
        }
    }

    #[cfg(any(test, feature = "testing"))]
    pub(super) fn coverage(&self) -> f64 {
        self.overlap_len as f64 / self.query_len as f64
    }

    #[cfg(any(test, feature = "testing"))]
    pub(super) fn tightness(&self) -> f64 {
        self.claim_len
            .map_or(0.0, |len| self.overlap_len as f64 / len as f64)
    }
}

pub(super) fn compute_overlap(
    range: SearchTimeRange,
    mode: ValidPeriodMode,
    valid_from: &TimeBound,
    valid_to: &TimeBound,
) -> Option<OverlapScore> {
    let (start, end) = (valid_from.resolved_at(), valid_to.resolved_at());
    if start.zip(end).is_some_and(|(s, e)| s >= e) {
        return None;
    }
    if (start.is_none() && *valid_from != TimeBound::Unbounded)
        || (end.is_none() && *valid_to != TimeBound::Unbounded)
    {
        return None;
    }
    let q_from = i128::from(range.from);
    let q_to = i128::from(range.to);
    if q_to <= q_from {
        return None;
    }
    #[cfg(any(test, feature = "testing"))]
    let query_len = u64::try_from(q_to - q_from).ok()?;
    let ov_start = start.map_or(q_from, |s| i128::from(s).max(q_from));
    let ov_end = end.map_or(q_to, |e| i128::from(e).min(q_to));
    if ov_end <= ov_start {
        return None;
    }
    let overlap_len = u64::try_from(ov_end - ov_start).ok()?;
    let claim_len = match (start, end) {
        (Some(s), Some(e)) => Some(u64::try_from(i128::from(e) - i128::from(s)).ok()?),
        _ => None,
    };
    Some(OverlapScore {
        overlap_len,
        #[cfg(any(test, feature = "testing"))]
        query_len,
        claim_len,
        mode,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ProximityScore {
    pub(super) distance: u128,
    pub(super) occurred_distance: Option<u128>,
}

impl ProximityScore {
    pub(super) fn cmp_closeness(&self, other: &Self) -> Ordering {
        self.distance.cmp(&other.distance).then_with(|| {
            match (self.occurred_distance, other.occurred_distance) {
                (Some(a), Some(b)) => a.cmp(&b),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            }
        })
    }
}

pub(super) fn compute_recency(
    axis: RecencyAxis,
    known_at: i64,
    validity: Option<SearchValidity>,
    candidate: &Candidate,
) -> Option<u128> {
    let ref_time = match axis {
        RecencyAxis::Recorded => known_at,
        RecencyAxis::At => match validity {
            Some(SearchValidity::At(at)) => at,
            _ => known_at,
        },
        RecencyAxis::ValidFrom | RecencyAxis::Expiry => match validity {
            Some(SearchValidity::At(at)) => at,
            Some(SearchValidity::Period { range, .. }) => range.to.saturating_sub(1),
            None => known_at,
        },
    };
    match axis {
        RecencyAxis::At => elapsed_since(ref_time, candidate.at),
        RecencyAxis::Recorded => elapsed_since(ref_time, candidate.known_from),
        RecencyAxis::ValidFrom => {
            let times = candidate.claim_times.as_ref()?;
            let (start, end) = (times.valid_from.resolved_at(), times.valid_to.resolved_at());
            if start.zip(end).is_some_and(|(s, e)| s >= e) {
                return None;
            }
            elapsed_since(ref_time, start?)
        }
        RecencyAxis::Expiry => {
            let times = candidate.claim_times.as_ref()?;
            let (start, end) = (times.valid_from.resolved_at(), times.valid_to.resolved_at());
            if start.is_some_and(|s| s > ref_time) || start.zip(end).is_some_and(|(s, e)| s >= e) {
                return None;
            }
            match end {
                Some(end) if end > ref_time => Some(0),
                Some(end) => Some((i128::from(ref_time) - i128::from(end) + 1) as u128),
                None if times.valid_to == TimeBound::Unbounded => Some(0),
                None => None,
            }
        }
    }
}

fn elapsed_since(reference: i64, timestamp: i64) -> Option<u128> {
    (timestamp <= reference).then(|| (i128::from(reference) - i128::from(timestamp)) as u128)
}

pub(super) fn compute_proximity(target: i64, candidate: &Candidate) -> Option<ProximityScore> {
    match candidate.key.kind {
        RecordKind::Memory => {
            let distance = u128::from(candidate.at.abs_diff(target));
            Some(ProximityScore {
                distance,
                occurred_distance: (distance == 0).then_some(0),
            })
        }
        RecordKind::Claim => {
            let times = candidate.claim_times.as_ref()?;
            let valid_dist = interval_distance(target, &times.valid_from, &times.valid_to);
            let occurred_dist = times
                .occurred
                .as_ref()
                .and_then(|(from, to)| interval_distance(target, from, to));
            let distance = match (valid_dist, occurred_dist) {
                (Some(v), Some(o)) => v.min(o),
                (Some(v), None) => v,
                (None, Some(o)) => o,
                (None, None) => return None,
            };
            let occurred_distance = (distance == 0).then_some(occurred_dist).flatten();
            Some(ProximityScore {
                distance,
                occurred_distance,
            })
        }
        RecordKind::Topic | RecordKind::Entity => None,
    }
}

fn interval_distance(target: i64, from: &TimeBound, to: &TimeBound) -> Option<u128> {
    let (start, end) = (from.resolved_at(), to.resolved_at());
    if start.zip(end).is_some_and(|(s, e)| s >= e) {
        return None;
    }
    if let Some(s) = start
        && target < s
    {
        return Some((i128::from(s) - i128::from(target)) as u128);
    }
    if let Some(e) = end
        && target >= e
    {
        return Some((i128::from(target) - i128::from(e) + 1) as u128);
    }
    if (start.is_none() && *from != TimeBound::Unbounded)
        || (end.is_none() && *to != TimeBound::Unbounded)
    {
        return None;
    }
    Some(0)
}

#[derive(Clone, Copy)]
pub(super) struct SemanticMatch {
    pub(super) score: f64,
    pub(super) start: usize,
}

pub(super) fn direct_ranks(
    reader: &Reader<'_>,
    candidates: &mut [Candidate],
    minimum: f64,
    tied_ranks: bool,
) -> Result<()> {
    for channel in [Channel::Lexical, Channel::Semantic] {
        let score = |candidate: &Candidate| match channel {
            Channel::Lexical => candidate.lexical.as_ref().map(|hit| hit.score),
            Channel::Semantic => candidate
                .semantic
                .filter(|hit| hit.score >= minimum)
                .map(|hit| hit.score),
            Channel::Relation
            | Channel::Overlap
            | Channel::Recency
            | Channel::Proximity
            | Channel::Rerank => None,
        };
        candidates.sort_unstable_by(|a, b| {
            compare_score(score(b), score(a)).then_with(|| a.tie_key().cmp(&b.tie_key()))
        });
        let mut previous: Option<f64> = None;
        let mut rank = 0;
        for (index, candidate) in candidates.iter_mut().enumerate() {
            reader.check()?;
            let Some(value) = score(candidate) else {
                break;
            };
            if !tied_ranks || previous.is_none_or(|prev| prev.total_cmp(&value) != Ordering::Equal)
            {
                rank = index + 1;
                previous = Some(value);
            }
            candidate.ranks[channel.index()] = Some(rank);
        }
    }
    Ok(())
}

fn compare_score(a: Option<f64>, b: Option<f64>) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => a.total_cmp(&b),
        _ => a.is_some().cmp(&b.is_some()),
    }
}

fn assign_dense_ranks<K: Copy>(
    reader: &Reader<'_>,
    candidates: &mut [Candidate],
    channel: Channel,
    key_fn: impl Fn(&Candidate) -> Option<K>,
    cmp: impl Fn(&K, &K) -> Ordering,
) -> Result<()> {
    candidates.sort_unstable_by(|a, b| match (key_fn(a), key_fn(b)) {
        (Some(ka), Some(kb)) => cmp(&ka, &kb),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    });
    let mut previous: Option<K> = None;
    let mut rank = 0;
    for candidate in candidates {
        reader.check()?;
        let Some(key) = key_fn(candidate) else {
            break;
        };
        if previous
            .as_ref()
            .is_none_or(|prev| cmp(prev, &key) != Ordering::Equal)
        {
            rank += 1;
            previous = Some(key);
        }
        candidate.ranks[channel.index()] = Some(rank);
    }
    Ok(())
}

pub(super) fn relation_ranks(reader: &Reader<'_>, candidates: &mut [Candidate]) -> Result<()> {
    assign_dense_ranks(
        reader,
        candidates,
        Channel::Relation,
        |candidate| candidate.relation.map(|entry| entry.rank),
        Ord::cmp,
    )
}

pub(super) fn overlap_ranks(reader: &Reader<'_>, candidates: &mut [Candidate]) -> Result<()> {
    assign_dense_ranks(
        reader,
        candidates,
        Channel::Overlap,
        |candidate| candidate.overlap,
        |a, b| b.cmp_quality(a),
    )
}

pub(super) fn recency_ranks(reader: &Reader<'_>, candidates: &mut [Candidate]) -> Result<()> {
    assign_dense_ranks(
        reader,
        candidates,
        Channel::Recency,
        |candidate| candidate.recency,
        Ord::cmp,
    )
}

pub(super) fn proximity_ranks(reader: &Reader<'_>, candidates: &mut [Candidate]) -> Result<()> {
    assign_dense_ranks(
        reader,
        candidates,
        Channel::Proximity,
        |candidate| candidate.proximity,
        ProximityScore::cmp_closeness,
    )
}

pub(super) fn fuse_and_sort(
    reader: &Reader<'_>,
    candidates: &mut [Candidate],
    fuse: impl Fn(&mut Candidate),
) -> Result<()> {
    for candidate in &mut *candidates {
        reader.check()?;
        fuse(candidate);
    }
    candidates.sort_unstable_by(|a, b| {
        b.fused
            .total_cmp(&a.fused)
            .then_with(|| a.final_tie_key().cmp(&b.final_tie_key()))
    });
    Ok(())
}

impl Candidate {
    fn lacks_subject_evidence(&self) -> bool {
        match self.relation {
            Some(entry) => {
                entry.weak_weight.is_some()
                    && (self.weak_lexical
                        || (self.lexical.is_none()
                            && self.ranks[Channel::Semantic.index()].is_none()))
            }
            None => self.weak_lexical,
        }
    }

    pub(super) fn effective_weights(
        &self,
        mut weights: [f64; Channel::COUNT],
    ) -> [f64; Channel::COUNT] {
        if self.weak_lexical
            && let Some(hit) = &self.lexical
        {
            weights[Channel::Lexical.index()] *= hit.score;
        }
        if let Some(weight) = self.relation.and_then(|entry| entry.weak_weight) {
            weights[Channel::Relation.index()] *= weight;
        }
        if self.lacks_subject_evidence() {
            weights[Channel::Recency.index()] = 0.0;
        }
        weights
    }

    pub(super) fn fuse(&mut self) {
        self.fuse_with(
            Channel::ALL.map(|channel| channel.weight(super::RerankParams::DEFAULT.channel_weight)),
        );
    }

    pub(super) fn fuse_with(&mut self, weights: [f64; Channel::COUNT]) {
        let (base, boost) = self.fusion_terms(weights);
        self.fused = base + boost;
    }

    pub(super) fn fusion_terms(&self, base_weights: [f64; Channel::COUNT]) -> (f64, f64) {
        let weights = self.effective_weights(base_weights);
        let mut contributions = [0.0_f64; Channel::COUNT];
        let mut len = 0;
        for channel in Channel::ALL {
            let idx = channel.index();
            let weight = weights[idx];
            if channel != Channel::Recency
                && weight > 0.0
                && let Some(rank) = self.ranks[idx]
            {
                contributions[len] = weight / (RRF_K + rank as f64);
                len += 1;
            }
        }
        // Sum largest contributions first so equal contribution multisets
        // produce the same floating-point sum.
        contributions[..len].sort_unstable_by(|a, b| b.total_cmp(a));
        let base: f64 = contributions[..len].iter().sum();
        // Dense rank is diagnostic only. Scale the evidence by actual elapsed time.
        let boost = self.recency.map_or(0.0, |elapsed| {
            base * weights[Channel::Recency.index()] * recency_decay(elapsed)
        });
        (base, boost)
    }

    pub(super) fn tie_key(&self) -> (Reverse<i64>, crate::types::RecordKind, Reverse<i64>) {
        (Reverse(self.at), self.key.kind, Reverse(self.key.row))
    }

    fn final_tie_key(&self) -> (Reverse<i64>, RecordKind, Reverse<i64>, i64) {
        match self.key.kind {
            RecordKind::Claim => (
                Reverse(self.at),
                self.key.kind,
                Reverse(self.known_from),
                self.key.row,
            ),
            _ => (Reverse(self.at), self.key.kind, Reverse(self.key.row), 0),
        }
    }
}
