//! Public identifiers: 16-byte UUIDs for records, 32-byte digests for keys.

use rusqlite::types::{Assign, FromSql, FromSqlError, FromSqlResult, ToSql, ValueRef};
use std::fmt;
use std::str::FromStr;

macro_rules! uuid_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name([u8; 16]);

        impl $name {
            /// Wraps the 16 bytes of a UUID.
            #[must_use]
            pub const fn from_bytes(bytes: [u8; 16]) -> Self {
                Self(bytes)
            }

            /// The 16 bytes stored in the database.
            #[must_use]
            pub const fn as_bytes(&self) -> &[u8; 16] {
                &self.0
            }

            /// Issues a new random identifier.
            #[allow(dead_code, reason = "some identifier types are assigned by callers")]
            pub(crate) fn random() -> Self {
                Self(*uuid::Uuid::new_v4().as_bytes())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                uuid::Uuid::from_bytes(self.0).hyphenated().fmt(f)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self)
            }
        }

        impl FromStr for $name {
            type Err = InvalidId;

            fn from_str(text: &str) -> Result<Self, InvalidId> {
                uuid::Uuid::parse_str(text)
                    .map(|uuid| Self(*uuid.as_bytes()))
                    .map_err(|_| InvalidId)
            }
        }

        impl ToSql for $name {
            fn to_sql(&self, a: Assign<'_>) -> rusqlite::Result<()> {
                self.0.to_sql(a)
            }
        }

        impl FromSql for $name {
            fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
                let bytes = value.as_blob()?;
                bytes
                    .try_into()
                    .map(Self)
                    .map_err(|_| FromSqlError::InvalidBlobSize {
                        expected_size: 16,
                        blob_size: bytes.len(),
                    })
            }
        }
    };
}

macro_rules! digest_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name([u8; 32]);

        impl $name {
            /// Wraps 32 bytes chosen by the caller or derived by the core.
            #[must_use]
            pub const fn from_bytes(bytes: [u8; 32]) -> Self {
                Self(bytes)
            }

            /// The 32 bytes stored in the database.
            #[must_use]
            pub const fn as_bytes(&self) -> &[u8; 32] {
                &self.0
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($name), "("))?;
                for byte in &self.0[..4] {
                    write!(f, "{byte:02x}")?;
                }
                f.write_str("…)")
            }
        }

        impl ToSql for $name {
            fn to_sql(&self, a: Assign<'_>) -> rusqlite::Result<()> {
                self.0.to_sql(a)
            }
        }

        impl FromSql for $name {
            fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
                let bytes = value.as_blob()?;
                bytes
                    .try_into()
                    .map(Self)
                    .map_err(|_| FromSqlError::InvalidBlobSize {
                        expected_size: 32,
                        blob_size: bytes.len(),
                    })
            }
        }
    };
}

/// The text is not a UUID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidId;

impl fmt::Display for InvalidId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a UUID")
    }
}

impl std::error::Error for InvalidId {}

uuid_id!(
    /// The OS environment identified by the caller.
    EnvironmentId
);
uuid_id!(
    /// The partition a record belongs to.
    ScopeId
);
uuid_id!(
    /// One saved input (a Memory).
    InputId
);
uuid_id!(
    /// A conversation chosen by the caller; groups Memories for extraction.
    ConversationId
);
uuid_id!(
    /// One extraction group: the conversation ID, or the input ID of a
    /// Memory saved without one.
    GroupId
);
uuid_id!(
    /// One Claim.
    ClaimId
);
uuid_id!(
    /// One Topic.
    TopicId
);
uuid_id!(
    /// One Entity.
    EntityId
);
uuid_id!(
    /// One explicit alias of an Entity.
    EntityAliasId
);
uuid_id!(
    /// One LLM call, issued by the caller so a resend is recorded once.
    CallId
);

uuid_id!(
    /// One leased generation request.
    RequestId
);
uuid_id!(
    /// One attempted provider batch submission.
    SubmissionId
);

digest_id!(
    /// A vector target chosen by the caller; the core never interprets it.
    TargetId
);
digest_id!(
    /// Identifies the model and settings that produced a response.
    /// The core never interprets it.
    GeneratorId
);
digest_id!(
    /// The key of one unit of LLM work inside a Scope and stage.
    TargetKey
);

impl From<ConversationId> for GroupId {
    fn from(id: ConversationId) -> Self {
        Self(id.0)
    }
}

impl From<InputId> for GroupId {
    fn from(id: InputId) -> Self {
        Self(id.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_ids_round_trip_through_text() {
        let id = InputId::random();
        assert_eq!(id.to_string().parse::<InputId>(), Ok(id));
        assert_eq!("nope".parse::<InputId>(), Err(InvalidId));
    }
}
