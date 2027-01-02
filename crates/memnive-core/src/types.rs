//! Small types shared by several operations.

use crate::error::{Invalid, InvalidReason};
use crate::ids::TargetId;

/// The smallest and largest number of results one call may ask for.
pub const LIMIT_RANGE: std::ops::RangeInclusive<u32> = 1..=100;

/// The number of results when the caller gives no limit.
pub const DEFAULT_LIMIT: u32 = 20;

pub(crate) fn checked_limit(limit: u32) -> Result<u32, Invalid> {
    if LIMIT_RANGE.contains(&limit) {
        Ok(limit)
    } else {
        Err(Invalid::new("limit", InvalidReason::OutOfRange))
    }
}

/// A time range in UTC Unix milliseconds: the start is included, the end is
/// not. A missing bound is open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Period {
    /// The first instant inside the period.
    pub from: Option<i64>,
    /// The first instant after the period.
    pub to: Option<i64>,
}

impl Period {
    /// Whether `at` lies inside the period.
    #[must_use]
    pub fn contains(&self, at: i64) -> bool {
        self.from.is_none_or(|from| at >= from) && self.to.is_none_or(|to| at < to)
    }

    /// Refuses a period whose start is at or after its end.
    pub(crate) fn require_ordered(&self) -> Result<(), Invalid> {
        if self.from.zip(self.to).is_some_and(|(from, to)| from >= to) {
            Err(Invalid::new("period", InvalidReason::OutOfRange))
        } else {
            Ok(())
        }
    }
}

/// The kinds of records, in the fixed order used to break ties.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum RecordKind {
    /// A saved input.
    Memory = 0,
    /// A Claim.
    Claim = 1,
    /// A Topic.
    Topic = 2,
    /// An Entity.
    Entity = 3,
}

/// The stages of LLM work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Stage {
    /// Claim extraction.
    Plan,
    /// Topic and Entity creation.
    Contents,
    /// Entity identity judgment.
    Entity,
}

impl Stage {
    /// Every stage, in pipeline order.
    pub const ALL: [Self; 3] = [Self::Plan, Self::Contents, Self::Entity];

    /// The name of this stage.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Contents => "contents",
            Self::Entity => "entity",
        }
    }

    /// The stage stored as `value`, if any.
    #[must_use]
    pub(crate) fn from_stored(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|stage| stage.as_str() == value)
    }
}

/// Where Vectors come from: an identifier the caller chooses, the number of
/// dimensions and the most scalars one Vector covers.
///
/// Dimensions and chunk size are fixed the first time the identifier is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VectorTarget {
    /// The identifier; the core never interprets it.
    pub id: TargetId,
    /// The length of every Vector.
    pub dimensions: u32,
    /// The most Unicode scalars in one chunk.
    pub max_chars: u32,
}

/// What a Vector is made from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum VectorSubject {
    /// The body of a Memory.
    Memory,
    /// The text of a Claim.
    Claim,
    /// The name of an Entity.
    EntityName,
    /// The description of an Entity.
    EntityDescription,
    /// One explicit alias of a published Entity.
    EntityAlias,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods_include_the_start_and_exclude_the_end() {
        let period = Period {
            from: Some(10),
            to: Some(20),
        };
        assert!(period.contains(10) && period.contains(19));
        assert!(!period.contains(9) && !period.contains(20));
        assert!(Period::default().contains(i64::MIN));
    }

    #[test]
    fn stages_round_trip_through_their_stored_names() {
        for stage in Stage::ALL {
            assert_eq!(Stage::from_stored(stage.as_str()), Some(stage));
        }
        assert_eq!(Stage::from_stored("extract"), None);
    }
}
