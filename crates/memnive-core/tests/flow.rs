//! Flows across operations, through the public API only.

use memnive_core::{
    AliasKind, CallId, Cancel, ChunkVector, Core, Error, FindInput, GeneratorId, InputId,
    LlmCallResult, LlmUsageRecord, LlmWorkQuery, Period, SaveInput, SaveManyOutcome,
    SaveVectorsOutcome, ScopeAlias, ScopeId, ScopeKind, Stage, SubjectVectors, TargetId, TargetKey,
    VectorSubject, VectorSubjectId, VectorTarget,
};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const GENERATOR: GeneratorId = GeneratorId::from_bytes([0; 32]);

/// A database in its own directory under the target directory.
struct Fixture {
    core: Option<Core>,
    directory: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "{name}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let core = Core::open(directory.join("core.db")).unwrap();
        Self {
            core: Some(core),
            directory,
        }
    }

    fn core(&self) -> &Core {
        self.core.as_ref().unwrap()
    }

    fn reopen(&mut self) {
        self.core = None;
        self.core = Some(Core::open(self.directory.join("core.db")).unwrap());
    }

    fn wait_for_scope_deletions(&self, cancel: &Cancel) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.core().pending_scope_deletions(cancel).unwrap() != 0 {
            assert!(Instant::now() < deadline, "Scope deletion did not finish");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Whether the database file or its WAL holds the bytes.
    fn files_contain(&self, needle: &[u8]) -> bool {
        ["core.db", "core.db-wal"].iter().any(|name| {
            std::fs::read(self.directory.join(name))
                .unwrap_or_default()
                .windows(needle.len())
                .any(|window| window == needle)
        })
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.core = None;
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn input(scope_id: ScopeId, body: &str) -> SaveInput {
    SaveInput {
        scope_id,
        speaker: None,
        body: body.to_owned(),
        occurred_at: None,
        source_tag: None,
        conversation_id: None,
        dedupe_key: None,
    }
}

fn target() -> VectorTarget {
    VectorTarget {
        id: TargetId::from_bytes([3; 32]),
        dimensions: 2,
        max_chars: 40,
    }
}

/// Embeds every Memory the core reports as missing, the way a Worker would.
fn embed_missing(core: &Core, scope: ScopeId) -> Vec<InputId> {
    let cancel = Cancel::new();
    let missing = core
        .missing_vector_chunks(&target(), VectorSubject::Memory, &[scope], 100, &cancel)
        .unwrap();
    let vectors = missing
        .iter()
        .map(|subject| SubjectVectors {
            subject: subject.subject,
            vectors: subject
                .chunks
                .iter()
                .map(|chunk| ChunkVector {
                    index: chunk.index,
                    vector: vec![1.0, chunk.text.chars().count() as f32],
                })
                .collect(),
        })
        .collect::<Vec<_>>();
    let outcomes = core.save_vectors(&target(), &vectors, &cancel).unwrap();
    assert!(
        outcomes
            .iter()
            .all(|outcome| *outcome == SaveVectorsOutcome::Saved)
    );
    missing
        .iter()
        .map(|subject| match subject.subject {
            VectorSubjectId::Memory(id) => id,
            other => panic!("unexpected subject {other:?}"),
        })
        .collect()
}

#[test]
fn a_forgotten_memory_leaves_no_trace_and_its_key_can_be_used_again() {
    let mut db = Fixture::new("forget");
    let cancel = Cancel::new();
    let core = db.core();
    let scope = core
        .create_scope(ScopeKind::Project, "harbor", &[], &cancel)
        .unwrap();

    let secret = SaveInput {
        dedupe_key: Some(b"request-1".to_vec()),
        speaker: Some("Aoi".to_owned()),
        ..input(
            scope,
            "The vault code is quillfeather-9. It changes next spring, after the audit.",
        )
    };
    let kept = core
        .save(&input(scope, "The lighthouse keeps its lamp lit."), &cancel)
        .unwrap();
    let forgotten = core.save(&secret, &cancel).unwrap();
    assert_eq!(core.save(&secret, &cancel).unwrap(), forgotten, "a resend");

    // The long body is cut into several chunks; both Memories get Vectors.
    let embedded = embed_missing(core, scope);
    assert_eq!(embedded, [kept, forgotten]);
    assert!(embed_missing(core, scope).is_empty());
    assert!(db.files_contain(b"quillfeather"));

    assert_eq!(
        core.forget(scope, &[forgotten, forgotten], &cancel)
            .unwrap(),
        [forgotten]
    );
    assert!(
        core.forget(scope, &[forgotten], &cancel)
            .unwrap()
            .is_empty()
    );
    assert!(core.get(scope, forgotten, &cancel).unwrap().is_none());
    assert!(core.get(scope, kept, &cancel).unwrap().is_some());
    assert!(!db.files_contain(b"quillfeather"), "body, index and WAL");
    assert_eq!(
        core.export_memories(scope, 10, None, &cancel)
            .unwrap()
            .memories
            .len(),
        1
    );

    // The key went with the row: the same request is a new input now.
    let again = core.save(&secret, &cancel).unwrap();
    assert_ne!(again, forgotten);
    assert_eq!(embed_missing(core, scope), [again]);

    db.reopen();
    let core = db.core();
    assert!(core.get(scope, again, &cancel).unwrap().is_some());
    assert!(embed_missing(core, scope).is_empty());
    // One chunk for the short body, two for the long one.
    assert_eq!(core.delete_vectors(target().id, &cancel).unwrap(), 3);
    assert_eq!(embed_missing(core, scope).len(), 2);
}

#[test]
fn scopes_keep_their_records_apart_until_they_are_deleted() {
    let db = Fixture::new("scopes");
    let cancel = Cancel::new();
    let core = db.core();
    let global = core
        .create_scope(ScopeKind::Global, "global", &[], &cancel)
        .unwrap();
    let project = core
        .create_scope(
            ScopeKind::Project,
            "harbor",
            &[ScopeAlias {
                kind: AliasKind::ProjectPath,
                value: "/work/harbor".to_owned(),
            }],
            &cancel,
        )
        .unwrap();

    let same_key = |scope| SaveInput {
        dedupe_key: Some(b"shared".to_vec()),
        ..input(scope, "kelpforest tide tables")
    };
    let outcomes = core
        .save_many(
            &[
                same_key(global),
                same_key(project),
                same_key(project),
                SaveInput {
                    body: "another body".to_owned(),
                    ..same_key(project)
                },
                input(project, ""),
            ],
            &cancel,
        )
        .unwrap();
    let (in_global, in_project) = match &outcomes[..] {
        [
            SaveManyOutcome::Saved(in_global),
            SaveManyOutcome::Saved(in_project),
            SaveManyOutcome::Duplicate(duplicate),
            SaveManyOutcome::Conflict,
            SaveManyOutcome::Invalid(_),
        ] => {
            assert_eq!(duplicate, in_project);
            (*in_global, *in_project)
        }
        other => panic!("unexpected outcomes {other:?}"),
    };
    assert!(core.get(global, in_project, &cancel).unwrap().is_none());

    assert!(matches!(
        core.delete_scope(global, &cancel),
        Err(Error::GlobalScopeUndeletable)
    ));
    assert_eq!(core.delete_scope(project, &cancel).unwrap(), 1);
    assert!(matches!(
        core.get(project, in_project, &cancel),
        Err(Error::UnknownScope)
    ));
    assert!(core.get(global, in_global, &cancel).unwrap().is_some());
    assert!(db.files_contain(b"kelpforest"), "the Global copy stays");

    db.wait_for_scope_deletions(&cancel);
    assert_eq!(core.clear_scope(global, &cancel).unwrap(), 1);
    db.wait_for_scope_deletions(&cancel);
    assert!(!db.files_contain(b"kelpforest"));
    let scopes = core.list_scopes(&cancel).unwrap();
    assert_eq!(scopes.len(), 1);
    assert_eq!(scopes[0].id, global);
}

#[test]
fn a_cleared_scope_accepts_saves_while_its_old_records_are_discarded() {
    let db = Fixture::new("clear-scope");
    let core = db.core();
    let cancel = Cancel::new();
    let aliases = [ScopeAlias {
        kind: AliasKind::ProjectPath,
        value: "/work/cormorant".into(),
    }];
    let scope = core
        .create_scope(ScopeKind::Project, "cormorant", &aliases, &cancel)
        .unwrap();
    let old = core
        .save(&input(scope, "driftwoodarchive"), &cancel)
        .unwrap();
    core.record_llm_usage(
        &LlmUsageRecord {
            batch: false,
            call_id: CallId::from_bytes([9; 16]),
            stage: Stage::Plan,
            scope_id: scope,
            target_key: TargetKey::from_bytes([8; 32]),
            provider_id: "provider".into(),
            model_id: "model".into(),
            started_at: 0,
            duration_ms: 1,
            result: LlmCallResult::Completed,
            input_tokens: None,
            output_tokens: None,
            cached_input_tokens: None,
            reasoning_output_tokens: None,
        },
        &cancel,
    )
    .unwrap();
    let usage = core.llm_usage(scope, Period::default(), &cancel).unwrap();
    assert_eq!(usage.len(), 1);
    let scopes = core.list_scopes(&cancel).unwrap();
    assert_eq!(scopes[0].aliases, aliases);
    let find = |word: &str| {
        core.find(
            &FindInput {
                scope_ids: vec![scope],
                words: Some(word.into()),
                ..FindInput::default()
            },
            &cancel,
        )
        .unwrap()
        .hits
    };
    assert_eq!(find("driftwoodarchive").len(), 1);
    assert!(db.files_contain(b"driftwoodarchive"));
    assert_eq!(core.clear_scope(scope, &cancel).unwrap(), 1);
    assert_eq!(core.list_scopes(&cancel).unwrap(), scopes);
    assert!(find("driftwoodarchive").is_empty());
    assert!(core.get(scope, old, &cancel).unwrap().is_none());
    assert_eq!(
        core.llm_usage(scope, Period::default(), &cancel).unwrap(),
        usage
    );
    let new = core.save(&input(scope, "sanderlings"), &cancel).unwrap();
    assert_eq!(find("sanderlings").len(), 1);

    db.wait_for_scope_deletions(&cancel);
    assert!(!db.files_contain(b"driftwoodarchive"));
    assert_eq!(
        core.get(scope, new, &cancel).unwrap().unwrap().body,
        "sanderlings"
    );
    let empty = core
        .create_scope(ScopeKind::Project, "empty", &[], &cancel)
        .unwrap();
    assert_eq!(core.clear_scope(empty, &cancel).unwrap(), 0);
    assert_eq!(core.pending_scope_deletions(&cancel).unwrap(), 0);
}

#[test]
fn scope_deletion_finishes_after_the_database_is_reopened() {
    let mut db = Fixture::new("resume-scope-deletion");
    let cancel = Cancel::new();
    let core = db.core();
    let scope = core
        .create_scope(ScopeKind::Project, "remove", &[], &cancel)
        .unwrap();
    let keep = core
        .create_scope(ScopeKind::Project, "keep", &[], &cancel)
        .unwrap();
    let old = vec![input(scope, "wigeonarchive"); 501];
    let count = core.save_many(&old, &cancel).unwrap().len();
    assert!(db.files_contain(b"wigeonarchive"));
    let kept = core.save(&input(keep, "oystercatcher"), &cancel).unwrap();

    assert_eq!(core.delete_scope(scope, &cancel).unwrap(), count as u64);
    db.reopen();
    db.wait_for_scope_deletions(&cancel);
    assert!(!db.files_contain(b"wigeonarchive"));
    assert_eq!(db.core().list_scopes(&cancel).unwrap()[0].id, keep);
    assert_eq!(
        db.core().get(keep, kept, &cancel).unwrap().unwrap().body,
        "oystercatcher"
    );
}

#[test]
fn a_response_prepared_before_a_rebuild_is_refused_after_it() {
    use memnive_core::{CompleteLlmOutcome, ConversationId, GroupId, LeaseLlmRequests};

    let db = Fixture::new("rebuild");
    let cancel = Cancel::new();
    let core = db.core();
    let scope = core
        .create_scope(ScopeKind::Project, "harbor", &[], &cancel)
        .unwrap();
    let conversation = ConversationId::from_bytes([7; 16]);
    core.save(
        &SaveInput {
            conversation_id: Some(conversation),
            ..input(scope, "Nothing in here is worth a Claim.")
        },
        &cancel,
    )
    .unwrap();

    let prepare = || {
        core.lease_llm_requests(
            &LeaseLlmRequests {
                query: LlmWorkQuery::Plan,
                scope_ids: &[scope],
                batch: false,
                limit: 1,
                ttl_ms: 60000,
                input_limit_bytes: 65536,
                generator_id: GENERATOR,
                plan_ready_before: None,
                contents_kind: Default::default(),
            },
            &cancel,
        )
        .unwrap()
        .requests
        .pop()
    };
    let no_claims = r#"{"claims":[]}"#;

    // The first round: no Claims, so the conversation is published at once.
    let first = prepare().unwrap();
    assert_eq!(
        core.complete_llm_request(first.request_id, no_claims, GENERATOR, Some(1), &cancel)
            .unwrap(),
        CompleteLlmOutcome::Published
    );
    assert!(prepare().is_none());

    // After the rebuild the conversation waits again, but the old ticket and
    // its response no longer fit: the rebuild left a draft with a new ID.
    core.rebuild_conversation(scope, GroupId::from(conversation), &cancel)
        .unwrap();
    assert_eq!(
        core.complete_llm_request(first.request_id, no_claims, GENERATOR, Some(1), &cancel)
            .unwrap(),
        CompleteLlmOutcome::Stale
    );

    // A ticket prepared after the rebuild works, once.
    let second = prepare().unwrap();
    assert_ne!(second.request_id, first.request_id);
    assert_eq!(
        core.complete_llm_request(second.request_id, no_claims, GENERATOR, Some(1), &cancel)
            .unwrap(),
        CompleteLlmOutcome::Published
    );
    assert_eq!(
        core.complete_llm_request(second.request_id, no_claims, GENERATOR, Some(1), &cancel)
            .unwrap(),
        CompleteLlmOutcome::Stale
    );
}

#[test]
fn a_reset_extraction_never_accepts_a_ticket_from_before_it() {
    use memnive_core::{CompleteLlmOutcome, ConversationId, GroupId, LeaseLlmRequests};

    let db = Fixture::new("reset");
    let cancel = Cancel::new();
    let core = db.core();
    let scope = core
        .create_scope(ScopeKind::Project, "harbor", &[], &cancel)
        .unwrap();
    let conversation = ConversationId::from_bytes([8; 16]);
    let in_conversation = |text: &str| SaveInput {
        conversation_id: Some(conversation),
        ..input(scope, text)
    };
    core.save(&in_conversation("The first thing said."), &cancel)
        .unwrap();

    let prepare = || {
        core.lease_llm_requests(
            &LeaseLlmRequests {
                query: LlmWorkQuery::Plan,
                scope_ids: &[scope],
                batch: false,
                limit: 1,
                ttl_ms: 60000,
                input_limit_bytes: 65536,
                generator_id: GENERATOR,
                plan_ready_before: None,
                contents_kind: Default::default(),
            },
            &cancel,
        )
        .unwrap()
        .requests
        .pop()
    };
    let no_claims = r#"{"claims":[]}"#;

    // A ticket is prepared and its response is held back.
    let early = prepare().unwrap();

    // The conversation is rebuilt, grows by one Memory, and loses it again.
    // The forget throws the draft of the rebuild away; a new one takes its
    // place, so the state never looks like it did when the ticket was made.
    core.rebuild_conversation(scope, GroupId::from(conversation), &cancel)
        .unwrap();
    let later = core
        .save(&in_conversation("Something added later."), &cancel)
        .unwrap();
    assert_eq!(core.forget(scope, &[later], &cancel).unwrap(), [later]);
    assert_eq!(
        core.complete_llm_request(early.request_id, no_claims, GENERATOR, Some(1), &cancel)
            .unwrap(),
        CompleteLlmOutcome::Stale
    );
    assert!(
        core.fail_llm_request(early.request_id, Some(1), &cancel)
            .unwrap()
            == memnive_core::FailLlmOutcome::Stale
    );

    // Two callers hold the same fresh ticket. One gives up and marks the
    // work as failed; the other stores a good response. The mark goes with
    // the success, so the conversation is listed again when it grows.
    let fresh = prepare().unwrap();
    assert!(prepare().is_none());
    assert_eq!(
        core.fail_llm_request(fresh.request_id, Some(1), &cancel)
            .unwrap(),
        memnive_core::FailLlmOutcome::MarkedFailed
    );
    assert_eq!(
        core.complete_llm_request(fresh.request_id, no_claims, GENERATOR, Some(1), &cancel)
            .unwrap(),
        CompleteLlmOutcome::Stale
    );
    core.clear_llm_failures(Stage::Plan, scope, &cancel)
        .unwrap();
    let fresh = prepare().unwrap();
    assert_eq!(
        core.complete_llm_request(fresh.request_id, no_claims, GENERATOR, Some(1), &cancel)
            .unwrap(),
        CompleteLlmOutcome::Published
    );
    core.save(
        &in_conversation("A new turn after the extraction."),
        &cancel,
    )
    .unwrap();
    assert_eq!(
        core.llm_work_status(LlmWorkQuery::Plan, &[scope], &cancel)
            .unwrap()
            .pending_unleased,
        1,
        "the old failure mark does not hide the new work"
    );
}
