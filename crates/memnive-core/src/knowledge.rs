//! Reading one Claim, Topic or Entity as it was known at a record time.

use crate::cancel::Cancel;
use crate::db::{self, Core};
use crate::error::Result;
use crate::ids::{ClaimId, EntityId, EnvironmentId, ScopeId, TopicId};
use crate::model::{EvidenceSpan, Position, TimeBound, TopicCategory};

mod read;
pub(crate) use read::{claim, collect, profile_row, profile_view};
pub(crate) mod visibility;

#[cfg(test)]
mod tests;

/// The knowledge record to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KnowledgeRef {
    /// A Claim.
    Claim(ClaimId),
    /// A Topic.
    Topic(TopicId),
    /// An Entity.
    Entity(EntityId),
}

/// A Claim as read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimView {
    /// The Environment of this record.
    pub environment_id: EnvironmentId,
    /// The Claim ID.
    pub id: ClaimId,
    /// The one statement the Claim makes.
    pub text: String,
    /// How the Claim is positioned, if it fits a position.
    pub position: Option<Position>,
    /// The start of the period the content applies to.
    pub valid_from: TimeBound,
    /// The end of the period the content applies to.
    pub valid_to: TimeBound,
    /// The start and end of the time the event happened, if it has one.
    pub occurred: Option<(TimeBound, TimeBound)>,
    /// The evidence, in the order it was cited.
    pub evidence: Vec<EvidenceSpan>,
    /// When the Claim was published, in UTC Unix milliseconds.
    pub known_from: i64,
}

/// A Topic as read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopicView {
    /// The Environment of this record.
    pub environment_id: EnvironmentId,
    /// The Topic ID.
    pub id: TopicId,
    /// The title.
    pub title: String,
    /// What the Topic gathers.
    pub category: TopicCategory,
    /// The member Claims with their texts, in order. Together they are the
    /// body of the Topic.
    pub claims: Vec<TopicClaim>,
    /// When the Topic was published, in UTC Unix milliseconds.
    pub known_from: i64,
}

/// A member Claim of a Topic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopicClaim {
    /// The Claim.
    pub claim_id: ClaimId,
    /// The one statement the Claim makes.
    pub text: String,
}

/// A Claim an Entity is related to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntityClaim {
    /// The Claim.
    pub claim_id: ClaimId,
    /// Whether the Claim's position and period apply to the Entity.
    pub is_target: bool,
}

/// The shared profile of Entities judged to be the same subject.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileView {
    /// The name version at the requested record time, if it still exists.
    pub name: Option<String>,
    /// The original description of the Entity that named the profile.
    pub description: Option<String>,
    /// The Entities that share the profile.
    pub members: Vec<EntityId>,
}

/// An Entity as read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntityView {
    /// The Environment of this record.
    pub environment_id: EnvironmentId,
    /// The Entity ID.
    pub id: EntityId,
    /// The name.
    pub name: String,
    /// The description that identifies it, if any.
    pub description: Option<String>,
    /// The related Claims.
    pub claims: Vec<EntityClaim>,
    /// The profile the Entity belonged to at the record time.
    pub profile: ProfileView,
    /// When the Entity was published, in UTC Unix milliseconds.
    pub known_from: i64,
}

/// A knowledge record as read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Knowledge {
    /// A Claim.
    Claim(ClaimView),
    /// A Topic.
    Topic(TopicView),
    /// An Entity.
    Entity(EntityView),
}

impl Core {
    /// Reads one knowledge record as it was known at `known_at`. A record
    /// of another Scope, a record that does not exist and a record not yet
    /// visible at that time all give `None`.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope or
    /// [`crate::Error::Invalid`] for a negative `known_at`.
    pub fn get_knowledge(
        &self,
        scope_id: ScopeId,
        record: KnowledgeRef,
        known_at: i64,
        cancel: &Cancel,
    ) -> Result<Option<Knowledge>> {
        self.read(cancel, |reader| {
            db::require_scope(reader, scope_id)?;
            let known_at = db::known_at(reader, Some(known_at))?;
            match record {
                KnowledgeRef::Claim(id) => {
                    Ok(read::claim(reader, scope_id, id, known_at)?.map(Knowledge::Claim))
                }
                KnowledgeRef::Topic(id) => {
                    Ok(read::topic(reader, scope_id, id, known_at)?.map(Knowledge::Topic))
                }
                KnowledgeRef::Entity(id) => {
                    Ok(read::entity(reader, scope_id, id, known_at)?.map(Knowledge::Entity))
                }
            }
        })
    }
}
