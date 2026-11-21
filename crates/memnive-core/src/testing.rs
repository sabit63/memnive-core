//! Fixtures for tests: a database in a private directory and builders that
//! put Scopes, Memories and published knowledge straight into its tables.
//!
//! The builders let a test of one operation start from any state without
//! running the operations that normally produce it. They keep the invariants
//! the schema cannot check: evidence stays inside the Scope, knowledge text
//! is indexed, and published records carry the time of their write.

use crate::cancel::Cancel;
use crate::db::{Core, Writer};
use crate::ids::{ClaimId, ConversationId, EntityId, GroupId, InputId, ScopeId, TopicId};
use crate::llm::write_name_candidates;
use crate::model::{ClaimDecision, EntityDecision, Position, TimeAxis, TimeBound, TopicCategory};
use crate::text::index::{KnowledgeText, index_knowledge, index_memory};
use crate::text::scalar_len;
use crate::types::VectorTarget;
use crate::vector::math::encode;
use crate::vector::{EntityField, VectorSubjectId};
use crate::vector::{VectorCandidates, write_candidate_pairs};
use rusqlite::{Connection, OptionalExtension, params};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A database in its own directory under `target/`, removed when dropped.
///
/// Dereferences to the open [`Core`].
#[derive(Debug)]
pub struct TestDb {
    core: Option<Core>,
    directory: PathBuf,
}

impl Deref for TestDb {
    type Target = Core;

    fn deref(&self) -> &Core {
        self.core.as_ref().expect("the test database is open")
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        self.core = None;
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

impl Default for TestDb {
    fn default() -> Self {
        Self::new()
    }
}

/// A Memory to put into the database. Only the Scope and the body are
/// required; fill the rest with struct update syntax.
#[derive(Clone, Debug)]
pub struct TestMemory<'a> {
    /// The Scope.
    pub scope_id: ScopeId,
    /// The body.
    pub body: &'a str,
    /// The speaker.
    pub speaker: Option<&'a str>,
    /// When it was said.
    pub occurred_at: Option<i64>,
    /// Where it came from.
    pub source_tag: Option<&'a str>,
    /// The conversation it belongs to.
    pub conversation_id: Option<ConversationId>,
    /// The time zone recorded with the save.
    pub saved_time_zone: &'a str,
}

impl<'a> TestMemory<'a> {
    /// A Memory with only a body, saved in UTC.
    #[must_use]
    pub fn new(scope_id: ScopeId, body: &'a str) -> Self {
        Self {
            scope_id,
            body,
            speaker: None,
            occurred_at: None,
            source_tag: None,
            conversation_id: None,
            saved_time_zone: "UTC",
        }
    }
}

/// A Claim to put into the database.
#[derive(Clone, Debug)]
pub struct TestClaim<'a> {
    /// The Scope.
    pub scope_id: ScopeId,
    /// The text.
    pub text: &'a str,
    /// The Memories cited as evidence; each is cited whole.
    pub evidence: &'a [InputId],
    /// The position.
    pub position: Option<Position>,
    /// Whether the Claim is published; a draft has no `known_from`.
    pub published: bool,
    /// Puts the Claim into a new section even if its group already has one.
    pub new_section: bool,
}

impl<'a> TestClaim<'a> {
    /// A published Claim in the section of its group.
    #[must_use]
    pub fn new(scope_id: ScopeId, text: &'a str, evidence: &'a [InputId]) -> Self {
        Self {
            scope_id,
            text,
            evidence,
            position: None,
            published: true,
            new_section: false,
        }
    }
}

fn row_id(db: &Connection, table: &str, column: &str, id: &[u8; 16]) -> i64 {
    db.query_row(
        &format!("SELECT row_id FROM {table} WHERE {column} = ?"),
        [id.as_slice()],
        |row| row.get(0),
    )
    .unwrap_or_else(|error| panic!("{table} row for the fixture: {error}"))
}

impl TestDb {
    /// Creates and opens an empty database.
    ///
    /// # Panics
    /// Panics if the directory or the database cannot be created.
    #[must_use]
    pub fn new() -> Self {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-db")
            .join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&directory).expect("create the test directory");
        let core = Core::open(directory.join("core.db")).expect("open the test database");
        Self {
            core: Some(core),
            directory,
        }
    }

    /// The directory that holds the database and nothing else.
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// The path of the database file.
    #[must_use]
    pub fn db_path(&self) -> PathBuf {
        self.directory.join("core.db")
    }

    /// Closes the database; the files stay until the value is dropped.
    pub fn close(&mut self) {
        self.core = None;
    }

    /// Closes the database if it is open and opens it again.
    ///
    /// # Panics
    /// Panics if the database cannot be opened.
    pub fn reopen(&mut self) {
        self.core = None;
        self.core = Some(Core::open(self.db_path()).expect("reopen the test database"));
    }

    /// Waits for every hidden Scope to be removed.
    ///
    /// # Panics
    /// Panics if the count cannot be read or a Scope remains after 30 seconds.
    pub fn wait_for_scope_deletions(&self) {
        let cancel = Cancel::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let pending = self
                .pending_scope_deletions(&cancel)
                .expect("read the pending Scope deletion count");
            if pending == 0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{pending} Scope deletions still pending"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(test)]
    pub(crate) fn stop_scope_sweeper(&mut self) {
        self.core
            .as_mut()
            .expect("the test database is open")
            .stop_scope_sweeper();
    }

    fn put<T>(&self, put: impl FnOnce(&Writer<'_>) -> rusqlite::Result<T>) -> T {
        self.write(&Cancel::new(), |writer| Ok(put(writer)?))
            .expect("write the fixture")
    }

    /// Runs a query that returns one integer, for assertions.
    ///
    /// # Panics
    /// Panics if the query fails.
    #[must_use]
    pub fn query_i64(&self, sql: &str) -> i64 {
        self.read(&Cancel::new(), |reader| {
            Ok(reader.query_row(sql, [], |row| row.get(0))?)
        })
        .expect("run the assertion query")
    }

    /// The number of rows in a table, for assertions.
    #[must_use]
    pub fn count(&self, table: &str) -> i64 {
        self.query_i64(&format!("SELECT count(*) FROM {table}"))
    }

    /// Creates a Project Scope.
    #[must_use]
    pub fn scope(&self, name: &str) -> ScopeId {
        self.scope_of_kind("project", name)
    }

    /// Creates the Global Scope.
    #[must_use]
    pub fn global_scope(&self) -> ScopeId {
        self.scope_of_kind("global", "global")
    }

    fn scope_of_kind(&self, kind: &str, name: &str) -> ScopeId {
        let scope_id = ScopeId::random();
        self.put(|w| {
            w.execute(
                "INSERT INTO scope(scope_id, kind, name, created_at) VALUES (?, ?, ?, ?)",
                params![scope_id, kind, name, w.now()],
            )
        });
        scope_id
    }

    /// Saves a Memory with only a body.
    #[must_use]
    pub fn memory(&self, scope_id: ScopeId, body: &str) -> InputId {
        self.memory_with(&TestMemory::new(scope_id, body))
    }

    /// Saves a Memory and indexes its body.
    #[must_use]
    pub fn memory_with(&self, memory: &TestMemory<'_>) -> InputId {
        let input_id = InputId::random();
        self.put(|w| {
            w.execute(
                "INSERT INTO memory_input(input_id, scope_id, speaker, body, occurred_at, \
                 saved_at, saved_time_zone, source_tag, conversation_id) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    input_id,
                    memory.scope_id,
                    memory.speaker,
                    memory.body,
                    memory.occurred_at,
                    w.now(),
                    memory.saved_time_zone,
                    memory.source_tag,
                    memory.conversation_id,
                ],
            )?;
            index_memory(w, w.last_insert_rowid(), memory.body).expect("index the Memory");
            Ok(())
        });
        input_id
    }

    /// Marks Memories as extracted.
    pub fn mark_extracted(&self, input_ids: &[InputId]) {
        self.put(|w| {
            for input_id in input_ids {
                w.execute(
                    "INSERT OR IGNORE INTO extraction_done(input_row_id) \
                     SELECT row_id FROM memory_input WHERE input_id = ?",
                    [input_id],
                )?;
            }
            Ok(())
        });
    }

    /// The extraction group of a Memory: its conversation, or itself.
    #[must_use]
    pub fn group_of(&self, input_id: InputId) -> GroupId {
        self.read(&Cancel::new(), |reader| {
            let conversation: Option<ConversationId> = reader.query_row(
                "SELECT conversation_id FROM memory_input WHERE input_id = ?",
                [input_id],
                |row| row.get(0),
            )?;
            Ok(conversation.map_or_else(|| input_id.into(), GroupId::from))
        })
        .expect("read the group of the Memory")
    }

    /// Saves a published Claim that cites the given Memories whole.
    #[must_use]
    pub fn claim(&self, scope_id: ScopeId, text: &str, evidence: &[InputId]) -> ClaimId {
        self.claim_with(&TestClaim::new(scope_id, text, evidence))
    }

    /// Saves a Claim with its evidence and unknown period boundaries, and
    /// indexes its text when it is published.
    ///
    /// The Claim joins the section of its group (the group of its first
    /// evidence), or a new one. A draft Claim has no section.
    ///
    /// # Panics
    /// Panics if the Claim has no evidence.
    #[must_use]
    pub fn claim_with(&self, claim: &TestClaim<'_>) -> ClaimId {
        let claim_id = ClaimId::random();
        let first = *claim.evidence.first().expect("a Claim cites evidence");
        let group_id = self.group_of(first);
        self.put(|w| {
            let section = if claim.published {
                let existing = if claim.new_section {
                    None
                } else {
                    w.query_row(
                        "SELECT max(row_id) FROM section WHERE scope_id = ? AND group_id = ?",
                        params![claim.scope_id, group_id],
                        |row| row.get::<_, Option<i64>>(0),
                    )?
                };
                if let Some(section) = existing {
                    Some(section)
                } else {
                    w.execute(
                        "INSERT INTO section(scope_id, group_id) VALUES (?, ?)",
                        params![claim.scope_id, group_id],
                    )?;
                    Some(w.last_insert_rowid())
                }
            } else {
                None
            };
            w.execute(
                "INSERT INTO claim(claim_id, scope_id, group_id, section_row_id, text, \
                 position, known_from) VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![
                    claim_id,
                    claim.scope_id,
                    group_id,
                    section,
                    claim.text,
                    claim.position.map(Position::as_str),
                    claim.published.then(|| w.now()),
                ],
            )?;
            let claim_row = w.last_insert_rowid();
            for (position, input_id) in claim.evidence.iter().enumerate() {
                let (input_row, body): (i64, String) = w.query_row(
                    "SELECT row_id, body FROM memory_input WHERE input_id = ? AND scope_id = ?",
                    params![input_id, claim.scope_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                w.execute(
                    "INSERT INTO claim_evidence(claim_row_id, position, input_row_id, \
                     start_char, end_char) VALUES (?, ?, ?, 0, ?)",
                    params![
                        claim_row,
                        position as i64,
                        input_row,
                        scalar_len(&body) as i64
                    ],
                )?;
            }
            for axis in [TimeAxis::ValidFrom, TimeAxis::ValidTo] {
                w.execute(
                    "INSERT INTO claim_time(claim_row_id, axis, kind) VALUES (?, ?, 'unknown')",
                    params![claim_row, axis.as_str()],
                )?;
            }
            if claim.published {
                index_knowledge(w, KnowledgeText::Claim, claim_row, claim.text)
                    .expect("index the Claim");
            }
            Ok(())
        });
        claim_id
    }

    /// Sets one time boundary of a Claim, replacing the one it had.
    pub fn claim_time(&self, claim_id: ClaimId, axis: TimeAxis, bound: &TimeBound) {
        self.put(|w| {
            let claim_row = row_id(w, "claim", "claim_id", claim_id.as_bytes());
            let (value, basis, offset_days) = match bound {
                TimeBound::Unknown | TimeBound::Unbounded => (None, None, None),
                TimeBound::Absolute { value, basis, .. } => (Some(value.as_str()), *basis, None),
                TimeBound::Relative {
                    basis, offset_days, ..
                } => (None, Some(*basis), Some(*offset_days)),
            };
            w.execute(
                "INSERT OR REPLACE INTO claim_time(claim_row_id, axis, kind, value, \
                 basis_position, offset_days, resolved_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![
                    claim_row,
                    axis.as_str(),
                    bound.kind(),
                    value,
                    basis,
                    offset_days,
                    bound.resolved_at(),
                ],
            )
        });
    }

    /// Saves a published Topic over Claims of one section and indexes its
    /// title. The Topic joins the section of its first Claim.
    ///
    /// # Panics
    /// Panics if the Topic has no Claims.
    #[must_use]
    pub fn topic(&self, scope_id: ScopeId, title: &str, claims: &[ClaimId]) -> TopicId {
        let topic_id = TopicId::random();
        self.put(|w| {
            let section = self.section_of(w, claims);
            w.execute(
                "INSERT INTO topic(topic_id, scope_id, section_row_id, title, category, \
                 known_from) VALUES (?, ?, ?, ?, ?, ?)",
                params![
                    topic_id,
                    scope_id,
                    section,
                    title,
                    TopicCategory::Semantic.as_str(),
                    w.now(),
                ],
            )?;
            let topic_row = w.last_insert_rowid();
            for (position, claim_id) in claims.iter().enumerate() {
                w.execute(
                    "INSERT INTO topic_member(topic_row_id, position, claim_row_id) \
                     VALUES (?, ?, ?)",
                    params![
                        topic_row,
                        position as i64,
                        row_id(w, "claim", "claim_id", claim_id.as_bytes()),
                    ],
                )?;
            }
            index_knowledge(w, KnowledgeText::TopicTitle, topic_row, title)
                .expect("index the Topic");
            Ok(())
        });
        topic_id
    }

    /// Saves a published Entity, indexes its text, and records its name matches.
    /// Each Claim comes with whether the Entity is its target. The Entity joins
    /// the section of its first Claim.
    ///
    /// # Panics
    /// Panics if the Entity has no Claims.
    #[must_use]
    pub fn entity(
        &self,
        scope_id: ScopeId,
        name: &str,
        description: Option<&str>,
        claims: &[(ClaimId, bool)],
    ) -> EntityId {
        let entity_id = EntityId::random();
        self.write(&Cancel::new(), |w| {
            let ids = claims.iter().map(|(id, _)| *id).collect::<Vec<_>>();
            let section = self.section_of(w, &ids);
            w.execute(
                "INSERT INTO entity(entity_id, scope_id, section_row_id, name, description, \
                 known_from) VALUES (?, ?, ?, ?, ?, ?)",
                params![entity_id, scope_id, section, name, description, w.now()],
            )?;
            let entity_row = w.last_insert_rowid();
            for (claim_id, is_target) in claims {
                w.execute(
                    "INSERT INTO entity_claim(entity_row_id, claim_row_id, is_target) \
                     VALUES (?, ?, ?)",
                    params![
                        entity_row,
                        row_id(w, "claim", "claim_id", claim_id.as_bytes()),
                        is_target,
                    ],
                )?;
            }
            index_knowledge(w, KnowledgeText::EntityName, entity_row, name)
                .expect("index the Entity name");
            if let Some(description) = description {
                index_knowledge(w, KnowledgeText::EntityDescription, entity_row, description)
                    .expect("index the Entity description");
            }
            write_name_candidates(w, scope_id)
        })
        .expect("write the Entity fixture");
        entity_id
    }

    fn section_of(&self, db: &Connection, claims: &[ClaimId]) -> i64 {
        let first = claims.first().expect("the record has Claims");
        db.query_row(
            "SELECT section_row_id FROM claim WHERE claim_id = ?",
            [first],
            |row| row.get::<_, Option<i64>>(0),
        )
        .expect("read the section of the Claim")
        .expect("the Claim is published")
    }

    /// Records the current identity judgment of two Entities.
    pub fn entity_judgment(&self, a: EntityId, b: EntityId, decision: EntityDecision) {
        self.put(|w| {
            let a = row_id(w, "entity", "entity_id", a.as_bytes());
            let b = row_id(w, "entity", "entity_id", b.as_bytes());
            w.execute(
                "INSERT INTO entity_judgment(left_entity_row_id, right_entity_row_id, \
                 decision, prompt_fingerprint, known_from) VALUES (?, ?, ?, zeroblob(32), ?)",
                params![a.min(b), a.max(b), decision.as_str(), w.now()],
            )
        });
    }

    /// Records the current judgment of a source Claim about a candidate.
    pub fn claim_judgment(&self, source: ClaimId, candidate: ClaimId, decision: ClaimDecision) {
        self.put(|w| {
            w.execute(
                "INSERT INTO claim_judgment(source_claim_row_id, candidate_claim_row_id, \
                 decision, prompt_fingerprint, known_from) VALUES (?, ?, ?, zeroblob(32), ?)",
                params![
                    row_id(w, "claim", "claim_id", source.as_bytes()),
                    row_id(w, "claim", "claim_id", candidate.as_bytes()),
                    decision.as_str(),
                    w.now(),
                ],
            )
        });
    }

    /// Saves an open shared profile over Entities and indexes its name and
    /// description.
    pub fn profile(
        &self,
        scope_id: ScopeId,
        name: &str,
        description: Option<&str>,
        members: &[EntityId],
    ) {
        self.put(|w| {
            w.execute(
                "INSERT INTO entity_profile(scope_id, name, description, input_fingerprint, \
                 known_from) VALUES (?, ?, ?, zeroblob(32), ?)",
                params![scope_id, name, description, w.now()],
            )?;
            let profile_row = w.last_insert_rowid();
            for member in members {
                w.execute(
                    "INSERT INTO entity_profile_member(profile_row_id, entity_row_id) \
                     VALUES (?, ?)",
                    params![
                        profile_row,
                        row_id(w, "entity", "entity_id", member.as_bytes()),
                    ],
                )?;
            }
            index_knowledge(w, KnowledgeText::ProfileName, profile_row, name)
                .expect("index the profile name");
            if let Some(description) = description {
                index_knowledge(
                    w,
                    KnowledgeText::ProfileDescription,
                    profile_row,
                    description,
                )
                .expect("index the profile description");
            }
            Ok(())
        });
    }

    /// Stores one Vector that covers the whole text of a subject, registering
    /// the target if it is new and recording candidate pairs for Claim and Entity Vectors.
    pub fn vector(&self, target: &VectorTarget, subject: VectorSubjectId, vector: &[f32]) {
        self.write(&Cancel::new(), |w| {
            w.execute(
                "INSERT OR IGNORE INTO vector_target(target_id, dimensions, max_chars) \
                 VALUES (?, ?, ?)",
                params![target.id, target.dimensions, target.max_chars],
            )?;
            let embedding = encode(vector);
            let length = |sql: &str, id: &[u8; 16]| -> rusqlite::Result<(i64, i64)> {
                let (row, text): (i64, String) =
                    w.query_row(sql, [id.as_slice()], |row| Ok((row.get(0)?, row.get(1)?)))?;
                Ok((row, scalar_len(&text) as i64))
            };
            let row = match subject {
                VectorSubjectId::Memory(id) => {
                    let (row, end) = length(
                        "SELECT row_id, body FROM memory_input WHERE input_id = ?",
                        id.as_bytes(),
                    )?;
                    w.execute(
                        "INSERT INTO memory_vector(target_id, input_row_id, chunk_index, \
                         start_char, end_char, embedding) VALUES (?, ?, 0, 0, ?, ?)",
                        params![target.id, row, end, embedding],
                    )?;
                    row
                }
                VectorSubjectId::Claim(id) => {
                    let (row, end) = length(
                        "SELECT row_id, text FROM claim WHERE claim_id = ?",
                        id.as_bytes(),
                    )?;
                    w.execute(
                        "INSERT INTO claim_vector(target_id, claim_row_id, chunk_index, \
                         start_char, end_char, embedding) VALUES (?, ?, 0, 0, ?, ?)",
                        params![target.id, row, end, embedding],
                    )?;
                    row
                }
                VectorSubjectId::EntityName(id) | VectorSubjectId::EntityDescription(id) => {
                    let (field, sql) = if matches!(subject, VectorSubjectId::EntityName(_)) {
                        (
                            EntityField::Name,
                            "SELECT row_id, name FROM entity WHERE entity_id = ?",
                        )
                    } else {
                        (
                            EntityField::Description,
                            "SELECT row_id, description FROM entity WHERE entity_id = ?",
                        )
                    };
                    let (row, end) = length(sql, id.as_bytes())?;
                    w.execute(
                        "INSERT INTO entity_vector(target_id, entity_row_id, field, \
                         chunk_index, start_char, end_char, embedding) \
                         VALUES (?, ?, ?, 0, 0, ?, ?)",
                        params![target.id, row, field.as_str(), end, embedding],
                    )?;
                    row
                }
            };
            let kind = subject.subject();
            let peers =
                VectorCandidates::default()
                    .select(w, target.id, kind, row, &[vector], || w.check())?;
            write_candidate_pairs(w, target.id, kind, row, &peers)?;
            Ok(())
        })
        .expect("write the Vector fixture");
    }

    /// The `row_id` of a Memory, for assertions on tables keyed by it.
    #[must_use]
    pub fn memory_row(&self, input_id: InputId) -> Option<i64> {
        self.read(&Cancel::new(), |reader| {
            Ok(reader
                .query_row(
                    "SELECT row_id FROM memory_input WHERE input_id = ?",
                    [input_id],
                    |row| row.get(0),
                )
                .optional()?)
        })
        .expect("read the row of the Memory")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::TargetId;

    #[test]
    fn fixtures_build_a_consistent_graph() {
        let db = TestDb::new();
        let scope = db.scope("project");
        let conversation = ConversationId::random();
        let said = TestMemory {
            conversation_id: Some(conversation),
            occurred_at: Some(1_000),
            speaker: Some("Aoi"),
            ..TestMemory::new(scope, "The lighthouse moved to the north pier.")
        };
        let first = db.memory_with(&said);
        let second = db.memory_with(&TestMemory {
            body: "Aoi approved the move.",
            ..said.clone()
        });
        let alone = db.memory(scope, "A note without a conversation.");
        assert_eq!(db.group_of(first), GroupId::from(conversation));
        assert_eq!(db.group_of(alone), GroupId::from(alone));

        let moved = db.claim(scope, "The lighthouse is on the north pier.", &[first]);
        let approved = db.claim(scope, "Aoi approved the move.", &[first, second]);
        let draft = db.claim_with(&TestClaim {
            published: false,
            ..TestClaim::new(scope, "A draft.", &[alone])
        });
        let _ = draft;
        db.claim_time(
            moved,
            TimeAxis::ValidFrom,
            &TimeBound::Relative {
                basis: 0,
                offset_days: 1,
                resolved_at: Some(86_400_000),
            },
        );
        let _ = db.topic(scope, "Lighthouse move", &[moved, approved]);
        let lighthouse = db.entity(
            scope,
            "Lighthouse",
            Some("The harbor light."),
            &[(moved, true)],
        );
        let other = db.entity(scope, "The light", None, &[(approved, false)]);
        db.entity_judgment(other, lighthouse, EntityDecision::Same);
        db.claim_judgment(approved, moved, ClaimDecision::Outside);
        db.profile(scope, "Harbor lighthouse", None, &[lighthouse, other]);
        db.mark_extracted(&[first, second]);
        let target = VectorTarget {
            id: TargetId::from_bytes([7; 32]),
            dimensions: 2,
            max_chars: 100,
        };
        db.vector(&target, VectorSubjectId::Memory(first), &[1.0, 0.0]);
        db.vector(&target, VectorSubjectId::Claim(moved), &[0.0, 1.0]);
        db.vector(
            &target,
            VectorSubjectId::EntityName(lighthouse),
            &[1.0, 1.0],
        );
        db.vector(
            &target,
            VectorSubjectId::EntityDescription(lighthouse),
            &[1.0, 2.0],
        );

        for (table, rows) in [
            ("memory_input", 3),
            ("memory_fts", 3),
            ("section", 1),
            ("claim", 3),
            ("claim_evidence", 4),
            ("claim_time", 6),
            ("topic_member", 2),
            ("entity_claim", 2),
            ("entity_judgment", 1),
            ("claim_judgment", 1),
            ("entity_profile_member", 2),
            ("extraction_done", 2),
            ("knowledge_text", 7),
            ("knowledge_fts", 7),
            ("vector_target", 1),
            ("entity_vector", 2),
        ] {
            assert_eq!(db.count(table), rows, "{table}");
        }
        assert_eq!(db.count("pragma_foreign_key_check"), 0);
        assert_eq!(
            db.query_i64("SELECT count(*) FROM claim WHERE known_from IS NULL"),
            1
        );
        assert_eq!(
            db.query_i64(
                "SELECT count(*) FROM knowledge_fts WHERE knowledge_fts MATCH 'lighthouse'"
            ),
            4
        );
    }
}
