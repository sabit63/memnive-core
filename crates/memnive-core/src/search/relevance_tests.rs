use crate::testing::{TestDb, TestMemory};
use crate::{
    ApiError, Cancel, ConversationId, DEFAULT_SIMILARITY, Embedder, Error, InputId, LexicalFilter,
    Period, RecordKind, ScopeId, SearchHit, SearchInput, SearchOutput, SearchRecord, SearchScope,
    TargetId, VectorSubjectId, VectorTarget,
};

const FILTER: LexicalFilter = LexicalFilter {
    min_coverage: 0.35,
    max_prevalence: 1.0 / 3.0,
};

fn input(scope: ScopeId, query: &str) -> SearchInput {
    SearchInput {
        scope_ids: vec![scope],
        query: query.into(),
        scope: SearchScope {
            kinds: vec![RecordKind::Memory],
            ..SearchScope::default()
        },
        ..SearchInput::default()
    }
}

fn relevant(db: &TestDb, request: &SearchInput, filter: LexicalFilter) -> SearchOutput {
    db.search_relevant_memories(request, filter, None, &Cancel::new())
        .unwrap()
}

fn id(hit: &SearchHit) -> InputId {
    let SearchRecord::Memory { attributes, .. } = &hit.record else {
        panic!("expected a Memory");
    };
    attributes.input_id
}

#[test]
fn rejects_invalid_thresholds_and_non_memory_searches() {
    let db = TestDb::new();
    let mut request = input(db.global_scope(), "Beacon");
    let invalid = |request: &SearchInput, filter, field| {
        let result = db.search_relevant_memories(request, filter, None, &Cancel::new());
        assert!(matches!(result, Err(Error::Invalid(error)) if error.field == field));
    };
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.01, 1.01] {
        invalid(
            &request,
            LexicalFilter {
                min_coverage: value,
                ..FILTER
            },
            "min_coverage",
        );
        invalid(
            &request,
            LexicalFilter {
                max_prevalence: value,
                ..FILTER
            },
            "max_prevalence",
        );
    }
    for kinds in [
        vec![],
        vec![RecordKind::Claim],
        vec![RecordKind::Memory, RecordKind::Claim],
        vec![RecordKind::Topic],
        vec![RecordKind::Entity],
    ] {
        request.scope.kinds = kinds;
        invalid(&request, FILTER, "kinds");
    }
}

#[test]
fn a_lone_memory_passes_even_at_zero_prevalence() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let beacon = db.memory(scope, "Beacon. Beacon again.");
    let filter = LexicalFilter {
        min_coverage: 1.0,
        max_prevalence: 0.0,
    };
    let output = relevant(&db, &input(scope, "Beacon"), filter);
    assert_eq!(output.candidates, 1);
    assert_eq!(id(&output.hits[0]), beacon);
}

#[test]
fn selective_coverage_counts_all_query_terms_and_stays_independent_of_idf() {
    for df in [1, 2] {
        let db = TestDb::new();
        let scope = db.global_scope();
        for i in 0..10 {
            let _ = db.memory(scope, if i < df { "Beacon" } else { "unrelated" });
        }
        let long = input(scope, "Beacon project status update meeting agenda today");
        assert_eq!(
            db.search(&long, None, &Cancel::new()).unwrap().candidates,
            df
        );
        assert_eq!(relevant(&db, &long, FILTER).candidates, 0);

        let single = input(scope, "Beacon");
        let original = db.search(&single, None, &Cancel::new()).unwrap();
        assert_eq!(original.candidates, df);
        assert_eq!(relevant(&db, &single, FILTER), original);

        let request = input(scope, "Beaconについて相談");
        let original = db.search(&request, None, &Cancel::new()).unwrap();
        assert_eq!(original.candidates, df);
        assert_eq!(relevant(&db, &request, FILTER), original);
        let filter = LexicalFilter {
            min_coverage: 0.5,
            ..FILTER
        };
        assert_eq!(relevant(&db, &request, filter).candidates, df);
        let stricter = LexicalFilter {
            min_coverage: 1.0,
            ..FILTER
        };
        assert_eq!(relevant(&db, &request, stricter).candidates, 0);
    }
}

#[test]
fn frequent_single_terms_are_rejected_and_rare_topics_survive() {
    let db = TestDb::new();
    let scope = db.global_scope();
    for i in 0..100 {
        let body = match i {
            0..2 => "common Beacon",
            2..12 => "common lunar module",
            12..40 => "common",
            _ => "unrelated",
        };
        let _ = db.memory(scope, body);
    }
    let common = input(scope, "common");
    assert_eq!(
        db.search(&common, None, &Cancel::new()).unwrap().candidates,
        40
    );
    for (query, count) in [
        ("common", 0),
        ("Beacon", 2),
        ("lunar", 10),
        ("lunar module", 10),
        ("common Beacon", 2),
    ] {
        assert_eq!(
            relevant(&db, &input(scope, query), FILTER).candidates,
            count,
            "{query}"
        );
    }
}

#[test]
fn prevalence_exempts_populations_up_to_ten() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let request = input(scope, "Beacon");
    for count in 1..=15 {
        let _ = db.memory(scope, "Beacon");
        if count <= 10 {
            assert_eq!(relevant(&db, &request, FILTER).hits.len(), count);
        } else if count == 11 {
            assert_eq!(relevant(&db, &request, FILTER).candidates, 0);
        }
    }
    for _ in 0..15 {
        let _ = db.memory(scope, "unrelated");
    }
    assert_eq!(
        db.search(&request, None, &Cancel::new())
            .unwrap()
            .candidates,
        15
    );
    assert_eq!(relevant(&db, &request, FILTER).candidates, 0);
}

#[test]
fn prevalence_counts_the_scope_at_known_at_before_period_filtering() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let other = db.scope("elsewhere");
    let save = |scope, at, body| {
        db.memory_with(&TestMemory {
            occurred_at: Some(at),
            ..TestMemory::new(scope, body)
        })
    };
    let _ = save(scope, 10, "Beacon. Beacon again.");
    for _ in 0..5 {
        let _ = save(scope, 10, "Beacon");
    }
    for _ in 0..10 {
        let _ = save(scope, 10, "unrelated");
    }
    let _ = save(other, 10, "elsewhere");
    let _ = save(scope, 20, "Beacon. Beacon.");
    // Leave only the index entry matching outside the candidate period.
    db.write(&Cancel::new(), |w| {
        w.execute(
            "UPDATE memory_input SET body='outside' WHERE occurred_at=20",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let mut request = input(scope, "Beacon");
    request.known_at = Some(db.last_write_at());
    request.period = Some(Period {
        from: Some(10),
        to: Some(20),
    });
    let _ = save(scope, 10, "later");
    // Seven of seventeen documents give 6/16, including the out-of-period Memory.
    let exact = LexicalFilter {
        max_prevalence: 6.0 / 16.0,
        ..FILTER
    };
    assert_eq!(relevant(&db, &request, exact).candidates, 6);
    let stricter = LexicalFilter {
        max_prevalence: 5.0 / 16.0,
        ..FILTER
    };
    assert_eq!(relevant(&db, &request, stricter).candidates, 0);
}

#[test]
fn coverage_is_the_best_single_passage_even_when_idf_prefers_another() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let together = db.memory(scope, "red green blue. Beacon lunar.");
    let _ = db.memory(scope, "red green blue. Beacon. lunar.");
    let _ = db.memory(scope, "red green blue. Beacon. lunar.");
    let _ = db.memory(scope, "red green blue. Beacon. lunar.");
    let _ = db.memory(scope, "red green blue");
    let _ = db.memory(scope, "red green blue");
    for _ in 0..5 {
        let _ = db.memory(scope, "red green blue");
    }
    let request = input(scope, "red green blue Beacon lunar");
    let original = db.search(&request, None, &Cancel::new()).unwrap();
    let expected = original
        .hits
        .iter()
        .find(|hit| id(hit) == together)
        .unwrap();
    let filtered = relevant(
        &db,
        &request,
        LexicalFilter {
            max_prevalence: 0.5,
            ..FILTER
        },
    );
    assert_eq!(filtered.hits, std::slice::from_ref(expected));
}

struct FixedEmbedder;

impl Embedder for FixedEmbedder {
    fn target(&self) -> VectorTarget {
        VectorTarget {
            id: TargetId::from_bytes([1; 32]),
            dimensions: 2,
            max_chars: 128,
        }
    }

    fn embed(&self, texts: &[&str], _: &Cancel) -> Result<Vec<Vec<f32>>, ApiError> {
        Ok(vec![vec![1.0, 0.0]; texts.len()])
    }
}

#[test]
fn only_direct_similarity_at_or_above_the_threshold_rescues_weak_coverage() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let save = |body, vector: [f32; 2]| {
        let memory = db.memory(scope, body);
        db.vector(
            &FixedEmbedder.target(),
            VectorSubjectId::Memory(memory),
            &vector,
        );
        memory
    };
    let low = save("Beacon low. project. status.", [0.0, 1.0]);
    let high = save("Beacon high", [3.0, 4.0]);
    let semantic = save("different wording", [1.0, 0.0]);
    let mut request = input(scope, "Beacon project status");
    let cancel = Cancel::new();
    let original = db.search(&request, Some(&FixedEmbedder), &cancel).unwrap();
    assert_eq!(original.candidates, 3);
    let low_hit = original.hits.iter().find(|hit| id(hit) == low).unwrap();
    assert_eq!(low_hit.similarity, Some(0.5));
    assert!(low_hit.lexical > 0.0);
    assert!(relevant(&db, &request, FILTER).hits.is_empty());

    let search = |request: &SearchInput| {
        db.search_relevant_memories(request, FILTER, Some(&FixedEmbedder), &cancel)
            .unwrap()
    };
    assert_eq!(DEFAULT_SIMILARITY, 0.78);
    for threshold in [None, Some(0.8)] {
        request.min_similarity = threshold;
        let output = search(&request);
        assert_eq!(output.candidates, 2);
        assert!(
            output
                .hits
                .iter()
                .any(|hit| id(hit) == high && hit.lexical > 0.0)
        );
        assert!(
            output
                .hits
                .iter()
                .any(|hit| id(hit) == semantic && hit.lexical == 0.0)
        );
    }
    request.min_similarity = Some(0.81);
    let output = search(&request);
    assert_eq!(output.candidates, 1);
    assert_eq!(id(&output.hits[0]), semantic);
}

#[test]
fn filters_after_ranking_and_before_count_and_limit() {
    let db = TestDb::new();
    let scope = db.global_scope();
    for _ in 0..2 {
        let _ = db.memory(scope, &format!("Beacon {}", "background ".repeat(100)));
    }
    for _ in 0..6 {
        let _ = db.memory(scope, "common common common");
    }
    for _ in 0..3 {
        let _ = db.memory(scope, "unrelated");
    }
    let mut request = input(scope, "common Beacon");
    let original = db.search(&request, None, &Cancel::new()).unwrap();
    let filtered = relevant(&db, &request, FILTER);
    assert_eq!(filtered.hits, original.hits[6..]);
    request.limit = Some(1);
    let limited = relevant(&db, &request, FILTER);
    assert_eq!(limited.candidates, 2);
    assert_eq!(limited.hits, filtered.hits[..1]);
}

#[test]
fn propagation_alone_only_passes_at_zero_coverage() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let conversation_id = Some(ConversationId::random());
    let save = |body| {
        db.memory_with(&TestMemory {
            conversation_id,
            ..TestMemory::new(scope, body)
        })
    };
    let source = save("Beacon");
    let _ = save("response");
    let request = input(scope, "Beacon");
    let original = db.search(&request, None, &Cancel::new()).unwrap();
    assert_eq!(original.candidates, 2);
    let output = relevant(&db, &request, FILTER);
    assert_eq!(output.candidates, 1);
    assert_eq!(id(&output.hits[0]), source);
    let permissive = LexicalFilter {
        min_coverage: 0.0,
        max_prevalence: 1.0,
    };
    assert_eq!(relevant(&db, &request, permissive), original);
}

#[test]
fn conversation_environment_and_representation_only_restrict_candidates() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let conversation_id = ConversationId::random();
    let environment_id = db.environment("selected");
    let candidate = db.memory_with(&TestMemory {
        conversation_id: Some(conversation_id),
        environment_id,
        ..TestMemory::new(scope, "common Beacon")
    });
    for _ in 0..4 {
        let other = db.memory(scope, "common");
        let _ = db.claim(scope, "represented", &[other]);
    }
    for _ in 0..6 {
        let _ = db.memory(scope, "unrelated");
    }
    // Even df=5 exceeds the threshold at N=11, including represented Memories.
    let mut request = input(scope, "common");
    request.conversations = Some(vec![crate::ScopedConversation {
        scope_id: scope,
        conversation_id,
    }]);
    assert_eq!(relevant(&db, &request, FILTER).candidates, 0);
    request.conversations = None;
    request.environment_ids = Some(vec![environment_id]);
    let _ = db.claim(scope, "candidate", &[candidate]);
    request.query = "Beacon".into();
    assert_eq!(relevant(&db, &request, FILTER).candidates, 0);
    request.scope.include_represented = true;
    assert_eq!(relevant(&db, &request, FILTER).candidates, 1);
    request.query = "common".into();
    assert_eq!(relevant(&db, &request, FILTER).candidates, 0);
    request.query = "common Beacon unseen".into();
    let third = LexicalFilter {
        min_coverage: 1.0 / 3.0,
        ..FILTER
    };
    let output = relevant(&db, &request, third);
    assert_eq!(output.candidates, 1);
    assert_eq!(id(&output.hits[0]), candidate);
    let stricter = LexicalFilter {
        min_coverage: 0.34,
        ..FILTER
    };
    assert_eq!(relevant(&db, &request, stricter).candidates, 0);
}

#[test]
fn failed_embedding_keeps_lexical_matches_and_unseen_queries_return_nothing() {
    struct Failing;
    impl Embedder for Failing {
        fn target(&self) -> VectorTarget {
            FixedEmbedder.target()
        }
        fn embed(&self, _: &[&str], _: &Cancel) -> Result<Vec<Vec<f32>>, ApiError> {
            Err(crate::ApiErrorKind::Timeout.into())
        }
    }
    let db = TestDb::new();
    let scope = db.global_scope();
    let beacon = db.memory(scope, "Beacon");
    db.vector(
        &Failing.target(),
        VectorSubjectId::Memory(beacon),
        &[1.0, 0.0],
    );
    for (query, count) in [
        ("Beacon", 1),
        ("Beacon project status", 0),
        ("project status", 0),
    ] {
        let out = db
            .search_relevant_memories(&input(scope, query), FILTER, Some(&Failing), &Cancel::new())
            .unwrap();
        assert_eq!(
            out.semantic,
            crate::SemanticSearch::Failed(crate::ApiErrorKind::Timeout.into())
        );
        assert_eq!(out.candidates, count);
    }
}
