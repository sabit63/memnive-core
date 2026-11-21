//! The vocabulary of records, shared by reads, writes and the LLM stages.
//!
//! Each enum knows the text stored in its column, so no module spells a
//! stored value by hand.

use crate::ids::InputId;

macro_rules! stored_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum $name {
            $($(#[$vmeta])* $variant),+
        }

        impl $name {
            /// Every value, in declaration order.
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            /// The name of this value.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }

            /// The value stored as `text`, if any.
            #[must_use]
            pub(crate) fn from_stored(text: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|value| value.as_str() == text)
            }
        }
    };
}

stored_enum!(
    /// How a Claim is positioned. A Claim that fits none has no position.
    Position {
        /// Stated as a fact.
        Asserted => "asserted",
        /// Proposed.
        Proposed => "proposed",
        /// Planned.
        Planned => "planned",
        /// Approved.
        Approved => "approved",
        /// Carried out.
        Performed => "performed",
        /// Withdrawn.
        Withdrawn => "withdrawn",
        /// Not confirmed.
        Unconfirmed => "unconfirmed",
    }
);

stored_enum!(
    /// What a Topic gathers.
    TopicCategory {
        /// Events.
        Episodic => "episodic",
        /// Facts.
        Semantic => "semantic",
        /// Procedures.
        Procedural => "procedural",
    }
);

stored_enum!(
    /// The four time boundaries a Claim may carry.
    TimeAxis {
        /// The start of the period the content applies to.
        ValidFrom => "valid_from",
        /// The end of the period the content applies to.
        ValidTo => "valid_to",
        /// The start of the time the event happened.
        OccurredFrom => "occurred_from",
        /// The end of the time the event happened.
        OccurredTo => "occurred_to",
    }
);

stored_enum!(
    /// The result of comparing two Entities.
    EntityDecision {
        /// The same subject.
        Same => "same",
        /// Different subjects.
        Different => "different",
        /// Could not be decided.
        Indeterminate => "indeterminate",
    }
);

stored_enum!(
    /// What a source Claim does to a candidate Claim.
    ClaimDecision {
        /// Corrects it.
        Corrects => "corrects",
        /// Withdraws it.
        Withdraws => "withdraws",
        /// Neither.
        Outside => "outside",
        /// Could not be decided.
        Indeterminate => "indeterminate",
    }
);

/// One boundary of a period.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TimeBound {
    /// Not known.
    Unknown,
    /// Open-ended.
    Unbounded,
    /// A date (`YYYY-MM-DD`) or an RFC 3339 date-time.
    Absolute {
        /// The date or date-time as written.
        value: String,
        /// The position, among the Claim's evidence, of the Memory whose
        /// time zone resolves a date; `None` for a date-time.
        basis: Option<u32>,
        /// The resolved instant in UTC Unix milliseconds, if resolved.
        resolved_at: Option<i64>,
    },
    /// A number of calendar days from the local date of a Memory.
    Relative {
        /// The position of the basis Memory among the Claim's evidence.
        basis: u32,
        /// The number of days from the basis.
        offset_days: i64,
        /// The resolved instant in UTC Unix milliseconds, if resolved.
        resolved_at: Option<i64>,
    },
}

impl TimeBound {
    /// The value stored in `claim_time.kind`.
    #[must_use]
    pub(crate) const fn kind(&self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Unbounded => "unbounded",
            Self::Absolute { .. } => "absolute",
            Self::Relative { .. } => "relative",
        }
    }

    /// The resolved instant, if the boundary has one.
    #[must_use]
    pub const fn resolved_at(&self) -> Option<i64> {
        match self {
            Self::Absolute { resolved_at, .. } | Self::Relative { resolved_at, .. } => *resolved_at,
            Self::Unknown | Self::Unbounded => None,
        }
    }
}

/// The attributes of a saved Memory, without its body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryAttributes {
    /// The input ID issued by the core.
    pub input_id: InputId,
    /// The display name of the speaker, if given.
    pub speaker: Option<String>,
    /// When it was said, in UTC Unix milliseconds, if known.
    pub occurred_at: Option<i64>,
    /// When the core saved it, in UTC Unix milliseconds.
    pub saved_at: i64,
    /// The system time zone at the save.
    pub saved_time_zone: String,
    /// Where the record came from, if given.
    pub source_tag: Option<String>,
}

/// A range of Unicode scalars inside the body of one Memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvidenceSpan {
    /// The Memory.
    pub input_id: InputId,
    /// The first scalar of the range.
    pub start_char: u32,
    /// The scalar after the range.
    pub end_char: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_values_round_trip() {
        for position in Position::ALL {
            assert_eq!(Position::from_stored(position.as_str()), Some(*position));
        }
        assert_eq!(Position::from_stored("unknown"), None);
        assert_eq!(TimeAxis::ALL.len(), 4);
        assert_eq!(ClaimDecision::Outside.as_str(), "outside");
    }
}
