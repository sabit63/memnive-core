use rusqlite::{named_params, params};

use super::*;
use crate::model::{ClaimDecision, TimeAxis, TimeBound};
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
    assert_eq!(plans.len(), 10, "every step of the related_to table");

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
fn source_tag_keeps_an_untagged_entry_for_a_tagged_correction() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let plain = db.memory(scope, "old evidence");
    let tagged = db.memory_with(&TestMemory {
        source_tag: Some("explicit"),
        ..TestMemory::new(scope, "new evidence")
    });
    let old = db.claim(scope, "needle", &[plain]);
    let new = db.claim(scope, "replacement", &[tagged]);
    db.claim_judgment(new, old, ClaimDecision::Corrects);
    let mut request = input(scope, "needle");
    request.source_tag = Some("explicit".into());
    assert_eq!(records(&run(&db, &request)), [SearchRef::Claim(new)]);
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
    // RRF: both gets rank 2 twice; the other two have one rank 1 each.
    assert_eq!(
        records(&output),
        [
            SearchRef::Memory(both),
            SearchRef::Memory(semantic),
            SearchRef::Memory(lexical),
        ]
    );
    assert_eq!(output.candidates, 3);
    let expected_both_lexical = 1.0 / (1.0 + (3.0_f64 / 2.0).ln() + 1.0);
    assert!((output.hits[0].lexical - expected_both_lexical).abs() < 1e-12);
    assert_eq!(output.hits[0].similarity, Some(0.8));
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
    assert_eq!(
        (output.hits[1].lexical, output.hits[1].similarity),
        (0.0, Some(1.0))
    );
    let hit = &output.hits[2];
    assert_eq!((hit.lexical, hit.similarity), (1.0, Some(0.5)));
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
fn uses_half_open_correction_and_withdrawal_history() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let old = db.claim(
        scope,
        "needle original advice",
        &[db.memory(scope, "original")],
    );
    let correcting = db.claim(scope, "replacement", &[db.memory(scope, "newer")]);
    let withdrawing = db.claim(scope, "retraction", &[db.memory(scope, "other")]);
    let before = last_write(&db);
    db.claim_judgment(correcting, old, ClaimDecision::Corrects);
    let corrected_at = last_write(&db);
    db.claim_judgment(withdrawing, old, ClaimDecision::Withdraws);
    let withdrawn_at = last_write(&db);
    // TestDb can insert judgments. Close one at a later write to exercise its history.
    db.write(&Cancel::new(), |writer| {
        writer.execute(
            "UPDATE claim_judgment SET known_to = ?
             WHERE source_claim_row_id = (SELECT row_id FROM claim WHERE claim_id = ?)",
            params![writer.now(), correcting],
        )?;
        Ok(())
    })
    .unwrap();
    let closed_at = last_write(&db);
    let mut request = input(scope, "needle");
    for (at, expected_records, expected_changes) in [
        (before, vec![SearchRef::Claim(old)], vec![]),
        (
            corrected_at,
            vec![SearchRef::Claim(correcting), SearchRef::Claim(old)],
            vec![ClaimChange::CorrectedBy(correcting)],
        ),
        (
            withdrawn_at,
            vec![
                SearchRef::Claim(withdrawing),
                SearchRef::Claim(correcting),
                SearchRef::Claim(old),
            ],
            vec![
                ClaimChange::WithdrawnBy(withdrawing),
                ClaimChange::CorrectedBy(correcting),
            ],
        ),
        (
            closed_at,
            vec![SearchRef::Claim(withdrawing), SearchRef::Claim(old)],
            vec![ClaimChange::WithdrawnBy(withdrawing)],
        ),
    ] {
        request.known_at = Some(at);
        let output = run(&db, &request);
        assert_eq!(records(&output), expected_records);
        let old_hit = output
            .hits
            .iter()
            .find(|hit| record(hit) == SearchRef::Claim(old))
            .expect("expected old Claim in results");
        let SearchRecord::Claim { changes, .. } = &old_hit.record else {
            panic!("expected changed Claim");
        };
        assert_eq!(*changes, expected_changes);
    }
    request.scope.include_changed_claims = false;
    assert_eq!(
        records(&run(&db, &request)),
        [SearchRef::Claim(withdrawing)]
    );
    assert_eq!(
        db.search_explain(
            &request,
            None,
            SearchEvalOptions::baseline(),
            &Cancel::new()
        )
        .unwrap()
        .candidates,
        0
    );
    request.known_at = Some(before);
    assert_eq!(records(&run(&db, &request)), [SearchRef::Claim(old)]);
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
fn unknown_semantic_matches_do_not_change_verified_rank_or_top_hit() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let approved = |text| {
        db.claim_with(&TestClaim {
            position: Some(Position::Approved),
            ..TestClaim::new(scope, text, &[db.memory(scope, "evidence")])
        })
    };
    let semantic_first = approved("aurora");
    let middle = approved("aurora comet");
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
    let unknown = db.claim(scope, "needle", &[db.memory(scope, "evidence")]);
    let mut request = input(scope, "needle");
    request.conditions.occurred_period = Some(SearchTimeRange { from: 10, to: 20 });
    let output = run(&db, &request);
    assert_eq!(
        records(&output),
        [
            SearchRef::Claim(within),
            SearchRef::Claim(unknown),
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

#[test]
fn weighted_rrf_sums_largest_contributions_first_and_skips_zero_weights() {
    use super::candidates::{Candidate, Key};
    use super::rank::Channel;

    let make = |ranks: [Option<usize>; Channel::COUNT]| Candidate {
        key: Key::new(RecordKind::Memory, 1),
        scope: ScopeId::from_bytes([1; 16]),
        at: 0,
        known_from: 0,
        lexical: None,
        semantic: None,
        claim_times: None,
        overlap: None,
        recency: None,
        proximity: None,
        ranks,
        correction_priority: super::CorrectionPriority::Ordinary,
        fused: 0.0,
        unverified: false,
    };

    let mut a = make([Some(3), Some(30), Some(30), None, None, None, None]);
    let mut b = make([Some(10), Some(18), Some(31), None, None, None, None]);
    a.fuse();
    b.fuse();
    assert_eq!(a.fused.to_bits(), 0.038_095_238_095_238_1_f64.to_bits());
    assert_eq!(a.fused.to_bits(), b.fused.to_bits());

    let mut c = make([Some(5), Some(1), Some(10), Some(2), Some(1), None, None]);
    c.fuse_with([1.0, 0.0, 2.0, 0.0, 0.5, 0.0, 0.0]);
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
    let pinned = run(
        &db,
        &SearchInput {
            known_at: Some(clamped),
            ..request_base.clone()
        },
    );
    assert_eq!(records(&pinned), initial_order);
    let pinned_scores: Vec<u64> = pinned.hits.iter().map(|h| h.lexical.to_bits()).collect();
    assert_eq!(pinned_scores, initial_scores);

    // Late Vectors still influence semantic ranks at the fixed record time.
    let target = target();
    db.vector(&target, VectorSubjectId::Memory(common_a), &[1.0, 0.0]);
    db.vector(&target, VectorSubjectId::Memory(common_b), &[0.0, 1.0]);
    let with_vec = run_with(
        &db,
        &SearchInput {
            known_at: Some(clamped),
            ..request_base.clone()
        },
        &fixed(target),
    );
    assert_eq!(records(&with_vec)[0], SearchRef::Memory(common_a));

    // Forgetting permanently removes the record even at the historical `clamped`.
    assert_eq!(
        db.forget(scope, &[rare_m], &Cancel::new()).unwrap(),
        [rare_m]
    );
    let after_forget = run(
        &db,
        &SearchInput {
            known_at: Some(clamped),
            ..request_base
        },
    );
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
fn correction_propagation_follows_forward_chains_cycles_filters_and_preserves_relation() {
    let db = TestDb::new();
    // Query plan for correction_targets_sql avoids table scans.
    db.read(&Cancel::new(), |reader| {
        let sql = super::relations::correction_targets_sql();
        let mut stmt = reader.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let details: Vec<String> = stmt
            .query_map(
                named_params! {
                    ":row": 1_i64,
                    ":known_at": i64::MAX,
                    ":corrects": ClaimDecision::Corrects.as_str(),
                    ":withdraws": ClaimDecision::Withdraws.as_str(),
                },
                |row| row.get(3),
            )?
            .collect::<rusqlite::Result<_>>()?;
        assert!(!details.is_empty());
        assert!(
            details.iter().all(|d| !d.starts_with("SCAN ")),
            "{details:?}"
        );
        assert!(
            details
                .iter()
                .any(|d| d.contains("claim_judgment_by_candidate")),
            "{details:?}"
        );
        Ok(())
    })
    .unwrap();

    let scope = db.global_scope();
    let m_a = db.memory_with(&TestMemory {
        occurred_at: Some(100),
        ..TestMemory::new(scope, "ev a")
    });
    let m_b = db.memory_with(&TestMemory {
        occurred_at: Some(200),
        ..TestMemory::new(scope, "ev b")
    });
    let m_c = db.memory_with(&TestMemory {
        occurred_at: Some(300),
        ..TestMemory::new(scope, "ev c")
    });
    let c_a = db.claim_with(&TestClaim {
        position: Some(Position::Asserted),
        ..TestClaim::new(scope, "anchorleaf initial", &[m_a])
    });
    let c_b = db.claim_with(&TestClaim {
        position: Some(Position::Asserted),
        ..TestClaim::new(scope, "middle replacement", &[m_b])
    });
    let c_c = db.claim_with(&TestClaim {
        position: Some(Position::Approved),
        ..TestClaim::new(scope, "final verified", &[m_c])
    });
    db.claim_judgment(c_b, c_a, ClaimDecision::Corrects);
    db.claim_judgment(c_c, c_b, ClaimDecision::Corrects);

    // Multi-hop chain A <- B <- C reaches C with include_changed_claims = false.
    let mut req = input(scope, "anchorleaf");
    req.scope.include_changed_claims = false;
    let out = run(&db, &req);
    assert_eq!(out.candidates, 1);
    assert_eq!(records(&out), [SearchRef::Claim(c_c)]);

    // Propagated Claim filtered out by period or condition reduces `candidates` to 0.
    let mut filtered = req.clone();
    filtered.period = Some(Period {
        from: Some(0),
        to: Some(250),
    });
    assert_eq!(run(&db, &filtered).candidates, 0);
    let mut pos_filtered = req.clone();
    pos_filtered.conditions.position = Some(Position::Proposed);
    pos_filtered.conditions.include_unknown = false;
    assert_eq!(run(&db, &pos_filtered).candidates, 0);

    // Reverse direction does not propagate from C back to B or A.
    let mut rev_req = input(scope, "final");
    rev_req.scope.include_changed_claims = true;
    assert_eq!(records(&run(&db, &rev_req)), [SearchRef::Claim(c_c)]);

    // Topic Relation channel stays independent and a Claim reachable via both gets both channels.
    let topic_other = db.claim(scope, "topic sibling", &[m_a]);
    let _topic = db.topic(scope, "anchorleaf topic", &[topic_other, c_c]);
    let both_out = explain(&db, &req);
    assert_eq!(record(&both_out.hits[0].hit), SearchRef::Claim(c_c));
    assert!(
        both_out.hits[0]
            .channels
            .iter()
            .any(|c| c.channel == ExplainChannel::Relation)
    );
    assert!(
        both_out.hits[0]
            .channels
            .iter()
            .any(|c| c.channel == ExplainChannel::Correction)
    );
    let sibling_hit = both_out
        .hits
        .iter()
        .find(|h| record(&h.hit) == SearchRef::Claim(topic_other))
        .expect("topic sibling returned");
    let sibling_rel = sibling_hit
        .channels
        .iter()
        .find(|c| c.channel == ExplainChannel::Relation)
        .expect("sibling Relation channel");
    let c_rel = both_out.hits[0]
        .channels
        .iter()
        .find(|c| c.channel == ExplainChannel::Relation)
        .expect("c_c Relation channel");
    assert_eq!(sibling_rel.rank, 1);
    assert_eq!(c_rel.rank, 1);

    // Cycle A <-> B terminates cleanly.
    let cyc_db = TestDb::new();
    let cyc_scope = cyc_db.global_scope();
    let cyc_a = cyc_db.claim(
        cyc_scope,
        "cyclenode one",
        &[cyc_db.memory(cyc_scope, "e1")],
    );
    let cyc_b = cyc_db.claim(cyc_scope, "other node", &[cyc_db.memory(cyc_scope, "e2")]);
    cyc_db.claim_judgment(cyc_b, cyc_a, ClaimDecision::Corrects);
    cyc_db.claim_judgment(cyc_a, cyc_b, ClaimDecision::Corrects);
    let mut cyc_req = input(cyc_scope, "cyclenode");
    cyc_req.scope.include_changed_claims = true;
    assert_eq!(run(&cyc_db, &cyc_req).candidates, 2);
    cyc_req.scope.include_changed_claims = false;
    assert_eq!(run(&cyc_db, &cyc_req).candidates, 0);
}

#[test]
fn full_match_follows_an_open_chain_even_after_two_partial_entries() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let evidence = [db.memory(scope, "evidence")];
    let exact = db.claim(scope, "retention policy", &evidence);
    let middle = db.claim(scope, "intermediate", &evidence);
    let latest = db.claim(scope, "replacement", &evidence);
    let direct = db.claim(scope, "other retention policy", &evidence);
    db.claim_judgment(middle, exact, ClaimDecision::Corrects);
    db.claim_judgment(latest, middle, ClaimDecision::Corrects);
    // Both partial entries outrank the lexical-only root in entry RRF and
    // expand the shared intermediate before the full match reaches it.
    let target = target();
    for text in ["retention archive", "policy revision"] {
        let partial = db.claim(scope, text, &evidence);
        db.vector(&target, VectorSubjectId::Claim(partial), &[1.0, 0.0]);
        db.claim_judgment(middle, partial, ClaimDecision::Corrects);
    }
    let verify = |claim| {
        db.claim_time(claim, TimeAxis::ValidFrom, &TimeBound::Unbounded);
        db.claim_time(claim, TimeAxis::ValidTo, &TimeBound::Unbounded);
    };
    verify(direct);
    let mut req = input(scope, "retention policy");
    req.scope.include_changed_claims = false;
    req.conditions.validity = Some(SearchValidity::At(0));
    req.conditions.include_unknown = true;
    let embedder = fixed(target);
    let priorities = || {
        db.search_explain(
            &req,
            Some(&embedder),
            SearchEvalOptions::default(),
            &Cancel::new(),
        )
        .unwrap()
        .hits
        .into_iter()
        .map(|h| (record(&h.hit), h.correction_priority))
        .collect::<std::collections::HashMap<_, _>>()
    };
    // An unverified correction cannot change the order of verified results.
    assert_eq!(
        priorities()[&SearchRef::Claim(direct)],
        CorrectionPriority::Ordinary
    );
    verify(latest);
    let open = priorities();
    assert_eq!(open[&SearchRef::Claim(direct)], CorrectionPriority::Direct);
    assert_eq!(
        open[&SearchRef::Claim(latest)],
        CorrectionPriority::Predecessor
    );
    db.close_claim_judgment(middle, exact);
    let closed = priorities();
    assert_eq!(
        closed[&SearchRef::Claim(latest)],
        CorrectionPriority::Ordinary
    );
    assert_eq!(
        closed[&SearchRef::Claim(direct)],
        CorrectionPriority::Ordinary
    );
}

#[test]
fn a_successor_matching_every_term_keeps_the_correction_priority() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let evidence = [db.memory(scope, "evidence")];
    let old = db.claim(scope, "retention policy thirty", &evidence);
    let successor = db.claim(scope, "retention policy ninety", &evidence);
    db.claim_judgment(successor, old, ClaimDecision::Corrects);
    // Plain RRF puts this partial match first: lexical 2nd, semantic 1st and
    // relation 1st outweigh the successor's lexical 1st and correction 1st.
    let partial = db.claim(scope, "retention archive", &evidence);
    let target = target();
    db.vector(&target, VectorSubjectId::Claim(partial), &[1.0, 0.0]);
    let _ = db.topic(scope, "retention", &[partial]);
    for claim in [successor, partial] {
        db.claim_time(claim, TimeAxis::ValidFrom, &TimeBound::Unbounded);
        db.claim_time(claim, TimeAxis::ValidTo, &TimeBound::Unbounded);
    }

    let mut req = input(scope, "retention policy");
    req.scope.kinds = vec![RecordKind::Claim];
    req.scope.include_changed_claims = false;
    req.conditions.validity = Some(SearchValidity::At(0));
    let embedder = fixed(target);
    let hits = db
        .search_explain(
            &req,
            Some(&embedder),
            SearchEvalOptions::default(),
            &Cancel::new(),
        )
        .unwrap()
        .hits;
    let ranked: Vec<_> = hits
        .iter()
        .map(|h| (record(&h.hit), h.correction_priority))
        .collect();
    // Matching every term must not rank the successor below where a
    // successor without any match (a `Predecessor`) would be placed.
    assert_eq!(
        ranked,
        [
            (SearchRef::Claim(successor), CorrectionPriority::Direct),
            (SearchRef::Claim(partial), CorrectionPriority::Ordinary),
        ]
    );
    assert!(hits[1].fused > hits[0].fused);
}

#[test]
fn correction_ranks_use_the_best_other_entry_in_a_cycle() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let evidence = [db.memory(scope, "evidence")];
    let a = db.claim(scope, "cycle anchor", &evidence);
    let b = db.claim(scope, "cycle", &evidence);
    let c = db.claim(scope, "replacement", &evidence);
    db.claim_judgment(b, a, ClaimDecision::Corrects);
    db.claim_judgment(c, b, ClaimDecision::Corrects);
    db.claim_judgment(a, c, ClaimDecision::Corrects);

    let correction_ranks = |query| {
        explain(&db, &input(scope, query))
            .hits
            .into_iter()
            .filter_map(|hit| {
                let channel = hit
                    .channels
                    .iter()
                    .find(|channel| channel.channel == ExplainChannel::Correction)?;
                Some((record(&hit.hit), channel.rank))
            })
            .collect::<std::collections::HashMap<_, _>>()
    };
    let from_a = correction_ranks("anchor");
    assert_eq!(from_a.get(&SearchRef::Claim(a)), None);
    let from_both = correction_ranks("cycle anchor");
    assert_eq!(from_both.get(&SearchRef::Claim(a)), Some(&2));
    assert_eq!(from_both.get(&SearchRef::Claim(b)), Some(&1));
    assert_eq!(from_both.get(&SearchRef::Claim(c)), Some(&1));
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
    let c_fix = db.claim(scope, "fresh correction", &[m_new]);
    db.claim_judgment(c_fix, c_old, ClaimDecision::Corrects);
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
    assert!(all_hits.contains(&SearchRef::Claim(c_fix)));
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
            Some((1, Some(50.0)))
        );
        assert_eq!(
            channel_rank(&out.hits[1], ExplainChannel::Recency),
            Some((2, Some(150.0)))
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
        // while weight 1.0 Overlap keeps c_older_vf (Ovl#1) ahead of narrower Claims (Rec weighted 0.5).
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
            Some((1, Some(0.0)))
        );
        assert_eq!(
            channel_rank(
                by_id[&SearchRef::Claim(c_newer_vf)],
                ExplainChannel::Recency
            ),
            Some((2, Some(100.0)))
        );
        assert_eq!(
            channel_rank(
                by_id[&SearchRef::Claim(c_older_vf)],
                ExplainChannel::Recency
            ),
            Some((3, Some(200.0)))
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
            Some((1, Some(0.0)))
        );
        assert_eq!(
            channel_rank(&out.hits[1], ExplainChannel::Recency),
            Some((1, Some(0.0)))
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
            Some((1, Some(0.0)))
        );
        assert_eq!(
            channel_rank(c_1000_hit, ExplainChannel::Recency),
            Some((2, Some(1.0)))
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
        }); // |199 - 200| = 1 -> ties c_at_end_200 at rank 2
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
        assert_eq!(
            proximity(by_id[&SearchRef::Memory(m_at_199)]),
            Some((2, Some(1.0), None))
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
            Some((2, Some(u128::from(i64::MIN.abs_diff(50)) as f64), None))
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
                db.delete_scope(global, cancel),
                Err(Error::GlobalScopeUndeletable)
            ));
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
