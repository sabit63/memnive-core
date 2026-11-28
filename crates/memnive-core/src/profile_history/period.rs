use super::RecordPeriod;

impl RecordPeriod {
    /// Project a stored half-open interval onto the snapshot, hiding future closures.
    pub(super) fn at(from: i64, to: Option<i64>, at: i64) -> Option<Self> {
        (from <= at && to.is_none_or(|end| from < end)).then(|| Self {
            known_from: from,
            known_to: to.filter(|&end| end <= at),
        })
    }

    pub(super) fn since(self, from: i64) -> Option<Self> {
        self.overlap(Self {
            known_from: from,
            known_to: None,
        })
    }

    pub(super) fn overlap(self, other: Self) -> Option<Self> {
        let known_from = self.known_from.max(other.known_from);
        let known_to = match (self.known_to, other.known_to) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        known_to.is_none_or(|end| known_from < end).then_some(Self {
            known_from,
            known_to,
        })
    }
}

/// Coalesce a union in chronological order, including adjacent intervals.
pub(super) fn merge(periods: &mut Vec<RecordPeriod>) {
    periods.sort_unstable_by_key(|p| p.known_from);
    periods.dedup_by(|next, previous| {
        if previous.known_to.is_some_and(|end| end < next.known_from) {
            return false;
        }
        previous.known_to = previous.known_to.zip(next.known_to).map(|(a, b)| a.max(b));
        true
    });
}

#[test]
fn clips_at_the_snapshot_and_unites_touching_intervals() {
    let p = |from, to| RecordPeriod {
        known_from: from,
        known_to: to,
    };
    assert_eq!(RecordPeriod::at(3, Some(5), 4), Some(p(3, None)));
    assert_eq!(RecordPeriod::at(3, Some(5), 5), Some(p(3, Some(5))));
    assert_eq!(RecordPeriod::at(3, Some(3), 4), None);
    assert_eq!(RecordPeriod::at(3, None, 2), None);
    assert_eq!(p(1, Some(3)).overlap(p(3, None)), None);
    assert_eq!(p(3, None).overlap(p(1, Some(4))), Some(p(3, Some(4))));
    let mut spans = vec![
        p(4, Some(5)),
        p(2, Some(4)),
        p(1, Some(3)),
        p(7, None),
        p(8, Some(9)),
    ];
    merge(&mut spans);
    assert_eq!(spans, [p(1, Some(5)), p(7, None)]);
}
