use rusqlite::{named_params, params};

use super::*;
use crate::model::{TimeAxis, TimeBound};
use crate::testing::{TestClaim, TestDb, TestMemory};
use crate::{
    ChunkVector, ConversationId, SaveVectorsOutcome, SubjectVectors, TargetId, VectorSubject,
    VectorSubjectId,
};

fn input(scope: ScopeId, query: &str) -> SearchInput {
    SearchInput {
        scope_ids: vec![scope],
        query: query.into(),
        ..SearchInput::default()
    }
}

fn run(db: &TestDb, input: &SearchInput) -> SearchOutput {
    db.search(input, None, &Cancel::new())
        .expect("search succeeds")
}

fn record(hit: &SearchHit) -> SearchRef {
    match &hit.record {
        SearchRecord::Memory { attributes, .. } => SearchRef::Memory(attributes.input_id),
        SearchRecord::Claim { claim, .. } => SearchRef::Claim(claim.id),
        SearchRecord::Topic(topic) => SearchRef::Topic(topic.id),
        SearchRecord::Entity { entity, .. } => SearchRef::Entity(entity.id),
    }
}

fn records(output: &SearchOutput) -> Vec<SearchRef> {
    output.hits.iter().map(record).collect()
}

fn last_write(db: &TestDb) -> i64 {
    db.query_i64("SELECT last_write_at FROM core_state")
}

fn target() -> VectorTarget {
    VectorTarget {
        id: TargetId::from_bytes([1; 32]),
        dimensions: 2,
        max_chars: 128,
    }
}

type EmbedReply = std::result::Result<Vec<Vec<f32>>, ApiError>;

struct FakeEmbedder<F>(VectorTarget, F);

impl<F: Fn(&[&str], &Cancel) -> EmbedReply + Send + Sync> Embedder for FakeEmbedder<F> {
    fn target(&self) -> VectorTarget {
        self.0
    }

    fn embed(&self, texts: &[&str], cancel: &Cancel) -> EmbedReply {
        (self.1)(texts, cancel)
    }
}

fn fake(
    target: VectorTarget,
    reply: impl Fn(&[&str], &Cancel) -> EmbedReply + Send + Sync,
) -> impl Embedder {
    FakeEmbedder(target, reply)
}

fn fixed(target: VectorTarget) -> impl Embedder {
    fake(target, |_, _| Ok(vec![vec![1.0, 0.0]]))
}

fn run_with(db: &TestDb, input: &SearchInput, embedder: &dyn Embedder) -> SearchOutput {
    db.search(input, Some(embedder), &Cancel::new())
        .expect("search succeeds")
}

#[test]
fn relation_steps_keep_the_root_to_peer_query_plan() {
    let db = TestDb::new();
    let plans = db
        .read(&Cancel::new(), |reader| {
            let kinds = [
                RecordKind::Memory,
                RecordKind::Claim,
                RecordKind::Topic,
                RecordKind::Entity,
            ];
            let mut plans = Vec::new();
            for root in kinds {
                for peer in kinds {
                    let Some(sql) = super::relations::neighbors_sql(root, peer)? else {
                        continue;
                    };
                    let mut statement = reader.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                    let rows = statement.query_map(
                        named_params! { ":row": 1_i64, ":known_at": i64::MAX },
                        |row| row.get::<_, String>(3),
                    )?;
                    plans.push((
                        format!("{root:?}->{peer:?}"),
                        rows.collect::<rusqlite::Result<Vec<_>>>()?,
                    ));
                }
            }
            Ok(plans)
        })
        .unwrap();
    assert_eq!(plans.len(), 9, "every step of the related_to table");

    let forbidden = [
        "topic_by_scope",
        "entity_by_scope",
        "claim_by_group",
        "section_by_group",
        "memory_input_by_time",
        "memory_input_by_conversation",
    ];
    for (path, details) in plans {
        assert!(!details.is_empty(), "no plan for {path}");
        for detail in details {
            assert!(
                !detail.starts_with("SCAN "),
                "{path} scans a table: {detail}"
            );
            for index in forbidden {
                assert!(!detail.contains(index), "{path} uses {index}: {detail}");
            }
        }
    }
}

#[test]
fn validates_query_limit_period_scope_and_cancellation() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let cancel = Cancel::new();
    let unused = fake(target(), |_, _| panic!("invalid input reached embed"));
    let invalid = |input: &SearchInput, expected| {
        assert!(matches!(
            db.search(input, Some(&unused), &cancel),
            Err(Error::Invalid(error)) if error.field == expected
        ));
    };
    for query in ["", "needle\0suffix"] {
        invalid(&input(scope, query), "query");
    }
    let mut request = input(scope, "needle");
    for tag in [String::new(), "記".repeat(501)] {
        request.source_tag = Some(tag);
        invalid(&request, "source_tag");
    }
    request.source_tag = None;
    for limit in [0, 101] {
        request.limit = Some(limit);
        invalid(&request, "limit");
    }
    request.limit = Some(100);
    request.period = Some(Period {
        from: Some(10),
        to: Some(10),
    });
    invalid(&request, "period");
    request.period = None;
    request.conditions.occurred_period = Some(SearchTimeRange { from: 20, to: 10 });
    invalid(&request, "occurred_period");
    request.conditions.occurred_period = None;
    request.conditions.validity = Some(SearchValidity::Period {
        range: SearchTimeRange { from: 20, to: 20 },
        mode: ValidPeriodMode::Overlap,
    });
    invalid(&request, "valid_period");
    request.conditions.validity = None;
    request.known_at = Some(-1);
    invalid(&request, "known_at");
    request.known_at = None;
    request.scope_ids.push(ScopeId::from_bytes([0; 16]));
    assert!(matches!(
        db.search(&request, Some(&unused), &cancel),
        Err(Error::UnknownScope)
    ));
    cancel.cancel();
    assert!(matches!(
        db.search(&request, Some(&unused), &cancel),
        Err(Error::Cancelled)
    ));
}

#[test]
fn has_knowledge_selects_only_requested_scopes_and_knowledge_kinds() {
    use RecordKind::{Claim, Entity, Memory, Topic};

    let db = TestDb::new();
    let scope = db.global_scope();
    let empty = db.scope("empty");
    let evidence = db.memory(scope, "evidence");
    let kinds = [Claim, Topic, Entity];
    let has = |scopes: &[ScopeId], kinds: &[RecordKind]| {
        db.has_knowledge(scopes, kinds, i64::MAX, &Cancel::new())
            .unwrap()
    };
    assert!(!has(&[scope], &kinds));
    let _ = db.claim_with(&TestClaim {
        published: false,
        ..TestClaim::new(scope, "draft", &[evidence])
    });
    assert!(!has(&[scope], &[Memory, Claim]));

    let _ = db.claim(scope, "published", &[evidence]);
    assert!(has(&[scope], &[Claim]));
    assert!(has(&[empty, scope], &[Memory, Topic, Claim, Claim]));
    assert!(!has(&[scope], &[Topic]));
    assert!(!has(&[empty], &kinds));
    assert!(!has(&[], &kinds));
    assert!(!has(&[scope], &[]));
    assert!(!has(&[scope], &[Memory]));
}

#[test]
fn has_knowledge_matches_search_at_publication_and_evidence_boundaries() {
    use RecordKind::{Claim, Entity, Topic};

    let db = TestDb::new();
    let scope = db.global_scope();
    let evidence = db.memory(scope, "evidence");
    let claim = db.claim_with(&TestClaim {
        position: Some(Position::Withdrawn),
        ..TestClaim::new(scope, "needle", &[evidence])
    });
    let claim_at = last_write(&db);
    let _ = db.topic(scope, "needle", &[claim]);
    let topic_at = last_write(&db);
    let _ = db.entity(scope, "needle", None, &[(claim, true)]);
    let entity_at = last_write(&db);

    let check = |kind, known_at, expected| {
        let mut request = input(scope, "needle");
        request.scope.kinds = vec![kind];
        request.known_at = Some(known_at);
        let has_hits = !run(&db, &request).hits.is_empty();
        assert_eq!(has_hits, expected, "{kind:?} search at {known_at}");
        assert_eq!(
            db.has_knowledge(&[scope], &[kind], known_at, &Cancel::new())
                .unwrap(),
            has_hits,
            "{kind:?} existence at {known_at}"
        );
    };
    for (kind, published) in [(Claim, claim_at), (Topic, topic_at), (Entity, entity_at)] {
        check(kind, published - 1, false);
        check(kind, published, true);
    }

    let evidence_at = db
        .write(&Cancel::new(), |writer| {
            let saved_at = writer.now();
            writer.execute(
                "UPDATE memory_input SET saved_at = ? WHERE input_id = ?",
                params![saved_at, evidence],
            )?;
            Ok(saved_at)
        })
        .expect("make the evidence visible after all three publications");
    check(Claim, evidence_at - 1, false);
    check(Claim, evidence_at, true);
    check(Topic, evidence_at - 1, true);
    check(Entity, evidence_at - 1, true);
}

#[test]
fn has_knowledge_validates_scopes_time_and_cancellation() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let unknown = ScopeId::from_bytes([0; 16]);
    let cancel = Cancel::new();
    let kinds = [RecordKind::Claim];
    let _ = db.claim(scope, "published", &[db.memory(scope, "evidence")]);
    for selection in [kinds.as_slice(), &[]] {
        assert!(matches!(
            db.has_knowledge(&[scope, unknown], selection, i64::MAX, &cancel),
            Err(Error::UnknownScope)
        ));
    }
    assert!(matches!(
        db.has_knowledge(&[scope], &kinds, -1, &cancel),
        Err(Error::Invalid(error))
            if error.field == "known_at" && error.reason == InvalidReason::OutOfRange
    ));
    cancel.cancel();
    assert!(matches!(
        db.has_knowledge(&[scope], &kinds, i64::MAX, &cancel),
        Err(Error::Cancelled)
    ));
}

#[test]
fn source_tag_filters_memories_and_knowledge_in_search_and_explain() {
    use std::collections::HashSet;

    let db = TestDb::new();
    let scope = db.global_scope();
    let plain = db.memory(scope, "needle");
    let tagged = db.memory_with(&TestMemory {
        source_tag: Some("explicit"),
        ..TestMemory::new(scope, "needle")
    });
    let other = db.memory_with(&TestMemory {
        source_tag: Some("Explicit"),
        ..TestMemory::new(scope, "needle")
    });
    let plain_claim = db.claim(scope, "needle", &[plain]);
    let claim = db.claim(scope, "needle", &[plain, tagged]);
    let plain_topic = db.topic(scope, "needle", &[plain_claim]);
    let topic = db.topic(scope, "needle", &[plain_claim, claim]);
    let plain_entity = db.entity(scope, "needle", None, &[(plain_claim, true)]);
    let entity = db.entity(
        scope,
        "needle",
        None,
        &[(plain_claim, true), (claim, false)],
    );
    let mut request = input(scope, "needle");
    request.scope.kinds = vec![
        RecordKind::Memory,
        RecordKind::Claim,
        RecordKind::Topic,
        RecordKind::Entity,
    ];
    request.scope.include_represented = true;
    let matching = HashSet::from([
        SearchRef::Memory(tagged),
        SearchRef::Claim(claim),
        SearchRef::Topic(topic),
        SearchRef::Entity(entity),
    ]);
    let mut all = matching.clone();
    all.extend([
        SearchRef::Memory(plain),
        SearchRef::Memory(other),
        SearchRef::Claim(plain_claim),
        SearchRef::Topic(plain_topic),
        SearchRef::Entity(plain_entity),
    ]);
    assert_eq!(
        records(&run(&db, &request))
            .into_iter()
            .collect::<HashSet<_>>(),
        all
    );

    request.source_tag = Some("explicit".into());
    let output = run(&db, &request);
    assert_eq!(output.candidates, 4);
    assert_eq!(
        records(&output).into_iter().collect::<HashSet<_>>(),
        matching
    );
    let explained = explain(&db, &request);
    assert_eq!(explained.candidates, output.candidates);
    assert_eq!(
        explained
            .hits
            .into_iter()
            .map(|entry| entry.hit)
            .collect::<Vec<_>>(),
        output.hits
    );
}

#[test]
fn source_tag_ignores_unpublished_claims() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let plain = db.memory(scope, "plain evidence");
    let tagged = db.memory_with(&TestMemory {
        source_tag: Some("explicit"),
        ..TestMemory::new(scope, "tagged evidence")
    });
    let published = db.claim(scope, "published", &[plain]);
    let draft = db.claim_with(&TestClaim {
        published: false,
        ..TestClaim::new(scope, "draft", &[plain, tagged])
    });
    let _ = db.topic(scope, "needle", &[published, draft]);
    let _ = db.entity(scope, "needle", None, &[(published, true), (draft, false)]);

    let mut request = input(scope, "needle");
    request.scope.kinds = vec![RecordKind::Topic, RecordKind::Entity];
    request.source_tag = Some("explicit".into());
    assert_eq!(run(&db, &request).candidates, 0);
}

#[test]
fn zero_max_chars_is_invalid_for_registered_and_unregistered_targets() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let memory = db.memory(scope, "evidence");
    let registered = target();
    let invalid = |target| {
        let embedder = fake(target, |_, _| panic!("invalid target reached embed"));
        assert!(matches!(
            db.search(&input(scope, "query"), Some(&embedder), &Cancel::new()),
            Err(Error::Invalid(error))
                if error.field == "max_chars" && error.reason == InvalidReason::OutOfRange
        ));
    };

    invalid(VectorTarget {
        max_chars: 0,
        ..registered
    });
    db.vector(&registered, VectorSubjectId::Memory(memory), &[1.0, 0.0]);
    invalid(VectorTarget {
        max_chars: 0,
        ..registered
    });
}

#[test]
fn skips_embedding_for_whitespace() {
    let db = TestDb::new();
    let embedder = fake(target(), |_, _| panic!("whitespace reached embed"));
    let output = run_with(&db, &input(db.global_scope(), " \t\n　"), &embedder);
    assert_eq!(output.semantic, SemanticSearch::NotRequested);
    assert_eq!(output.candidates, 0);
}

#[test]
fn embedding_failure_preserves_the_error_and_lexical_results() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let id = db.memory(scope, "needle");
    let other = db.memory(scope, "unrelated");
    db.vector(&target(), VectorSubjectId::Memory(other), &[1.0, 0.0]);
    let request = input(scope, "needle");
    let mut error = ApiError::new(ApiErrorKind::Timeout);
    error.usage.input_tokens = Some(3);
    let output = run_with(&db, &request, &fake(target(), |_, _| Err(error)));
    assert_eq!(output.semantic, SemanticSearch::Failed(error));
    assert_eq!(records(&output), [SearchRef::Memory(id)]);
    for vectors in [
        vec![],
        vec![vec![1.0, 0.0]; 2],
        vec![vec![1.0]],
        vec![vec![0.0, -0.0]],
        vec![vec![f32::NAN, 1.0]],
        vec![vec![f32::INFINITY, 1.0]],
    ] {
        let output = run_with(&db, &request, &fake(target(), |_, _| Ok(vectors.clone())));
        assert_eq!(
            output.semantic,
            SemanticSearch::Failed(ApiErrorKind::InvalidResponse.into()),
            "{vectors:?}"
        );
        assert_eq!(records(&output), [SearchRef::Memory(id)]);
        assert_eq!(output.hits[0].similarity, None);
    }
}

#[test]
fn validates_min_similarity_before_embedding_even_without_an_embedder() {
    let db = TestDb::new();
    let mut request = input(db.global_scope(), "needle");
    let unused = fake(target(), |_, _| panic!("invalid threshold reached embed"));
    for minimum in [f64::NAN, -0.1, 1.01] {
        request.min_similarity = Some(minimum);
        for embedder in [None, Some(&unused as &dyn Embedder)] {
            assert!(matches!(
                db.search(&request, embedder, &Cancel::new()),
                Err(Error::Invalid(error)) if error.field == "min_similarity" && error.reason == InvalidReason::OutOfRange
            ));
        }
    }
}

#[test]
fn search_explain_rejects_zero_rerank_pool() {
    let db = TestDb::new();
    let request = input(db.global_scope(), "needle");
    let result = db.search_explain(
        &request,
        None,
        SearchEvalOptions {
            rerank: Some(RerankParams {
                pool: 0,
                ..RerankParams::DEFAULT
            }),
            ..SearchEvalOptions::default()
        },
        &Cancel::new(),
    );
    assert!(matches!(
        result,
        Err(Error::Invalid(error))
            if error.field == "pool" && error.reason == InvalidReason::OutOfRange
    ));
}

#[test]
fn embeds_the_whole_query_once_without_registering_its_target() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let db = TestDb::new();
    let scope = db.global_scope();
    let calls = AtomicUsize::new(0);
    let request = input(scope, "  a needle  ");
    let embedder = fake(
        VectorTarget {
            max_chars: 2,
            ..target()
        },
        |texts, _| {
            assert_eq!(texts, [request.query.as_str()]);
            calls.fetch_add(1, Ordering::Relaxed);
            let _ = db.memory(scope, "needle");
            Ok(vec![vec![1.0, 0.0]])
        },
    );
    let output = run_with(&db, &request, &embedder);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(output.semantic, SemanticSearch::Used);
    assert_eq!(
        output.candidates, 1,
        "search sees a write made during embedding"
    );
    assert_eq!(db.count("vector_target"), 0);
}

#[test]
fn rejects_registered_target_mismatch_before_embedding() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let id = db.memory(scope, "needle");
    let target = target();
    db.vector(&target, VectorSubjectId::Memory(id), &[1.0, 0.0]);
    for mismatch in [
        VectorTarget {
            max_chars: 256,
            ..target
        },
        VectorTarget {
            dimensions: 3,
            ..target
        },
    ] {
        let embedder = fake(mismatch, |_, _| panic!("mismatched target reached embed"));
        assert!(matches!(
            db.search(&input(scope, "needle"), Some(&embedder), &Cancel::new()),
            Err(Error::VectorTargetMismatch)
        ));
    }
}

#[test]
fn cancellation_during_embedding_stops_search() {
    let db = TestDb::new();
    let request = input(db.global_scope(), "needle");
    for reply in [Ok(vec![vec![1.0, 0.0]]), Err(ApiErrorKind::Timeout.into())] {
        let embedder = fake(target(), |_, cancel| {
            cancel.cancel();
            reply.clone()
        });
        assert!(matches!(
            db.search(&request, Some(&embedder), &Cancel::new()),
            Err(Error::Cancelled)
        ));
    }
    let cancelled = fake(target(), |_, _| Err(ApiErrorKind::Cancelled.into()));
    assert!(matches!(
        db.search(&request, Some(&cancelled), &Cancel::new()),
        Err(Error::Cancelled)
    ));
}

#[test]
fn combines_lexical_and_semantic_ranks_across_memories_and_reports_scores() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let other = db.scope("unreadable");
    let lexical = db.memory_with(&TestMemory {
        speaker: Some("Speaker"),
        occurred_at: Some(10),
        source_tag: Some("source"),
        saved_time_zone: "Asia/Tokyo",
        ..TestMemory::new(scope, "aurora comet. Comet elsewhere.")
    });
    let both = db.memory_with(&TestMemory {
        occurred_at: Some(20),
        ..TestMemory::new(scope, "aurora only")
    });
    let semantic = db.memory_with(&TestMemory {
        occurred_at: Some(30),
        ..TestMemory::new(scope, "radiance")
    });
    let weak = db.memory(scope, "unrelated sentence");
    let hidden = db.memory(other, "aurora comet");
    let wrong_target = db.memory(scope, "different target");
    let target = target();
    db.vector(&target, VectorSubjectId::Memory(lexical), &[0.0, 1.0]);
    db.vector(&target, VectorSubjectId::Memory(both), &[3.0, 4.0]);
    db.vector(&target, VectorSubjectId::Memory(semantic), &[1.0, 0.0]);
    db.vector(&target, VectorSubjectId::Memory(weak), &[0.0, 1.0]);
    db.vector(&target, VectorSubjectId::Memory(hidden), &[1.0, 0.0]);
    db.vector(
        &VectorTarget {
            id: TargetId::from_bytes([2; 32]),
            ..target
        },
        VectorSubjectId::Memory(wrong_target),
        &[1.0, 0.0],
    );
    let mut request = input(scope, "aurora comet");
    let lexical_only = run(&db, &request);
    assert_eq!(lexical_only.semantic, SemanticSearch::NotRequested);
    assert_eq!(
        records(&lexical_only),
        [SearchRef::Memory(lexical), SearchRef::Memory(both)]
    );
    let embedder = fixed(target);
    let output = run_with(&db, &request, &embedder);
    assert_eq!(output.semantic, SemanticSearch::Used);
    assert_eq!(output.candidates, 3);
    assert_eq!(
        records(&output),
        [
            SearchRef::Memory(lexical),
            SearchRef::Memory(both),
            SearchRef::Memory(semantic),
        ]
    );

    let direct = db
        .search_explain(
            &request,
            Some(&embedder),
            SearchEvalOptions {
                rerank: None,
                ..SearchEvalOptions::default()
            },
            &Cancel::new(),
        )
        .unwrap();
    assert_eq!(
        direct
            .hits
            .iter()
            .map(|entry| record(&entry.hit))
            .collect::<Vec<_>>(),
        [
            SearchRef::Memory(both),
            SearchRef::Memory(semantic),
            SearchRef::Memory(lexical),
        ]
    );
    assert_eq!(
        direct.hits[0]
            .channels
            .iter()
            .map(|c| (c.channel, c.rank))
            .collect::<Vec<_>>(),
        [(ExplainChannel::Lexical, 2), (ExplainChannel::Semantic, 2)]
    );
    let expected_both_lexical = 1.0 / (1.0 + (3.0_f64 / 2.0).ln() + 1.0);
    assert!((direct.hits[0].hit.lexical - expected_both_lexical).abs() < 1e-12);
    assert_eq!(direct.hits[0].hit.similarity, Some(0.8));
    assert_eq!(
        (direct.hits[1].hit.lexical, direct.hits[1].hit.similarity),
        (0.0, Some(1.0))
    );
    assert_eq!(
        (direct.hits[2].hit.lexical, direct.hits[2].hit.similarity),
        (1.0, Some(0.5))
    );
    let baseline = db
        .search_explain(
            &request,
            Some(&embedder),
            SearchEvalOptions::baseline(),
            &Cancel::new(),
        )
        .unwrap();
    assert_eq!(baseline.semantic, SemanticSearch::Used);
    assert_eq!(
        (
            baseline.hits[0].hit.lexical,
            baseline.hits[0].hit.similarity
        ),
        (0.5, Some(0.8))
    );
    let hit = &output.hits[0];
    assert_eq!(hit.scope_id, scope);
    let SearchRecord::Memory {
        attributes,
        excerpt,
    } = &hit.record
    else {
        panic!("expected lexical Memory");
    };
    assert_eq!(attributes.speaker.as_deref(), Some("Speaker"));
    assert_eq!(attributes.occurred_at, Some(10));
    assert!(attributes.saved_at > 10);
    assert_eq!(attributes.source_tag.as_deref(), Some("source"));
    assert_eq!(attributes.saved_time_zone, "Asia/Tokyo");
    assert_eq!(excerpt.text, "aurora comet. Comet elsewhere.");
    request.min_similarity = Some(0.5);
    let output = run_with(&db, &request, &embedder);
    assert_eq!(output.candidates, 4);
    assert!(records(&output).contains(&SearchRef::Memory(weak)));
    request.limit = Some(1);
    assert_eq!(run_with(&db, &request, &embedder).candidates, 4);
    assert_eq!(run_with(&db, &request, &embedder).hits.len(), 1);
}

#[test]
fn excerpts_use_scalar_offsets_at_lexical_match_or_strongest_vector_chunk() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let body = format!("{} needle {}", "😀".repeat(1300), "界".repeat(1300));
    let id = db.memory(scope, &body);
    let target = VectorTarget {
        max_chars: 300,
        ..target()
    };
    let cancel = Cancel::new();
    let missing = db
        .missing_vector_chunks(&target, VectorSubject::Memory, &[scope], 1, &cancel)
        .unwrap();
    let chunks = &missing[0].chunks;
    let last_start = body.chars().count() - chunks.last().unwrap().text.chars().count();
    assert!(last_start > 2_000);
    let mut vectors: Vec<_> = chunks
        .iter()
        .map(|chunk| ChunkVector {
            index: chunk.index,
            vector: vec![0.0, 1.0],
        })
        .collect();
    vectors.last_mut().unwrap().vector = vec![1.0, 0.0];
    assert_eq!(
        db.save_vectors(
            &target,
            &[SubjectVectors {
                subject: VectorSubjectId::Memory(id),
                vectors
            }],
            &cancel
        )
        .unwrap(),
        [SaveVectorsOutcome::Saved],
    );
    let mut request = input(scope, "unrelated");
    let embedder = fixed(target);
    let output = run_with(&db, &request, &embedder);
    let SearchRecord::Memory { excerpt, .. } = &output.hits[0].record else {
        panic!("expected semantic Memory");
    };
    assert_eq!(excerpt.total, 2608);
    assert_eq!(excerpt.end - excerpt.start, 1_000);
    assert!(excerpt.start <= last_start && last_start < excerpt.end);
    assert_eq!(excerpt.end, excerpt.total);
    assert!(excerpt.omitted_before && !excerpt.omitted_after);
    request.query = "needle".into();
    let output = run_with(&db, &request, &embedder);
    let SearchRecord::Memory { excerpt, .. } = &output.hits[0].record else {
        panic!("expected lexical Memory");
    };
    assert!(excerpt.text.contains("needle"));
    assert_eq!(excerpt.end - excerpt.start, 1_000);
    assert!(excerpt.omitted_before && excerpt.omitted_after);
    assert_eq!(
        excerpt.text,
        body.chars()
            .skip(excerpt.start)
            .take(1_000)
            .collect::<String>()
    );
}

#[test]
fn joined_word_parts_find_a_memory_and_anchor_its_excerpt() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let before = format!("{} open src/text/", "😀".repeat(1300));
    let body = format!("{before}words.rs now {}", "界".repeat(1300));
    let id = db.memory(scope, &body);

    let output = run(&db, &input(scope, "words"));
    assert_eq!(records(&output), [SearchRef::Memory(id)]);
    let SearchRecord::Memory { excerpt, .. } = &output.hits[0].record else {
        panic!("expected a Memory");
    };
    let start = before.chars().count();
    assert!(excerpt.start <= start && start + "words".len() <= excerpt.end);
    assert!(excerpt.text.contains("src/text/words.rs"));
}

#[test]
fn memory_period_is_half_open_and_uses_saved_time_as_fallback() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let fallback = db.memory(scope, "needle");
    let saved = last_write(&db);
    let at_start = db.memory_with(&TestMemory {
        occurred_at: Some(saved),
        ..TestMemory::new(scope, "needle")
    });
    let _at_end = db.memory_with(&TestMemory {
        occurred_at: Some(saved + 1),
        ..TestMemory::new(scope, "needle")
    });
    let _before = db.memory_with(&TestMemory {
        occurred_at: Some(saved - 1),
        ..TestMemory::new(scope, "needle")
    });
    let mut request = input(scope, "needle");
    request.period = Some(Period {
        from: Some(saved),
        to: Some(saved + 1),
    });
    assert_eq!(
        records(&run(&db, &request)),
        [SearchRef::Memory(at_start), SearchRef::Memory(fallback)]
    );
}

#[test]
fn representation_uses_visible_claim_evidence_and_record_time() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let represented = db.memory(scope, "needle represented");
    let empty_extraction = db.memory(scope, "needle empty");
    db.mark_extracted(&[empty_extraction]);
    let draft_evidence = db.memory(scope, "needle draft");
    let _draft = db.claim_with(&TestClaim {
        published: false,
        ..TestClaim::new(scope, "needle draft", &[draft_evidence])
    });
    let before_publication = last_write(&db);
    let claim = db.claim(scope, "needle published", &[represented]);
    let late = db.memory(scope, "needle late");
    let mut request = input(scope, "needle");
    request.known_at = Some(before_publication);
    let output = run(&db, &request);
    assert_eq!(output.known_at, before_publication);
    assert_eq!(
        records(&output),
        [
            SearchRef::Memory(draft_evidence),
            SearchRef::Memory(empty_extraction),
            SearchRef::Memory(represented),
        ]
    );
    request.known_at = Some(i64::MAX);
    let output = run(&db, &request);
    assert_eq!(output.known_at, last_write(&db));
    assert_eq!(
        records(&output),
        [
            SearchRef::Memory(late),
            SearchRef::Memory(draft_evidence),
            SearchRef::Memory(empty_extraction),
            SearchRef::Claim(claim),
        ]
    );
    request.scope.include_represented = true;
    assert_eq!(run(&db, &request).candidates, 5);
    assert!(records(&run(&db, &request)).contains(&SearchRef::Memory(represented)));
    assert_eq!(
        db.forget(scope, &[represented], &Cancel::new()).unwrap(),
        [represented]
    );
    request.known_at = Some(before_publication);
    assert!(!records(&run(&db, &request)).contains(&SearchRef::Memory(represented)));
}

#[test]
fn follows_topic_and_profile_entries_and_attaches_claim_attributes() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let a = db.claim(scope, "first statement", &[db.memory(scope, "alpha")]);
    let b = db.claim(scope, "second statement", &[db.memory(scope, "bravo")]);
    let c = db.claim(scope, "third statement", &[db.memory(scope, "charlie")]);
    let t = db.claim(scope, "topic-only statement", &[db.memory(scope, "delta")]);
    let entity_a = db.entity(scope, "Aurora", None, &[(a, false)]);
    let entity_b = db.entity(scope, "Alias", None, &[(b, false)]);
    let entity_c = db.entity(scope, "Alternate", Some("Equipment"), &[(c, true)]);
    let topic = db.topic(scope, "Aurora", &[t]);
    let other_topic = db.topic(scope, "Deployment details", &[c]);
    db.join_profile(entity_b, entity_a);
    let before_last_member = last_write(&db);
    db.join_profile(entity_c, entity_b);
    let mut request = input(scope, "aurora");
    request.known_at = Some(before_last_member);
    assert_eq!(
        records(&run(&db, &request)),
        [
            SearchRef::Claim(t),
            SearchRef::Claim(b),
            SearchRef::Claim(a),
        ]
    );
    request.known_at = None;
    let output = run(&db, &request);
    assert_eq!(
        records(&output),
        [
            SearchRef::Claim(t),
            SearchRef::Claim(c),
            SearchRef::Claim(b),
            SearchRef::Claim(a),
        ]
    );
    let SearchRecord::Claim {
        claim,
        topics,
        entities,
        ..
    } = &output.hits[1].record
    else {
        panic!("expected Claim from a member of the same profile");
    };
    assert_eq!(claim.text, "third statement");
    assert_eq!(claim.evidence.len(), 1);
    assert_eq!(
        (topics[0].id, topics[0].title.as_str()),
        (other_topic, "Deployment details")
    );
    assert_eq!(topics[0].claims, [c]);
    assert_eq!(
        (entities[0].id, entities[0].name.as_str()),
        (entity_c, "Alternate")
    );
    request.scope.kinds = vec![RecordKind::Topic, RecordKind::Entity];
    assert_eq!(
        records(&run(&db, &request)),
        [
            SearchRef::Topic(topic),
            SearchRef::Entity(entity_c),
            SearchRef::Entity(entity_b),
            SearchRef::Entity(entity_a)
        ]
    );
}

// Three members of one profile, each with its own Claim: `[named, described, silent]`.
fn profile_of_three(db: &TestDb, scope: ScopeId) -> ([EntityId; 3], [ClaimId; 3]) {
    let claim = |text| db.claim(scope, text, &[db.memory(scope, "evidence")]);
    let claims = [claim("first"), claim("second"), claim("third")];
    let named = db.entity(scope, "aurora", None, &[(claims[0], true)]);
    let described = db.entity(
        scope,
        "speaker",
        Some("resonance forecast"),
        &[(claims[1], true)],
    );
    let silent = db.entity(scope, "bystander", None, &[(claims[2], false)]);
    db.rename_profile(named, "nebula");
    db.join_profile(described, named);
    db.join_profile(silent, named);
    ([named, described, silent], claims)
}

fn claim_hits(output: &SearchOutput) -> Vec<SearchRef> {
    let mut hits = records(output);
    hits.retain(|hit| matches!(hit, SearchRef::Claim(_)));
    hits.sort_by_key(|hit| format!("{hit:?}"));
    hits
}

fn sorted(claims: &[ClaimId]) -> Vec<SearchRef> {
    let mut hits: Vec<_> = claims.iter().copied().map(SearchRef::Claim).collect();
    hits.sort_by_key(|hit| format!("{hit:?}"));
    hits
}

#[test]
fn aliases_reach_the_whole_profile_without_merging_namesakes_or_changing_find() {
    for (primary, alias, namesake) in [
        ("白灯", "カモメ", "巡視艇カモメ"),
        ("声の庭", "こだま", "冊子こだま"),
    ] {
        let db = TestDb::new();
        let scope = db.global_scope();
        let claim = |text| db.claim(scope, text, &[db.memory(scope, "evidence")]);
        let own = claim("first");
        let related = claim("second");
        let separate = claim("third");
        let owner = db.entity(scope, primary, None, &[(own, true)]);
        let peer = db.entity(scope, "neighbor", None, &[(related, true)]);
        db.join_profile(peer, owner);
        let other = db.entity(scope, namesake, None, &[(separate, true)]);
        let mut request = input(scope, alias);
        request.scope.kinds = vec![RecordKind::Entity, RecordKind::Claim];
        let cancel = Cancel::new();
        let find = || {
            db.find(
                &crate::FindInput {
                    scope_ids: vec![scope],
                    words: Some(alias.into()),
                    targets: crate::FindTargets {
                        entity: true,
                        memory: false,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                &cancel,
            )
            .unwrap()
            .hits
        };
        let profiles = || {
            db.profiles(
                &crate::ProfilesInput {
                    scope_ids: vec![scope],
                    words: Some(alias.into()),
                    ..Default::default()
                },
                &cancel,
            )
            .unwrap()
            .hits
        };
        let before = (find(), profiles());
        let id = db.entity_alias(owner, alias);
        assert_eq!((find(), profiles()), before);
        let lexical = run(&db, &request);
        assert_eq!(claim_hits(&lexical), sorted(&[own, related, separate]));
        assert!(records(&lexical).contains(&SearchRef::Entity(owner)));
        assert!(records(&lexical).contains(&SearchRef::Entity(other)));
        assert_eq!(
            claim_hits(&run(&db, &input(scope, primary))),
            sorted(&[own, related])
        );
        db.vector(&target(), VectorSubjectId::EntityAlias(id), &[1.0, 0.0]);
        let semantic = run_with(&db, &input(scope, "unrelated"), &fixed(target()));
        assert_eq!(claim_hits(&semantic), sorted(&[own, related]));
        let both = run_with(&db, &request, &fixed(target()));
        assert_eq!(claim_hits(&both), sorted(&[own, related, separate]));
        assert_eq!(db.count("entity_candidate"), 0);
    }
}

#[test]
fn alias_matches_respect_scope_and_entity_publication_time() {
    let db = TestDb::new();
    let scope = db.scope("owner");
    let claim = db.claim(scope, "report", &[db.memory(scope, "evidence")]);
    let before_publication = last_write(&db);
    let owner = db.entity(scope, "Beacon", None, &[(claim, true)]);
    let alias = db.entity_alias(owner, "Lighthouse");
    db.vector(&target(), VectorSubjectId::EntityAlias(alias), &[1.0, 0.0]);

    let search = |scope, known_at| {
        let mut request = input(scope, "Lighthouse");
        request.scope.kinds = vec![RecordKind::Entity];
        request.known_at = known_at;
        let lexical = run(&db, &request);
        request.query = "unrelated".into();
        let semantic = run_with(&db, &request, &fixed(target()));
        [lexical, semantic]
    };
    for output in search(scope, None) {
        assert_eq!(records(&output), [SearchRef::Entity(owner)]);
    }
    for (scope, at) in [(db.global_scope(), None), (scope, Some(before_publication))] {
        let [lexical, semantic] = search(scope, at);
        assert_eq!(lexical.candidates, 0, "lexical search at {at:?}");
        assert_eq!(semantic.candidates, 0, "Vector search at {at:?}");
    }
}

#[test]
fn matching_aliases_share_entity_idf_best_similarity_and_one_relation_rank() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let ([owner, _, _], claims) = profile_of_three(&db, scope);
    let mut request = input(scope, "signal resonance");
    request.scope.kinds = vec![RecordKind::Entity, RecordKind::Claim];
    let first = db.entity_alias(owner, "signal");
    db.vector(&target(), VectorSubjectId::EntityAlias(first), &[1.0, 0.0]);
    let search = || {
        db.search_explain(
            &request,
            Some(&fixed(target())),
            SearchEvalOptions::default(),
            &Cancel::new(),
        )
        .unwrap()
        .hits
    };
    let before = search();
    assert_eq!(before.len(), claims.len() + 2);
    let owner_hit = before
        .iter()
        .find(|h| record(&h.hit) == SearchRef::Entity(owner))
        .unwrap();
    assert_eq!(owner_hit.hit.similarity, Some(1.0));
    assert_eq!(owner_hit.hit.lexical, 0.5);
    for name in ["signal one", "signal two"] {
        let alias = db.entity_alias(owner, name);
        db.vector(&target(), VectorSubjectId::EntityAlias(alias), &[0.8, 0.6]);
    }
    assert_eq!(search(), before);
}

#[test]
fn a_weak_alias_vector_does_not_expand_a_description_match() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let ([_, speaker, _], claims) = profile_of_three(&db, scope);
    let weak = db.entity_alias(speaker, "host");
    db.vector(&target(), VectorSubjectId::EntityAlias(weak), &[0.0, 1.0]);
    db.vector(
        &target(),
        VectorSubjectId::EntityDescription(speaker),
        &[1.0, 0.0],
    );
    let mut request = input(scope, "resonance");
    request.min_similarity = Some(0.8);
    assert_eq!(
        claim_hits(&run_with(&db, &request, &fixed(target()))),
        sorted(&claims[1..2])
    );
    request.min_similarity = Some(0.5);
    assert_eq!(
        claim_hits(&run_with(&db, &request, &fixed(target()))),
        sorted(&claims)
    );
}

#[test]
fn entity_description_entry_reaches_only_its_own_claims() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let (_, claims) = profile_of_three(&db, scope);

    // Description only: the other members of the profile stay out.
    let described = run(&db, &input(scope, "resonance"));
    assert_eq!(claim_hits(&described), sorted(&claims[1..2]));

    // The member's own name, or the profile's name, still reaches every member.
    for name in ["aurora", "nebula"] {
        assert_eq!(claim_hits(&run(&db, &input(scope, name))), sorted(&claims));
    }

    // A member matched by description next to one matched by name: the name decides.
    let mixed = run(&db, &input(scope, "resonance aurora"));
    assert_eq!(claim_hits(&mixed), sorted(&claims));
}

#[test]
fn description_entry_keeps_its_rank_to_its_own_claims_beside_a_named_member() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let ([named, described, _], claims) = profile_of_three(&db, scope);
    let req = input(scope, "resonance aurora");
    let cancel = Cancel::new();
    let prepared = db.prepare_search(&req, None, &cancel).unwrap();
    db.read(&cancel, |reader| {
        let snapshot = prepared.snapshot(reader, &req, RankOptions::default())?;
        let best = test_candidate(snapshot.resolve(SearchRef::Entity(described))?.unwrap());
        let mut next = test_candidate(snapshot.resolve(SearchRef::Entity(named))?.unwrap());
        next.profile_wide_entry = true;
        let ranks = snapshot.related_claim_entry_ranks(&[best, next])?;
        let mut by_claim = Vec::new();
        for claim in claims {
            let key = snapshot.resolve(SearchRef::Claim(claim))?.unwrap();
            by_claim.push(ranks[&key].rank);
        }
        // Only the described member's own Claim takes its better rank.
        assert_eq!(by_claim, [2, 1, 2]);
        Ok(())
    })
    .unwrap();
}

#[test]
fn entity_vector_entry_reaches_the_profile_only_through_the_name() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let ([named, described, _], claims) = profile_of_three(&db, scope);
    let target = target();
    let request = input(scope, "unrelated");

    db.vector(&target, VectorSubjectId::EntityName(described), &[0.0, 1.0]);
    db.vector(
        &target,
        VectorSubjectId::EntityDescription(described),
        &[1.0, 0.0],
    );
    let output = run_with(&db, &request, &fixed(target));
    assert_eq!(claim_hits(&output), sorted(&claims[1..2]));

    db.vector(&target, VectorSubjectId::EntityName(named), &[1.0, 0.0]);
    let output = run_with(&db, &request, &fixed(target));
    assert_eq!(claim_hits(&output), sorted(&claims));
}

#[test]
fn topic_hit_lists_visible_claim_ids_in_claim_row_order() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let evidence = db.memory(scope, "evidence");
    let tagged = db.memory_with(&TestMemory {
        source_tag: Some("explicit"),
        ..TestMemory::new(scope, "tagged evidence")
    });
    let first = db.claim(scope, "first statement", &[evidence]);
    let second = db.claim(scope, "second statement", &[evidence]);
    let draft = db.claim_with(&TestClaim {
        published: false,
        ..TestClaim::new(scope, "draft statement", &[evidence])
    });
    let topic_id = db.topic(scope, "aurora", &[second, draft, first]);
    let before_later_claim = last_write(&db);
    let later = db.claim(scope, "later statement", &[evidence, tagged]);
    db.write(&Cancel::new(), |writer| {
        let inserted = writer.execute(
            "INSERT INTO topic_member(topic_row_id, claim_row_id)
             SELECT t.row_id, c.row_id FROM topic AS t JOIN claim AS c
             ON c.scope_id = t.scope_id AND c.section_row_id = t.section_row_id
             WHERE t.topic_id = ? AND c.claim_id = ?",
            params![topic_id, later],
        )?;
        assert_eq!(inserted, 1);
        Ok(())
    })
    .expect("attach the later Claim to the existing Topic fixture");

    let mut request = input(scope, "aurora");
    request.scope.kinds = vec![RecordKind::Topic];
    for (known_at, expected) in [
        (Some(before_later_claim), vec![first, second]),
        (None, vec![first, second, later]),
    ] {
        request.known_at = known_at;
        let output = run(&db, &request);
        let [hit] = output.hits.as_slice() else {
            panic!("expected one Topic hit");
        };
        let SearchRecord::Topic(topic) = &hit.record else {
            panic!("expected a Topic hit");
        };
        assert_eq!(topic.id, topic_id);
        assert_eq!(topic.title, "aurora");
        assert_eq!(topic.category, TopicCategory::Semantic);
        assert_eq!(topic.known_from, before_later_claim);
        assert_eq!(topic.claims, expected);
    }
    request.source_tag = Some("explicit".into());
    request.known_at = Some(before_later_claim);
    assert!(run(&db, &request).hits.is_empty());
    request.known_at = None;
    assert_eq!(records(&run(&db, &request)), [SearchRef::Topic(topic_id)]);
}

#[test]
fn vectors_find_claims_directly_and_through_entity_name_or_description() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let direct = db.claim(scope, "direct", &[db.memory(scope, "other")]);
    let rel = db.claim(scope, "related", &[db.memory(scope, "other")]);
    let entity = db.entity(scope, "alias", Some("equipment"), &[(rel, true)]);
    let target = target();
    db.vector(&target, VectorSubjectId::Claim(direct), &[1.0, 0.0]);
    db.vector(&target, VectorSubjectId::EntityName(entity), &[0.0, 1.0]);
    db.vector(
        &target,
        VectorSubjectId::EntityDescription(entity),
        &[1.0, 0.0],
    );
    let request = input(scope, "unrelated");
    let output = run_with(&db, &request, &fixed(target));
    assert_eq!(
        records(&output),
        [SearchRef::Claim(rel), SearchRef::Claim(direct)]
    );
    assert_eq!(output.hits[0].similarity, None);
    assert_eq!(output.hits[1].similarity, Some(1.0));
}

#[test]
fn searches_and_displays_shared_profile_only_during_its_open_history() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let claim = db.claim(scope, "statement", &[db.memory(scope, "evidence")]);
    let a = db.entity(
        scope,
        "first name",
        Some("origin details"),
        &[(claim, true)],
    );
    let b = db.entity(scope, "second name", Some("casing"), &[(claim, false)]);
    let other = db.entity(scope, "elsewhere", None, &[(claim, false)]);
    let before = last_write(&db);
    db.rename_profile(a, "nebula alias");
    db.join_profile(b, a);
    let opened = last_write(&db);
    db.join_profile(a, other);
    let closed = last_write(&db);
    let mut request = input(scope, "nebula");
    request.scope.kinds = vec![RecordKind::Entity];
    for at in [before, closed] {
        request.known_at = Some(at);
        assert_eq!(run(&db, &request).candidates, 0);
    }
    request.known_at = Some(opened);
    let output = run(&db, &request);
    assert_eq!(
        records(&output),
        [SearchRef::Entity(b), SearchRef::Entity(a)]
    );
    let SearchRecord::Entity {
        entity,
        profile,
        description,
        ..
    } = &output.hits[0].record
    else {
        panic!("expected Entity with an open profile");
    };
    assert_eq!(description.as_deref(), Some("casing"));
    assert_eq!(entity.name, "second name");
    assert_eq!(profile.name.as_deref(), Some("nebula alias"));
    assert_eq!(profile.description.as_deref(), Some("origin details"));
    assert_eq!(profile.members, [a, b]);
    request.scope = SearchScope::default();
    assert_eq!(records(&run(&db, &request)), [SearchRef::Claim(claim)]);
    request.scope.kinds = vec![RecordKind::Entity];
    request.conditions.related_to = Some(SearchRef::Entity(a));
    assert_eq!(records(&run(&db, &request)), [SearchRef::Entity(b)]);
    request.query = "casing".into();
    request.known_at = Some(closed);
    assert_eq!(
        run(&db, &request).candidates,
        0,
        "closed identity is not a neighbor"
    );
    request.conditions.related_to = None;
    let output = run(&db, &request);
    let SearchRecord::Entity { profile, .. } = &output.hits[0].record else {
        panic!("expected the remaining Entity");
    };
    assert_eq!(profile.name.as_deref(), Some("second name"));
    assert_eq!(profile.members, [b]);
}

#[test]
fn explicit_relation_is_one_hop_and_requires_a_visible_anchor() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let inaccessible = db.scope("inaccessible");
    let m = db.memory(scope, "needle evidence");
    let other_m = db.memory(inaccessible, "needle evidence");
    let a = db.claim(scope, "needle specific", &[m]);
    let b = db.claim(scope, "needle second", &[db.memory(scope, "evidence")]);
    let _other = db.claim(inaccessible, "needle private", &[other_m]);
    let entity = db.entity(scope, "needle Subject", None, &[(a, true)]);
    let e2 = db.entity(scope, "needle Alias", None, &[(b, true)]);
    let topic = db.topic(scope, "needle Subject", &[a]);
    db.join_profile(e2, entity);
    let mut request = input(scope, "needle");
    request
        .scope
        .kinds
        .extend([RecordKind::Topic, RecordKind::Entity]);
    request.scope.include_represented = true;
    request.conditions.related_to = Some(SearchRef::Memory(m));
    assert_eq!(records(&run(&db, &request)), [SearchRef::Claim(a)]);
    request.conditions.related_to = Some(SearchRef::Memory(other_m));
    assert_eq!(run(&db, &request).candidates, 0);
    request.conditions.related_to = Some(SearchRef::Entity(entity));
    assert_eq!(
        records(&run(&db, &request)),
        [
            SearchRef::Claim(a),
            SearchRef::Topic(topic),
            SearchRef::Entity(e2),
        ]
    );
}

#[test]
fn claim_relation_returns_matching_evidence_only_when_represented_memories_are_included() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let evidence = db.memory(scope, "needle evidence");
    let before_claim = last_write(&db);
    let claim = db.claim(scope, "statement", &[evidence]);
    let other_evidence = db.memory(scope, "needle other evidence");
    let _other_claim = db.claim(scope, "other statement", &[other_evidence]);

    let mut request = input(scope, "needle");
    request.scope.kinds = vec![RecordKind::Memory];
    request.conditions.related_to = Some(SearchRef::Claim(claim));
    assert_eq!(run(&db, &request).candidates, 0);

    request.scope.include_represented = true;
    let output = run(&db, &request);
    assert_eq!(output.candidates, 1);
    assert_eq!(records(&output), [SearchRef::Memory(evidence)]);

    request.known_at = Some(before_claim);
    assert_eq!(run(&db, &request).candidates, 0);
    request.known_at = None;
    request.scope_ids = vec![db.scope("unreadable claim")];
    assert_eq!(run(&db, &request).candidates, 0);
}

#[test]
fn applies_to_checks_transitive_targets_and_distinguishes_related_entities() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let a = db.claim(scope, "needle first", &[db.memory(scope, "evidence")]);
    let b = db.claim(scope, "needle second", &[db.memory(scope, "evidence")]);
    let c = db.claim(scope, "needle third", &[db.memory(scope, "evidence")]);
    let other = db.claim(scope, "needle fourth", &[db.memory(scope, "evidence")]);
    let unknown = db.claim(scope, "needle fifth", &[db.memory(scope, "evidence")]);
    let root = db.entity(scope, "origin", None, &[(a, true)]);
    let alias = db.entity(scope, "alias", None, &[(b, true)]);
    let alt = db.entity(scope, "alternate", None, &[(c, true)]);
    let _different = db.entity(scope, "different", None, &[(other, true)]);
    let _related = db.entity(scope, "related", None, &[(unknown, false)]);
    db.join_profile(alias, root);
    let before = last_write(&db);
    db.join_profile(alt, alias);
    let mut request = input(scope, "needle");
    request.conditions.applies_to = Some(root);
    request.conditions.include_unknown = false;
    request.known_at = Some(before);
    assert_eq!(
        records(&run(&db, &request)),
        [SearchRef::Claim(b), SearchRef::Claim(a)]
    );
    request.known_at = None;
    request.conditions.include_unknown = true;
    let output = run(&db, &request);
    assert_eq!(
        records(&output),
        [
            SearchRef::Claim(c),
            SearchRef::Claim(b),
            SearchRef::Claim(a),
            SearchRef::Claim(unknown),
        ]
    );
    assert!(!output.hits[0].unverified);
    assert!(output.hits[3].unverified);
}

#[test]
fn applies_to_changes_when_a_target_joins_the_profile() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let context = db.claim(scope, "background", &[db.memory(scope, "evidence")]);
    let claim = db.claim(scope, "needle", &[db.memory(scope, "evidence")]);
    let a = db.entity(scope, "origin", None, &[(context, false)]);
    let b = db.entity(scope, "alias", None, &[(context, false)]);
    let c = db.entity(scope, "alternate", None, &[(claim, true)]);
    db.join_profile(b, a);

    let mut request = input(scope, "needle");
    request.scope.kinds = vec![RecordKind::Claim];
    request.conditions.applies_to = Some(a);
    request.conditions.include_unknown = false;
    assert!(run(&db, &request).hits.is_empty());

    db.join_profile(c, b);
    let output = run(&db, &request);
    assert_eq!(records(&output), [SearchRef::Claim(claim)]);
    assert!(!output.hits[0].unverified);
}

fn resolved(at: i64) -> TimeBound {
    TimeBound::Absolute {
        value: "1970-01-01T00:00:00".into(),
        basis: 0,
        resolved_at: Some(at),
    }
}

#[test]
fn claim_time_bases_follow_the_visible_evidence_at_the_snapshot() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let hidden = db.memory(scope, "later evidence");
    let visible = db.memory(scope, "earlier evidence");
    let id = db.claim(scope, "needle", &[hidden, visible]);
    let entity = db.entity(scope, "person", None, &[(id, true)]);
    let absolute = |basis, at| TimeBound::Absolute {
        value: "1970-01-01".into(),
        basis,
        resolved_at: Some(at),
    };
    let relative = |basis| TimeBound::Relative {
        basis,
        offset_days: 1,
        resolved_at: Some(10),
    };
    db.claim_time(id, TimeAxis::ValidFrom, &relative(1));
    db.claim_time(id, TimeAxis::ValidTo, &absolute(0, 20));
    db.claim_time(id, TimeAxis::OccurredFrom, &absolute(1, 10));
    db.claim_time(id, TimeAxis::OccurredTo, &absolute(0, 20));
    let at = db.last_write_at();
    let cancel = Cancel::new();
    db.write(&cancel, |w| {
        w.execute(
            "UPDATE memory_input SET saved_at = ? WHERE input_id = ?",
            params![at + 1, hidden],
        )?;
        Ok(())
    })
    .unwrap();

    let Some(crate::Knowledge::Claim(view)) = db
        .get_knowledge(scope, crate::KnowledgeRef::Claim(id), at, &cancel)
        .unwrap()
    else {
        panic!("expected a visible Claim");
    };
    assert_eq!(view.evidence.len(), 1);
    assert_eq!(view.evidence[0].input_id, visible);
    assert_eq!(view.valid_from, relative(0));
    assert_eq!(view.valid_to, TimeBound::Unknown);
    assert_eq!(view.occurred, Some((absolute(0, 10), TimeBound::Unknown)));
    let history = db
        .profile_history(&crate::ProfileHistoryInput::new(scope, entity), &cancel)
        .unwrap()
        .unwrap();
    assert_eq!(history.known_at, at);
    assert_eq!(history.claims[0].claim, view);

    let mut request = input(scope, "needle");
    request.scope.kinds = vec![RecordKind::Claim];
    request.known_at = Some(at);
    request.conditions.validity = Some(SearchValidity::At(15));
    let result = run(&db, &request);
    let [hit] = result.hits.as_slice() else {
        panic!("expected the Claim with unverified validity");
    };
    assert!(hit.unverified);
    assert!(matches!(&hit.record, SearchRecord::Claim { claim, .. } if *claim == view));
    request.conditions.include_unknown = false;
    assert!(run(&db, &request).hits.is_empty());
}

#[test]
fn unknown_semantic_matches_do_not_change_verified_rank_or_top_hit() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let approved = |text| {
        db.claim_with(&TestClaim {
            position: Some(Position::Approved),
            ..TestClaim::new(scope, text, &[db.memory(scope, "evidence")])
        })
    };
    // Equal document frequencies isolate the effect of the unknown semantic match.
    let semantic_first = approved("aurora");
    let middle = approved("comet harbor");
    let lexical_first = approved("aurora comet harbor");
    let unknown = db.claim(scope, "statement", &[db.memory(scope, "evidence")]);
    let target = target();
    // The unknown is second by similarity, between two of the verified Claims.
    for (claim, embedding) in [
        (semantic_first, [1.0, 0.0]),
        (unknown, [10.0, 1.0]),
        (middle, [5.0, 1.0]),
        (lexical_first, [3.0, 1.0]),
    ] {
        db.vector(&target, VectorSubjectId::Claim(claim), &embedding);
    }

    let mut request = input(scope, "aurora comet harbor");
    request.conditions.position = Some(Position::Approved);
    let embedder = fixed(target);
    let verified = [lexical_first, semantic_first, middle].map(SearchRef::Claim);
    for include_unknown in [false, true] {
        request.conditions.include_unknown = include_unknown;
        let mut expected = verified.to_vec();
        if include_unknown {
            expected.push(SearchRef::Claim(unknown));
        }

        request.limit = None;
        let output = run_with(&db, &request, &embedder);
        assert_eq!(records(&output), expected);
        assert_eq!(output.candidates, expected.len() as u64);
        assert!(output.hits[..3].iter().all(|hit| !hit.unverified));
        if include_unknown {
            assert!(output.hits[3].unverified);
        }

        request.limit = Some(1);
        let limited = run_with(&db, &request, &embedder);
        assert_eq!(records(&limited), expected[..1]);
        assert_eq!(limited.candidates, output.candidates);
    }
}

#[test]
fn relation_rank_uses_entries_that_reach_claims_in_the_same_verification_group() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let approved = |text| {
        db.claim_with(&TestClaim {
            position: Some(Position::Approved),
            ..TestClaim::new(scope, text, &[db.memory(scope, "evidence")])
        })
    };
    let direct = approved("comet");
    let related = approved("statement");
    let unknown = db.claim(scope, "statement", &[db.memory(scope, "evidence")]);
    let _first_entry = db.topic(scope, "aurora comet", &[unknown]);
    let _second_entry = db.topic(scope, "aurora", &[related]);

    let mut request = input(scope, "aurora comet");
    request.conditions.position = Some(Position::Approved);
    let output = run(&db, &request);
    // Each verified Claim has one rank of 1, so evidence time breaks the tie.
    assert_eq!(
        records(&output),
        [
            SearchRef::Claim(related),
            SearchRef::Claim(direct),
            SearchRef::Claim(unknown),
        ]
    );
    request.conditions.include_unknown = false;
    assert_eq!(
        records(&run(&db, &request)),
        [SearchRef::Claim(related), SearchRef::Claim(direct)]
    );
}

#[test]
fn validity_and_position_prioritize_verified_hits_and_known_mismatches() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let approved = |text: &str| {
        db.claim_with(&TestClaim {
            position: Some(Position::Approved),
            ..TestClaim::new(scope, text, &[db.memory(scope, "evidence")])
        })
    };
    let matches = approved("needle");
    db.claim_time(matches, TimeAxis::ValidFrom, &resolved(10));
    db.claim_time(matches, TimeAxis::ValidTo, &resolved(20));
    let open = approved("needle");
    db.claim_time(open, TimeAxis::ValidFrom, &TimeBound::Unbounded);
    db.claim_time(open, TimeAxis::ValidTo, &resolved(10));
    let unknown = db.claim(scope, "needle supplies", &[db.memory(scope, "evidence")]);
    let reversed = approved("needle supplies");
    db.claim_time(reversed, TimeAxis::ValidFrom, &resolved(30));
    db.claim_time(reversed, TimeAxis::ValidTo, &resolved(10));
    let outside = approved("needle supplies");
    db.claim_time(outside, TimeAxis::ValidTo, &resolved(10));
    let _wrong_position = db.claim_with(&TestClaim {
        position: Some(Position::Proposed),
        ..TestClaim::new(scope, "needle supplies", &[db.memory(scope, "evidence")])
    });
    let original = db.memory(scope, "needle supplies");
    let mut request = input(scope, "needle supplies");
    request.conditions.validity = Some(SearchValidity::At(10));
    request.conditions.position = Some(Position::Approved);
    let output = run(&db, &request);
    assert_eq!(
        records(&output),
        [
            SearchRef::Claim(matches),
            SearchRef::Memory(original),
            SearchRef::Claim(reversed),
            SearchRef::Claim(unknown),
        ]
    );
    assert_eq!(output.candidates, 4);
    assert!(!output.hits[0].unverified);
    assert!(output.hits[1..].iter().all(|hit| hit.unverified));
    request.conditions.include_unknown = false;
    assert_eq!(records(&run(&db, &request)), [SearchRef::Claim(matches)]);
    request.conditions.validity = Some(SearchValidity::At(20));
    assert_eq!(run(&db, &request).candidates, 0);
    for (from, to, mode, expected) in [
        (5, 10, ValidPeriodMode::Covers, Some(open)),
        (5, 11, ValidPeriodMode::Covers, None),
        (10, 20, ValidPeriodMode::Covers, Some(matches)),
        (19, 21, ValidPeriodMode::Overlap, Some(matches)),
        (20, 21, ValidPeriodMode::Overlap, None),
    ] {
        request.conditions.validity = Some(SearchValidity::Period {
            range: SearchTimeRange { from, to },
            mode,
        });
        assert_eq!(
            records(&run(&db, &request)),
            expected.map(SearchRef::Claim).as_slice()
        );
    }
}

#[test]
fn occurrence_requires_full_containment_and_keeps_partial_or_missing_bounds_unverified() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let occurrence = |from, to| {
        let claim = db.claim(scope, "needle", &[db.memory(scope, "evidence")]);
        db.claim_time(claim, TimeAxis::OccurredFrom, &resolved(from));
        db.claim_time(claim, TimeAxis::OccurredTo, &resolved(to));
        claim
    };
    let within = occurrence(10, 20);
    let partial = occurrence(15, 25);
    let _before = occurrence(5, 10);
    let _after = occurrence(20, 25);
    let reversed = occurrence(21, 9);
    let empty = occurrence(16, 16);
    let unknown = db.claim(scope, "needle", &[db.memory(scope, "evidence")]);
    let mut request = input(scope, "needle");
    request.conditions.occurred_period = Some(SearchTimeRange { from: 10, to: 20 });
    let output = run(&db, &request);
    assert_eq!(
        records(&output),
        [
            SearchRef::Claim(within),
            SearchRef::Claim(unknown),
            SearchRef::Claim(empty),
            SearchRef::Claim(reversed),
            SearchRef::Claim(partial),
        ]
    );
    assert!(!output.hits[0].unverified);
    assert!(output.hits[1..].iter().all(|hit| hit.unverified));
}

#[test]
fn equal_fused_scores_use_newest_evidence_then_kind_and_row_id() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let conversation_id = Some(ConversationId::from_bytes([1; 16]));
    let memory_at = |body, at| {
        db.memory_with(&TestMemory {
            conversation_id,
            occurred_at: Some(at),
            ..TestMemory::new(scope, body)
        })
    };
    let a = memory_at("needle", 30);
    let b = memory_at("needle", 30);
    let claim = db.claim(
        scope,
        "statement",
        &[memory_at("older", 10), memory_at("latest", 30)],
    );
    let target = target();
    db.vector(&target, VectorSubjectId::Claim(claim), &[1.0, 0.0]);
    let request = input(scope, "needle");
    let embedder = fixed(target);
    let output = run_with(&db, &request, &embedder);
    assert_eq!(
        records(&output),
        [
            SearchRef::Memory(b),
            SearchRef::Memory(a),
            SearchRef::Claim(claim),
        ]
    );
    assert!(output.hits.iter().all(|hit| hit.at == 30));
    let baseline = db
        .search_explain(
            &request,
            Some(&embedder),
            SearchEvalOptions::baseline(),
            &Cancel::new(),
        )
        .unwrap();
    let baseline_records: Vec<_> = baseline
        .hits
        .iter()
        .map(|entry| record(&entry.hit))
        .collect();
    assert_eq!(
        baseline_records,
        [
            SearchRef::Memory(b),
            SearchRef::Claim(claim),
            SearchRef::Memory(a),
        ]
    );
}

#[test]
fn tied_claims_in_one_batch_keep_row_order() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let evidence = db.memory(scope, "evidence");
    let first = db.claim(scope, "needle", &[evidence]);
    let second = db.claim(scope, "needle", &[evidence]);
    db.write(&Cancel::new(), |writer| {
        let updated = writer.execute("UPDATE claim SET known_from = ?", [writer.now()])?;
        assert_eq!(updated, 2);
        Ok(())
    })
    .expect("publish both Claims in one batch");

    assert_tied_claim_order(&db, scope, [first, second]);
}

#[test]
fn tied_claims_prefer_the_later_publication() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let evidence = db.memory(scope, "evidence");
    let first = db.claim(scope, "needle", &[evidence]);
    let second = db.claim(scope, "needle", &[evidence]);
    assert_tied_claim_order(&db, scope, [second, first]);

    db.write(&Cancel::new(), |writer| {
        let updated = writer.execute(
            "UPDATE claim SET known_from = (SELECT min(known_from) FROM claim) - 1 WHERE claim_id = ?",
            [second],
        )?;
        assert_eq!(updated, 1);
        Ok(())
    })
    .expect("make the higher row_id older");

    assert_tied_claim_order(&db, scope, [first, second]);
}

#[test]
fn tied_claims_keep_evidence_time_above_publication_time() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let earlier = db.memory_with(&TestMemory {
        occurred_at: Some(10),
        ..TestMemory::new(scope, "earlier")
    });
    let later = db.memory_with(&TestMemory {
        occurred_at: Some(20),
        ..TestMemory::new(scope, "later")
    });
    let newer_at = db.claim(scope, "needle", &[later]);
    let older_at = db.claim(scope, "needle", &[earlier]);
    let output = explain(&db, &input(scope, "needle"));
    let [a, b] = output.hits.as_slice() else {
        panic!("expected two Claims");
    };
    assert_eq!(a.fused.to_bits(), b.fused.to_bits());
    assert!(a.hit.at > b.hit.at);
    assert_eq!(
        [record(&a.hit), record(&b.hit)],
        [SearchRef::Claim(newer_at), SearchRef::Claim(older_at)]
    );
}

fn assert_tied_claim_order(db: &TestDb, scope: ScopeId, expected: [ClaimId; 2]) {
    let output = explain(db, &input(scope, "needle"));
    let [a, b] = output.hits.as_slice() else {
        panic!("expected two Claims");
    };
    assert_eq!(a.hit.at, b.hit.at);
    assert_eq!(a.fused.to_bits(), b.fused.to_bits());
    assert_eq!(
        [record(&a.hit), record(&b.hit)],
        expected.map(SearchRef::Claim)
    );
}

#[test]
fn counts_all_candidates_with_default_and_maximum_limits() {
    let db = TestDb::new();
    let scope = db.global_scope();
    for _ in 0..101 {
        let _ = db.memory(scope, "needle");
    }
    let mut request = input(scope, "needle");
    let output = run(&db, &request);
    assert_eq!((output.candidates, output.hits.len()), (101, 20));
    request.limit = Some(100);
    let output = run(&db, &request);
    assert_eq!((output.candidates, output.hits.len()), (101, 100));
    request.query = "the and it".into();
    assert_eq!(run(&db, &request).candidates, 0);
}

fn explain(db: &TestDb, input: &SearchInput) -> SearchExplainOutput {
    db.search_explain(input, None, SearchEvalOptions::default(), &Cancel::new())
        .expect("search_explain succeeds")
}

fn test_candidate(key: candidates::Key) -> candidates::Candidate {
    candidates::Candidate {
        key,
        scope: ScopeId::from_bytes([1; 16]),
        at: 0,
        known_from: 0,
        lexical: None,
        weak_lexical: false,
        profile_wide_entry: false,
        relation: None,
        semantic: None,
        claim_times: None,
        overlap: None,
        recency: None,
        proximity: None,
        ranks: [None; rank::Channel::COUNT],
        rerank: None,
        fused: 0.0,
        unverified: false,
    }
}

#[test]
fn weighted_rrf_sums_largest_contributions_first_and_skips_zero_weights() {
    let make = |ranks| candidates::Candidate {
        ranks,
        ..test_candidate(candidates::Key::new(RecordKind::Memory, 1))
    };

    let mut a = make([Some(3), Some(30), Some(30), None, None, None, None]);
    let mut b = make([Some(10), Some(18), Some(31), None, None, None, None]);
    a.fuse();
    b.fuse();
    assert_eq!(a.fused.to_bits(), 0.038_095_238_095_238_1_f64.to_bits());
    assert_eq!(a.fused.to_bits(), b.fused.to_bits());

    let mut c = make([Some(5), Some(1), Some(10), Some(1), None, None, None]);
    c.fuse_with([1.0, 0.0, 2.0, 0.5, 0.0, 0.0, 0.0]);
    // Active contributions sorted descending: 2.0/70, 1.0/65, 0.5/61.
    let expected: f64 = (2.0 / 70.0) + (1.0 / 65.0) + (0.5 / 61.0);
    assert_eq!(c.fused.to_bits(), expected.to_bits());
}

#[test]
fn idf_is_stable_at_clamped_known_at_and_late_vectors_or_forget_still_affect_results() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let other = db.scope("other");

    let rare_m = db.memory(scope, "commonterm rareterm");
    let common_a = db.memory(scope, "commonterm filler one");
    let common_b = db.memory(scope, "commonterm filler two");
    let request_base = input(scope, "commonterm rareterm");
    let initial = run(&db, &request_base);
    let clamped = initial.known_at;
    let initial_order = records(&initial);
    let initial_scores: Vec<u64> = initial.hits.iter().map(|h| h.lexical.to_bits()).collect();
    assert_eq!(initial_order[0], SearchRef::Memory(rare_m));
    assert_eq!(initial_order.len(), 3);

    // Writes to another Scope and writes after `clamped` in the same Scope
    // must not alter IDF or ranking at `known_at = Some(clamped)`.
    for i in 0..5 {
        let _ = db.memory(other, &format!("commonterm rareterm external {i}"));
        let _ = db.memory(scope, &format!("commonterm rareterm future {i}"));
    }
    let request = SearchInput {
        known_at: Some(clamped),
        ..request_base
    };
    let pinned = run(&db, &request);
    assert_eq!(records(&pinned), initial_order);
    let pinned_scores: Vec<u64> = pinned.hits.iter().map(|h| h.lexical.to_bits()).collect();
    assert_eq!(pinned_scores, initial_scores);

    // Late Vectors still influence semantic ranks at the fixed record time.
    let target = target();
    db.vector(&target, VectorSubjectId::Memory(common_a), &[1.0, 0.0]);
    db.vector(&target, VectorSubjectId::Memory(common_b), &[0.0, 1.0]);
    let embedder = fixed(target);
    let with_vec = records(&run_with(&db, &request, &embedder));
    let position = |id| {
        with_vec
            .iter()
            .position(|r| *r == SearchRef::Memory(id))
            .expect("Memory is present")
    };
    assert!(position(common_a) < position(common_b));
    let direct = db
        .search_explain(
            &request,
            Some(&embedder),
            SearchEvalOptions {
                rerank: None,
                ..SearchEvalOptions::default()
            },
            &Cancel::new(),
        )
        .unwrap();
    assert_eq!(record(&direct.hits[0].hit), SearchRef::Memory(common_a));

    // Forgetting permanently removes the record even at the historical `clamped`.
    assert_eq!(
        db.forget(scope, &[rare_m], &Cancel::new()).unwrap(),
        [rare_m]
    );
    let after_forget = run(&db, &request);
    assert!(!records(&after_forget).contains(&SearchRef::Memory(rare_m)));
    assert_eq!(after_forget.candidates, 2);
}

#[test]
fn idf_preserves_invariants_entity_dedup_zero_df_and_rare_excerpts() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let c_rare = db.claim_with(&TestClaim {
        position: Some(Position::Approved),
        ..TestClaim::new(scope, "harbor rarebeacon", &[db.memory(scope, "ev1")])
    });
    let c_common1 = db.claim_with(&TestClaim {
        position: Some(Position::Approved),
        ..TestClaim::new(scope, "harbor anchor", &[db.memory(scope, "ev2")])
    });
    let _c_common2 = db.claim_with(&TestClaim {
        position: Some(Position::Approved),
        ..TestClaim::new(scope, "harbor anchor", &[db.memory(scope, "ev3")])
    });
    let c_unknown = db.claim(scope, "harbor anchor", &[db.memory(scope, "ev4")]);

    let long_prefix = "harbor anchor ".repeat(100);
    let long_mem = db.memory(
        scope,
        &format!("{long_prefix}intro.\nFinal sentence mentions rarebeacon clearly."),
    );

    let mut request = input(scope, "harbor anchor rarebeacon");
    request.conditions.position = Some(Position::Approved);
    request.conditions.include_unknown = true;
    let with_unknown = run(&db, &request);
    request.conditions.include_unknown = false;
    let without_unknown = run(&db, &request);

    let verified_prefix: Vec<_> = with_unknown
        .hits
        .iter()
        .filter(|h| !h.unverified)
        .map(|h| (record(h), h.lexical.to_bits()))
        .collect();
    let no_unknown_hits: Vec<_> = without_unknown
        .hits
        .iter()
        .map(|h| (record(h), h.lexical.to_bits()))
        .collect();
    assert_eq!(verified_prefix, no_unknown_hits);
    assert!(
        with_unknown
            .hits
            .iter()
            .any(|h| record(h) == SearchRef::Claim(c_unknown))
    );
    assert_eq!(records(&without_unknown)[0], SearchRef::Claim(c_rare));
    assert!(records(&without_unknown).contains(&SearchRef::Claim(c_common1)));

    // Long Memory excerpt centers on the rare-term passage rather than the common-term intro.
    for i in 0..5 {
        let _ = db.memory(scope, &format!("harbor anchor background {i}"));
    }
    let mut mem_req = input(scope, "harbor anchor rarebeacon");
    mem_req.scope.kinds = vec![RecordKind::Memory];
    mem_req.scope.include_represented = true;
    let mem_out = run(&db, &mem_req);
    let mem_hit = mem_out
        .hits
        .iter()
        .find(|h| record(h) == SearchRef::Memory(long_mem))
        .expect("long_mem returned");
    let SearchRecord::Memory { excerpt, .. } = &mem_hit.record else {
        panic!("expected Memory");
    };
    assert!(excerpt.text.contains("rarebeacon"));

    // Single-term query matches baseline 1.0.
    let single = run(&db, &input(scope, "rarebeacon"));
    let single_base = db
        .search_explain(
            &input(scope, "rarebeacon"),
            None,
            SearchEvalOptions::baseline(),
            &Cancel::new(),
        )
        .unwrap();
    assert_eq!(single.hits[0].lexical, 1.0);
    assert_eq!(single_base.hits[0].hit.lexical, 1.0);

    // Zero-df term still yields a finite score in (0, 1).
    let zero_df = run(&db, &input(scope, "harbor unseenquerytoken"));
    assert!(
        zero_df
            .hits
            .iter()
            .all(|h| h.lexical.is_finite() && h.lexical > 0.0 && h.lexical < 1.0)
    );

    // Multi-row Entity (name + description + profile_name) counts as one Key in `df`.
    let build_entity_db = |repeat_across_fields: bool| {
        let edb = TestDb::new();
        let es = edb.global_scope();
        let m1 = edb.memory(es, "sharedword alpha");
        let _m2 = edb.memory(es, "sharedword beta");
        let c1 = edb.claim(es, "sharedword claimone", &[m1]);
        let (desc, profile) = if repeat_across_fields {
            (Some("sharedword details"), Some("sharedword alias"))
        } else {
            (Some("other details"), None)
        };
        let ent = edb.entity(es, "sharedword subject", desc, &[(c1, true)]);
        if let Some(name) = profile {
            edb.rename_profile(ent, name);
        }
        let mut req = input(es, "sharedword alpha");
        req.scope.kinds = vec![RecordKind::Claim, RecordKind::Entity];
        let out = run(&edb, &req);
        out.hits
            .into_iter()
            .find(|h| record(h) == SearchRef::Claim(c1))
            .expect("c1 present")
            .lexical
            .to_bits()
    };
    assert_eq!(build_entity_db(false), build_entity_db(true));
}

#[test]
fn overlap_ranking_orders_overlap_and_covers_shares_ties_and_handles_extreme_bounds() {
    let db = TestDb::new();
    let scope = db.global_scope();

    let make_claim = |from: Option<TimeBound>, to: Option<TimeBound>| {
        let c = db.claim(scope, "needle period", &[db.memory(scope, "ev")]);
        if let Some(f) = from {
            db.claim_time(c, TimeAxis::ValidFrom, &f);
        }
        if let Some(t) = to {
            db.claim_time(c, TimeAxis::ValidTo, &t);
        }
        c
    };

    let exact = make_claim(Some(resolved(100)), Some(resolved(200)));
    let wide = make_claim(Some(resolved(0)), Some(resolved(500)));
    let unbounded = make_claim(Some(TimeBound::Unbounded), Some(TimeBound::Unbounded));
    let half = make_claim(Some(resolved(100)), Some(resolved(150)));
    let short = make_claim(Some(resolved(100)), Some(resolved(110)));
    let unknown = make_claim(None, None);
    let reversed = make_claim(Some(resolved(300)), Some(resolved(100)));
    let unrep_mem = db.memory(scope, "needle period memory");

    let mut req = input(scope, "needle period");
    req.conditions.validity = Some(SearchValidity::Period {
        range: SearchTimeRange { from: 100, to: 200 },
        mode: ValidPeriodMode::Overlap,
    });
    let out = explain(&db, &req);
    let ids: Vec<_> = out.hits.iter().map(|h| record(&h.hit)).collect();
    assert_eq!(
        ids[..5],
        [
            SearchRef::Claim(exact),
            SearchRef::Claim(wide),
            SearchRef::Claim(unbounded),
            SearchRef::Claim(half),
            SearchRef::Claim(short),
        ]
    );
    // Unverified hits (Memory, unknown, reversed) receive no Overlap channel.
    for entry in &out.hits[5..] {
        assert!(entry.hit.unverified);
        assert!(
            entry
                .channels
                .iter()
                .all(|c| c.channel != ExplainChannel::Overlap),
            "unexpected Overlap channel on unverified hit {:?}",
            record(&entry.hit)
        );
    }
    assert!(ids[5..].contains(&SearchRef::Memory(unrep_mem)));
    assert!(ids[5..].contains(&SearchRef::Claim(unknown)));
    assert!(ids[5..].contains(&SearchRef::Claim(reversed)));

    // include_unknown=false preserves verified order.
    req.conditions.include_unknown = false;
    assert_eq!(
        records(&run(&db, &req)),
        [
            SearchRef::Claim(exact),
            SearchRef::Claim(wide),
            SearchRef::Claim(unbounded),
            SearchRef::Claim(half),
            SearchRef::Claim(short),
        ]
    );

    // Covers mode ranks narrower covering Claims ahead of wider and unbounded Claims.
    req.conditions.validity = Some(SearchValidity::Period {
        range: SearchTimeRange { from: 120, to: 180 },
        mode: ValidPeriodMode::Covers,
    });
    assert_eq!(
        records(&run(&db, &req)),
        [
            SearchRef::Claim(exact),
            SearchRef::Claim(wide),
            SearchRef::Claim(unbounded),
        ]
    );

    // Equal (coverage, tightness) share the exact same Overlap rank.
    let tie_db = TestDb::new();
    let tie_scope = tie_db.global_scope();
    let left_tie = tie_db.claim(tie_scope, "tiequery", &[tie_db.memory(tie_scope, "e1")]);
    tie_db.claim_time(left_tie, TimeAxis::ValidFrom, &resolved(100));
    tie_db.claim_time(left_tie, TimeAxis::ValidTo, &resolved(130));
    let right_tie = tie_db.claim(tie_scope, "tiequery", &[tie_db.memory(tie_scope, "e2")]);
    tie_db.claim_time(right_tie, TimeAxis::ValidFrom, &resolved(170));
    tie_db.claim_time(right_tie, TimeAxis::ValidTo, &resolved(200));
    let mut tie_req = input(tie_scope, "tiequery");
    tie_req.conditions.validity = Some(SearchValidity::Period {
        range: SearchTimeRange { from: 100, to: 200 },
        mode: ValidPeriodMode::Overlap,
    });
    let tie_explain = explain(&tie_db, &tie_req);
    assert_eq!(tie_explain.hits.len(), 2);
    for entry in &tie_explain.hits {
        let ov = entry
            .channels
            .iter()
            .find(|c| c.channel == ExplainChannel::Overlap)
            .expect("Overlap channel present");
        assert_eq!(ov.rank, 1);
    }

    // Extreme i64 bounds must not overflow.
    let ext_db = TestDb::new();
    let ext_scope = ext_db.global_scope();
    let full_span = ext_db.claim(ext_scope, "extreme", &[ext_db.memory(ext_scope, "e1")]);
    ext_db.claim_time(full_span, TimeAxis::ValidFrom, &resolved(i64::MIN));
    ext_db.claim_time(full_span, TimeAxis::ValidTo, &resolved(i64::MAX));
    let left_half = ext_db.claim(ext_scope, "extreme", &[ext_db.memory(ext_scope, "e2")]);
    ext_db.claim_time(left_half, TimeAxis::ValidFrom, &resolved(i64::MIN));
    ext_db.claim_time(left_half, TimeAxis::ValidTo, &resolved(0));
    let mut ext_req = input(ext_scope, "extreme");
    ext_req.conditions.validity = Some(SearchValidity::Period {
        range: SearchTimeRange {
            from: i64::MIN,
            to: 0,
        },
        mode: ValidPeriodMode::Overlap,
    });
    ext_req.conditions.include_unknown = false;
    assert_eq!(
        records(&run(&ext_db, &ext_req)),
        [SearchRef::Claim(left_half), SearchRef::Claim(full_span)]
    );
}

#[test]
fn known_since_filters_half_open_interval_and_validates_bounds() {
    let db = TestDb::new();
    let scope = db.global_scope();

    let m_old = db.memory(scope, "intervalword old memory");
    let c_old = db.claim(scope, "intervalword old claim", &[m_old]);
    let e_old = db.entity(scope, "oldentity", None, &[(c_old, true)]);
    let t_old = db.topic(scope, "oldtopic", &[c_old]);
    let t_since = last_write(&db);

    let m_new = db.memory(scope, "intervalword new memory");
    let c_new = db.claim(scope, "intervalword new claim", &[m_new]);
    let e_new = db.entity(scope, "oldentity newent", None, &[(c_new, true)]);
    db.join_profile(e_new, e_old);
    let t_new = db.topic(scope, "newtopic", &[c_new]);
    let t_old_link_topic = db.topic(scope, "onlyoldlink", &[c_old]);
    let _ = t_old_link_topic;
    let t_end = last_write(&db);

    // Later record after `t_end` should be excluded when `known_at = Some(t_end)`.
    let _m_after = db.memory(scope, "intervalword after end");

    // Half-open (t_since, t_end] across Memory/Claim/Topic/Entity.
    let mut all_req = input(scope, "intervalword oldtopic newtopic oldentity");
    all_req.scope.kinds = vec![
        RecordKind::Memory,
        RecordKind::Claim,
        RecordKind::Topic,
        RecordKind::Entity,
    ];
    all_req.scope.include_represented = true;
    all_req.known_since = Some(t_since);
    all_req.known_at = Some(t_end);
    let all_hits = records(&run(&db, &all_req));
    assert!(all_hits.contains(&SearchRef::Memory(m_new)));
    assert!(all_hits.contains(&SearchRef::Claim(c_new)));
    assert!(all_hits.contains(&SearchRef::Topic(t_new)));
    assert!(all_hits.contains(&SearchRef::Entity(e_new)));
    assert!(!all_hits.contains(&SearchRef::Memory(m_old)));
    assert!(!all_hits.contains(&SearchRef::Claim(c_old)));
    assert!(!all_hits.contains(&SearchRef::Topic(t_old)));
    assert!(!all_hits.contains(&SearchRef::Entity(e_old)));

    // Old Topic entry reaches newly published Claim `c_new` if linked, and old Entity profile reaches `c_new`.
    let _t_old_with_new = db.topic(scope, "oldtopic2", &[c_new]);
    let mut entry_req = input(scope, "oldentity");
    entry_req.known_since = Some(t_since);
    entry_req.known_at = Some(t_end);
    assert!(records(&run(&db, &entry_req)).contains(&SearchRef::Claim(c_new)));

    // New Topic linking only old Claim `c_old` returns empty.
    let mut old_link_req = input(scope, "onlyoldlink");
    old_link_req.known_since = Some(t_since);
    old_link_req.known_at = Some(t_end);
    assert_eq!(run(&db, &old_link_req).candidates, 0);

    // known_since >= clamped_known_at returns empty without error.
    let current_last = last_write(&db);
    for (since, at) in [
        (current_last, None),
        (current_last, Some(current_last)),
        (current_last + 10, Some(i64::MAX)),
    ] {
        let mut empty_req = input(scope, "intervalword");
        empty_req.known_since = Some(since);
        empty_req.known_at = at;
        let out = run(&db, &empty_req);
        assert_eq!(out.candidates, 0);
        assert!(out.hits.is_empty());
        assert_eq!(out.known_at, current_last);
    }

    // UnknownScope still errors even when known_since >= clamped_known_at.
    let mut unknown_scope_req = input(ScopeId::from_bytes([9; 16]), "intervalword");
    unknown_scope_req.known_since = Some(current_last);
    assert!(matches!(
        db.search(&unknown_scope_req, None, &Cancel::new()),
        Err(Error::UnknownScope)
    ));

    // Invalid bounds: known_since < 0 and explicit known_since > requested known_at.
    for (since, at) in [(-1, None), (11, Some(10))] {
        let mut bad = input(scope, "intervalword");
        bad.known_since = Some(since);
        bad.known_at = at;
        assert!(matches!(
            db.search(&bad, None, &Cancel::new()),
            Err(Error::Invalid(err))
                if err.field == "known_since" && err.reason == InvalidReason::OutOfRange
        ));
    }
}

#[test]
fn idf_ties_and_scores_survive_reordering_query_terms() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let older = db.memory(scope, "orange apple peach");
    let newer = db.memory(scope, "apple peach lemon");
    let _ = db.memory(scope, "orange peach");
    let _ = db.memory(scope, "lemon");

    let result = run(&db, &input(scope, "orange apple peach lemon"));
    assert_eq!(result.hits[0].lexical, result.hits[1].lexical);
    assert_eq!(
        &records(&result)[..2],
        &[SearchRef::Memory(newer), SearchRef::Memory(older)]
    );
    for query in ["lemon apple peach orange", "peach lemon apple orange"] {
        assert_eq!(result, run(&db, &input(scope, query)), "{query}");
    }
}

const DAY_MS: i64 = 86_400_000;

fn explained_hit(out: &SearchExplainOutput, id: SearchRef) -> &SearchExplainHit {
    out.hits.iter().find(|h| record(&h.hit) == id).unwrap()
}

fn channel(hit: &SearchExplainHit, channel: ExplainChannel) -> Option<&ChannelContribution> {
    hit.channels.iter().find(|c| c.channel == channel)
}

#[test]
fn weak_lexical_second_place_gets_no_recency_boost() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let old = db.memory_with(&TestMemory {
        occurred_at: Some(last_write(&db) - 30 * DAY_MS),
        ..TestMemory::new(scope, "evidence")
    });
    let subject = db.claim(scope, "aurora policy", &[old]);
    let generic = db.claim(scope, "policy", &[db.memory(scope, "recent")]);
    let mut req = input(scope, "aurora policy");
    for recency in [None, Some(RecencyAxis::At)] {
        req.ranking.recency = recency;
        let out = explain(&db, &req);
        assert_eq!(
            records(&run(&db, &req)),
            [SearchRef::Claim(subject), SearchRef::Claim(generic)]
        );
        assert_eq!(record(&out.hits[0].hit), SearchRef::Claim(subject));
        let weak = explained_hit(&out, SearchRef::Claim(generic));
        let lexical = channel(weak, ExplainChannel::Lexical).unwrap();
        assert_eq!(lexical.rank, 2);
        assert_eq!(lexical.weight, weak.hit.lexical);
        assert_eq!(weak.fused, lexical.weight / 62.0);
        assert!(channel(weak, ExplainChannel::Recency).is_none());
    }
}

#[test]
fn weak_lexical_uses_whole_document_coverage_and_protects_the_rarest_term() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let claim = |text| db.claim(scope, text, &[db.memory(scope, "evidence")]);
    let both = claim("aurora harbor");
    let rare = claim("aurora");
    let split = claim("harbor.\npolicy");
    let _ = claim("harbor policy");
    let generic = claim("policy");
    let _ = claim("policy");
    let mut req = input(scope, "aurora harbor policy");
    req.ranking.recency = Some(RecencyAxis::At);
    let out = explain(&db, &req);
    for id in [both, rare, split] {
        let hit = explained_hit(&out, SearchRef::Claim(id));
        assert_eq!(channel(hit, ExplainChannel::Lexical).unwrap().weight, 1.0);
        assert!(channel(hit, ExplainChannel::Recency).is_some());
    }
    for id in [rare, split] {
        assert!(explained_hit(&out, SearchRef::Claim(id)).hit.lexical < 0.5);
    }
    let weak = explained_hit(&out, SearchRef::Claim(generic));
    assert_eq!(
        channel(weak, ExplainChannel::Lexical).unwrap().weight,
        weak.hit.lexical
    );
    assert!(channel(weak, ExplainChannel::Recency).is_none());
    req.query = "policy harbor aurora".into();
    assert_eq!(explain(&db, &req), out);
}

#[test]
fn weak_lexical_protects_terms_close_to_the_highest_idf() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let claim = |text| db.claim(scope, text, &[db.memory(scope, "evidence")]);
    let _ = claim("aurora");
    let subject = claim("harbor");
    let _ = claim("harbor");
    for _ in 0..12 {
        let _ = claim("policy");
    }
    let check = |query| {
        let mut req = input(scope, query);
        req.ranking.recency = Some(RecencyAxis::At);
        let out = explain(&db, &req);
        let hit = explained_hit(&out, SearchRef::Claim(subject));
        assert!(hit.hit.lexical < 0.5);
        assert_eq!(channel(hit, ExplainChannel::Lexical).unwrap().weight, 1.0);
        assert!(channel(hit, ExplainChannel::Recency).is_some());
    };
    // Document frequencies 1, 2 and 12.
    check("aurora harbor policy");
    for _ in 0..3 {
        let _ = claim("aurora");
        let _ = claim("harbor");
    }
    // Document frequencies 4 and 5.
    check("aurora harbor");
}

#[test]
fn weak_lexical_requires_distinct_observed_idfs() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let _ = db.claim(scope, "aurora", &[db.memory(scope, "first")]);
    let _ = db.claim(scope, "policy", &[db.memory(scope, "second")]);
    let mut req = input(scope, "policy");
    req.ranking.recency = Some(RecencyAxis::At);
    let check = |req: &SearchInput, idf| {
        let out = db
            .search_explain(
                req,
                None,
                SearchEvalOptions {
                    idf,
                    ..SearchEvalOptions::default()
                },
                &Cancel::new(),
            )
            .unwrap();
        assert!(!out.hits.is_empty());
        for hit in out.hits {
            assert_eq!(channel(&hit, ExplainChannel::Lexical).unwrap().weight, 1.0);
            assert!(channel(&hit, ExplainChannel::Recency).is_some());
        }
    };
    for query in [
        "policy",
        "policy absent",
        "aurora policy",
        "policy aurora absent",
    ] {
        req.query = query.into();
        check(&req, true);
    }
    let _ = db.claim(scope, "policy", &[db.memory(scope, "third")]);
    check(&req, false);
    let out = explain(&db, &req);
    assert!(channel(&out.hits[0], ExplainChannel::Recency).is_some());
    assert!(channel(&out.hits[1], ExplainChannel::Recency).is_none());
}

#[test]
fn weak_topic_entries_discount_relations_but_strong_evidence_preserves_recency() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let old = db.memory_with(&TestMemory {
        occurred_at: Some(last_write(&db) - 30 * DAY_MS),
        ..TestMemory::new(scope, "old")
    });
    let subject = db.claim(scope, "aurora", &[old]);
    let generic = db.claim(scope, "policy", &[db.memory(scope, "recent")]);
    let indirect = db.claim(scope, "other", &[db.memory(scope, "recent")]);
    let _ = db.topic(scope, "policy", &[generic, indirect]);
    let mut req = input(scope, "aurora policy");
    for recency in [None, Some(RecencyAxis::At)] {
        req.ranking.recency = recency;
        let out = explain(&db, &req);
        assert_eq!(record(&out.hits[0].hit), SearchRef::Claim(subject));
        let weak = explained_hit(&out, SearchRef::Claim(generic));
        for id in [generic, indirect] {
            let hit = explained_hit(&out, SearchRef::Claim(id));
            assert_eq!(
                channel(hit, ExplainChannel::Relation).unwrap().weight,
                weak.hit.lexical
            );
            assert!(channel(hit, ExplainChannel::Recency).is_none());
            assert_eq!(
                hit.fused,
                hit.channels.iter().map(|c| c.contribution).sum::<f64>()
            );
        }
    }

    let _ = db.topic(scope, "aurora", &[generic]);
    let _ = db.topic(scope, "policy", &[subject]);
    let out = explain(&db, &req);
    let via_topic = explained_hit(&out, SearchRef::Claim(generic));
    assert_eq!(
        channel(via_topic, ExplainChannel::Relation).unwrap().weight,
        1.0
    );
    assert_eq!(
        channel(via_topic, ExplainChannel::Lexical).unwrap().weight,
        via_topic.hit.lexical
    );
    assert!(channel(via_topic, ExplainChannel::Recency).is_some());
    let direct = explained_hit(&out, SearchRef::Claim(subject));
    assert!(channel(direct, ExplainChannel::Relation).unwrap().weight < 0.5);
    assert!(channel(direct, ExplainChannel::Recency).is_some());
}

#[test]
fn weak_entries_rank_below_a_rare_entity_and_its_whole_profile_is_protected() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let claim = |text| db.claim(scope, text, &[db.memory(scope, "evidence")]);
    let profile_hit = claim("policy");
    let other = claim("details");
    let strong = db.entity(scope, "alias", Some("aurora"), &[(profile_hit, true)]);
    let weak = db.entity(scope, "harbor policy", None, &[(profile_hit, false)]);
    db.join_profile(weak, strong);
    let _ = db.topic(scope, "harbor policy", &[other]);
    for _ in 0..2 {
        let _ = claim("launch budget");
    }
    // Two common terms give a higher passage score than the rare term alone.
    let mut req = input(scope, "aurora harbor policy launch budget");
    req.ranking.recency = Some(RecencyAxis::At);
    let out = explain(&db, &req);
    let protected = explained_hit(&out, SearchRef::Claim(profile_hit));
    let relation = channel(protected, ExplainChannel::Relation).unwrap();
    assert_eq!((relation.rank, relation.weight), (1, 1.0));
    assert!(channel(protected, ExplainChannel::Recency).is_some());
    let unrelated = explained_hit(&out, SearchRef::Claim(other));
    assert_eq!(
        channel(unrelated, ExplainChannel::Relation).unwrap().rank,
        2
    );
    assert!(channel(unrelated, ExplainChannel::Recency).is_none());

    // Force the weak entry to arrive first to exercise profile aggregation independently
    // of the entry sort. A later member can improve the weight while retaining rank 1.
    let cancel = Cancel::new();
    let prepared = db.prepare_search(&req, None, &cancel).unwrap();
    db.read(&cancel, |reader| {
        let snapshot = prepared.snapshot(reader, &req, RankOptions::default())?;
        let key = snapshot.resolve(SearchRef::Claim(profile_hit))?.unwrap();
        let mut first = test_candidate(snapshot.resolve(SearchRef::Entity(weak))?.unwrap());
        let mut second = test_candidate(snapshot.resolve(SearchRef::Entity(strong))?.unwrap());
        for (entry, score) in [(&mut first, 0.2), (&mut second, 0.4)] {
            entry.profile_wide_entry = true;
            entry.weak_lexical = true;
            entry.lexical = Some(crate::text::lexical::LexicalMatch {
                score,
                start: 0,
                end: 1,
            });
        }
        let mut entries = [first, second];
        for (weak, expected) in [(true, Some(0.4)), (false, None)] {
            entries[1].weak_lexical = weak;
            let best = snapshot.related_claim_entry_ranks(&entries)?[&key];
            assert_eq!((best.rank, best.weak_weight), (1, expected));
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn weak_lexical_with_semantic_rank_differs_from_paraphrases_and_semantic_entries() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let claim = |text| db.claim(scope, text, &[db.memory(scope, "evidence")]);
    let _ = claim("aurora policy");
    let generic = claim("policy");
    let paraphrase = claim("northern lights");
    let _ = db.topic(scope, "policy", &[paraphrase]);
    let related = claim("details");
    let entity = db.entity(scope, "policy", None, &[(related, true)]);
    for id in [
        VectorSubjectId::Claim(generic),
        VectorSubjectId::Claim(paraphrase),
        VectorSubjectId::EntityName(entity),
    ] {
        db.vector(&target(), id, &[3.0, 4.0]);
    }
    let mut req = input(scope, "aurora policy");
    req.min_similarity = Some(0.8);
    req.ranking.recency = Some(RecencyAxis::At);
    let out = db
        .search_explain(
            &req,
            Some(&fixed(target())),
            SearchEvalOptions::default(),
            &Cancel::new(),
        )
        .unwrap();
    let weak = explained_hit(&out, SearchRef::Claim(generic));
    assert_eq!(
        channel(weak, ExplainChannel::Semantic).unwrap().raw_score,
        Some(0.8)
    );
    assert!(channel(weak, ExplainChannel::Recency).is_none());
    let semantic = explained_hit(&out, SearchRef::Claim(paraphrase));
    assert!(channel(semantic, ExplainChannel::Lexical).is_none());
    assert!(channel(semantic, ExplainChannel::Relation).unwrap().weight < 0.5);
    for (id, evidence) in [
        (paraphrase, ExplainChannel::Semantic),
        (related, ExplainChannel::Relation),
    ] {
        let hit = explained_hit(&out, SearchRef::Claim(id));
        assert_eq!(channel(hit, evidence).unwrap().weight, 1.0);
        assert!(channel(hit, ExplainChannel::Recency).is_some());
        assert!(hit.fused > weak.fused);
    }
}

#[test]
fn recency_promotes_a_newer_claim_matching_the_same_rare_subject() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let old = db.memory_with(&TestMemory {
        occurred_at: Some(last_write(&db) - 30 * DAY_MS),
        ..TestMemory::new(scope, "old")
    });
    let older = db.claim(scope, "aurora policy", &[old]);
    let newer = db.claim(scope, "aurora", &[db.memory(scope, "recent")]);
    for _ in 0..2 {
        let _ = db.claim(scope, "policy", &[db.memory(scope, "evidence")]);
    }
    let mut req = input(scope, "aurora policy");
    assert_eq!(records(&run(&db, &req))[0], SearchRef::Claim(older));
    req.ranking.recency = Some(RecencyAxis::At);
    assert_eq!(records(&run(&db, &req))[0], SearchRef::Claim(newer));
}

#[test]
fn weak_lexical_successor_cannot_overtake_an_old_subject_match() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let subject = db.memory_with(&TestMemory {
        occurred_at: Some(last_write(&db) - 30 * DAY_MS),
        ..TestMemory::new(scope, "aurora policy")
    });
    let save = |body| {
        db.memory_with(&TestMemory {
            conversation_id: Some(ConversationId::from_bytes([1; 16])),
            ..TestMemory::new(scope, body)
        })
    };
    let _ = save("policy");
    let answer = save("details");
    let mut req = input(scope, "aurora policy");
    req.ranking.recency = Some(RecencyAxis::At);
    let out = explain(&db, &req);
    let hit = explained_hit(&out, SearchRef::Memory(answer));
    assert_eq!(record(&out.hits[0].hit), SearchRef::Memory(subject));
    assert!(channel(hit, ExplainChannel::Recency).is_none());
}

#[test]
fn weak_lexical_survives_memory_reranking_and_strong_successors_keep_recency() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let save = |body| {
        db.memory_with(&TestMemory {
            conversation_id: Some(ConversationId::from_bytes([1; 16])),
            ..TestMemory::new(scope, body)
        })
    };
    let _ = save("aurora policy");
    let answer = save("details");
    let _ = db.memory_with(&TestMemory {
        conversation_id: Some(ConversationId::from_bytes([2; 16])),
        ..TestMemory::new(scope, "aurora policy")
    });
    let generic_answer = db.memory_with(&TestMemory {
        conversation_id: Some(ConversationId::from_bytes([2; 16])),
        ..TestMemory::new(scope, "policy details")
    });
    let generic = db.memory(scope, "policy");
    let mut req = input(scope, "aurora policy");
    req.ranking.recency = Some(RecencyAxis::At);
    let out = explain(&db, &req);
    for (id, boosted) in [(generic, false), (answer, true), (generic_answer, true)] {
        let hit = explained_hit(&out, SearchRef::Memory(id));
        assert!(channel(hit, ExplainChannel::Rerank).is_some());
        assert_eq!(channel(hit, ExplainChannel::Recency).is_some(), boosted);
    }
}

#[test]
fn recency_at_overcomes_a_day_old_relation_only_when_requested() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let now = last_write(&db);
    let save = |at, text| {
        db.memory_with(&TestMemory {
            occurred_at: Some(at),
            ..TestMemory::new(scope, text)
        })
    };
    // Test claims have unknown validity by default.
    let claim = db.claim(scope, "beacon", &[save(now - DAY_MS, "evidence")]);
    let _topic = db.topic(scope, "beacon", &[claim]);
    let memory = save(now, "beacon");
    let target = target();
    db.vector(&target, VectorSubjectId::Claim(claim), &[1.0, 0.0]);
    db.vector(&target, VectorSubjectId::Memory(memory), &[1.0, 0.0]);
    let embedder = fixed(target);
    let mut req = input(scope, "beacon");
    assert_eq!(
        records(&run_with(&db, &req, &embedder)),
        [SearchRef::Claim(claim), SearchRef::Memory(memory)]
    );
    req.ranking.recency = Some(RecencyAxis::At);
    assert_eq!(
        records(&run_with(&db, &req, &embedder)),
        [SearchRef::Memory(memory), SearchRef::Claim(claim)]
    );

    let out = db
        .search_explain(
            &req,
            Some(&embedder),
            SearchEvalOptions {
                rerank: None,
                ..SearchEvalOptions::default()
            },
            &Cancel::new(),
        )
        .unwrap();
    assert_eq!(out.hits.len(), 2);
    assert_eq!(rank::recency_decay(DAY_MS as u128), 0.5);
    for (i, hit) in out.hits.iter().enumerate() {
        let (time, base) = hit.channels.split_last().unwrap();
        assert_eq!(base.len(), 2 + i);
        assert_eq!(base[0].channel, ExplainChannel::Lexical);
        assert_eq!(base[1].channel, ExplainChannel::Semantic);
        if i == 1 {
            assert_eq!(base[2].channel, ExplainChannel::Relation);
        }
        assert_eq!(time.channel, ExplainChannel::Recency);
        assert_eq!(time.rank, i + 1);
        let elapsed = out.known_at - hit.hit.at;
        let decay = 1.0 / (1.0 + elapsed as f64 / DAY_MS as f64);
        assert_eq!(time.raw_score, Some(decay));
        assert_eq!(time.weight, 3.0);
        let rrf = base.iter().map(|c| c.contribution).sum::<f64>();
        assert_eq!(time.contribution, rrf * 3.0 * decay);
        assert_eq!(hit.fused, rrf + time.contribution);
    }
}

#[test]
fn recency_keeps_a_strong_month_old_claim_above_a_weak_recent_match() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let evidence = db.memory_with(&TestMemory {
        occurred_at: Some(last_write(&db) - 30 * DAY_MS),
        ..TestMemory::new(scope, "evidence")
    });
    let claim = db.claim(scope, "alpha beacon", &[evidence]);
    let _topic = db.topic(scope, "alpha beacon", &[claim]);
    db.vector(&target(), VectorSubjectId::Claim(claim), &[1.0, 0.0]);
    for _ in 0..48 {
        let _ = db.memory(scope, "alpha beacon");
    }
    let weak = db.memory(scope, "beacon");
    let mut req = input(scope, "alpha beacon");
    req.limit = Some(50);
    req.ranking.recency = Some(RecencyAxis::At);
    let out = db
        .search_explain(
            &req,
            Some(&fixed(target())),
            SearchEvalOptions {
                rerank: None,
                ..SearchEvalOptions::default()
            },
            &Cancel::new(),
        )
        .unwrap();
    let hit = |id| out.hits.iter().find(|h| record(&h.hit) == id).unwrap();
    let strong = hit(SearchRef::Claim(claim));
    let recent = hit(SearchRef::Memory(weak));
    assert_eq!(recent.channels[0].rank, 50);
    assert!(strong.fused > recent.fused);
    assert_eq!(record(&out.hits[49].hit), SearchRef::Memory(weak));
}

#[test]
fn recency_keeps_years_old_valid_from_above_unknown_and_future() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let evidence = db.memory(scope, "evidence");
    let claim = || db.claim(scope, "beacon", &[evidence]);
    let old = claim();
    let unknown = claim();
    let future = claim();
    let now = last_write(&db);
    db.claim_time(old, TimeAxis::ValidFrom, &resolved(now - 3650 * DAY_MS));
    db.claim_time(future, TimeAxis::ValidFrom, &resolved(now + DAY_MS));
    let mut req = input(scope, "beacon");
    req.ranking.recency = Some(RecencyAxis::ValidFrom);
    let out = explain(&db, &req);
    assert_eq!(
        out.hits.iter().map(|h| record(&h.hit)).collect::<Vec<_>>(),
        [
            SearchRef::Claim(old),
            SearchRef::Claim(future),
            SearchRef::Claim(unknown)
        ]
    );
    for neutral in &out.hits[1..] {
        assert!(out.hits[0].fused > neutral.fused);
        assert!(
            neutral
                .channels
                .iter()
                .all(|c| c.channel != ExplainChannel::Recency)
        );
    }
}

#[test]
fn recency_axes_rank_within_reference_time_preserve_ties_and_keep_axisless_neutral() {
    let channel_rank = |entry: &SearchExplainHit, target: ExplainChannel| {
        entry
            .channels
            .iter()
            .find(|c| c.channel == target)
            .map(|c| (c.rank, c.raw_score))
    };

    // Default SearchRanking leaves Recency and Proximity inactive.
    {
        let db = TestDb::new();
        let scope = db.global_scope();
        let _ = db.memory_with(&TestMemory {
            occurred_at: Some(100),
            ..TestMemory::new(scope, "defaultrank")
        });
        let out = explain(&db, &input(scope, "defaultrank"));
        assert!(out.hits[0].channels.iter().all(|c| !matches!(
            c.channel,
            ExplainChannel::Recency | ExplainChannel::Proximity
        )));
    }

    // RecencyAxis::At uses known_at when validity is None and excludes future `at > known_at`.
    {
        let db = TestDb::new();
        let scope = db.global_scope();
        let m_old = db.memory_with(&TestMemory {
            occurred_at: Some(100),
            ..TestMemory::new(scope, "axisat")
        });
        let m_mid = db.memory_with(&TestMemory {
            occurred_at: Some(300),
            ..TestMemory::new(scope, "axisat")
        });
        let future_at = last_write(&db) + 1_000_000;
        let m_future = db.memory_with(&TestMemory {
            occurred_at: Some(future_at),
            ..TestMemory::new(scope, "axisat")
        });
        let mut req = input(scope, "axisat");
        req.ranking.recency = Some(RecencyAxis::At);
        let out = explain(&db, &req);
        let order: Vec<_> = out.hits.iter().map(|h| record(&h.hit)).collect();
        assert_eq!(
            order,
            [
                SearchRef::Memory(m_mid),
                SearchRef::Memory(m_old),
                SearchRef::Memory(m_future),
            ]
        );
        assert_eq!(
            channel_rank(&out.hits[0], ExplainChannel::Recency)
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            channel_rank(&out.hits[1], ExplainChannel::Recency)
                .unwrap()
                .0,
            2
        );
        assert_eq!(channel_rank(&out.hits[2], ExplainChannel::Recency), None);
    }

    // RecencyAxis::At uses validity At(t) when provided, ignoring Records with at > t.
    {
        let db = TestDb::new();
        let scope = db.global_scope();
        let ev100 = db.memory_with(&TestMemory {
            occurred_at: Some(100),
            ..TestMemory::new(scope, "ev100")
        });
        let ev200 = db.memory_with(&TestMemory {
            occurred_at: Some(200),
            ..TestMemory::new(scope, "ev200")
        });
        let ev300 = db.memory_with(&TestMemory {
            occurred_at: Some(300),
            ..TestMemory::new(scope, "ev300")
        });
        let c100 = db.claim(scope, "validityat", &[ev100]);
        let c200 = db.claim(scope, "validityat", &[ev200]);
        let c300 = db.claim(scope, "validityat", &[ev300]);
        for c in [c100, c200, c300] {
            db.claim_time(c, TimeAxis::ValidFrom, &TimeBound::Unbounded);
            db.claim_time(c, TimeAxis::ValidTo, &TimeBound::Unbounded);
        }
        let mut req = input(scope, "validityat");
        req.conditions.validity = Some(SearchValidity::At(250));
        req.ranking.recency = Some(RecencyAxis::At);
        let out = explain(&db, &req);
        assert_eq!(
            out.hits.iter().map(|h| record(&h.hit)).collect::<Vec<_>>(),
            [
                SearchRef::Claim(c200),
                SearchRef::Claim(c100),
                SearchRef::Claim(c300),
            ]
        );
        assert_eq!(
            channel_rank(&out.hits[0], ExplainChannel::Recency),
            Some((1, Some(rank::recency_decay(50))))
        );
        assert_eq!(
            channel_rank(&out.hits[1], ExplainChannel::Recency),
            Some((2, Some(rank::recency_decay(150))))
        );
        assert_eq!(channel_rank(&out.hits[2], ExplainChannel::Recency), None);
    }

    // RecencyAxis::Recorded ranks by saved_at/known_from relative to known_at even with validity At(t).
    {
        let db = TestDb::new();
        let scope = db.global_scope();
        let older_save_newer_at = db.memory_with(&TestMemory {
            occurred_at: Some(900),
            ..TestMemory::new(scope, "recaxis")
        });
        let newer_save_older_at = db.memory_with(&TestMemory {
            occurred_at: Some(100),
            ..TestMemory::new(scope, "recaxis")
        });
        let mut req = input(scope, "recaxis");
        req.conditions.validity = Some(SearchValidity::At(50));
        req.ranking.recency = Some(RecencyAxis::Recorded);
        let out = run(&db, &req);
        assert_eq!(
            records(&out),
            [
                SearchRef::Memory(newer_save_older_at),
                SearchRef::Memory(older_save_newer_at),
            ]
        );
    }

    // RecencyAxis::ValidFrom keeps Unbounded, Unknown, inverted, future and non-Claims neutral (None).
    {
        let db = TestDb::new();
        let scope = db.global_scope();
        let ev_old = db.memory_with(&TestMemory {
            occurred_at: Some(10),
            ..TestMemory::new(scope, "ev old")
        });
        let ev_mid = db.memory_with(&TestMemory {
            occurred_at: Some(20),
            ..TestMemory::new(scope, "ev mid")
        });
        let ev_newest = db.memory_with(&TestMemory {
            occurred_at: Some(999),
            ..TestMemory::new(scope, "ev newest")
        });
        let make_claim = |ev: InputId, from: Option<TimeBound>, to: Option<TimeBound>| {
            let c = db.claim(scope, "vftoken", &[ev]);
            if let Some(f) = from {
                db.claim_time(c, TimeAxis::ValidFrom, &f);
            }
            if let Some(t) = to {
                db.claim_time(c, TimeAxis::ValidTo, &t);
            }
            c
        };
        let c_newer_vf = make_claim(ev_old, Some(resolved(200)), Some(TimeBound::Unbounded));
        let c_older_vf = make_claim(ev_mid, Some(resolved(100)), Some(resolved(500)));
        let c_unbounded = make_claim(
            ev_newest,
            Some(TimeBound::Unbounded),
            Some(TimeBound::Unbounded),
        );
        let c_unknown = make_claim(ev_newest, None, Some(resolved(500)));
        let c_inverted = make_claim(ev_newest, Some(resolved(400)), Some(resolved(200)));
        let future_vf = last_write(&db) + 1_000_000;
        let c_future = make_claim(
            ev_newest,
            Some(resolved(future_vf)),
            Some(TimeBound::Unbounded),
        );
        let m_axisless = db.memory_with(&TestMemory {
            occurred_at: Some(999),
            ..TestMemory::new(scope, "vftoken")
        });
        let c_bg_link = db.claim(scope, "unrelated background", &[ev_old]);
        let t_axisless = db.topic(scope, "vftoken", &[c_bg_link]);
        let e_axisless = db.entity(scope, "vftoken", None, &[(c_bg_link, false)]);

        let mut req = input(scope, "vftoken");
        req.scope.kinds = vec![
            RecordKind::Memory,
            RecordKind::Claim,
            RecordKind::Topic,
            RecordKind::Entity,
        ];
        req.ranking.recency = Some(RecencyAxis::ValidFrom);
        let out = explain(&db, &req);
        let ids: Vec<_> = out.hits.iter().map(|h| record(&h.hit)).collect();
        assert_eq!(
            ids[..2],
            [SearchRef::Claim(c_newer_vf), SearchRef::Claim(c_older_vf)]
        );
        assert_eq!(
            channel_rank(&out.hits[0], ExplainChannel::Recency)
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            channel_rank(&out.hits[1], ExplainChannel::Recency)
                .unwrap()
                .0,
            2
        );
        for entry in &out.hits[2..] {
            assert_eq!(
                channel_rank(entry, ExplainChannel::Recency),
                None,
                "unexpected Recency on {:?}",
                record(&entry.hit)
            );
        }
        for neutral in [
            SearchRef::Claim(c_unbounded),
            SearchRef::Claim(c_unknown),
            SearchRef::Claim(c_inverted),
            SearchRef::Claim(c_future),
            SearchRef::Memory(m_axisless),
            SearchRef::Topic(t_axisless),
            SearchRef::Entity(e_axisless),
        ] {
            assert!(ids[2..].contains(&neutral), "missing {neutral:?}");
        }

        // Period validity sets reference instant to range.to - 1 (inclusive end of half-open Period),
        // and the wider overlap outweighs a 200 ms difference in freshness.
        let c_at_300 = make_claim(ev_old, Some(resolved(300)), Some(resolved(400)));
        let mut period_req = input(scope, "vftoken");
        period_req.conditions.validity = Some(SearchValidity::Period {
            range: SearchTimeRange { from: 100, to: 301 },
            mode: ValidPeriodMode::Overlap,
        });
        period_req.conditions.include_unknown = false;
        period_req.ranking.recency = Some(RecencyAxis::ValidFrom);
        let period_out = explain(&db, &period_req);
        let by_id: std::collections::HashMap<_, _> = period_out
            .hits
            .iter()
            .map(|h| (record(&h.hit), h))
            .collect();
        assert_eq!(
            record(&period_out.hits[0].hit),
            SearchRef::Claim(c_older_vf)
        );
        assert_eq!(
            channel_rank(by_id[&SearchRef::Claim(c_at_300)], ExplainChannel::Recency),
            Some((1, Some(rank::recency_decay(0))))
        );
        assert_eq!(
            channel_rank(
                by_id[&SearchRef::Claim(c_newer_vf)],
                ExplainChannel::Recency
            ),
            Some((2, Some(rank::recency_decay(100))))
        );
        assert_eq!(
            channel_rank(
                by_id[&SearchRef::Claim(c_older_vf)],
                ExplainChannel::Recency
            ),
            Some((3, Some(rank::recency_decay(200))))
        );
        assert_eq!(
            channel_rank(
                by_id[&SearchRef::Claim(c_unbounded)],
                ExplainChannel::Recency
            ),
            None
        );
    }

    // RecencyAxis::Expiry ties active & Unbounded at 0, expires half-open at ref_time, and keeps axisless neutral.
    {
        let db = TestDb::new();
        let scope = db.global_scope();
        let ev_old = db.memory_with(&TestMemory {
            occurred_at: Some(10),
            ..TestMemory::new(scope, "ev old")
        });
        let ev_mid = db.memory_with(&TestMemory {
            occurred_at: Some(20),
            ..TestMemory::new(scope, "ev mid")
        });
        let ev_high = db.memory_with(&TestMemory {
            occurred_at: Some(900),
            ..TestMemory::new(scope, "ev high")
        });
        let make_claim = |ev: InputId, from: TimeBound, to: TimeBound| {
            let c = db.claim(scope, "expword", &[ev]);
            db.claim_time(c, TimeAxis::ValidFrom, &from);
            db.claim_time(c, TimeAxis::ValidTo, &to);
            c
        };
        let future_end = last_write(&db) + 10_000_000;
        let c_unbounded = make_claim(ev_old, resolved(100), TimeBound::Unbounded);
        let c_active = make_claim(ev_mid, resolved(100), resolved(future_end));
        let c_future = make_claim(ev_high, resolved(future_end - 1), resolved(future_end));
        let c_future_unbounded = make_claim(ev_high, resolved(future_end), TimeBound::Unbounded);
        let c_edge_1000 = make_claim(ev_old, resolved(100), resolved(1000));
        let c_older_900 = make_claim(ev_mid, resolved(100), resolved(900));
        let c_unknown = make_claim(ev_high, resolved(100), TimeBound::Unknown);
        let c_inverted = make_claim(ev_high, resolved(400), resolved(200));
        let m_mem = db.memory_with(&TestMemory {
            occurred_at: Some(900),
            ..TestMemory::new(scope, "expword")
        });

        let mut req = input(scope, "expword");
        req.ranking.recency = Some(RecencyAxis::Expiry);
        let out = explain(&db, &req);
        let ids: Vec<_> = out.hits.iter().map(|h| record(&h.hit)).collect();
        // c_active and c_unbounded tie at rank 1 (elapsed = 0); tie_key orders c_active (at=20) before c_unbounded (at=10).
        assert_eq!(
            ids[..4],
            [
                SearchRef::Claim(c_active),
                SearchRef::Claim(c_unbounded),
                SearchRef::Claim(c_edge_1000),
                SearchRef::Claim(c_older_900),
            ]
        );
        assert_eq!(
            channel_rank(&out.hits[0], ExplainChannel::Recency),
            Some((1, Some(rank::recency_decay(0))))
        );
        assert_eq!(
            channel_rank(&out.hits[1], ExplainChannel::Recency),
            Some((1, Some(rank::recency_decay(0))))
        );
        assert_eq!(
            channel_rank(&out.hits[2], ExplainChannel::Recency)
                .unwrap()
                .0,
            2
        );
        assert_eq!(
            channel_rank(&out.hits[3], ExplainChannel::Recency)
                .unwrap()
                .0,
            3
        );
        for entry in &out.hits[4..] {
            assert_eq!(channel_rank(entry, ExplainChannel::Recency), None);
        }
        for neutral in [
            SearchRef::Claim(c_future),
            SearchRef::Claim(c_future_unbounded),
            SearchRef::Claim(c_unknown),
            SearchRef::Claim(c_inverted),
            SearchRef::Memory(m_mem),
        ] {
            assert!(ids[4..].contains(&neutral));
        }

        // Half-open Period [100, 1001) sets ref_time = 1000, so end=1000 expires with elapsed=1 while active/unbounded=0.
        let c_still_valid_1001 = make_claim(ev_old, resolved(100), resolved(1001));
        let mut period_req = input(scope, "expword");
        period_req.conditions.validity = Some(SearchValidity::Period {
            range: SearchTimeRange {
                from: 100,
                to: 1001,
            },
            mode: ValidPeriodMode::Overlap,
        });
        period_req.conditions.include_unknown = false;
        period_req.ranking.recency = Some(RecencyAxis::Expiry);
        let period_out = explain(&db, &period_req);
        let c_1000_hit = period_out
            .hits
            .iter()
            .find(|h| record(&h.hit) == SearchRef::Claim(c_edge_1000))
            .expect("c_edge_1000 present");
        let c_1001_hit = period_out
            .hits
            .iter()
            .find(|h| record(&h.hit) == SearchRef::Claim(c_still_valid_1001))
            .expect("c_still_valid_1001 present");
        assert_eq!(
            channel_rank(c_1001_hit, ExplainChannel::Recency),
            Some((1, Some(rank::recency_decay(0))))
        );
        assert_eq!(
            channel_rank(c_1000_hit, ExplainChannel::Recency),
            Some((2, Some(rank::recency_decay(1))))
        );
    }
}

#[test]
fn near_time_ranks_validity_occurred_memories_one_sided_bounds_and_extremes() {
    let proximity = |entry: &SearchExplainHit| {
        entry
            .channels
            .iter()
            .find(|c| c.channel == ExplainChannel::Proximity)
            .map(|c| (c.rank, c.raw_score, c.secondary_score))
    };

    // Unfiltered near_time: validity distance, half-open end vs Memory, one-sided bounds, fallback, Topic/Entity neutral.
    {
        let db = TestDb::new();
        let scope = db.global_scope();
        let ev_old = db.memory_with(&TestMemory {
            occurred_at: Some(10),
            ..TestMemory::new(scope, "ev old")
        });
        let ev_new = db.memory_with(&TestMemory {
            occurred_at: Some(900),
            ..TestMemory::new(scope, "ev new")
        });
        let make_claim =
            |vf: TimeBound, vt: TimeBound, occurred: Option<(TimeBound, TimeBound)>| {
                let c = db.claim(scope, "nearquery", &[ev_old]);
                db.claim_time(c, TimeAxis::ValidFrom, &vf);
                db.claim_time(c, TimeAxis::ValidTo, &vt);
                if let Some((of, ot)) = occurred {
                    db.claim_time(c, TimeAxis::OccurredFrom, &of);
                    db.claim_time(c, TimeAxis::OccurredTo, &ot);
                }
                c
            };

        // Target will be 200.
        let c_inside = make_claim(resolved(150), resolved(250), None);
        let c_at_end_200 = make_claim(resolved(100), resolved(200), None); // target == end -> dist = 1
        let m_at_199 = db.memory_with(&TestMemory {
            occurred_at: Some(199),
            ..TestMemory::new(scope, "nearquery")
        }); // Same distance as c_at_end_200 in the first stage.
        let c_one_sided_right = make_claim(resolved(300), TimeBound::Unknown, None); // dist = 100
        let c_one_sided_left_after = make_claim(TimeBound::Unknown, resolved(100), None); // dist = 101
        let c_one_sided_unknown_1 = make_claim(resolved(100), TimeBound::Unknown, None); // None
        let c_one_sided_unknown_2 = make_claim(TimeBound::Unknown, resolved(300), None); // None
        let c_inverted = make_claim(resolved(300), resolved(100), None); // None
        let c_occurred_fallback = make_claim(
            TimeBound::Unknown,
            TimeBound::Unknown,
            Some((resolved(205), resolved(210))),
        ); // fallback dist = 5
        let c_all_unknown = db.claim(scope, "nearquery", &[ev_new]); // None, high at=900
        let c_bg_link = db.claim(scope, "unrelated background", &[ev_old]);
        let topic_neutral = db.topic(scope, "nearquery", &[c_bg_link]);
        let entity_neutral = db.entity(scope, "nearquery", None, &[(c_bg_link, false)]);

        let mut req = input(scope, "nearquery");
        req.scope.kinds = vec![
            RecordKind::Memory,
            RecordKind::Claim,
            RecordKind::Topic,
            RecordKind::Entity,
        ];
        req.ranking.near_time = Some(200);
        let out = explain(&db, &req);
        assert_eq!(out.candidates, 13);

        let by_id: std::collections::HashMap<_, _> =
            out.hits.iter().map(|h| (record(&h.hit), h)).collect();
        assert_eq!(
            proximity(by_id[&SearchRef::Claim(c_inside)]),
            Some((1, Some(0.0), None))
        );
        assert_eq!(
            proximity(by_id[&SearchRef::Claim(c_at_end_200)]),
            Some((2, Some(1.0), None))
        );
        // Explain reports Proximity within the reranked Memories.
        assert_eq!(
            proximity(by_id[&SearchRef::Memory(m_at_199)]),
            Some((1, Some(1.0), None))
        );
        assert_eq!(
            proximity(by_id[&SearchRef::Claim(c_occurred_fallback)]),
            Some((3, Some(5.0), None))
        );
        assert_eq!(
            proximity(by_id[&SearchRef::Claim(c_one_sided_right)]),
            Some((4, Some(100.0), None))
        );
        assert_eq!(
            proximity(by_id[&SearchRef::Claim(c_one_sided_left_after)]),
            Some((5, Some(101.0), None))
        );
        for unranked in [
            SearchRef::Claim(c_one_sided_unknown_1),
            SearchRef::Claim(c_one_sided_unknown_2),
            SearchRef::Claim(c_inverted),
            SearchRef::Claim(c_all_unknown),
            SearchRef::Claim(c_bg_link),
            SearchRef::Topic(topic_neutral),
            SearchRef::Entity(entity_neutral),
        ] {
            assert_eq!(proximity(by_id[&unranked]), None, "unranked {unranked:?}");
        }
        // Baseline tie_key would put m_at_199 (at=199) or c_all_unknown (at=900) ahead of c_inside (at=10).
        assert_eq!(record(&out.hits[0].hit), SearchRef::Claim(c_inside));
        let c_unknown_pos = out
            .hits
            .iter()
            .position(|h| record(&h.hit) == SearchRef::Claim(c_all_unknown))
            .unwrap();
        let c_left_pos = out
            .hits
            .iter()
            .position(|h| record(&h.hit) == SearchRef::Claim(c_one_sided_left_after))
            .unwrap();
        assert!(c_left_pos < c_unknown_pos);
    }

    // Under validity At(t), verified Claims differentiate via `occurred` distance while Memories rank separately.
    {
        let db = TestDb::new();
        let scope = db.global_scope();
        let ev = db.memory_with(&TestMemory {
            occurred_at: Some(50),
            ..TestMemory::new(scope, "ev")
        });
        let make_valid = |of: Option<i64>, ot: Option<i64>| {
            let c = db.claim(scope, "atocc", &[ev]);
            db.claim_time(c, TimeAxis::ValidFrom, &TimeBound::Unbounded);
            db.claim_time(c, TimeAxis::ValidTo, &TimeBound::Unbounded);
            if let (Some(f), Some(t)) = (of, ot) {
                db.claim_time(c, TimeAxis::OccurredFrom, &resolved(f));
                db.claim_time(c, TimeAxis::OccurredTo, &resolved(t));
            }
            c
        };
        let c_no_occ = make_valid(None, None);
        let c_occ_far = make_valid(Some(100), Some(110));
        let c_occ_tie_a = make_valid(Some(195), Some(198));
        let c_occ_tie_b = make_valid(Some(203), Some(210));
        let c_occ_exact = make_valid(Some(190), Some(210));
        let m_near = db.memory_with(&TestMemory {
            occurred_at: Some(199),
            ..TestMemory::new(scope, "atocc")
        });
        let m_far = db.memory_with(&TestMemory {
            occurred_at: Some(900),
            ..TestMemory::new(scope, "atocc")
        });

        let mut req = input(scope, "atocc");
        req.conditions.validity = Some(SearchValidity::At(200));
        req.ranking.near_time = Some(200);
        let with_unknown = explain(&db, &req);
        assert_eq!(
            with_unknown
                .hits
                .iter()
                .map(|h| record(&h.hit))
                .collect::<Vec<_>>(),
            [
                SearchRef::Claim(c_occ_exact),
                SearchRef::Claim(c_occ_tie_b),
                SearchRef::Claim(c_occ_tie_a),
                SearchRef::Claim(c_occ_far),
                SearchRef::Claim(c_no_occ),
                SearchRef::Memory(m_near),
                SearchRef::Memory(m_far),
            ]
        );
        assert_eq!(
            proximity(&with_unknown.hits[0]),
            Some((1, Some(0.0), Some(0.0)))
        );
        assert_eq!(
            proximity(&with_unknown.hits[1]),
            Some((2, Some(0.0), Some(3.0)))
        );
        assert_eq!(
            proximity(&with_unknown.hits[2]),
            Some((2, Some(0.0), Some(3.0)))
        );
        assert_eq!(
            proximity(&with_unknown.hits[3]),
            Some((3, Some(0.0), Some(91.0)))
        );
        assert_eq!(proximity(&with_unknown.hits[4]), Some((4, Some(0.0), None)));
        assert_eq!(proximity(&with_unknown.hits[5]), Some((1, Some(1.0), None)));
        assert_eq!(
            proximity(&with_unknown.hits[6]),
            Some((2, Some(700.0), None))
        );

        req.conditions.include_unknown = false;
        let without_unknown = explain(&db, &req);
        assert_eq!(
            without_unknown.hits,
            with_unknown
                .hits
                .into_iter()
                .filter(|h| !h.hit.unverified)
                .collect::<Vec<_>>()
        );
    }

    // Determinism at fixed known_at across external/future writes, extreme i64 bounds, and combined channels.
    {
        let db = TestDb::new();
        let scope = db.global_scope();
        let other = db.scope("other");
        let m1 = db.memory_with(&TestMemory {
            occurred_at: Some(10),
            ..TestMemory::new(scope, "extperiod")
        });
        let m2 = db.memory_with(&TestMemory {
            occurred_at: Some(0),
            ..TestMemory::new(scope, "extperiod")
        });
        let c_extreme = db.claim(scope, "extperiod", &[m1]);
        db.claim_time(c_extreme, TimeAxis::ValidFrom, &resolved(i64::MIN));
        db.claim_time(c_extreme, TimeAxis::ValidTo, &resolved(0));
        let c_wide = db.claim(scope, "extperiod", &[m2]);
        db.claim_time(c_wide, TimeAxis::ValidFrom, &resolved(i64::MIN));
        db.claim_time(c_wide, TimeAxis::ValidTo, &resolved(i64::MAX));

        // Negative near_time including i64::MIN works without overflow and ranks Claim ahead of Memory.
        let m_unrep = db.memory_with(&TestMemory {
            occurred_at: Some(50),
            ..TestMemory::new(scope, "extperiod")
        });
        let mut neg_req = input(scope, "extperiod");
        neg_req.ranking.near_time = Some(i64::MIN);
        let neg_out = explain(&db, &neg_req);
        assert_eq!(proximity(&neg_out.hits[0]), Some((1, Some(0.0), None)));
        let m_unrep_hit = neg_out
            .hits
            .iter()
            .find(|h| record(&h.hit) == SearchRef::Memory(m_unrep))
            .expect("m_unrep returned");
        assert_eq!(
            proximity(m_unrep_hit),
            Some((1, Some(u128::from(i64::MIN.abs_diff(50)) as f64), None))
        );

        let mut req = input(scope, "extperiod");
        req.conditions.validity = Some(SearchValidity::Period {
            range: SearchTimeRange {
                from: i64::MIN,
                to: 100,
            },
            mode: ValidPeriodMode::Overlap,
        });
        req.conditions.include_unknown = false;
        req.ranking = SearchRanking {
            recency: Some(RecencyAxis::Recorded),
            near_time: Some(i64::MAX),
        };
        let initial = explain(&db, &req);
        let pinned_known_at = initial.known_at;
        assert!(initial.hits.iter().all(|h| {
            h.channels
                .iter()
                .any(|c| c.channel == ExplainChannel::Overlap)
                && h.channels
                    .iter()
                    .any(|c| c.channel == ExplainChannel::Recency)
                && h.channels
                    .iter()
                    .any(|c| c.channel == ExplainChannel::Proximity)
        }));
        // c_wide spans up to i64::MAX (distance = 1 at target = i64::MAX) while c_extreme ends at 0 (distance = i64::MAX + 1).
        assert_eq!(record(&initial.hits[0].hit), SearchRef::Claim(c_wide));

        let _ = db.memory(other, "extperiod external");
        let _ = db.memory(scope, "extperiod future");
        req.known_at = Some(pinned_known_at);
        assert_eq!(explain(&db, &req), initial);
    }
}

mod query_cache {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn registered() -> (TestDb, SearchInput, VectorSubjectId) {
        let db = TestDb::new();
        let scope = db.global_scope();
        let subject = VectorSubjectId::Memory(db.memory(scope, "stored text"));
        db.vector(&target(), subject, &[1.0, 0.0]);
        let request = SearchInput {
            query_vector_cache: true,
            ..input(scope, "needle")
        };
        (db, request, subject)
    }

    #[track_caller]
    fn check_search(
        db: &TestDb,
        request: &SearchInput,
        target: VectorTarget,
        expected: SemanticSearch,
    ) -> SearchOutput {
        let calls = AtomicUsize::new(0);
        let embedder = fake(target, |texts, cancel| {
            calls.fetch_add(1, Ordering::Relaxed);
            fixed(target).embed(texts, cancel)
        });
        let output = run_with(db, request, &embedder);
        assert_eq!(output.semantic, expected);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            usize::from(expected == SemanticSearch::Used)
        );
        output
    }

    fn other_target() -> VectorTarget {
        VectorTarget {
            id: TargetId::from_bytes([2; 32]),
            ..target()
        }
    }

    #[test]
    fn repeated_search_reuses_the_same_results() {
        let (db, request, _) = registered();
        let first = check_search(&db, &request, target(), SemanticSearch::Used);
        assert_eq!(first.candidates, 1);
        assert_eq!(first.hits[0].similarity, Some(1.0));
        let second = check_search(&db, &request, target(), SemanticSearch::Cached);
        assert_eq!(
            second,
            SearchOutput {
                semantic: SemanticSearch::Cached,
                ..first
            }
        );
        let other_scope = SearchInput {
            scope_ids: vec![db.scope("empty")],
            ..request
        };
        assert_eq!(
            check_search(&db, &other_scope, target(), SemanticSearch::Cached).candidates,
            0
        );
    }

    #[test]
    fn query_and_target_must_match_exactly() {
        let (db, mut request, subject) = registered();
        db.vector(&other_target(), subject, &[1.0, 0.0]);
        check_search(&db, &request, target(), SemanticSearch::Used);
        check_search(&db, &request, other_target(), SemanticSearch::Used);
        request.query.push(' ');
        check_search(&db, &request, target(), SemanticSearch::Used);
        request.query.pop();
        check_search(&db, &request, target(), SemanticSearch::Cached);
        for mismatch in [
            VectorTarget {
                dimensions: 3,
                ..target()
            },
            VectorTarget {
                max_chars: 129,
                ..target()
            },
        ] {
            assert!(matches!(
                db.search(&request, Some(&fixed(mismatch)), &Cancel::new()),
                Err(Error::VectorTargetMismatch)
            ));
        }
    }

    #[test]
    fn failed_and_invalid_embeddings_are_retried() {
        let (db, mut request, _) = registered();
        for reply in [
            Err(ApiErrorKind::Timeout.into()),
            Ok(vec![]),
            Ok(vec![vec![1.0, 0.0]; 2]),
            Ok(vec![vec![1.0]]),
            Ok(vec![vec![f32::NAN, 0.0]]),
            Ok(vec![vec![f32::INFINITY, 0.0]]),
            Ok(vec![vec![0.0, -0.0]]),
        ] {
            request.query.push('x');
            let expected = reply
                .as_ref()
                .err()
                .copied()
                .unwrap_or(ApiErrorKind::InvalidResponse.into());
            let output = run_with(&db, &request, &fake(target(), |_, _| reply.clone()));
            assert_eq!(output.semantic, SemanticSearch::Failed(expected));
            check_search(&db, &request, target(), SemanticSearch::Used);
        }
    }

    #[test]
    fn oversized_embeddings_still_produce_semantic_results() {
        let (db, request, subject) = registered();
        check_search(&db, &request, target(), SemanticSearch::Used);
        let large = VectorTarget {
            dimensions: 1024 * 1024 + 1,
            ..other_target()
        };
        let vector = vec![1.0; large.dimensions as usize];
        db.vector(&large, subject, &vector);
        let calls = AtomicUsize::new(0);
        let embedder = fake(large, |_, _| {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok(vec![vector.clone()])
        });
        for _ in 0..2 {
            let output = run_with(&db, &request, &embedder);
            assert_eq!(output.semantic, SemanticSearch::Used);
            assert_eq!(output.candidates, 1);
        }
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        check_search(&db, &request, target(), SemanticSearch::Cached);
    }

    #[test]
    fn unregistered_target_always_embeds() {
        let (db, request, subject) = registered();
        for _ in 0..2 {
            check_search(&db, &request, other_target(), SemanticSearch::Used);
        }
        db.vector(&other_target(), subject, &[1.0, 0.0]);
        check_search(&db, &request, other_target(), SemanticSearch::Used);
    }

    #[test]
    fn delete_vectors_evicts_only_the_deleted_target() {
        let (db, request, subject) = registered();
        db.vector(&other_target(), subject, &[1.0, 0.0]);
        for target in [target(), other_target()] {
            check_search(&db, &request, target, SemanticSearch::Used);
        }
        db.delete_vectors(target().id, &Cancel::new()).unwrap();
        db.vector(&target(), subject, &[1.0, 0.0]);
        check_search(&db, &request, target(), SemanticSearch::Used);
        check_search(&db, &request, other_target(), SemanticSearch::Cached);
    }

    #[test]
    fn delete_vectors_except_evicts_only_unkept_targets_and_is_idempotent() {
        let (db, request, subject) = registered();
        db.vector(&other_target(), subject, &[1.0, 0.0]);
        for target in [target(), other_target()] {
            check_search(&db, &request, target, SemanticSearch::Used);
        }

        assert_eq!(
            db.delete_vectors_except(Some(target().id), &Cancel::new())
                .unwrap(),
            1
        );
        check_search(&db, &request, target(), SemanticSearch::Cached);
        check_search(&db, &request, other_target(), SemanticSearch::Used);

        db.vector(&other_target(), subject, &[1.0, 0.0]);
        check_search(&db, &request, other_target(), SemanticSearch::Used);
        assert_eq!(db.delete_vectors_except(None, &Cancel::new()).unwrap(), 2);
        check_search(&db, &request, target(), SemanticSearch::Used);
        check_search(&db, &request, other_target(), SemanticSearch::Used);

        let deletions = db.query_i64("SELECT vector_deletions FROM core_state");
        assert_eq!(db.delete_vectors_except(None, &Cancel::new()).unwrap(), 0);
        assert_eq!(
            db.query_i64("SELECT vector_deletions FROM core_state"),
            deletions
        );
    }

    #[test]
    fn delete_vectors_during_embedding_discards_the_reply() {
        let (db, request, subject) = registered();
        let embedder = fake(target(), |texts, cancel| {
            db.delete_vectors(target().id, cancel).unwrap();
            db.vector(&target(), subject, &[1.0, 0.0]);
            fixed(target()).embed(texts, cancel)
        });
        assert_eq!(
            run_with(&db, &request, &embedder).semantic,
            SemanticSearch::Used
        );
        check_search(&db, &request, target(), SemanticSearch::Used);
    }

    #[derive(Clone, Copy)]
    enum Erase {
        Forget,
        DeleteScope,
        ClearScope,
    }

    impl Erase {
        fn run(
            self,
            db: &TestDb,
            scope: ScopeId,
            ids: &[crate::InputId],
            cancel: &Cancel,
        ) -> Result<u64> {
            match self {
                Self::Forget => Ok(db.forget(scope, ids, cancel)?.len() as u64),
                Self::DeleteScope => db.delete_scope(scope, cancel),
                Self::ClearScope => db.clear_scope(scope, cancel),
            }
        }
    }

    #[test]
    fn forget_and_scope_erasure_clear_queries_even_for_zero_records() {
        for erase in [Erase::Forget, Erase::DeleteScope, Erase::ClearScope] {
            for populated in [false, true] {
                let (db, request, _) = registered();
                let scope = db.scope("erased");
                let ids = populated.then(|| db.memory(scope, "erase me"));
                check_search(&db, &request, target(), SemanticSearch::Used);
                assert_eq!(
                    erase
                        .run(&db, scope, ids.as_slice(), &Cancel::new())
                        .unwrap(),
                    u64::from(populated)
                );
                check_search(&db, &request, target(), SemanticSearch::Used);
            }
        }
    }

    #[test]
    fn erasure_during_embedding_discards_the_reply_across_scopes() {
        for erase in [Erase::Forget, Erase::DeleteScope, Erase::ClearScope] {
            let (db, request, _) = registered();
            let scope = db.scope("erased");
            let other_request = SearchInput {
                scope_ids: vec![db.scope("other")],
                ..request.clone()
            };
            let embedder = fake(target(), |texts, cancel| {
                erase.run(&db, scope, &[], cancel).unwrap();
                fixed(target()).embed(texts, cancel)
            });
            assert_eq!(
                run_with(&db, &request, &embedder).semantic,
                SemanticSearch::Used
            );
            check_search(&db, &other_request, target(), SemanticSearch::Used);
        }
    }

    #[test]
    fn failed_deletions_preserve_cached_and_in_flight_queries() {
        let (db, request, _) = registered();
        check_search(&db, &request, target(), SemanticSearch::Used);
        let pending = SearchInput {
            query: "pending".into(),
            ..request.clone()
        };
        let embedder = fake(target(), |texts, cancel| {
            let cancelled = Cancel::new();
            cancelled.cancel();
            let global = request.scope_ids[0];
            for erase in [Erase::Forget, Erase::DeleteScope, Erase::ClearScope] {
                assert!(matches!(
                    erase.run(&db, ScopeId::random(), &[], cancel),
                    Err(Error::UnknownScope)
                ));
                assert!(matches!(
                    erase.run(&db, global, &[], &cancelled),
                    Err(Error::Cancelled)
                ));
            }
            assert!(matches!(
                db.delete_vectors(target().id, &cancelled),
                Err(Error::Cancelled)
            ));
            // Make the writer reject the next transactions while reads still work.
            db.write(cancel, |writer| {
                Ok(writer.pragma_update(None, "query_only", true)?)
            })
            .unwrap();
            for erase in [Erase::Forget, Erase::DeleteScope, Erase::ClearScope] {
                assert!(matches!(
                    erase.run(&db, global, &[], cancel),
                    Err(Error::Sqlite(_))
                ));
            }
            assert!(matches!(
                db.delete_vectors(target().id, cancel),
                Err(Error::Sqlite(_))
            ));
            fixed(target()).embed(texts, cancel)
        });
        assert_eq!(
            run_with(&db, &pending, &embedder).semantic,
            SemanticSearch::Used
        );
        for input in [&request, &pending] {
            check_search(&db, input, target(), SemanticSearch::Cached);
        }
    }

    #[test]
    fn clear_query_vectors_evicts_every_target() {
        let (db, request, subject) = registered();
        db.vector(&other_target(), subject, &[1.0, 0.0]);
        for target in [target(), other_target()] {
            check_search(&db, &request, target, SemanticSearch::Used);
        }
        db.clear_query_vectors();
        for target in [target(), other_target()] {
            check_search(&db, &request, target, SemanticSearch::Used);
        }
    }

    #[test]
    fn clear_during_embedding_discards_the_reply() {
        let (db, request, _) = registered();
        let embedder = fake(target(), |texts, cancel| {
            db.clear_query_vectors();
            fixed(target()).embed(texts, cancel)
        });
        assert_eq!(
            run_with(&db, &request, &embedder).semantic,
            SemanticSearch::Used
        );
        check_search(&db, &request, target(), SemanticSearch::Used);
    }

    #[test]
    fn concurrent_misses_cache_the_last_reply() {
        use std::sync::{Mutex, mpsc};
        use std::time::Duration;

        let (db, request, _) = registered();
        let (started, entered) = mpsc::channel();
        let (finished, resume) = mpsc::channel();
        let resume = Mutex::new(resume);
        let slow = fake(target(), |_, _| {
            started.send(()).unwrap();
            resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .expect("second search finishes during embedding");
            Ok(vec![vec![0.0, 1.0]])
        });
        std::thread::scope(|threads| {
            let first = threads.spawn(|| run_with(&db, &request, &slow));
            entered.recv_timeout(Duration::from_secs(10)).unwrap();
            let second = check_search(&db, &request, target(), SemanticSearch::Used);
            finished.send(()).unwrap();
            assert_eq!(second.candidates, 1);
            let first = first.join().unwrap();
            assert_eq!(first.semantic, SemanticSearch::Used);
            assert_eq!(first.candidates, 0);
        });
        assert_eq!(
            check_search(&db, &request, target(), SemanticSearch::Cached).candidates,
            0
        );
    }

    #[test]
    fn cache_hits_and_clears_preserve_last_write_at() {
        let (db, request, _) = registered();
        let before = last_write(&db);
        check_search(&db, &request, target(), SemanticSearch::Used);
        check_search(&db, &request, target(), SemanticSearch::Cached);
        assert_eq!(last_write(&db), before);
        db.clear_query_vectors();
        assert_eq!(last_write(&db), before);
    }

    #[test]
    fn disabled_searches_neither_read_nor_store_queries() {
        let (db, mut request, _) = registered();
        request.query_vector_cache = SearchInput::default().query_vector_cache;
        for _ in 0..2 {
            check_search(&db, &request, target(), SemanticSearch::Used);
        }
        request.query_vector_cache = true;
        check_search(&db, &request, target(), SemanticSearch::Used);
    }

    #[test]
    fn disabled_search_keeps_the_previously_cached_vector() {
        let (db, mut request, _) = registered();
        check_search(&db, &request, target(), SemanticSearch::Used);
        request.query_vector_cache = false;
        let different = fake(target(), |_, _| Ok(vec![vec![0.0, 1.0]]));
        let disabled = run_with(&db, &request, &different);
        assert_eq!(disabled.semantic, SemanticSearch::Used);
        assert_eq!(disabled.candidates, 0);
        request.query_vector_cache = true;
        assert_eq!(
            check_search(&db, &request, target(), SemanticSearch::Cached).candidates,
            1
        );
    }
}

#[test]
fn rerank_uses_the_best_chunk_and_anchors_the_excerpt_at_its_shortest_window() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let prefix = "😀 ".repeat(700);
    let aligned = db.memory(
        scope,
        &format!("alpha\n\n{prefix}\n\nalpha filler beta. answer alpha beta"),
    );
    let misaligned = db.memory(scope, "alpha filler beta. answer alpha beta\n\nbackground material covering other unrelated details");
    let distant = db.memory(
        scope,
        "alpha one two three four five six seven eight nine ten beta",
    );
    let apart = db.memory(scope, &format!("alpha\n\n{prefix}\n\nbeta"));
    let target = VectorTarget {
        max_chars: 64,
        ..target()
    };
    let cancel = Cancel::new();
    let vectors = db
        .missing_vector_chunks(&target, VectorSubject::Memory, &[scope], 10, &cancel)
        .unwrap();
    for memory in vectors {
        let stored = SubjectVectors {
            subject: memory.subject,
            vectors: memory
                .chunks
                .iter()
                .map(|chunk| {
                    let strong = match memory.subject {
                        VectorSubjectId::Memory(id) if id == misaligned => {
                            chunk.text.contains("background")
                        }
                        _ => chunk.text.contains("beta"),
                    };
                    ChunkVector {
                        index: chunk.index,
                        vector: if strong {
                            vec![1.0, 0.0]
                        } else {
                            vec![0.0, 1.0]
                        },
                    }
                })
                .collect(),
        };
        assert_eq!(
            db.save_vectors(&target, &[stored], &cancel).unwrap(),
            [SaveVectorsOutcome::Saved]
        );
    }
    let request = input(scope, "alpha beta");
    let embedder = fixed(target);
    let output = run_with(&db, &request, &embedder);
    assert_eq!(output.candidates, 4);
    assert_eq!(record(&output.hits[0]), SearchRef::Memory(aligned));
    let SearchRecord::Memory { excerpt, .. } = &output.hits[0].record else {
        panic!("expected Memory")
    };
    assert!(excerpt.omitted_before && excerpt.text.contains("answer alpha beta"));
    let explained = db
        .search_explain(
            &request,
            Some(&embedder),
            SearchEvalOptions::default(),
            &cancel,
        )
        .unwrap();
    let scores: Vec<_> = explained
        .hits
        .iter()
        .map(|h| {
            let [c] = h.channels.as_slice() else {
                panic!("expected one Memory channel")
            };
            assert_eq!(c.channel, ExplainChannel::Rerank);
            assert_eq!(h.fused, 2.0 / (60.0 + c.rank as f64));
            c.raw_score.unwrap()
        })
        .collect();
    assert!(scores.windows(2).all(|pair| pair[0] >= pair[1]));
    for id in [misaligned, distant, apart] {
        let idx = records(&output)
            .iter()
            .position(|&r| r == SearchRef::Memory(id))
            .unwrap();
        assert!(scores[0] > scores[idx], "{id}");
    }
}

#[test]
fn rerank_propagates_one_step_with_scalar_length_and_temporal_channels() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let save = |group, body: &str, speaker| {
        db.memory_with(&TestMemory {
            conversation_id: Some(ConversationId::from_bytes([group; 16])),
            speaker: Some(speaker),
            // At equal timestamps the next row decides.
            occurred_at: Some(10),
            ..TestMemory::new(scope, body)
        })
    };
    let mut sources = Vec::new();
    let mut answers = Vec::new();
    for (group, length) in [(1, 80), (2, 20)] {
        sources.push(save(group, "beacon", "user"));
        answers.push(save(group, &"界".repeat(length), "assistant"));
        save(group, "further reply", "assistant");
    }
    let mut req = input(scope, "beacon");
    req.ranking.recency = Some(RecencyAxis::Recorded);
    req.ranking.near_time = Some(10);
    let out = explain(&db, &req);
    assert_eq!(out.candidates, 4);
    let channel = |id| {
        let h = out
            .hits
            .iter()
            .find(|h| record(&h.hit) == SearchRef::Memory(id))
            .unwrap();
        for c in [ExplainChannel::Recency, ExplainChannel::Proximity] {
            assert!(h.channels.iter().any(|v| v.channel == c));
        }
        assert_eq!(h.channels.len(), 3);
        assert_eq!(h.hit.similarity, None);
        if answers.contains(&id) {
            assert_eq!(h.hit.lexical, 0.0);
        }
        let c = h
            .channels
            .iter()
            .find(|v| v.channel == ExplainChannel::Rerank)
            .unwrap();
        assert_eq!(c.weight, 2.0);
        (c.rank, c.raw_score.unwrap())
    };
    assert_eq!(channel(sources[0]), (1, 1.0));
    assert_eq!(channel(sources[1]), (1, 1.0));
    assert_eq!(channel(answers[0]), (3, 0.5));
    assert_eq!(channel(answers[1]), (4, 0.125));
    let hits = records(&run(&db, &req));
    assert_eq!(
        &hits[2..],
        &[SearchRef::Memory(answers[0]), SearchRef::Memory(answers[1])]
    );
}

#[test]
fn rerank_successor_is_visible_in_the_same_conversation_and_passes_all_filters() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let other = db.scope("other");
    let group = Some(ConversationId::from_bytes([1; 16]));
    let save = |scope, conversation_id, at, body: &str, tag| {
        db.memory_with(&TestMemory {
            conversation_id,
            occurred_at: Some(at),
            source_tag: Some(tag),
            ..TestMemory::new(scope, body)
        })
    };
    // Save the answer first so known_since can reject it while retaining the question.
    let answer = save(scope, group, 20, "explanation", "reply");
    let since = last_write(&db);
    let question = save(scope, group, 10, "beacon", "question");
    let null = save(scope, None, 10, "beacon", "question");
    save(scope, None, 11, "null successor", "question");
    save(
        scope,
        Some(ConversationId::from_bytes([2; 16])),
        11,
        "another conversation",
        "question",
    );
    save(other, group, 11, "another scope", "question");
    let snapshot = last_write(&db);
    let future = save(scope, group, 15, "future answer", "question");
    save(scope, group, 30, "eligible later answer", "question");
    let mut req = input(scope, "beacon");
    req.scope_ids.push(other);
    req.scope.kinds = vec![RecordKind::Memory];
    req.known_at = Some(snapshot);
    let output = run(&db, &req);
    assert_eq!(output.candidates, 3);
    assert!(records(&output).contains(&SearchRef::Memory(answer)));
    let only_sources = |req: &SearchInput| {
        let out = run(&db, req);
        assert_eq!(out.candidates, 2);
        for id in [question, null] {
            assert!(records(&out).contains(&SearchRef::Memory(id)));
        }
    };
    req.known_since = Some(since);
    only_sources(&req);
    req.known_since = None;
    req.period = Some(Period {
        from: None,
        to: Some(20),
    });
    only_sources(&req);
    req.period = None;
    req.source_tag = Some("question".into());
    only_sources(&req);
    req.source_tag = None;
    req.known_at = None;
    assert!(records(&run(&db, &req)).contains(&SearchRef::Memory(future)));
    let claim = db.claim(scope, "claim evidence", &[future, question]);
    req.conditions.related_to = Some(SearchRef::Claim(claim));
    req.scope.include_represented = true;
    assert_eq!(run(&db, &req).candidates, 2);
    req.conditions.related_to = None;
    // A represented immediate successor blocks the later eligible answer.
    let another = save(scope, group, 12, "beacon", "question");
    req.scope.include_represented = false;
    let out = run(&db, &req);
    assert_eq!(out.candidates, 2);
    assert!(records(&out).contains(&SearchRef::Memory(another)));
    req.scope.include_represented = true;
    assert!(records(&run(&db, &req)).contains(&SearchRef::Memory(future)));
    req.conditions.position = Some(Position::Approved);
    req.conditions.include_unknown = false;
    assert_eq!(run(&db, &req).candidates, 0);
    req.conditions.include_unknown = true;
    let unknown = run(&db, &req);
    assert!(unknown.hits.iter().all(|h| h.unverified));
    assert!(records(&unknown).contains(&SearchRef::Memory(future)));
}

#[test]
fn rerank_promotes_an_existing_tail_candidate_once_and_preserves_tail_ties() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let group = Some(ConversationId::from_bytes([2; 16]));
    let tail = [db.memory(scope, "alpha"), db.memory(scope, "alpha")];
    let source = db.memory_with(&TestMemory {
        conversation_id: group,
        occurred_at: Some(10),
        ..TestMemory::new(scope, "alpha beta")
    });
    let successor = db.memory_with(&TestMemory {
        conversation_id: group,
        occurred_at: Some(20),
        ..TestMemory::new(scope, "alpha partial")
    });
    let req = input(scope, "alpha beta");
    let mut p = RerankParams {
        pool: 1,
        ..RerankParams::DEFAULT
    };
    let search = |params| {
        db.search_explain(
            &req,
            None,
            SearchEvalOptions {
                rerank: Some(params),
                ..SearchEvalOptions::default()
            },
            &Cancel::new(),
        )
        .unwrap()
    };
    let out = search(p);
    assert_eq!(out.candidates, 4);
    assert_eq!(record(&out.hits[0].hit), SearchRef::Memory(source));
    assert_eq!(record(&out.hits[1].hit), SearchRef::Memory(successor));
    assert_eq!(out.hits[0].channels[0].raw_score, Some(1.0));
    assert_eq!(
        out.hits[1].channels[0].raw_score,
        Some(0.5 + 0.125 + 0.5 * "alpha partial".len() as f64 / 80.0)
    );
    for (entry, id) in out.hits[2..].iter().zip(tail.iter().rev()) {
        assert_eq!(record(&entry.hit), SearchRef::Memory(*id));
        assert_eq!(
            (entry.channels[0].rank, entry.channels[0].raw_score),
            (3, None)
        );
    }
    p.channel_weight = 1.25;
    assert_eq!(search(p).hits[0].fused, 1.25 / 61.0);
}

#[test]
fn mixed_rerank_fuses_claim_relation_and_direct_channels_with_memory_rank() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let memory = db.memory(scope, "beacon");
    let claim = db.claim(scope, "beacon", &[db.memory(scope, "evidence")]);
    let _topic = db.topic(scope, "beacon", &[claim]);
    let target = target();
    db.vector(&target, VectorSubjectId::Claim(claim), &[1.0, 0.0]);
    let embedder = fixed(target);
    let req = input(scope, "beacon");
    let run = |req, options| {
        db.search_explain(req, Some(&embedder), options, &Cancel::new())
            .unwrap()
    };
    let mixed = run(&req, SearchEvalOptions::default());
    assert_eq!(record(&mixed.hits[0].hit), SearchRef::Claim(claim));
    assert_eq!(record(&mixed.hits[1].hit), SearchRef::Memory(memory));
    let channels = &mixed.hits[0].channels;
    assert_eq!(
        channels.iter().map(|c| c.channel).collect::<Vec<_>>(),
        [
            ExplainChannel::Lexical,
            ExplainChannel::Semantic,
            ExplainChannel::Relation
        ]
    );
    let legacy = run(
        &req,
        SearchEvalOptions {
            rerank: None,
            ..SearchEvalOptions::default()
        },
    );
    assert_eq!(*channels, legacy.hits[0].channels);
    assert_eq!(mixed.hits[1].channels.len(), 1);
    assert_eq!(mixed.hits[1].channels[0].channel, ExplainChannel::Rerank);
}

#[test]
fn rerank_replaces_only_memory_positions_and_appends_overflow_after_knowledge() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let at = |time, body, group| {
        db.memory_with(&TestMemory {
            occurred_at: Some(time),
            conversation_id: group,
            ..TestMemory::new(scope, body)
        })
    };
    let group = Some(ConversationId::from_bytes([8; 16]));
    let close = at(10, "alpha beta", group);
    let answer = at(11, "explanation", group);
    let far = at(30, "alpha one two three four five beta", None);
    let middle = db.claim(scope, "alpha beta", &[at(20, "middle evidence", None)]);
    let last = db.claim(scope, "alpha beta", &[at(5, "last evidence", None)]);
    let linked = db.claim(scope, "alpha beta", &[at(1, "linked evidence", None)]);
    let _topic = db.topic(scope, "alpha", &[linked]);

    let req = input(scope, "alpha beta");
    let before = db
        .search_explain(
            &req,
            None,
            SearchEvalOptions {
                rerank: None,
                ..SearchEvalOptions::default()
            },
            &Cancel::new(),
        )
        .unwrap();
    let after = explain(&db, &req);
    let ids = |out: &SearchExplainOutput| {
        out.hits
            .iter()
            .map(|entry| record(&entry.hit))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(&before),
        [
            SearchRef::Claim(linked),
            SearchRef::Memory(far),
            SearchRef::Claim(middle),
            SearchRef::Memory(close),
            SearchRef::Claim(last)
        ]
    );
    assert_eq!(
        ids(&after),
        [
            SearchRef::Claim(linked),
            SearchRef::Memory(close),
            SearchRef::Claim(middle),
            SearchRef::Memory(far),
            SearchRef::Claim(last),
            SearchRef::Memory(answer)
        ]
    );
    assert_eq!(after.candidates, before.candidates + 1);
    assert!(
        before.hits[0]
            .channels
            .iter()
            .any(|c| c.channel == ExplainChannel::Relation)
    );
    for (old, new) in before.hits.iter().zip(&after.hits) {
        if matches!(old.hit.record, SearchRecord::Claim { .. }) {
            assert_eq!(new, old);
        }
    }
}

#[test]
fn rerank_span_uses_pool_idf_for_covered_and_missing_query_terms() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let rare = db.memory(scope, "wal");
    let common = db.memory(scope, "deploy");
    let _another = db.memory(scope, "deploy");
    let mut req = input(scope, "deploy wal unseen");
    req.scope.kinds = vec![RecordKind::Memory];
    let out = db
        .search_explain(
            &req,
            None,
            SearchEvalOptions {
                rerank: Some(RerankParams {
                    w_sem: 0.0,
                    w_bm25: 0.0,
                    w_syn: 0.0,
                    w_prox: 1.0,
                    ..RerankParams::DEFAULT
                }),
                ..SearchEvalOptions::default()
            },
            &Cancel::new(),
        )
        .unwrap();
    let idf = |df: f64| ((3.0 - df + 0.5) / (df + 0.5)).ln_1p();
    let total = idf(1.0) + idf(2.0) + idf(0.0);
    assert_eq!(record(&out.hits[0].hit), SearchRef::Memory(rare));
    for (id, df) in [(rare, 1.0), (common, 2.0)] {
        let hit = out
            .hits
            .iter()
            .find(|h| record(&h.hit) == SearchRef::Memory(id))
            .unwrap();
        assert!((hit.channels[0].raw_score.unwrap() - 0.5 * idf(df) / total).abs() < 1e-12);
    }
}

#[test]
fn rerank_pool_uses_first_stage_time_and_recency_competes_with_rerank_inside_memory_slots() {
    let db = TestDb::new();
    let scope = db.global_scope();
    // The recent save has an older utterance time, so the first stage's tie key
    // alone would choose the other Memory for a one-record pool.
    let save = |at, body| {
        db.memory_with(&TestMemory {
            occurred_at: Some(at),
            ..TestMemory::new(scope, body)
        })
    };
    let close = save(30, "alpha beta");
    let recent = save(10, "alpha one two three beta");
    let _claim = db.claim(scope, "alpha beta", &[save(20, "evidence")]);
    let mut req = input(scope, "alpha beta");
    req.ranking.recency = Some(RecencyAxis::Recorded);
    let ranked = |params| {
        db.search_explain(
            &req,
            None,
            SearchEvalOptions {
                rerank: Some(params),
                ..SearchEvalOptions::default()
            },
            &Cancel::new(),
        )
        .unwrap()
        .hits
        .into_iter()
        .filter(|h| matches!(h.hit.record, SearchRecord::Memory { .. }))
        .collect::<Vec<_>>()
    };
    let pool_one = ranked(RerankParams {
        pool: 1,
        ..RerankParams::DEFAULT
    });
    assert_eq!(record(&pool_one[0].hit), SearchRef::Memory(recent));
    let score = |h: &SearchExplainHit| {
        h.channels
            .iter()
            .find(|c| c.channel == ExplainChannel::Rerank)
            .unwrap()
            .raw_score
    };
    assert!(score(&pool_one[0]).is_some() && score(&pool_one[1]).is_none());
    let normal = ranked(RerankParams::DEFAULT);
    assert_eq!(record(&normal[0].hit), SearchRef::Memory(close));
    // Scaling the sole base channel scales both scores equally for nearby saves.
    let low_weight = ranked(RerankParams {
        channel_weight: 0.1,
        ..RerankParams::DEFAULT
    });
    assert_eq!(record(&low_weight[0].hit), SearchRef::Memory(close));
    for hit in normal.iter().chain(&low_weight) {
        assert_eq!(
            hit.fused,
            hit.channels.iter().map(|c| c.contribution).sum::<f64>()
        );
    }
}

#[test]
fn rerank_measures_query_and_chunk_proximity_in_searchable_terms() {
    let db = TestDb::new();
    // Stop words occupy source characters, including before the excerpt, but no term positions.
    let prefix = "猫 the ".repeat(300);
    for (name, first) in [("plain", "alpha"), ("identifier", "wal_file")] {
        let scope = db.scope(name);
        let query = format!("{first} and beta");
        let adjacent = db.memory(scope, &format!("{prefix}{query}"));
        let distant = db.memory(scope, &format!("{prefix}{first} bridge beta"));
        let out = db
            .search_explain(
                &input(scope, &query),
                None,
                SearchEvalOptions {
                    rerank: Some(RerankParams {
                        w_sem: 0.0,
                        w_bm25: 0.0,
                        w_prox: 1.0,
                        w_syn: 0.0,
                        ..RerankParams::DEFAULT
                    }),
                    ..SearchEvalOptions::default()
                },
                &Cancel::new(),
            )
            .unwrap();
        assert_eq!(out.hits.len(), 2);
        let best = &out.hits[0];
        assert_eq!(record(&best.hit), SearchRef::Memory(adjacent));
        assert_eq!(record(&out.hits[1].hit), SearchRef::Memory(distant));
        assert_eq!(best.channels[0].raw_score, Some(1.0));
        assert!(out.hits[1].channels[0].raw_score.unwrap() < 1.0);
        let SearchRecord::Memory { excerpt, .. } = &best.hit.record else {
            panic!("expected Memory");
        };
        assert!(excerpt.omitted_before && excerpt.text.ends_with(&query));
        assert_eq!(excerpt.end, prefix.chars().count() + query.chars().count());
    }
}

#[test]
fn rerank_counts_only_distinct_ordered_pairs_from_the_original_query() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let actual_pair = db.memory(scope, "blue red marker green");
    let absent_pair = db.memory(scope, "blue green marker red");
    let options = SearchEvalOptions {
        rerank: Some(RerankParams {
            w_sem: 0.0,
            w_bm25: 0.0,
            w_prox: 1.0,
            w_syn: 0.0,
            ..RerankParams::DEFAULT
        }),
        ..SearchEvalOptions::default()
    };
    let out = db
        .search_explain(
            &input(scope, "red red blue red blue red green"),
            None,
            options,
            &Cancel::new(),
        )
        .unwrap();
    // Both windows cover all three terms in four tokens. The three query pairs
    // are red-blue, blue-red and red-green, regardless of their frequencies.
    assert_eq!(out.hits.len(), 2);
    for (hit, (id, bigram)) in out
        .hits
        .iter()
        .zip([(actual_pair, 1.0 / 3.0), (absent_pair, 0.0)])
    {
        assert_eq!(record(&hit.hit), SearchRef::Memory(id));
        assert_eq!(hit.channels[0].channel, ExplainChannel::Rerank);
        assert!((hit.channels[0].raw_score.unwrap() - (0.75 + bigram) * 0.5).abs() < 1e-12);
    }
}

#[test]
fn rerank_zero_propagation_does_not_add_the_successor_to_candidates() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let save = |at, text| {
        db.memory_with(&TestMemory {
            conversation_id: Some(ConversationId::from_bytes([1; 16])),
            occurred_at: Some(at),
            ..TestMemory::new(scope, text)
        })
    };
    let source = save(1, "beacon");
    save(2, "reply");
    let req = input(scope, "beacon");
    assert_eq!(run(&db, &req).candidates, 2);
    let out = db
        .search_explain(
            &req,
            None,
            SearchEvalOptions {
                rerank: Some(RerankParams {
                    propagation: 0.0,
                    ..RerankParams::DEFAULT
                }),
                ..SearchEvalOptions::default()
            },
            &Cancel::new(),
        )
        .unwrap();
    assert_eq!(out.candidates, 1);
    assert_eq!(out.hits.len(), 1);
    assert_eq!(record(&out.hits[0].hit), SearchRef::Memory(source));
}

#[test]
fn rerank_bm25_normalization_includes_chunks_without_lexical_matches() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let matched = db.memory(scope, "beacon");
    let unmatched = db.memory(scope, "reply");
    db.vector(&target(), VectorSubjectId::Memory(unmatched), &[1.0, 0.0]);
    let out = db
        .search_explain(
            &input(scope, "beacon"),
            Some(&fixed(target())),
            SearchEvalOptions {
                rerank: Some(RerankParams {
                    w_sem: 0.0,
                    w_bm25: 1.0,
                    w_syn: 0.0,
                    w_prox: 0.0,
                    ..RerankParams::DEFAULT
                }),
                ..SearchEvalOptions::default()
            },
            &Cancel::new(),
        )
        .unwrap();
    assert_eq!(out.hits.len(), 2);
    // With two observations (one positive, one zero), the match is one
    // population standard deviation above the mean on the six-sigma scale.
    for (hit, (id, score)) in out
        .hits
        .iter()
        .zip([(matched, 0.5 + 1.0 / 6.0), (unmatched, 0.0)])
    {
        assert_eq!(record(&hit.hit), SearchRef::Memory(id));
        assert_eq!(hit.channels[0].channel, ExplainChannel::Rerank);
        assert!((hit.channels[0].raw_score.unwrap() - score).abs() < 1e-12);
    }
}

#[test]
fn conversations_filter_shared_ids_before_the_result_limit() {
    let db = TestDb::new();
    let work = db.global_scope();
    let archive = db.scope("archive");
    let conversation_id = ConversationId::random();
    for (scope, body) in [(work, "beacon"), (archive, "beacon signal")] {
        for _ in 0..3 {
            let _ = db.memory_with(&TestMemory {
                conversation_id: Some(conversation_id),
                ..TestMemory::new(scope, body)
            });
        }
    }
    let mut req = input(work, "beacon signal");
    req.scope_ids.push(archive);
    req.limit = Some(2);
    let assert_full_page_from = |req: &SearchInput, scope| {
        let hits = run(&db, req).hits;
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|hit| hit.scope_id == scope));
    };
    assert_full_page_from(&req, archive);
    req.conversations = Some(vec![ScopedConversation {
        scope_id: work,
        conversation_id,
    }]);
    assert_full_page_from(&req, work);
    req.scope_ids = vec![archive];
    assert!(run(&db, &req).hits.is_empty());
}

#[test]
fn conversations_filter_direct_semantic_and_propagated_memory_hits() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let other = db.scope("other");
    let first = ConversationId::random();
    let second = ConversationId::random();
    let save = |scope_id, conversation_id, body| {
        db.memory_with(&TestMemory {
            conversation_id,
            ..TestMemory::new(scope_id, body)
        })
    };
    let question = save(scope, Some(first), "beacon");
    let _ = save(other, Some(first), "beacon");
    let reply = save(scope, Some(first), "reply");
    let semantic = save(other, Some(second), "different words");
    let outside = save(scope, Some(second), "different words");
    let _ = save(scope, None, "beacon");
    let claim = db.claim(scope, "beacon", &[question]);
    let _ = db.topic(scope, "beacon", &[claim]);
    let _ = db.entity(scope, "beacon", None, &[(claim, true)]);
    let target = target();
    for id in [semantic, outside] {
        db.vector(&target, VectorSubjectId::Memory(id), &[1.0, 0.0]);
    }
    let mut req = input(scope, "beacon");
    req.scope_ids.push(other);
    req.scope = SearchScope {
        kinds: vec![
            RecordKind::Memory,
            RecordKind::Claim,
            RecordKind::Entity,
            RecordKind::Topic,
        ],
        include_represented: true,
    };
    let selected = ScopedConversation {
        scope_id: scope,
        conversation_id: first,
    };
    req.conversations = Some(vec![
        selected,
        ScopedConversation {
            scope_id: other,
            conversation_id: second,
        },
    ]);
    req.known_at = Some(last_write(&db));
    let _ = save(scope, Some(first), "later beacon");
    let out = run_with(&db, &req, &fixed(target));
    assert_eq!(out.candidates, 3);
    let hits: Vec<_> = out
        .hits
        .iter()
        .map(|hit| {
            let SearchRecord::Memory { attributes, .. } = &hit.record else {
                panic!("expected only Memories")
            };
            (attributes.input_id, attributes.conversation_id)
        })
        .collect();
    for expected in [
        (question, Some(first)),
        (reply, Some(first)),
        (semantic, Some(second)),
    ] {
        assert!(hits.contains(&expected), "{hits:?}");
    }
    req.conversations = Some(vec![selected; 100]);
    assert_eq!(run(&db, &req).candidates, 2);
    req.scope.kinds = vec![RecordKind::Claim, RecordKind::Entity, RecordKind::Topic];
    assert!(run(&db, &req).hits.is_empty());
    for (pairs, reason) in [
        (vec![], InvalidReason::Empty),
        (vec![selected; 101], InvalidReason::TooLong),
    ] {
        req.conversations = Some(pairs);
        assert!(
            matches!(db.search(&req, None, &Cancel::new()), Err(Error::Invalid(value))
            if value == Invalid::new("conversations", reason))
        );
    }
}

#[test]
fn semantic_hits_respect_the_environment_filter() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let other = db.environment("other");
    let kept = db.memory_with(&TestMemory {
        environment_id: other,
        ..TestMemory::new(scope, "first")
    });
    let excluded = db.memory(scope, "second");
    for id in [kept, excluded] {
        db.vector(&target(), VectorSubjectId::Memory(id), &[1.0, 0.0]);
    }
    let mut query = input(scope, "different");
    let embedder = fixed(target());
    assert_eq!(run_with(&db, &query, &embedder).hits.len(), 2);
    query.environment_ids = Some(vec![other]);
    let output = run_with(&db, &query, &embedder);
    assert_eq!(records(&output), [SearchRef::Memory(kept)]);
    assert_eq!(output.hits[0].record.environment_id(), other);
}
