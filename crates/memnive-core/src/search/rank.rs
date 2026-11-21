use std::cmp::{Ordering, Reverse};

use super::candidates::Candidate;
use crate::db::Reader;
use crate::error::Result;

// The smoothing constant used by search's reciprocal rank fusion.
const RRF_K: f64 = 60.0;

#[derive(Clone, Copy)]
pub(super) struct SemanticMatch {
    pub(super) score: f64,
    pub(super) start: usize,
}

pub(super) fn direct_ranks(
    reader: &Reader<'_>,
    candidates: &mut [Candidate],
    minimum: f64,
) -> Result<()> {
    for channel in 0..2 {
        let score = |candidate: &Candidate| match channel {
            0 => candidate.lexical.as_ref().map(|hit| hit.score),
            _ => candidate
                .semantic
                .filter(|hit| hit.score >= minimum)
                .map(|hit| hit.score),
        };
        candidates.sort_unstable_by(|a, b| {
            compare_score(score(b), score(a)).then_with(|| a.tie_key().cmp(&b.tie_key()))
        });
        for (index, candidate) in candidates.iter_mut().enumerate() {
            reader.check()?;
            if score(candidate).is_none() {
                break;
            }
            candidate.ranks[channel] = Some(index + 1);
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

pub(super) fn relation_ranks(reader: &Reader<'_>, candidates: &mut [Candidate]) -> Result<()> {
    candidates.sort_unstable_by_key(|candidate| {
        let entry_rank = candidate.ranks[2];
        (entry_rank.is_none(), entry_rank)
    });
    let mut previous_entry = None;
    let mut rank = 0;
    for candidate in candidates {
        reader.check()?;
        let Some(entry_rank) = candidate.ranks[2] else {
            break;
        };
        // Claims with the same best entry share its rank within this group.
        if previous_entry != Some(entry_rank) {
            rank += 1;
            previous_entry = Some(entry_rank);
        }
        candidate.ranks[2] = Some(rank);
    }
    Ok(())
}

pub(super) fn sort(candidates: &mut [Candidate]) {
    candidates.sort_unstable_by(|a, b| {
        b.fused
            .total_cmp(&a.fused)
            .then_with(|| a.tie_key().cmp(&b.tie_key()))
    });
}

impl Candidate {
    pub(super) fn fuse(&mut self) {
        let mut ranks = self.ranks;
        // Sum in the same order even if equal ranks came from different channels.
        ranks.sort_unstable();
        self.fused = ranks
            .into_iter()
            .flatten()
            .map(|rank| 1.0 / (RRF_K + rank as f64))
            .sum();
    }

    pub(super) fn tie_key(&self) -> (Reverse<i64>, crate::types::RecordKind, Reverse<i64>) {
        (Reverse(self.at), self.key.kind, Reverse(self.key.row))
    }
}
