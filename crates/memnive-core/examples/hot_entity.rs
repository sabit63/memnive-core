//! Times the Entity stage when one name appears in every conversation.
//!
//! ```text
//! cargo run --release --offline -p memnive-core --example hot_entity --features testing -- 1000 steady
//! cargo run --release --offline -p memnive-core --example hot_entity --features testing -- 1000 bulk
//! ```
//!
//! `steady` judges each Entity right after its conversation is published.
//! `bulk` publishes every conversation first and judges afterwards. Every
//! response joins the existing profile, as a model would for the same subject.

use memnive_core::testing::TestDb;
use memnive_core::{
    Cancel, ChunkVector, CompleteLlmOutcome, EntityId, InputId, KnowledgeRef, LeaseLlmRequests,
    LlmWorkQuery, RecordKind, ScopeId, SearchInput, SearchScope, SubjectVectors, TargetId,
    VectorSubject, VectorTarget,
};
use std::time::{Duration, Instant};

const NAME: &str = "ユーザー";
const EXISTING: &str = r#"{"profileId":"p1","name":null}"#;
const INPUT_LIMIT: u32 = 256 * 1024;

#[derive(Default)]
struct Totals {
    list: Duration,
    prepare: Duration,
    save: Duration,
    publish: Duration,
    vectors: Duration,
    readiness_fixture: Duration,
    calls: usize,
    input_bytes: usize,
    largest_input: usize,
    slowest_list: Duration,
    slowest_prepare: Duration,
    slowest_save: Duration,
}

fn timed<T>(run: impl FnOnce() -> T) -> (T, Duration) {
    let start = Instant::now();
    let value = run();
    (value, start.elapsed())
}

fn ms(time: Duration) -> f64 {
    time.as_secs_f64() * 1_000.0
}

fn publish(db: &TestDb, scope: ScopeId, index: usize, totals: &mut Totals) -> (InputId, EntityId) {
    // Three Claims of about 229 bytes and a description of about 177 bytes,
    // the sizes of the earlier measurement.
    let memory = db.memory(scope, &format!("conversation {index} about the user"));
    let claims = (0..3)
        .map(|part| {
            let text = format!(
                "{NAME}は会話{index}の{part}番目の話題について、作業の進め方と確認の手順を具体的に説明し、次回までに担当者へ結果を共有すると述べた。記録番号は{index:05}-{part}である。"
            );
            (db.claim(scope, &text, &[memory]), true)
        })
        .collect::<Vec<_>>();
    let description = format!(
        "この記録の利用者本人。会話{index}で、作業の進め方と確認の手順を説明した人物である。"
    );
    let (entity, time) = timed(|| db.entity(scope, NAME, Some(&description), &claims));
    totals.publish += time;
    (memory, entity)
}

fn save_vectors(db: &TestDb, scope: ScopeId, target: &VectorTarget, totals: &mut Totals) {
    let cancel = Cancel::new();
    for field in [VectorSubject::EntityName, VectorSubject::EntityDescription] {
        loop {
            let missing = db
                .missing_vector_chunks(target, field, &[scope], 100, &cancel)
                .expect("list the missing Vectors");
            if missing.is_empty() {
                break;
            }
            let vectors = missing
                .into_iter()
                .enumerate()
                .map(|(offset, subject)| SubjectVectors {
                    subject: subject.subject,
                    vectors: subject
                        .chunks
                        .iter()
                        .map(|chunk| ChunkVector {
                            index: chunk.index,
                            // Nearly identical Vectors: the same name and a similar description.
                            vector: vec![1.0, 0.001 * (offset % 7) as f32, 0.0, 0.0],
                        })
                        .collect(),
                })
                .collect::<Vec<_>>();
            let (_, time) = timed(|| {
                db.save_vectors(target, &vectors, &cancel)
                    .expect("save the Vectors")
            });
            totals.vectors += time;
        }
    }
}

/// Judges pending Entities until none is listed. Returns how many it judged.
fn judge(db: &TestDb, scope: ScopeId, target: &VectorTarget, totals: &mut Totals) -> usize {
    let cancel = Cancel::new();
    let query = LlmWorkQuery::Entity(*target);
    let mut judged = 0;
    loop {
        let (listed, time) = timed(|| {
            db.llm_work_status(query, &[scope], &cancel)
                .expect("list the work")
        });
        totals.list += time;
        totals.slowest_list = totals.slowest_list.max(time);
        assert!(listed.waiting_for_vectors.is_empty(), "the Scope is ready");
        if listed.pending_unleased == 0 {
            return judged;
        }
        let (leased, time) = timed(|| {
            db.lease_llm_requests(
                &LeaseLlmRequests {
                    query,
                    scope_ids: &[scope],
                    batch: false,
                    limit: 10,
                    ttl_ms: 60000,
                    input_limit_bytes: INPUT_LIMIT,
                    generator_id: memnive_core::GeneratorId::from_bytes([0; 32]),
                    plan_ready_before: None,
                    contents_kind: Default::default(),
                },
                &cancel,
            )
            .unwrap()
        });
        totals.prepare += time;
        totals.slowest_prepare = totals.slowest_prepare.max(time);
        for prepared in leased.requests {
            let input = prepared.request.expect("the input fits").input;
            totals.calls += 1;
            totals.input_bytes += input.len();
            totals.largest_input = totals.largest_input.max(input.len());
            let (outcome, time) = timed(|| {
                db.complete_llm_request(
                    prepared.request_id,
                    EXISTING,
                    memnive_core::GeneratorId::from_bytes([0; 32]),
                    Some(1),
                    &cancel,
                )
                .expect("save the response")
            });
            totals.save += time;
            totals.slowest_save = totals.slowest_save.max(time);
            assert_eq!(outcome, CompleteLlmOutcome::Published);
            judged += 1;
        }
    }
}

fn main() {
    let mut arguments = std::env::args().skip(1);
    let count: usize = arguments
        .next()
        .and_then(|value| value.parse().ok())
        .expect("the number of conversations");
    let mode = arguments.next().unwrap_or_else(|| "steady".into());
    let with_vectors = arguments.next().as_deref() == Some("vectors");

    let db = TestDb::new();
    let scope = db.scope("bench");
    let cancel = Cancel::new();
    let target = VectorTarget {
        id: TargetId::from_bytes([7; 32]),
        dimensions: 4,
        max_chars: 2_000,
    };
    let mut totals = Totals::default();
    let mut published = Vec::with_capacity(count);
    let mut judged = 0;

    let (_, whole) = timed(|| match mode.as_str() {
        "steady" => {
            for index in 0..count {
                published.push(publish(&db, scope, index, &mut totals));
                if with_vectors {
                    save_vectors(&db, scope, &target, &mut totals);
                }
                let (_, time) = timed(|| db.mark_judgment_vectors_failed(&target, scope));
                totals.readiness_fixture += time;
                judged += judge(&db, scope, &target, &mut totals);
            }
        }
        "bulk" => {
            for index in 0..count {
                published.push(publish(&db, scope, index, &mut totals));
            }
            if with_vectors {
                save_vectors(&db, scope, &target, &mut totals);
            }
            let (_, time) = timed(|| db.mark_judgment_vectors_failed(&target, scope));
            totals.readiness_fixture += time;
            judged += judge(&db, scope, &target, &mut totals);
        }
        other => panic!("unknown mode {other}"),
    });

    println!("conversations: {count}, mode: {mode}, Vectors: {with_vectors}");
    println!("judged: {judged}, calls: {}", totals.calls);
    println!(
        "input: total {:.1} MiB, average {:.1} KiB, largest {:.1} KiB",
        totals.input_bytes as f64 / 1_048_576.0,
        totals.input_bytes as f64 / 1_024.0 / totals.calls.max(1) as f64,
        totals.largest_input as f64 / 1_024.0
    );
    println!("whole run:                {:>10.1} ms", ms(whole));
    println!("  publish (Entity):       {:>10.1} ms", ms(totals.publish));
    println!("  save_vectors:           {:>10.1} ms", ms(totals.vectors));
    println!(
        "  fixture: mark missing judgment Vectors: {:>10.1} ms",
        ms(totals.readiness_fixture)
    );
    println!(
        "  llm_work_status:          {:>10.1} ms   slowest {:.3} ms",
        ms(totals.list),
        ms(totals.slowest_list)
    );
    println!(
        "  lease_llm_requests:      {:>10.1} ms   slowest {:.3} ms",
        ms(totals.prepare),
        ms(totals.slowest_prepare)
    );
    println!(
        "  complete_llm_request:      {:>10.1} ms   slowest {:.3} ms",
        ms(totals.save),
        ms(totals.slowest_save)
    );

    // Reads and deletion on the finished profile.
    let (_, last) = *published.last().expect("at least one conversation");
    let (view, time) = timed(|| {
        db.get_knowledge(scope, KnowledgeRef::Entity(last), i64::MAX, &cancel)
            .expect("read the Entity")
    });
    if let Some(memnive_core::Knowledge::Entity(entity)) = view {
        println!(
            "get_knowledge (Entity):   {:>10.3} ms   members {}",
            ms(time),
            entity.profile.members.len()
        );
    }
    for (label, kinds) in [
        ("search name, Entities", vec![RecordKind::Entity]),
        ("search name, Claims", vec![RecordKind::Claim]),
    ] {
        let input = SearchInput {
            scope_ids: vec![scope],
            query: NAME.into(),
            scope: SearchScope {
                kinds,
                ..SearchScope::default()
            },
            limit: Some(10),
            ..SearchInput::default()
        };
        let (output, time) = timed(|| db.search(&input, &cancel).expect("search"));
        println!(
            "{label:<25} {:>10.3} ms   hits {}",
            ms(time),
            output.hits.len()
        );
    }
    let (first_memory, _) = published[0];
    let (_, time) = timed(|| db.forget(scope, &[first_memory], &cancel).expect("forget"));
    println!("forget the creator:       {:>10.3} ms", ms(time));
    let (middle_memory, _) = published[count / 2];
    let (_, time) = timed(|| db.forget(scope, &[middle_memory], &cancel).expect("forget"));
    println!("forget a member:          {:>10.3} ms", ms(time));
}
