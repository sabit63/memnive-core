//! Reads, writes, deletions and a backup at the same time, through the
//! public API, on a real file.

use memnive_core::{
    Cancel, ChunkVector, Core, FindInput, InputId, SaveInput, SaveVectorsOutcome, ScopeId,
    ScopeKind, SearchInput, SubjectVectors, TargetId, VectorSubject, VectorTarget,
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
    let cancel = Cancel::new();
    let scope = core
        .create_scope(ScopeKind::Project, "harbor", &[], &cancel)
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
                let missing = core
                    .missing_vector_chunks(&target, VectorSubject::Memory, &[scope], 20, &cancel)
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
                                vector: vec![1.0, 0.5],
                            })
                            .collect(),
                    })
                    .collect::<Vec<_>>();
                for outcome in core.save_vectors(&target, &vectors, &cancel).unwrap() {
                    // A subject forgotten since the list was read is rejected, not stored.
                    assert!(matches!(
                        outcome,
                        SaveVectorsOutcome::Saved
                            | SaveVectorsOutcome::AlreadySaved
                            | SaveVectorsOutcome::Rejected(_)
                    ));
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
    let cancel = Cancel::new();
    let old = core
        .create_scope(ScopeKind::Project, "remove", &[], &cancel)
        .unwrap();
    let keep = core
        .create_scope(ScopeKind::Project, "keep", &[], &cancel)
        .unwrap();
    let inputs: Vec<_> = (0..700)
        .map(|entry| SaveInput {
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
