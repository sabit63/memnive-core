//! Reads, writes, deletions and a backup at the same time, through the
//! public API, on a real file.

mod common;

use common::FixedEmbedder;
use memnive_core::{
    Cancel, Core, FindInput, InputId, SaveInput, ScopeId, ScopeKind, SearchInput, TargetId,
    VectorPolicy, VectorStep, VectorStepOutcome, VectorTarget,
};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// A word that appears in every body and nowhere else in the database.
const MARKER: &str = "quillwort";

fn directory(name: &str) -> PathBuf {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "{name}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn files_contain(directory: &Path, needle: &[u8]) -> bool {
    ["core.db", "core.db-wal"].iter().any(|name| {
        std::fs::read(directory.join(name))
            .unwrap_or_default()
            .windows(needle.len())
            .any(|window| window == needle)
    })
}

fn body(index: usize) -> String {
    format!("Entry {index} mentions the {MARKER} beside the tide pool, twice: {MARKER}.")
}

fn save(core: &Core, scope: ScopeId, index: usize) -> InputId {
    core.save(
        &SaveInput {
            environment_id: common::ENVIRONMENT,
            time_zone: None,
            scope_id: scope,
            speaker: None,
            body: body(index),
            occurred_at: Some(1_000 + index as i64),
            source_tag: None,
            conversation_id: None,
            dedupe_key: None,
        },
        &Cancel::new(),
    )
    .unwrap()
}

#[test]
fn operations_from_many_threads_leave_a_sound_database() {
    let directory = directory("concurrency");
    let core = Core::open(directory.join("core.db")).unwrap();
    common::register_environment(&core);
    let cancel = Cancel::new();
    let scope = core
        .create_scope(ScopeKind::Project, "harbor", &[], &[], &cancel)
        .unwrap();
    let target = VectorTarget {
        id: TargetId::from_bytes([9; 32]),
        dimensions: 2,
        max_chars: 1_000,
    };

    let saved = Mutex::new(Vec::<InputId>::new());
    let forgotten = Mutex::new(Vec::<InputId>::new());
    let done = AtomicBool::new(false);
    let reads = AtomicUsize::new(0);

    std::thread::scope(|threads| {
        // Saves, and forgets every third Memory a little later.
        threads.spawn(|| {
            // The other threads stop when this one ends, even by a panic.
            struct Finished<'a>(&'a AtomicBool);
            impl Drop for Finished<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            let _finished = Finished(&done);
            for index in 0..150 {
                let id = save(&core, scope, index);
                saved.lock().unwrap().push(id);
                if index % 3 == 2 {
                    let victim = saved.lock().unwrap()[index - 2];
                    assert_eq!(core.forget(scope, &[victim], &cancel).unwrap(), [victim]);
                    forgotten.lock().unwrap().push(victim);
                }
            }
        });

        // Embeds whatever is missing, the way a Worker would.
        threads.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                if let VectorStep::Ran(report) = core.run_vector_step(&[scope], &FixedEmbedder(target), &|_, _| true, &VectorPolicy::default(), &cancel).unwrap() {
                    assert!(matches!(report.outcome, VectorStepOutcome::Saved { marked, .. } if marked.is_empty()));
                }
            }
        });

        // Pages through `find` to the end, again and again.
        threads.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                let mut input = FindInput {
                    scope_ids: vec![scope],
                    words: Some(MARKER.to_owned()),
                    limit: Some(7),
                    ..FindInput::default()
                };
                let mut seen = std::collections::HashSet::new();
                loop {
                    let page = core.find(&input, &cancel).unwrap();
                    for hit in &page.hits {
                        assert!(hit.excerpt.text.contains(MARKER));
                        let memnive_core::FindRecord::Memory(attributes) = &hit.record else {
                            panic!("only Memories were asked for");
                        };
                        assert!(seen.insert(attributes.input_id), "a hit came twice");
                    }
                    reads.fetch_add(1, Ordering::SeqCst);
                    match page.next_cursor {
                        Some(cursor) => input.cursor = Some(cursor),
                        None => break,
                    }
                }
            }
        });

        // Searches and reads single Memories.
        threads.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                let output = core
                    .search(
                        &SearchInput {
                            scope_ids: vec![scope],
                            query: format!("{MARKER} tide"),
                            limit: Some(10),
                            ..SearchInput::default()
                        },
                        None,
                        &cancel,
                    )
                    .unwrap();
                assert!(output.hits.len() <= 10);
                let ids = saved.lock().unwrap().clone();
                for id in ids.iter().rev().take(5) {
                    if let Some(memory) = core.get(scope, *id, &cancel).unwrap() {
                        assert!(memory.body.contains(MARKER));
                    }
                }
                reads.fetch_add(1, Ordering::SeqCst);
            }
        });

        // One backup in the middle of it all.
        threads.spawn(|| {
            while saved.lock().unwrap().len() < 40 && !done.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            core.backup(directory.join("copy.db"), &cancel).unwrap();
        });
    });
    assert!(reads.load(Ordering::SeqCst) > 0);

    // Once everything is quiet, every forgotten Memory is gone for every reader.
    let forgotten = forgotten.into_inner().unwrap();
    let saved = saved.into_inner().unwrap();
    assert_eq!(forgotten.len(), 50);
    for id in &forgotten {
        assert!(core.get(scope, *id, &cancel).unwrap().is_none());
    }
    let page = core
        .find(
            &FindInput {
                scope_ids: vec![scope],
                words: Some(MARKER.to_owned()),
                limit: Some(100),
                ..FindInput::default()
            },
            &cancel,
        )
        .unwrap();
    assert_eq!(page.hits.len(), 100);
    assert!(page.next_cursor.is_none());

    // The copy opens on its own and holds a state from the middle.
    let copy = Core::open(directory.join("copy.db")).unwrap();
    let copied = copy
        .export_memories(scope, 100, None, &cancel)
        .unwrap()
        .memories;
    assert!(!copied.is_empty() && copied.len() <= 150);
    drop(copy);

    // Forgetting the rest leaves no body, index entry or WAL frame behind.
    let rest = saved
        .iter()
        .filter(|id| !forgotten.contains(id))
        .copied()
        .collect::<Vec<_>>();
    assert_eq!(core.forget(scope, &rest, &cancel).unwrap(), rest);
    assert!(!files_contain(&directory, MARKER.as_bytes()));
    drop(core);
    assert!(!files_contain(&directory, MARKER.as_bytes()));

    // The file itself is sound.
    let raw = rusqlite::Connection::open(directory.join("core.db")).unwrap();
    let integrity: String = raw
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let broken_references: i64 = raw
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(broken_references, 0);
    for table in ["memory_input", "memory_fts", "memory_vector"] {
        let rows: i64 = raw
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 0, "{table}");
    }
    drop(raw);
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn another_scope_accepts_writes_between_deletion_batches() {
    let directory = directory("scope-deletion");
    let core = Core::open(directory.join("core.db")).unwrap();
    common::register_environment(&core);
    let cancel = Cancel::new();
    let old = core
        .create_scope(ScopeKind::Project, "remove", &[], &[], &cancel)
        .unwrap();
    let keep = core
        .create_scope(ScopeKind::Project, "keep", &[], &[], &cancel)
        .unwrap();
    let inputs: Vec<_> = (0..700)
        .map(|entry| SaveInput {
            environment_id: common::ENVIRONMENT,
            time_zone: None,
            scope_id: old,
            body: (0..60)
                .map(|word| format!("entry{entry}word{word}"))
                .collect::<Vec<_>>()
                .join(" "),
            speaker: None,
            occurred_at: None,
            source_tag: None,
            conversation_id: None,
            dedupe_key: None,
        })
        .collect();
    let outcomes = core.save_many(&inputs, &cancel).unwrap();
    assert_eq!(outcomes.len(), 700);
    assert_eq!(core.delete_scope(old, &cancel).unwrap(), 700);

    let first = save(&core, keep, 0);
    assert_eq!(core.pending_scope_deletions(&cancel).unwrap(), 1);
    let saved: Vec<_> = std::thread::scope(|threads| {
        let writers: Vec<_> = (0..3)
            .map(|writer| {
                let core = &core;
                threads.spawn(move || {
                    (1..=5)
                        .map(|index| save(core, keep, writer * 5 + index))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        std::iter::once(first)
            .chain(
                writers
                    .into_iter()
                    .flat_map(|writer| writer.join().unwrap()),
            )
            .collect()
    });

    let deadline = Instant::now() + Duration::from_secs(30);
    while core.pending_scope_deletions(&cancel).unwrap() != 0 {
        assert!(Instant::now() < deadline, "Scope deletion did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
    let exported = core
        .export_memories(keep, 100, None, &cancel)
        .unwrap()
        .memories;
    assert_eq!(exported.len(), saved.len());
    for id in saved {
        assert!(core.get(keep, id, &cancel).unwrap().is_some());
    }
    drop(core);
    std::fs::remove_dir_all(directory).unwrap();
}

mod llm {
    use super::{common, directory};
    use memnive_core::{
        ApiError, ApiErrorKind, Cancel, ConversationId, Core, Error, FindInput, FindTargets,
        Generator, GeneratorId, LlmPolicy, LlmRequest, LlmStep, LlmStepOutcome, LlmWorkQuery,
        Period, Reply, SaveInput, ScopeId, ScopeKind, Stage, TokenUsage,
    };
    use std::collections::{HashMap, HashSet};
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    const CONVERSATIONS: usize = 6;
    const WAIT: Duration = Duration::from_secs(10);

    fn conversations(path: &Path) -> (Core, ScopeId) {
        let core = Core::open(path).unwrap();
        common::register_environment(&core);
        let cancel = Cancel::new();
        let scope = core
            .create_scope(ScopeKind::Project, "harbor", &[], &[], &cancel)
            .unwrap();
        for group in 0..CONVERSATIONS {
            for turn in 0..2 {
                core.save(
                    &SaveInput {
                        environment_id: common::ENVIRONMENT,
                        time_zone: None,
                        scope_id: scope,
                        speaker: None,
                        body: format!("Harbor {group} entry {turn}"),
                        occurred_at: Some(1_000 + (group * 2 + turn) as i64),
                        source_tag: None,
                        conversation_id: Some(ConversationId::from_bytes([group as u8; 16])),
                        dedupe_key: None,
                    },
                    &cancel,
                )
                .unwrap();
            }
        }
        (core, scope)
    }

    struct FakeGenerator<F>(F);

    impl<F> Generator for FakeGenerator<F>
    where
        F: Fn(&LlmRequest, &Cancel) -> Result<(), ApiError> + Send + Sync,
    {
        fn provider_id(&self) -> &str {
            "local"
        }
        fn model_id(&self) -> &str {
            "harbor"
        }
        fn generator_id(&self, _: Stage) -> GeneratorId {
            GeneratorId::from_bytes([0; 32])
        }
        fn input_limit_bytes(&self, _: Stage) -> u32 {
            65_536
        }

        fn generate(&self, request: &LlmRequest, cancel: &Cancel) -> Result<Reply, ApiError> {
            (self.0)(request, cancel)?;
            let text = match request.stage {
                Stage::Plan => {
                    // Keep contents inputs distinct too, by extracting the first Memory's text.
                    let claim = request
                        .input
                        .lines()
                        .find(|line| line.starts_with("Harbor "))
                        .unwrap();
                    serde_json::json!({"claims": [{
                        "id": "c1", "text": claim, "position": null,
                        "validTime": {"from": {"kind": "unknown"}, "to": {"kind": "unknown"}},
                        "occurredTime": null, "memoryIds": ["m1"]
                    }]})
                    .to_string()
                }
                Stage::Contents => r#"{"topics":[],"entities":[]}"#.into(),
                Stage::Entity => panic!("unexpected entity generation"),
            };
            Ok(Reply {
                text,
                usage: TokenUsage::default(),
                stop_reason: None,
                generator_id: self.generator_id(request.stage),
            })
        }
    }

    fn publish(
        core: &Core,
        scope: ScopeId,
        generator: &dyn Generator,
        workers: usize,
        cancel: &Cancel,
    ) {
        let step = |query| {
            core.run_llm_step(
                query,
                &[scope],
                generator,
                &|_| true,
                &LlmPolicy::default(),
                cancel,
            )
            .unwrap()
        };
        let published = Mutex::new(HashSet::new());
        let deadline = Instant::now() + Duration::from_secs(30);
        thread::scope(|threads| {
            for _ in 0..workers {
                threads.spawn(|| {
                    while published.lock().unwrap().len() < CONVERSATIONS {
                        assert!(
                            Instant::now() < deadline,
                            "conversations did not finish publishing"
                        );
                        for query in [LlmWorkQuery::Contents, LlmWorkQuery::Plan] {
                            match step(query) {
                                LlmStep::Idle { .. } => continue,
                                LlmStep::Ran(report) => {
                                    assert_eq!(report.calls, 1);
                                    match (report.responded, report.outcome) {
                                        (true, LlmStepOutcome::Published) => assert!(
                                            published.lock().unwrap().insert(report.target_key),
                                            "published a conversation twice"
                                        ),
                                        (true, LlmStepOutcome::Saved) => {}
                                        (false, LlmStepOutcome::ApiFailed(error)) => {
                                            assert_eq!(error.kind, ApiErrorKind::HttpStatus(429));
                                        }
                                        other => panic!("unexpected {query:?} outcome: {other:?}"),
                                    }
                                    break;
                                }
                                LlmStep::NotYet { ready_at } => {
                                    panic!("unexpected {query:?} wait until {ready_at}")
                                }
                            }
                        }
                    }
                });
            }
        });
        for query in [LlmWorkQuery::Plan, LlmWorkQuery::Contents] {
            assert!(
                matches!(step(query), LlmStep::Idle { .. }),
                "{query:?} still has work"
            );
        }
    }

    fn retry_and_count_claims(path: &Path, workers: usize, require_overlap: bool) -> usize {
        let (core, scope) = conversations(path);
        let cancel = Cancel::new();
        let first_inputs = Mutex::new(HashSet::new());
        let arrived = Condvar::new();
        let attempts = Mutex::new(HashMap::new());
        let generator = FakeGenerator(|request: &LlmRequest, _: &Cancel| {
            if require_overlap {
                // The first call cannot leave generate until a second call has entered.
                let mut inputs = first_inputs.lock().unwrap();
                if inputs.len() < 2 {
                    assert!(
                        inputs.insert(request.input.clone()),
                        "same input leased twice"
                    );
                    arrived.notify_all();
                    let (inputs, _) = arrived
                        .wait_timeout_while(inputs, WAIT, |inputs| inputs.len() < 2)
                        .unwrap();
                    assert_eq!(inputs.len(), 2, "two generate calls did not overlap");
                }
            }
            let mut attempts = attempts.lock().unwrap();
            let count = attempts
                .entry((request.stage, request.input.clone()))
                .or_insert(0);
            *count += 1;
            match *count {
                1 => Err(ApiErrorKind::HttpStatus(429).into()),
                2 => Ok(()),
                _ => panic!(
                    "duplicate successful call for {:?}: {}",
                    request.stage, request.input
                ),
            }
        });
        publish(&core, scope, &generator, workers, &cancel);

        let attempts = attempts.into_inner().unwrap();
        let usage = core.llm_usage(scope, Period::default(), &cancel).unwrap();
        assert_eq!(
            usage.len(),
            4,
            "expected success and failure for both stages"
        );
        for stage in [Stage::Plan, Stage::Contents] {
            let inputs: Vec<_> = attempts.iter().filter(|((s, _), _)| *s == stage).collect();
            assert_eq!(inputs.len(), CONVERSATIONS, "{stage:?} inputs");
            assert!(
                inputs.iter().all(|(_, count)| **count == 2),
                "{stage:?} did not retry every input"
            );
            // Each input returned one 429 and one successful reply.
            for completed in [false, true] {
                let row = usage
                    .iter()
                    .find(|row| row.stage == stage && row.completed == completed)
                    .unwrap_or_else(|| panic!("missing {stage:?} usage for completed={completed}"));
                assert_eq!(
                    row.calls,
                    inputs.len() as u64,
                    "{stage:?} completed={completed}"
                );
            }
        }

        let claims = core
            .find(
                &FindInput {
                    scope_ids: vec![scope],
                    period: Some(Period::default()),
                    targets: FindTargets {
                        memory: false,
                        claim: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                &cancel,
            )
            .unwrap();
        assert!(claims.next_cursor.is_none());
        claims.hits.len()
    }

    #[test]
    fn concurrent_steps_retry_each_input_and_publish_the_same_claim_count() {
        let directory = directory("llm-retry");
        let parallel = retry_and_count_claims(&directory.join("parallel.db"), 4, true);
        let serial = retry_and_count_claims(&directory.join("serial.db"), 1, false);
        assert_eq!(parallel, serial);
        assert_eq!(serial, CONVERSATIONS);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn cancelling_concurrent_plan_steps_releases_every_lease_without_usage() {
        const WORKERS: usize = 4;
        let directory = directory("llm-cancel");
        let (core, scope) = conversations(&directory.join("core.db"));
        let cancel = Cancel::new();
        let (entered, calls) = mpsc::channel();
        let generator = FakeGenerator(|request: &LlmRequest, cancel: &Cancel| {
            assert_eq!(request.stage, Stage::Plan);
            let (resume, cancelled) = mpsc::channel();
            entered.send(resume).unwrap();
            cancelled
                .recv_timeout(WAIT)
                .expect("plan generation was not cancelled");
            assert!(cancel.is_cancelled());
            Err(ApiErrorKind::Cancelled.into())
        });
        thread::scope(|threads| {
            for _ in 0..WORKERS {
                threads.spawn(|| {
                    let result = core.run_llm_step(
                        LlmWorkQuery::Plan,
                        &[scope],
                        &generator,
                        &|_| true,
                        &LlmPolicy::default(),
                        &cancel,
                    );
                    assert!(
                        matches!(result, Err(Error::Cancelled)),
                        "unexpected plan result: {result:?}"
                    );
                });
            }
            let waiting: Vec<_> = (0..WORKERS)
                .map(|_| calls.recv_timeout(WAIT).expect("missing plan call"))
                .collect();
            cancel.cancel();
            for call in waiting {
                call.send(()).unwrap();
            }
        });

        let fresh = Cancel::new();
        assert!(
            core.llm_usage(scope, Period::default(), &fresh)
                .unwrap()
                .is_empty()
        );
        let plans = AtomicUsize::new(0);
        let generator = FakeGenerator(|request: &LlmRequest, _: &Cancel| {
            if request.stage == Stage::Plan {
                plans.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        });
        publish(&core, scope, &generator, WORKERS, &fresh);
        assert_eq!(plans.into_inner(), CONVERSATIONS);
        drop(core);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
