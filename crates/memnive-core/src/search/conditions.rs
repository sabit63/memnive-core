use std::collections::HashSet;

use super::candidates::{Candidate, Key, Snapshot};
use super::{
    SearchConditions, SearchInput, SearchRef, SearchTimeRange, SearchValidity, ValidPeriodMode,
};
use crate::error::{Invalid, InvalidReason, Result};
use crate::model::TimeBound;
use crate::text::validate_text;
use crate::types::RecordKind;

pub(super) fn validate(input: &SearchInput) -> Result<()> {
    if let Some(conversations) = &input.conversations {
        if conversations.is_empty() {
            return Err(Invalid::new("conversations", InvalidReason::Empty).into());
        }
        if conversations.len() > 100 {
            return Err(Invalid::new("conversations", InvalidReason::TooLong).into());
        }
    }
    if let Some(tag) = &input.source_tag {
        validate_text("source_tag", tag, 500)?;
    }
    if let Some(since) = input.known_since {
        if since < 0 {
            return Err(Invalid::new("known_since", InvalidReason::OutOfRange).into());
        }
        if input
            .known_at
            .is_some_and(|known_at| known_at >= 0 && since > known_at)
        {
            return Err(Invalid::new("known_since", InvalidReason::OutOfRange).into());
        }
    }
    let period = input.period.and_then(|period| period.from.zip(period.to));
    let validity = match input.conditions.validity {
        Some(SearchValidity::Period { range, .. }) => Some(range),
        _ => None,
    };
    for (field, range) in [
        ("period", period),
        ("valid_period", validity.map(|range| (range.from, range.to))),
        (
            "occurred_period",
            input
                .conditions
                .occurred_period
                .map(|range| (range.from, range.to)),
        ),
    ] {
        if range.is_some_and(|(from, to)| from >= to) {
            return Err(Invalid::new(field, InvalidReason::OutOfRange).into());
        }
    }
    Ok(())
}

pub(super) struct Filters<'a> {
    conditions: &'a SearchConditions,
    related: Option<HashSet<Key>>,
    subjects: Option<HashSet<i64>>,
}

impl<'a> Filters<'a> {
    pub(super) fn new(snapshot: &'a Snapshot<'_>) -> Result<Self> {
        let conditions = &snapshot.input.conditions;
        let related = if let Some(record) = conditions.related_to {
            Some(match snapshot.resolve(record)? {
                Some(key) => snapshot.neighbors(key)?,
                None => HashSet::new(),
            })
        } else {
            None
        };
        let subjects = if let Some(id) = conditions.applies_to {
            Some(
                if let Some(key) = snapshot.resolve(SearchRef::Entity(id))? {
                    snapshot.profile_members(key.row)?.into_iter().collect()
                } else {
                    HashSet::new()
                },
            )
        } else {
            None
        };
        Ok(Self {
            conditions,
            related,
            subjects,
        })
    }

    pub(super) fn allows_relation(&self, key: Key) -> bool {
        self.related
            .as_ref()
            .is_none_or(|related| related.contains(&key))
            && self
                .subjects
                .as_ref()
                .is_none_or(|subjects| !subjects.is_empty())
    }

    pub(super) fn unverified(
        &self,
        snapshot: &Snapshot<'_>,
        candidate: &mut Candidate,
    ) -> Result<Option<bool>> {
        let key = candidate.key;
        let conditions = self.conditions;
        let wants_times = conditions.validity.is_some() || conditions.occurred_period.is_some();
        let mut unknown = false;
        if key.kind != RecordKind::Claim {
            unknown = wants_times || conditions.position.is_some() || self.subjects.is_some();
        } else {
            if let Some(position) = conditions.position {
                match snapshot.position(key.row)? {
                    Some(actual) if actual != position => return Ok(None),
                    Some(_) => {}
                    None => unknown = true,
                }
            }
            if wants_times {
                let times = snapshot.claim_times(key.row, candidate.scope)?;
                if let Some(validity) = conditions.validity {
                    match valid(validity, &times.valid_from, &times.valid_to) {
                        Match::Outside => return Ok(None),
                        Match::Unknown => unknown = true,
                        Match::Matching => {}
                    }
                }
                if let Some(period) = conditions.occurred_period {
                    match occurred(period, times.occurred.as_ref()) {
                        Match::Outside => return Ok(None),
                        Match::Unknown => unknown = true,
                        Match::Matching => {}
                    }
                }
                candidate.claim_times = Some(times);
            }
            if let Some(subjects) = &self.subjects {
                let targets = snapshot.claim_targets(key.row)?;
                if targets.is_empty() {
                    unknown = true;
                } else {
                    let mut matches = false;
                    for target in targets {
                        snapshot.reader.check()?;
                        if subjects.contains(&target) {
                            matches = true;
                            break;
                        }
                    }
                    if !matches {
                        return Ok(None);
                    }
                }
            }
        }
        Ok((!unknown || conditions.include_unknown).then_some(unknown))
    }
}

#[derive(Clone, Copy)]
enum Match {
    Matching,
    Outside,
    Unknown,
}

fn valid(validity: SearchValidity, from: &TimeBound, to: &TimeBound) -> Match {
    let (start, end) = (from.resolved_at(), to.resolved_at());
    if start.zip(end).is_some_and(|(start, end)| start >= end) {
        return Match::Unknown;
    }
    let outside = match validity {
        SearchValidity::At(at) => {
            start.is_some_and(|start| start > at) || end.is_some_and(|end| end <= at)
        }
        SearchValidity::Period {
            range,
            mode: ValidPeriodMode::Overlap,
        } => {
            start.is_some_and(|start| start >= range.to) || end.is_some_and(|end| end <= range.from)
        }
        SearchValidity::Period {
            range,
            mode: ValidPeriodMode::Covers,
        } => start.is_some_and(|start| start > range.from) || end.is_some_and(|end| end < range.to),
    };
    if outside {
        Match::Outside
    } else if (start.is_none() && *from != TimeBound::Unbounded)
        || (end.is_none() && *to != TimeBound::Unbounded)
    {
        Match::Unknown
    } else {
        Match::Matching
    }
}

fn occurred(query: SearchTimeRange, bounds: Option<&(TimeBound, TimeBound)>) -> Match {
    let Some((from, to)) = bounds.and_then(|(from, to)| from.resolved_at().zip(to.resolved_at()))
    else {
        return Match::Unknown;
    };
    if from >= to {
        Match::Unknown
    } else if to <= query.from || from >= query.to {
        Match::Outside
    } else if query.from <= from && to <= query.to {
        Match::Matching
    } else {
        Match::Unknown
    }
}
