use rusqlite::params;
use std::sync::Barrier;

use crate::testing::{TestClaim, TestDb, TestMemory, entity_peers};
use crate::{ConversationId, LlmWorkQuery, SaveInput};

use super::math::encode;
use super::{
    Cancel, ChunkVector, EntityId, Error, Invalid, InvalidReason, MissingVectors,
    SaveVectorsOptions, SaveVectorsOutcome, ScopeId, SubjectVectors, TargetId, VectorChunk,
    VectorRejection, VectorSubject, VectorSubjectId, VectorTarget,
};

fn target(value: u8) -> VectorTarget {
    VectorTarget {
        id: TargetId::from_bytes([value; 32]),
        dimensions: 2,
        max_chars: 4,
    }
}

fn subjects(
    db: &TestDb,
    scope: ScopeId,
    [body, text, name, description]: [&str; 4],
) -> [VectorSubjectId; 4] {
    let memory = db.memory(scope, body);
    let claim = db.claim(scope, text, &[memory]);
    let entity = db.entity(scope, name, Some(description), &[(claim, true)]);
    [
        VectorSubjectId::Memory(memory),
        VectorSubjectId::Claim(claim),
        VectorSubjectId::EntityName(entity),
        VectorSubjectId::EntityDescription(entity),
    ]
}

fn input(subject: VectorSubjectId, vectors: &[&[f32]]) -> SubjectVectors {
    SubjectVectors {
        subject,
        vectors: vectors
            .iter()
            .enumerate()
            .map(|(index, vector)| ChunkVector {
                index: u32::try_from(index).unwrap(),
                vector: vector.to_vec(),
            })
            .collect(),
    }
}

fn pending(
    db: &TestDb,
    target: &VectorTarget,
    subject: VectorSubjectId,
    scopes: &[ScopeId],
    limit: u32,
) -> Vec<VectorSubjectId> {
    db.missing_vector_chunks(target, subject.subject(), scopes, limit, &Cancel::new())
        .unwrap()
        .into_iter()
        .map(|row| row.subject)
        .collect()
}

#[test]
fn missing_memory_loads_text_after_selecting_ordered_row_ids() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let target = target(1);
    let scope_json = serde_json::json!([scope.to_string()]).to_string();
    let sql = super::storage::SubjectStorage::for_subject(VectorSubject::Memory).missing_sql();
    let accesses = db
        .read(&Cancel::new(), |reader| {
            let mut statement = reader.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            let details = statement
                .query_map(params![target.id, scope_json, 10_i64, i64::MIN], |row| {
                    row.get::<_, String>(3)
                })?;
            Ok(details
                .collect::<rusqlite::Result<Vec<_>>>()?
                .into_iter()
                .filter(|detail| {
                    ["SEARCH ", "SCAN ", "USE TEMP B-TREE"]
                        .iter()
                        .any(|prefix| detail.starts_with(prefix))
                })
                .collect::<Vec<_>>())
        })
        .unwrap();
    assert_eq!(
        accesses,
        [
            "SEARCH s USING INTEGER PRIMARY KEY (rowid=?)",
            "SEARCH s USING COVERING INDEX memory_input_by_time (scope_id=?)",
            "SCAN json_each VIRTUAL TABLE INDEX 1:",
            "SEARCH memory_vector USING COVERING INDEX sqlite_autoindex_memory_vector_1 (target_id=? AND input_row_id=?)",
            "SEARCH vector_failure USING PRIMARY KEY (target_id=? AND input_row_id=?)",
            "USE TEMP B-TREE FOR ORDER BY",
        ],
        "expected Memory text lookup by row ID after an index-only ordered selection"
    );
}

fn stored_chunks(
    db: &TestDb,
    target: TargetId,
    subject: VectorSubject,
) -> Vec<(u32, u32, u32, Vec<u8>)> {
    let table = match subject {
        VectorSubject::Memory => "memory_vector WHERE target_id = ?",
        VectorSubject::Claim => "claim_vector WHERE target_id = ?",
        VectorSubject::EntityName => "entity_vector WHERE target_id = ? AND field = 'name'",
        VectorSubject::EntityDescription => {
            "entity_vector WHERE target_id = ? AND field = 'description'"
        }
    };
    db.read(&Cancel::new(), |reader| {
        let mut statement = reader.prepare(&format!(
            "SELECT chunk_index, start_char, end_char, embedding FROM {table} ORDER BY chunk_index"
        ))?;
        let rows = statement.query_map([target], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
    .unwrap()
}

#[test]
fn missing_and_save_agree_on_lossless_scalar_ranges_and_save_never_rewrites() {
    let db = TestDb::new();
    let scope = db.scope("selected");
    let target = target(1);
    let cancel = Cancel::new();
    let texts = ["😀\n\nabc", "界。次の文", "one two", "abca\u{301}d"];
    let subjects = subjects(&db, scope, texts);
    let expected_pieces = [
        ("😀\n\n", "abc", 3, 6),
        ("界。", "次の文", 2, 5),
        ("one ", "two", 4, 7),
        ("abc", "a\u{301}d", 3, 6),
    ];
    for ((subject, text), (first, last, middle, end)) in
        subjects.into_iter().zip(texts).zip(expected_pieces)
    {
        let expected = vec![MissingVectors {
            subject,
            chunks: vec![
                VectorChunk {
                    index: 0,
                    start_char: 0,
                    end_char: middle,
                    text: first.to_owned(),
                },
                VectorChunk {
                    index: 1,
                    start_char: middle,
                    end_char: end,
                    text: last.to_owned(),
                },
            ],
        }];
        assert_eq!(format!("{first}{last}"), text);
        for _ in 0..2 {
            assert_eq!(
                db.missing_vector_chunks(&target, subject.subject(), &[scope], 1, &cancel)
                    .unwrap(),
                expected
            );
        }
    }
    assert_eq!(db.count("vector_target"), 0);

    let batch = subjects.map(|subject| input(subject, &[&[1.0, -2.0], &[0.5, 0.0]]));
    assert_eq!(
        db.save_vectors(&target, &batch, &cancel).unwrap(),
        [SaveVectorsOutcome::Saved; 4]
    );
    assert_eq!(db.count("vector_target"), 1);
    let replay = subjects.map(|subject| input(subject, &[]));
    assert_eq!(
        db.save_vectors(&target, &replay, &cancel).unwrap(),
        [SaveVectorsOutcome::AlreadySaved; 4]
    );

    for (subject, (_, _, middle, end)) in subjects.into_iter().zip(expected_pieces) {
        assert!(pending(&db, &target, subject, &[scope], 1).is_empty());
        assert_eq!(
            stored_chunks(&db, target.id, subject.subject()),
            [
                (0, 0, middle, vec![0, 0, 128, 63, 0, 0, 0, 192]),
                (1, middle, end, vec![0, 0, 0, 63, 0, 0, 0, 0]),
            ]
        );
    }
}

#[test]
fn missing_limits_subjects_in_row_order_across_scopes_and_skips_saved_or_failed() {
    let db = TestDb::new();
    let earlier_scope = db.scope("earlier");
    let later_scope = db.scope("later");
    let other_scope = db.scope("outside");
    let first = subjects(&db, earlier_scope, ["Ab\n\ncd"; 4]);
    let outside = subjects(&db, other_scope, ["Ab\n\ncd"; 4]);
    let second = subjects(&db, later_scope, ["Ab\n\ncd"; 4]);
    let third = subjects(&db, earlier_scope, ["Ab\n\ncd"; 4]);
    let selected = [later_scope, earlier_scope, later_scope];
    let target_a = target(1);
    let target_b = target(2);
    let cancel = Cancel::new();

    for (((first, second), third), outside) in first.into_iter().zip(second).zip(third).zip(outside)
    {
        assert_eq!(
            pending(&db, &target_a, first, &selected, 2),
            [first, second]
        );
        assert_eq!(pending(&db, &target_a, first, &[other_scope], 1), [outside]);
        assert!(pending(&db, &target_a, first, &[], 1).is_empty());

        db.mark_vector_failed(&target_a, first, &cancel).unwrap();
        // Inject the first chunk alone because saving a subject requires all of its chunks.
        let sql = match second {
            VectorSubjectId::Memory(_) => {
                "INSERT INTO memory_vector(target_id, input_row_id, chunk_index, start_char, end_char, embedding)
                 SELECT ?1, row_id, 0, 0, 4, ?2 FROM memory_input WHERE input_id = ?3"
            }
            VectorSubjectId::Claim(_) => {
                "INSERT INTO claim_vector(target_id, claim_row_id, chunk_index, start_char, end_char, embedding)
                 SELECT ?1, row_id, 0, 0, 4, ?2 FROM claim WHERE claim_id = ?3"
            }
            VectorSubjectId::EntityName(_) => {
                "INSERT INTO entity_vector(target_id, entity_row_id, field, chunk_index, start_char, end_char, embedding)
                 SELECT ?1, row_id, 'name', 0, 0, 4, ?2 FROM entity WHERE entity_id = ?3"
            }
            VectorSubjectId::EntityDescription(_) => {
                "INSERT INTO entity_vector(target_id, entity_row_id, field, chunk_index, start_char, end_char, embedding)
                 SELECT ?1, row_id, 'description', 0, 0, 4, ?2 FROM entity WHERE entity_id = ?3"
            }
        };
        db.write(&cancel, |writer| {
            writer.execute(
                sql,
                params![
                    target_a.id,
                    encode(&[1.0, 0.0]),
                    second.as_bytes().as_slice()
                ],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(pending(&db, &target_a, first, &selected, 2), [third]);
        assert_eq!(
            pending(&db, &target_b, first, &selected, 3),
            [first, second, third]
        );

        let unknown = ScopeId::random();
        assert!(matches!(
            db.missing_vector_chunks(
                &target_a,
                first.subject(),
                &[earlier_scope, unknown],
                1,
                &cancel
            ),
            Err(Error::UnknownScope)
        ));
    }
}

#[test]
fn draft_knowledge_and_absent_descriptions_are_ineligible_for_all_operations() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let memory = db.memory(scope, "body");
    let claim = db.claim(scope, "claim", &[memory]);
    let draft_claim = db.claim_with(&TestClaim {
        published: false,
        ..TestClaim::new(scope, "draft", &[memory])
    });
    let no_description = db.entity(scope, "name", None, &[(claim, true)]);
    let draft_entity = EntityId::random();
    let cancel = Cancel::new();
    db.write(&cancel, |writer| {
        // The Entity fixture always publishes. Reuse the published Claim's section for a draft.
        let name = "draft name";
        assert_eq!(
            writer.execute(
                "INSERT INTO entity(entity_id, scope_id, section_row_id, name, name_key, description)
                 SELECT ?, scope_id, section_row_id, ?, ?, ? FROM claim WHERE claim_id = ?",
                params![draft_entity, name, crate::llm::name_key(name), "draft description", claim],
            )?,
            1
        );
        Ok(())
    })
    .unwrap();

    let target = target(1);
    let ineligible = [
        VectorSubjectId::Claim(draft_claim),
        VectorSubjectId::EntityName(draft_entity),
        VectorSubjectId::EntityDescription(draft_entity),
        VectorSubjectId::EntityDescription(no_description),
    ];
    assert_eq!(
        pending(&db, &target, ineligible[0], &[scope], 10),
        [VectorSubjectId::Claim(claim)]
    );
    assert_eq!(
        pending(&db, &target, ineligible[1], &[scope], 10),
        [VectorSubjectId::EntityName(no_description)]
    );
    assert!(pending(&db, &target, ineligible[2], &[scope], 10).is_empty());
    let batch = ineligible.map(|subject| input(subject, &[&[1.0, 0.0]]));
    assert_eq!(
        db.save_vectors(&target, &batch, &cancel).unwrap(),
        [SaveVectorsOutcome::Rejected(VectorRejection::SubjectMissing); 4]
    );
    for subject in ineligible {
        db.mark_vector_failed(&target, subject, &cancel).unwrap();
    }
    assert_eq!(db.count("vector_target"), 0);
}

#[test]
fn save_rejects_each_invalid_subject_without_partial_rows_and_keeps_input_order() {
    use SaveVectorsOutcome::{Rejected, Saved};
    use VectorRejection::{ChunkMismatch, DimensionMismatch, NotComparable, SubjectMissing};

    let db = TestDb::new();
    let scope = db.scope("p");
    let invalid = subjects(&db, scope, ["Ab\n\ncd"; 4]);
    let valid = subjects(&db, scope, ["Ef\n\ngh"; 4]);
    let missing = [
        VectorSubjectId::Memory(crate::InputId::random()),
        VectorSubjectId::Claim(crate::ClaimId::random()),
        VectorSubjectId::EntityName(EntityId::random()),
        VectorSubjectId::EntityDescription(EntityId::random()),
    ];
    let target = target(1);
    let cancel = Cancel::new();
    let vector = [1.0, 0.0];

    for ((invalid, valid), missing) in invalid.into_iter().zip(valid).zip(missing) {
        let rejected_only = input(invalid, &[&vector, &[0.0, 0.0]]);
        if invalid.subject() == VectorSubject::Memory {
            assert_eq!(
                db.save_vectors(&target, std::slice::from_ref(&rejected_only), &cancel)
                    .unwrap(),
                [Rejected(NotComparable)]
            );
            assert_eq!(db.count("vector_target"), 0);
        }
        db.mark_vector_failed(&target, missing, &cancel).unwrap();
        let batch = [
            input(missing, &[&vector, &vector]),
            input(invalid, &[&vector]),
            input(invalid, &[&vector, &[1.0]]),
            input(valid, &[&vector, &vector]),
            rejected_only,
            input(invalid, &[&vector, &[f32::NAN, 1.0]]),
            input(invalid, &[&vector, &[1.0, f32::INFINITY]]),
        ];
        assert_eq!(
            db.save_vectors(&target, &batch, &cancel).unwrap(),
            [
                Rejected(SubjectMissing),
                Rejected(ChunkMismatch),
                Rejected(DimensionMismatch),
                Saved,
                Rejected(NotComparable),
                Rejected(NotComparable),
                Rejected(NotComparable),
            ]
        );
        assert_eq!(pending(&db, &target, invalid, &[scope], 10), [invalid]);
        assert_eq!(stored_chunks(&db, target.id, invalid.subject()).len(), 2);
    }
    assert_eq!(db.clear_vector_failures(target.id, &cancel).unwrap(), 0);
}

#[test]
fn listing_marks_unsplittable_subjects_and_fills_the_page() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let indivisible = subjects(&db, scope, ["a\u{301}"; 4]);
    let first = subjects(&db, scope, ["x"; 4]);
    let second = subjects(&db, scope, ["y"; 4]);
    let target = VectorTarget {
        max_chars: 1,
        ..target(1)
    };
    let cancel = Cancel::new();

    assert_eq!(db.count("vector_target"), 0);
    for _ in 0..2 {
        for ((indivisible, first), second) in indivisible.into_iter().zip(first).zip(second) {
            let listed = db
                .missing_vector_chunks(&target, indivisible.subject(), &[scope], 2, &cancel)
                .unwrap();
            assert_eq!(
                listed
                    .iter()
                    .map(|item| (item.subject, item.chunks.len()))
                    .collect::<Vec<_>>(),
                [(first, 1), (second, 1)]
            );
            assert_eq!(pending(&db, &target, first, &[scope], 2), [first, second]);
        }
        assert_eq!(db.count("vector_target"), 1);
        assert_eq!(db.clear_vector_failures(target.id, &cancel).unwrap(), 4);
    }
}

#[test]
fn listing_continues_after_a_page_of_unsplittable_subjects() {
    let db = TestDb::new();
    let scope = db.scope("p");
    for _ in 0..3 {
        let _ = db.memory(scope, "a\u{301}");
    }
    let fits = VectorSubjectId::Memory(db.memory(scope, "x"));
    let target = VectorTarget {
        max_chars: 1,
        ..target(1)
    };

    assert_eq!(pending(&db, &target, fits, &[scope], 2), [fits]);
    assert_eq!(
        db.clear_vector_failures(target.id, &Cancel::new()).unwrap(),
        3
    );
}

#[test]
fn listing_rechecks_a_subject_forgotten_before_marking_it() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let removed = db.memory(scope, "a\u{301}");
    let fits = VectorSubjectId::Memory(db.memory(scope, "x"));
    let target = VectorTarget {
        max_chars: 1,
        ..target(1)
    };
    db.before_vector_write(move |core| {
        assert_eq!(
            core.forget(scope, &[removed], &Cancel::new()).unwrap(),
            [removed]
        );
    });

    assert_eq!(pending(&db, &target, fits, &[scope], 1), [fits]);
    assert_eq!(db.count("vector_target"), 0);
}

#[test]
fn listing_refills_the_page_if_a_collected_subject_is_forgotten() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "a\u{301}");
    let removed = db.memory(scope, "x");
    let first = VectorSubjectId::Memory(db.memory(scope, "y"));
    let second = VectorSubjectId::Memory(db.memory(scope, "z"));
    let target = VectorTarget {
        max_chars: 1,
        ..target(1)
    };
    db.before_vector_write(move |core| {
        assert_eq!(
            core.forget(scope, &[removed], &Cancel::new()).unwrap(),
            [removed]
        );
    });

    assert_eq!(pending(&db, &target, first, &[scope], 2), [first, second]);
    assert_eq!(
        db.clear_vector_failures(target.id, &Cancel::new()).unwrap(),
        1
    );
}

#[test]
fn listing_keeps_failure_marks_committed_before_cancellation() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "a\u{301}");
    let _ = db.memory(scope, "b\u{301}");
    let target = VectorTarget {
        max_chars: 1,
        ..target(1)
    };
    let cancel = Cancel::new();
    let cancel_second = cancel.clone();
    db.before_vector_write(move |core| {
        core.before_vector_write(move |_| cancel_second.cancel());
    });

    assert!(matches!(
        db.missing_vector_chunks(&target, VectorSubject::Memory, &[scope], 1, &cancel),
        Err(Error::Cancelled)
    ));
    assert_eq!(
        db.clear_vector_failures(target.id, &Cancel::new()).unwrap(),
        1
    );
}

#[test]
fn counting_missing_vectors_reads_only_and_stops_at_the_limit() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let other = db.scope("q");
    let _ = db.memory(scope, "a\u{301}");
    let saved = VectorSubjectId::Memory(db.memory(scope, "x"));
    let failed = VectorSubjectId::Memory(db.memory(scope, "y"));
    let _ = db.memory(scope, "z");
    let _ = db.memory(other, "w");
    let target = VectorTarget {
        max_chars: 1,
        ..target(1)
    };
    let cancel = Cancel::new();
    let count = |limit| {
        db.count_missing_vectors(&target, VectorSubject::Memory, &[scope], limit, &cancel)
            .unwrap()
    };

    assert_eq!(
        count(100),
        4,
        "an unmarked unsplittable subject still counts"
    );
    assert_eq!(count(2), 2);
    assert_eq!(db.count("vector_target"), 0);
    assert_eq!(db.count("vector_failure"), 0);
    assert_eq!(
        db.count_missing_vectors(&target, VectorSubject::Memory, &[], 100, &cancel)
            .unwrap(),
        0
    );

    db.vector(&target, saved, &[1.0, 0.0]);
    db.mark_vector_failed(&target, failed, &cancel).unwrap();
    assert_eq!(count(100), 2);
    assert_eq!(db.count("vector_failure"), 1);

    assert!(matches!(
        db.count_missing_vectors(&target, VectorSubject::Memory, &[scope], 0, &cancel),
        Err(Error::Invalid(Invalid {
            field: "limit",
            reason: InvalidReason::OutOfRange
        }))
    ));
    let other_shape = VectorTarget {
        dimensions: 3,
        ..target
    };
    assert!(matches!(
        db.count_missing_vectors(&other_shape, VectorSubject::Memory, &[scope], 100, &cancel),
        Err(Error::VectorTargetMismatch)
    ));
}

#[test]
fn listing_does_not_register_again_a_target_its_own_mark_registered_and_was_deleted() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "a\u{301}");
    let _ = db.memory(scope, "b\u{301}");
    let fits = VectorSubjectId::Memory(db.memory(scope, "x"));
    let target = VectorTarget {
        max_chars: 1,
        ..target(1)
    };
    // The first page's mark registers the target; it is deleted before the
    // next page is read.
    db.after_vector_mark(move |core| {
        core.delete_vectors(target.id, &Cancel::new()).unwrap();
    });

    assert_eq!(pending(&db, &target, fits, &[scope], 1), [fits]);
    assert_eq!(db.count("vector_target"), 0);
    assert_eq!(db.count("vector_failure"), 0);
}

#[test]
fn listing_does_not_register_a_target_deleted_before_marking() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "a\u{301}");
    let fits = VectorSubjectId::Memory(db.memory(scope, "x"));
    let registered = VectorSubjectId::Memory(db.memory(scope, "y"));
    let target = VectorTarget {
        max_chars: 1,
        ..target(1)
    };
    db.vector(&target, registered, &[1.0, 0.0]);
    db.before_vector_write(move |core| {
        core.delete_vectors(target.id, &Cancel::new()).unwrap();
    });

    // The deletion also removes the Vector of `registered`, but the page was
    // read before it.
    assert_eq!(pending(&db, &target, fits, &[scope], 1), [fits]);
    assert_eq!(db.count("vector_target"), 0);
    assert_eq!(db.count("vector_failure"), 0);

    let reshaped = VectorTarget {
        dimensions: 3,
        ..target
    };
    db.mark_vector_failed(&reshaped, fits, &Cancel::new())
        .unwrap();
    assert_eq!(db.count("vector_target"), 1);
}

#[test]
fn listing_the_only_unsplittable_subject_unblocks_judgment_work() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let claim = db.claim(scope, "x", &[db.memory(scope, "evidence")]);
    let peer = db.entity(scope, "x", None, &[(claim, true)]);
    let source = db.entity(scope, "a\u{301}", None, &[(claim, true)]);
    db.entity_pair(scope, peer, source);
    let target = VectorTarget {
        max_chars: 1,
        ..target(1)
    };
    db.vector(&target, VectorSubjectId::Claim(claim), &[1.0, 0.0]);
    db.vector(&target, VectorSubjectId::EntityName(peer), &[1.0, 0.0]);

    let cancel = Cancel::new();
    let query = LlmWorkQuery::Entity(target);
    let waiting = db.list_llm_work(query, &[scope], 1, &cancel).unwrap();
    assert!(waiting.work.is_empty());
    assert_eq!(waiting.waiting_for_vectors, [scope]);

    assert!(
        pending(
            &db,
            &target,
            VectorSubjectId::EntityName(source),
            &[scope],
            1
        )
        .is_empty()
    );

    let ready = db.list_llm_work(query, &[scope], 1, &cancel).unwrap();
    assert_eq!(ready.work.len(), 1);
    assert!(ready.waiting_for_vectors.is_empty());
}

#[test]
fn save_marks_a_chunk_that_cannot_fit_without_storing_its_vectors() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let indivisible = subjects(&db, scope, ["a\u{301}"; 4]);
    let fits = subjects(&db, scope, ["x"; 4]);
    let target = VectorTarget {
        max_chars: 1,
        ..target(1)
    };
    let cancel = Cancel::new();

    for (indivisible, fits) in indivisible.into_iter().zip(fits) {
        let batch = [
            input(indivisible, &[&[1.0, 0.0]]),
            input(fits, &[&[1.0, 0.0]]),
        ];
        assert_eq!(
            db.save_vectors(&target, &batch, &cancel).unwrap(),
            [
                SaveVectorsOutcome::Rejected(VectorRejection::ChunkDoesNotFit),
                SaveVectorsOutcome::Saved,
            ]
        );
        assert_eq!(
            stored_chunks(&db, target.id, indivisible.subject()).len(),
            1
        );
    }
    assert_eq!(db.clear_vector_failures(target.id, &cancel).unwrap(), 4);
}

#[test]
fn saving_vectors_clears_the_failure_mark_of_that_subject_only() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let marked = subjects(&db, scope, ["one"; 4]);
    let other = subjects(&db, scope, ["two"; 4]);
    let target = target(1);
    let cancel = Cancel::new();
    for (marked, other) in marked.into_iter().zip(other) {
        db.mark_vector_failed(&target, marked, &cancel).unwrap();
        db.mark_vector_failed(&target, other, &cancel).unwrap();
        assert_eq!(
            db.save_vectors(&target, &[input(marked, &[&[1.0, 0.0]])], &cancel)
                .unwrap(),
            [SaveVectorsOutcome::Saved]
        );
    }
    // One mark per subject kind is left: the subjects that still have no Vectors.
    assert_eq!(db.clear_vector_failures(target.id, &cancel).unwrap(), 4);
}

#[test]
fn first_failure_registers_target_and_all_uses_detect_parameter_mismatches() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let subjects = subjects(&db, scope, ["text"; 4]);
    let cancel = Cancel::new();

    for (value, subject) in (1..).zip(subjects) {
        let target = target(value);
        assert_eq!(db.count("vector_target"), i64::from(value - 1));
        db.mark_vector_failed(&target, subject, &cancel).unwrap();
        assert_eq!(db.count("vector_target"), i64::from(value));
        assert!(pending(&db, &target, subject, &[scope], 1).is_empty());
        for changed in [
            VectorTarget {
                dimensions: 3,
                ..target
            },
            VectorTarget {
                max_chars: 5,
                ..target
            },
        ] {
            assert!(matches!(
                db.missing_vector_chunks(&changed, subject.subject(), &[scope], 1, &cancel),
                Err(Error::VectorTargetMismatch)
            ));
            assert!(matches!(
                db.save_vectors(&changed, &[input(subject, &[&[1.0, 0.0]])], &cancel),
                Err(Error::VectorTargetMismatch)
            ));
            assert!(matches!(
                db.mark_vector_failed(&changed, subject, &cancel),
                Err(Error::VectorTargetMismatch)
            ));
        }
    }
}

#[test]
fn failure_marks_are_idempotent_per_field_and_clear_by_target() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let subjects = subjects(&db, scope, ["text"; 4]);
    let target_a = target(1);
    let target_b = target(2);
    let cancel = Cancel::new();
    for subject in subjects {
        db.mark_vector_failed(&target_a, subject, &cancel).unwrap();
        if let VectorSubjectId::EntityName(id) = subject {
            assert_eq!(
                pending(
                    &db,
                    &target_a,
                    VectorSubjectId::EntityDescription(id),
                    &[scope],
                    1
                ),
                [VectorSubjectId::EntityDescription(id)]
            );
        }
        db.mark_vector_failed(&target_a, subject, &cancel).unwrap();
        db.mark_vector_failed(&target_b, subject, &cancel).unwrap();
        assert!(pending(&db, &target_a, subject, &[scope], 1).is_empty());
    }
    assert_eq!(db.clear_vector_failures(target_a.id, &cancel).unwrap(), 4);
    assert_eq!(db.clear_vector_failures(target_a.id, &cancel).unwrap(), 0);
    assert_eq!(db.clear_vector_failures(target(3).id, &cancel).unwrap(), 0);
    assert_eq!(db.count("vector_target"), 2);
    for subject in subjects {
        assert_eq!(pending(&db, &target_a, subject, &[scope], 1), [subject]);
        assert!(pending(&db, &target_b, subject, &[scope], 1).is_empty());
    }
}

#[test]
fn delete_counts_vector_rows_in_every_scope_and_allows_registration_again() {
    let db = TestDb::new();
    let first_scope = db.scope("first");
    let second_scope = db.scope("second");
    let first = subjects(&db, first_scope, ["Ab\n\ncd"; 4]);
    let second = subjects(&db, second_scope, ["Ab\n\ncd"; 4]);
    let target_a = target(1);
    let target_b = VectorTarget {
        max_chars: 6,
        ..target(2)
    };
    let cancel = Cancel::new();

    for subject in first.into_iter().chain(second) {
        let batch = [input(subject, &[&[1.0, 0.0], &[0.0, 1.0]])];
        assert_eq!(
            db.save_vectors(&target_a, &batch, &cancel).unwrap(),
            [SaveVectorsOutcome::Saved]
        );
        db.mark_vector_failed(&target_a, subject, &cancel).unwrap();
    }
    for subject in first {
        db.vector(&target_b, subject, &[1.0, 0.0]);
    }
    for subject in second {
        db.mark_vector_failed(&target_b, subject, &cancel).unwrap();
    }

    let wal = db.db_path().with_extension("db-wal");
    assert!(wal.metadata().unwrap().len() > 0);
    assert_eq!(db.delete_vectors(target_a.id, &cancel).unwrap(), 16);
    assert_eq!(wal.metadata().unwrap().len(), 0);
    assert_eq!(db.delete_vectors(target_a.id, &cancel).unwrap(), 0);
    assert_eq!(db.clear_vector_failures(target_a.id, &cancel).unwrap(), 0);
    assert_eq!(db.count("vector_target"), 1);

    let changed = VectorTarget {
        dimensions: 1,
        max_chars: 6,
        ..target_a
    };
    let scopes = [second_scope, first_scope];
    for (first, second) in first.into_iter().zip(second) {
        assert!(pending(&db, &target_b, first, &scopes, 2).is_empty());
        assert_eq!(stored_chunks(&db, target_b.id, first.subject()).len(), 1);
        assert_eq!(pending(&db, &changed, first, &scopes, 2), [first, second]);
        let batch = [input(first, &[&[2.0]])];
        assert_eq!(
            db.save_vectors(&changed, &batch, &cancel).unwrap(),
            [SaveVectorsOutcome::Saved]
        );
        assert_eq!(pending(&db, &changed, first, &scopes, 2), [second]);
    }
    assert_eq!(db.clear_vector_failures(target_b.id, &cancel).unwrap(), 4);
}

#[test]
fn vector_deletions_count_only_named_scopes_but_remove_rows_from_all_scopes() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let visible = db.scope("visible");
    let hidden = db.scope("to delete");
    let delete_target = target(1);
    let clear_target = target(2);
    let cancel = Cancel::new();
    for scope in [visible, hidden] {
        for subject in subjects(&db, scope, ["text"; 4]) {
            db.vector(&delete_target, subject, &[1.0, 0.0]);
            for target in [&delete_target, &clear_target] {
                db.mark_vector_failed(target, subject, &cancel).unwrap();
            }
        }
    }
    assert_eq!(db.delete_scope(hidden, &cancel).unwrap(), 1);
    assert_eq!(db.pending_scope_deletions(&cancel).unwrap(), 1);

    let count = |table, target_id: TargetId| {
        db.read(&cancel, |reader| {
            Ok(reader.query_row(
                &format!("SELECT count(*) FROM {table} WHERE target_id = ?"),
                [target_id],
                |row| row.get::<_, i64>(0),
            )?)
        })
        .unwrap()
    };
    for (vectors, failures, rows) in [
        ("memory_vector", "vector_failure", 2),
        ("claim_vector", "claim_vector_failure", 2),
        ("entity_vector", "entity_vector_failure", 4),
    ] {
        assert_eq!(count(vectors, delete_target.id), rows, "{vectors}");
        for target in [&delete_target, &clear_target] {
            assert_eq!(count(failures, target.id), rows, "{failures}");
        }
    }

    assert_eq!(
        db.clear_vector_failures(clear_target.id, &cancel).unwrap(),
        4
    );
    assert_eq!(db.delete_vectors(delete_target.id, &cancel).unwrap(), 4);
    for table in [
        "vector_failure",
        "claim_vector_failure",
        "entity_vector_failure",
    ] {
        assert_eq!(count(table, clear_target.id), 0, "{table}");
        assert_eq!(count(table, delete_target.id), 0, "{table}");
    }
    for table in [
        "memory_vector",
        "claim_vector",
        "entity_vector",
        "vector_target",
    ] {
        assert_eq!(count(table, delete_target.id), 0, "{table}");
    }
    assert_eq!(count("vector_target", clear_target.id), 1);
    assert_eq!(db.pending_scope_deletions(&cancel).unwrap(), 1);
}

#[test]
fn registered_vector_targets_reject_zero_parameters_as_invalid() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let subject = VectorSubjectId::Memory(db.memory(scope, "text"));
    let target = target(1);
    let cancel = Cancel::new();
    db.mark_vector_failed(&target, subject, &cancel).unwrap();
    assert_eq!(db.count("vector_target"), 1);
    for (invalid, expected) in [
        (
            VectorTarget {
                dimensions: 0,
                ..target
            },
            "dimensions",
        ),
        (
            VectorTarget {
                max_chars: 0,
                ..target
            },
            "max_chars",
        ),
    ] {
        assert!(matches!(
            db.mark_vector_failed(&invalid, subject, &cancel),
            Err(Error::Invalid(Invalid { field, reason: InvalidReason::OutOfRange })) if field == expected
        ));
    }
}

#[test]
fn invalid_parameters_and_cancelled_writes_leave_no_target() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let subject = VectorSubjectId::Memory(db.memory(scope, "text"));
    let cancel = Cancel::new();
    let valid = target(1);
    let batch = [input(subject, &[&[1.0, 0.0]])];
    for (invalid, expected) in [
        (
            VectorTarget {
                dimensions: 0,
                ..valid
            },
            "dimensions",
        ),
        (
            VectorTarget {
                max_chars: 0,
                ..valid
            },
            "max_chars",
        ),
    ] {
        assert!(matches!(
            db.missing_vector_chunks(&invalid, subject.subject(), &[scope], 1, &cancel),
            Err(Error::Invalid(Invalid { field, reason: InvalidReason::OutOfRange })) if field == expected
        ));
        assert!(matches!(
            db.save_vectors(&invalid, &batch, &cancel),
            Err(Error::Invalid(Invalid { field, reason: InvalidReason::OutOfRange })) if field == expected
        ));
    }
    for invalid in [0, 101] {
        assert!(matches!(
            db.missing_vector_chunks(&valid, subject.subject(), &[scope], invalid, &cancel),
            Err(Error::Invalid(Invalid {
                field: "limit",
                reason: InvalidReason::OutOfRange
            }))
        ));
    }
    cancel.cancel();
    assert!(matches!(
        db.save_vectors(&valid, &batch, &cancel),
        Err(Error::Cancelled)
    ));
    assert_eq!(db.count("vector_target"), 0);
    assert_eq!(db.count("memory_vector"), 0);
}

#[test]
fn entity_similarity_floor_is_inclusive_and_applies_only_to_new_saves() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let claim = db.claim(scope, "claim", &[db.memory(scope, "evidence")]);
    let make = |name| db.entity(scope, name, Some("desc"), &[(claim, true)]);
    let target = target(1);
    let cancel = Cancel::new();
    let save = |subject, vector: &[f32], floor| {
        db.save_vectors_with_options(
            &target,
            &[input(subject, &[vector])],
            SaveVectorsOptions {
                entity_min_similarity: Some(floor),
            },
            &cancel,
        )
        .unwrap()
    };
    let name = VectorSubjectId::EntityName;
    let desc = VectorSubjectId::EntityDescription;
    let (a, b, c) = (make("a"), make("b"), make("c"));
    db.vector(&target, name(a), &[1.0, 0.0]);
    db.vector(&target, desc(a), &[1.0, 0.0]);
    assert_eq!(save(name(b), &[3.0, 4.0], 0.9), [SaveVectorsOutcome::Saved]);
    assert_eq!(
        save(name(b), &[3.0, 4.0], 0.0),
        [SaveVectorsOutcome::AlreadySaved]
    );
    assert!(entity_peers(&db, b).is_empty());
    assert_eq!(save(desc(b), &[0.0, 1.0], 0.5), [SaveVectorsOutcome::Saved]);
    assert_eq!(entity_peers(&db, b), [a]);
    assert_eq!(
        save(name(c), &[-1.0, 0.0], 0.0),
        [SaveVectorsOutcome::Saved]
    );
    assert_eq!(entity_peers(&db, c), [a, b]);
    assert_eq!(
        save(desc(c), &[-1.0, 0.0], 1.0),
        [SaveVectorsOutcome::Saved]
    );
    assert_eq!(entity_peers(&db, c), [a, b]);
}

#[test]
fn invalid_entity_similarity_floor_rejects_the_batch_and_valid_floors_preserve_claim_pairs() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let evidence = db.memory(scope, "source");
    let batch = [
        input(
            VectorSubjectId::Claim(db.claim(scope, "a", &[evidence])),
            &[&[1.0, 0.0]],
        ),
        input(
            VectorSubjectId::Claim(db.claim(scope, "b", &[evidence])),
            &[&[-1.0, 0.0]],
        ),
    ];
    let save = |floor| {
        db.save_vectors_with_options(
            &target(1),
            &batch,
            SaveVectorsOptions {
                entity_min_similarity: Some(floor),
            },
            &Cancel::new(),
        )
    };
    for floor in [-0.01, 1.01, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert!(matches!(
            save(floor),
            Err(Error::Invalid(Invalid {
                field: "entity_min_similarity",
                reason: InvalidReason::OutOfRange
            }))
        ));
    }
    assert_eq!(db.count("vector_target"), 0);
    assert_eq!(save(1.0).unwrap(), [SaveVectorsOutcome::Saved; 2]);
    assert_eq!(db.count("claim_candidate"), 1);
}

#[test]
fn entity_vectors_store_only_the_new_subjects_five_nearest_eligible_peers() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let foreign = db.scope("foreign");
    let cancel = Cancel::new();
    let primary = VectorTarget {
        max_chars: 64,
        ..target(1)
    };
    let secondary = VectorTarget {
        max_chars: 64,
        ..target(2)
    };
    let make_entity = |scope, name: &str| {
        let memory = db.memory(scope, name);
        let claim = db.claim(scope, name, &[memory]);
        (
            db.entity(scope, name, Some("description"), &[(claim, true)]),
            memory,
        )
    };
    let peers = (0..7)
        .map(|i| {
            let (entity, memory) = make_entity(scope, &format!("peer {i}"));
            let vector = if i == 0 { [0.0, -1.0] } else { [1.0, 1.0] };
            db.vector(&primary, VectorSubjectId::EntityName(entity), &vector);
            (entity, memory)
        })
        .collect::<Vec<_>>();
    let weak = VectorSubjectId::EntityName(peers[0].0);
    let (other_scope, _) = make_entity(foreign, "other scope");
    let (other_target, _) = make_entity(scope, "other target");
    let (other_field, _) = make_entity(scope, "other field");
    let (draft, _) = make_entity(scope, "draft");
    for (target, subject) in [
        (primary, VectorSubjectId::EntityName(other_scope)),
        (secondary, VectorSubjectId::EntityName(other_target)),
        (primary, VectorSubjectId::EntityDescription(other_field)),
    ] {
        db.vector(&target, subject, &[1.0, 0.0]);
    }
    db.write(&cancel, |writer| {
        writer.execute(
            "UPDATE entity SET known_from = NULL WHERE entity_id = ?",
            [draft],
        )?;
        // Seed a draft peer with a Vector because saving Vectors requires published Entities.
        let inserted = writer.execute(
            "INSERT INTO entity_vector(target_id, entity_row_id, field, chunk_index, start_char, end_char, embedding)
             SELECT ?1, row_id, 'name', 0, 0, length(name), ?2 FROM entity WHERE entity_id = ?3",
            params![primary.id, encode(&[1.0, 0.0]), draft],
        )?;
        assert_eq!(inserted, 1);
        Ok(())
    })
    .unwrap();

    let (fresh, _) = make_entity(scope, "new entity");
    let fresh_name = VectorSubjectId::EntityName(fresh);
    assert_eq!(
        db.save_vectors(&primary, &[input(fresh_name, &[&[1.0, 0.0]])], &cancel)
            .unwrap(),
        [SaveVectorsOutcome::Saved],
    );
    // The six equally close peers tie for five places. The first peer would
    // pick the new Entity if its own nearest neighbors were computed again.
    let nearest = peers[1..6]
        .iter()
        .map(|&(entity, _)| entity)
        .collect::<Vec<_>>();
    assert_eq!(entity_peers(&db, fresh), nearest);
    assert_eq!(
        db.save_vectors(&primary, &[input(weak, &[&[0.0, -1.0]])], &cancel)
            .unwrap(),
        [SaveVectorsOutcome::AlreadySaved],
    );
    assert_eq!(entity_peers(&db, fresh), nearest);

    let (removed, evidence) = peers[1];
    assert_eq!(db.forget(scope, &[evidence], &cancel).unwrap(), [evidence]);
    assert_eq!(entity_peers(&db, fresh), nearest[1..]);
    assert!(entity_peers(&db, removed).is_empty());

    assert_eq!(
        db.save_vectors(&secondary, &[input(fresh_name, &[&[1.0, 0.0]])], &cancel)
            .unwrap(),
        [SaveVectorsOutcome::Saved],
    );
    assert_eq!(
        entity_peers(&db, fresh),
        nearest[1..]
            .iter()
            .copied()
            .chain([other_target])
            .collect::<Vec<_>>(),
    );
}

#[test]
fn entity_vector_batches_use_previous_saves_and_the_best_pair_of_chunks() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let cancel = Cancel::new();
    let target = target(1);
    let memory = db.memory(scope, "evidence");
    let claim = db.claim(scope, "claim", &[memory]);
    let make_entity = |name: &str, text: &str| db.entity(scope, name, Some(text), &[(claim, true)]);
    let earlier = (0..6)
        .map(|i| {
            let entity = make_entity(&format!("peer {i}"), "one");
            db.vector(
                &target,
                VectorSubjectId::EntityDescription(entity),
                &[1.0, 1.0],
            );
            entity
        })
        .collect::<Vec<_>>();
    let wrong_length = make_entity("wrong vector length", "one");
    // Seed a stored peer whose dimensions would be rejected by save_vectors.
    db.write(&cancel, |writer| {
        let inserted = writer.execute(
            "INSERT INTO entity_vector(target_id, entity_row_id, field, chunk_index, start_char, end_char, embedding)
             SELECT ?1, row_id, 'description', 0, 0, length(description), ?2 FROM entity WHERE entity_id = ?3",
            params![target.id, encode(&[1.0]), wrong_length],
        )?;
        assert_eq!(inserted, 1);
        Ok(())
    })
    .unwrap();
    let query = make_entity("query", "one two");
    let peer = make_entity("peer", "two one");
    let rejected = make_entity("rejected", "one");
    let desc = VectorSubjectId::EntityDescription;
    assert_eq!(
        db.save_vectors(
            &target,
            &[
                input(desc(peer), &[&[-1.0, 0.0], &[0.0, -1.0]]),
                input(desc(rejected), &[&[0.0, 0.0]]),
                input(desc(query), &[&[0.0, 1.0], &[0.0, -1.0]]),
            ],
            &cancel,
        )
        .unwrap(),
        [
            SaveVectorsOutcome::Saved,
            SaveVectorsOutcome::Rejected(VectorRejection::NotComparable),
            SaveVectorsOutcome::Saved,
        ],
    );
    assert_eq!(
        entity_peers(&db, query),
        earlier[..4]
            .iter()
            .copied()
            .chain([peer])
            .collect::<Vec<_>>(),
    );
    assert!(entity_peers(&db, rejected).is_empty());
    assert!(entity_peers(&db, wrong_length).is_empty());
}

fn claim_candidates(db: &TestDb, source: crate::ClaimId) -> Vec<crate::ClaimId> {
    db.read(&Cancel::new(), |reader| {
        let mut select = reader.prepare(
            "SELECT candidate.claim_id FROM claim AS source
             JOIN claim_candidate AS c ON source.row_id = c.source_claim_row_id
             JOIN claim AS candidate ON candidate.row_id = c.candidate_claim_row_id
             WHERE source.claim_id = ? ORDER BY candidate.row_id",
        )?;
        Ok(select
            .query_map([source], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    })
    .unwrap()
}

#[test]
fn claim_pairs_point_from_the_later_utterance_to_the_earlier_one() {
    let target = target(1);
    for occurred_at in [Some(3_000), None] {
        for save_later_first in [true, false] {
            let db = TestDb::new();
            let scope = db.scope("local");
            let conversation = ConversationId::random();
            let evidence = |body, occurred_at| {
                db.memory_with(&TestMemory {
                    conversation_id: Some(conversation),
                    occurred_at,
                    ..TestMemory::new(scope, body)
                })
            };
            let first = evidence("first utterance", Some(1_000));
            let last = evidence("last utterance", occurred_at);
            let middle = evidence("middle utterance", Some(2_000));
            let later = db.claim(scope, "late", &[first, last]);
            let earlier = db.claim(scope, "old", &[middle]);

            let mut save_order = [later, earlier];
            if !save_later_first {
                save_order.reverse();
            }
            for claim in save_order {
                db.vector(&target, VectorSubjectId::Claim(claim), &[1.0, 0.0]);
            }

            assert_eq!(
                claim_candidates(&db, later),
                [earlier],
                "{occurred_at:?}, save later Claim first: {save_later_first}"
            );
            assert!(claim_candidates(&db, earlier).is_empty());
        }
    }
}

#[test]
fn claim_pairs_with_equal_utterance_times_point_from_the_larger_row() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let target = target(1);
    let evidence = db.memory_with(&TestMemory {
        occurred_at: Some(1_000),
        ..TestMemory::new(scope, "evidence")
    });
    let smaller = db.claim(scope, "one", &[evidence]);
    let larger = db.claim(scope, "two", &[evidence]);
    for claim in [larger, smaller] {
        db.vector(&target, VectorSubjectId::Claim(claim), &[1.0, 0.0]);
    }

    assert_eq!(claim_candidates(&db, larger), [smaller]);
    assert!(claim_candidates(&db, smaller).is_empty());
}

#[test]
fn a_claim_pair_is_not_added_against_an_existing_reverse_pair() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let target = target(1);
    let latest = db.memory_with(&TestMemory {
        occurred_at: Some(2_000),
        ..TestMemory::new(scope, "later utterance")
    });
    let earliest = db.memory_with(&TestMemory {
        occurred_at: Some(1_000),
        ..TestMemory::new(scope, "earlier utterance")
    });
    let later = db.claim(scope, "late", &[latest]);
    let earlier = db.claim(scope, "old", &[earliest]);
    db.vector(&target, VectorSubjectId::Claim(earlier), &[1.0, 0.0]);
    // Seed the direction that the current evidence would no longer produce.
    db.write(&Cancel::new(), |writer| {
        let inserted = writer.execute(
            "INSERT INTO claim_candidate(scope_id, source_claim_row_id, candidate_claim_row_id)
             SELECT source.scope_id, source.row_id, candidate.row_id
             FROM claim AS source CROSS JOIN claim AS candidate
             WHERE source.claim_id = ? AND candidate.claim_id = ?",
            params![earlier, later],
        )?;
        assert_eq!(inserted, 1);
        Ok(())
    })
    .unwrap();

    db.vector(&target, VectorSubjectId::Claim(later), &[1.0, 0.0]);
    assert_eq!(claim_candidates(&db, earlier), [later]);
    assert!(claim_candidates(&db, later).is_empty());
}

#[test]
fn a_memory_can_be_saved_between_comparison_and_vector_write() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let memory = db.memory(scope, "seed");
    let peer = db.claim(scope, "peer", &[memory]);
    let source = db.claim(scope, "new", &[memory]);
    let target = target(1);
    db.vector(&target, VectorSubjectId::Claim(peer), &[1.0, 0.0]);
    let cancel = Cancel::new();
    db.before_vector_write(move |core| {
        core.save(
            &SaveInput {
                scope_id: scope,
                speaker: None,
                body: "another Memory".into(),
                occurred_at: None,
                source_tag: None,
                conversation_id: None,
                dedupe_key: None,
            },
            &Cancel::new(),
        )
        .unwrap();
    });

    let batch = [input(VectorSubjectId::Claim(source), &[&[1.0, 0.0]])];
    assert_eq!(
        db.save_vectors(&target, &batch, &cancel).unwrap(),
        [SaveVectorsOutcome::Saved]
    );
    assert_eq!(
        db.save_vectors(&target, &batch, &cancel).unwrap(),
        [SaveVectorsOutcome::AlreadySaved]
    );
    assert_eq!(db.count("memory_input"), 2);
    assert_eq!(claim_candidates(&db, source), [peer]);
}

#[test]
fn forgetting_a_peer_between_comparison_and_write_leaves_its_slot_empty() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let target = target(1);
    let claim = VectorSubjectId::Claim;
    let peers: Vec<_> = (0..11)
        .map(|_| {
            let memory = db.memory(scope, "peer evidence");
            let peer = db.claim(scope, "peer", &[memory]);
            db.vector(&target, claim(peer), &[1.0, 0.0]);
            (peer, memory)
        })
        .collect();
    let source = db.claim(scope, "new", &[db.memory(scope, "source evidence")]);
    let removed = peers[0].1;
    db.before_vector_write(move |core| {
        assert_eq!(
            core.forget(scope, &[removed], &Cancel::new()).unwrap(),
            [removed]
        );
    });

    assert_eq!(
        db.save_vectors(
            &target,
            &[input(claim(source), &[&[1.0, 0.0]])],
            &Cancel::new()
        )
        .unwrap(),
        [SaveVectorsOutcome::Saved]
    );
    assert_eq!(
        claim_candidates(&db, source),
        peers[1..10]
            .iter()
            .map(|&(peer, _)| peer)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        db.query_i64("SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
}

#[test]
fn deleting_peer_vectors_between_comparison_and_write_skips_the_pair() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let target = target(1);
    let claim = VectorSubjectId::Claim;
    let memory = db.memory(scope, "evidence");
    let peer = db.claim(scope, "peer", &[memory]);
    let source = db.claim(scope, "new", &[memory]);
    db.vector(&target, claim(peer), &[1.0, 0.0]);
    db.before_vector_write(move |core| {
        assert_eq!(core.delete_vectors(target.id, &Cancel::new()).unwrap(), 1);
    });

    assert_eq!(
        db.save_vectors(
            &target,
            &[input(claim(source), &[&[1.0, 0.0]])],
            &Cancel::new()
        )
        .unwrap(),
        [SaveVectorsOutcome::Saved]
    );
    assert_eq!(db.count("claim"), 2);
    assert_eq!(db.count("claim_vector"), 1);
    assert_eq!(db.count("claim_candidate"), 0);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
}

#[test]
fn forgetting_a_prepared_subject_leaves_no_vector_or_pair_for_it() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let target = target(1);
    let removed = db.memory(scope, "removed evidence");
    let missing = VectorSubjectId::Claim(db.claim(scope, "old", &[removed]));
    let surviving =
        VectorSubjectId::Claim(db.claim(scope, "new", &[db.memory(scope, "kept evidence")]));
    db.before_vector_write(move |core| {
        assert_eq!(
            core.forget(scope, &[removed], &Cancel::new()).unwrap(),
            [removed]
        );
    });

    let batch = [
        input(missing, &[&[1.0, 0.0]]),
        input(missing, &[]),
        input(surviving, &[&[1.0, 0.0]]),
    ];
    assert_eq!(
        db.save_vectors(&target, &batch, &Cancel::new()).unwrap(),
        [
            SaveVectorsOutcome::Rejected(VectorRejection::SubjectMissing),
            SaveVectorsOutcome::Rejected(VectorRejection::SubjectMissing),
            SaveVectorsOutcome::Saved,
        ]
    );
    assert_eq!(db.count("claim_vector"), 1);
    assert_eq!(db.count("claim_candidate"), 0);
}

#[test]
fn deleting_saved_vectors_between_read_and_write_retries_the_whole_batch() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let target = target(1);
    let saved = db.memory(scope, "old");
    let missing = db.memory(scope, "new");
    let a = input(VectorSubjectId::Memory(saved), &[&[1.0, 0.0]]);
    let b = input(VectorSubjectId::Memory(missing), &[&[0.0, 1.0]]);
    let cancel = Cancel::new();
    assert_eq!(
        db.save_vectors(&target, std::slice::from_ref(&a), &cancel)
            .unwrap(),
        [SaveVectorsOutcome::Saved]
    );
    db.before_vector_write(move |core| {
        assert_eq!(core.delete_vectors(target.id, &Cancel::new()).unwrap(), 1);
    });

    // B comes first so a retry after writing B would report it as AlreadySaved.
    let batch = [b, a];
    assert_eq!(
        db.save_vectors(&target, &batch, &cancel).unwrap(),
        [SaveVectorsOutcome::Saved; 2]
    );
    assert_eq!(db.count("vector_target"), 1);
    assert_eq!(db.count("memory_vector"), 2);
    assert_eq!(
        db.save_vectors(&target, &batch, &cancel).unwrap(),
        [SaveVectorsOutcome::AlreadySaved; 2]
    );
}

#[test]
fn forgetting_an_already_saved_subject_between_read_and_write_rejects_it() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let target = target(1);
    let memory = db.memory(scope, "text");
    let batch = [input(VectorSubjectId::Memory(memory), &[&[1.0, 0.0]])];
    let cancel = Cancel::new();
    assert_eq!(
        db.save_vectors(&target, &batch, &cancel).unwrap(),
        [SaveVectorsOutcome::Saved]
    );
    db.before_vector_write(move |core| {
        assert_eq!(
            core.forget(scope, &[memory], &Cancel::new()).unwrap(),
            [memory]
        );
    });

    assert_eq!(
        db.save_vectors(&target, &batch, &cancel).unwrap(),
        [SaveVectorsOutcome::Rejected(
            VectorRejection::SubjectMissing
        )]
    );
    assert_eq!(db.count("memory_vector"), 0);
}

#[test]
fn chunk_order_preserves_stored_spans_and_candidate_pairs() {
    let target = target(1);
    let snapshot = |reverse| {
        let db = TestDb::new();
        let scope = db.scope("local");
        let memory = db.memory(scope, "evidence");
        let peer = db.claim(scope, "peer", &[memory]);
        let source = db.claim(scope, "one two", &[memory]);
        db.vector(&target, VectorSubjectId::Claim(peer), &[1.0, 0.0]);
        let mut batch = input(VectorSubjectId::Claim(source), &[&[1.0, 0.0], &[0.0, 1.0]]);
        if reverse {
            batch.vectors.reverse();
        }
        assert_eq!(
            db.save_vectors(&target, &[batch], &Cancel::new()).unwrap(),
            [SaveVectorsOutcome::Saved]
        );
        assert_eq!(claim_candidates(&db, source), [peer]);
        stored_chunks(&db, target.id, VectorSubject::Claim)
    };
    assert_eq!(snapshot(false), snapshot(true));
}

#[test]
fn duplicate_missing_and_out_of_range_chunk_indices_store_nothing() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let subject = VectorSubjectId::Memory(db.memory(scope, "one two"));
    let target = target(1);
    let cancel = Cancel::new();
    for indices in [&[0, 0][..], &[1], &[0, 2]] {
        let batch = [SubjectVectors {
            subject,
            vectors: indices
                .iter()
                .map(|&index| ChunkVector {
                    index,
                    vector: vec![1.0, 0.0],
                })
                .collect(),
        }];
        assert_eq!(
            db.save_vectors(&target, &batch, &cancel).unwrap(),
            [SaveVectorsOutcome::Rejected(VectorRejection::ChunkMismatch)],
            "{indices:?}",
        );
        assert_eq!(db.count("memory_vector"), 0);
        assert_eq!(db.count("vector_target"), 0);
    }
}

#[test]
fn repeated_subjects_see_only_successful_earlier_saves() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let subject = VectorSubjectId::Memory(db.memory(scope, "text"));
    let batch = [
        input(subject, &[]),
        input(subject, &[&[1.0, 0.0]]),
        input(subject, &[]),
    ];

    assert_eq!(
        db.save_vectors(&target(1), &batch, &Cancel::new()).unwrap(),
        [
            SaveVectorsOutcome::Rejected(VectorRejection::ChunkMismatch),
            SaveVectorsOutcome::Saved,
            SaveVectorsOutcome::AlreadySaved,
        ]
    );
    assert_eq!(db.count("memory_vector"), 1);
}

#[test]
fn concurrent_vector_saves_see_all_earlier_saves() {
    let target = target(1);
    for round in 1..=20 {
        let db = TestDb::new();
        let scope = db.scope("local");
        let memory = db.memory(scope, "evidence");
        let claims: Vec<_> = (0..11)
            .map(|_| VectorSubjectId::Claim(db.claim(scope, "text", &[memory])))
            .collect();
        let start = Barrier::new(2);
        let db = &db;
        let start = &start;
        std::thread::scope(|threads| {
            for half in [&claims[..5], &claims[5..]] {
                threads.spawn(move || {
                    let cancel = Cancel::new();
                    start.wait();
                    for &claim in half {
                        assert_eq!(
                            db.save_vectors(&target, &[input(claim, &[&[1.0, 0.0]])], &cancel)
                                .unwrap(),
                            [SaveVectorsOutcome::Saved],
                            "round {round}, Claim {claim:?}"
                        );
                    }
                });
            }
        });
        assert_eq!(db.count("claim_candidate"), 55, "round {round}");
    }
}

#[test]
fn claim_vectors_record_ten_nearest_eligible_peers_without_recalculating_old_sets() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let foreign = db.scope("foreign");
    let cancel = Cancel::new();
    let primary = VectorTarget {
        max_chars: 64,
        ..target(1)
    };
    let secondary = VectorTarget {
        max_chars: 64,
        ..target(2)
    };
    let claim = VectorSubjectId::Claim;
    let make_claim = |scope, text: &str| {
        let memory = db.memory(scope, text);
        (db.claim(scope, text, &[memory]), memory)
    };
    let peers: Vec<_> = (0..12)
        .map(|i| {
            let (id, memory) = make_claim(scope, &format!("peer {i}"));
            let vector = if i == 0 { [0.0, -1.0] } else { [1.0, 1.0] };
            db.vector(&primary, claim(id), &vector);
            (id, memory)
        })
        .collect();
    let foreign = make_claim(foreign, "foreign").0;
    let other_target = make_claim(scope, "other target").0;
    let draft = db.claim_with(&TestClaim {
        published: false,
        ..TestClaim::new(scope, "draft", &[db.memory(scope, "draft evidence")])
    });
    for (target, id) in [(primary, foreign), (secondary, other_target)] {
        db.vector(&target, claim(id), &[1.0, 0.0]);
    }
    // Seed a draft peer with a Vector because saving Vectors requires published Claims.
    db.write(&cancel, |writer| {
        let inserted = writer.execute(
            "INSERT INTO claim_vector(target_id, claim_row_id, chunk_index, start_char, end_char, embedding)
             SELECT ?1, row_id, 0, 0, length(text), ?2 FROM claim WHERE claim_id = ?3",
            params![primary.id, encode(&[1.0, 0.0]), draft],
        )?;
        assert_eq!(inserted, 1);
        Ok(())
    })
    .unwrap();

    let source = make_claim(scope, "new source").0;
    let source_vectors = input(claim(source), &[&[1.0, 0.0]]);
    assert_eq!(
        db.save_vectors(&primary, std::slice::from_ref(&source_vectors), &cancel)
            .unwrap(),
        [SaveVectorsOutcome::Saved],
    );
    let nearest = peers[1..11].iter().map(|&(id, _)| id).collect::<Vec<_>>();
    assert_eq!(claim_candidates(&db, source), nearest);
    assert_eq!(
        db.forget(scope, &[peers[1].1], &cancel).unwrap(),
        [peers[1].1]
    );
    assert_eq!(claim_candidates(&db, source), nearest[1..]);

    assert_eq!(
        db.save_vectors(
            &primary,
            &[
                source_vectors.clone(),
                input(claim(peers[0].0), &[&[0.0, -1.0]])
            ],
            &cancel
        )
        .unwrap(),
        [
            SaveVectorsOutcome::AlreadySaved,
            SaveVectorsOutcome::AlreadySaved
        ],
    );
    assert_eq!(claim_candidates(&db, source), nearest[1..]);

    // A different target can add a pair to the same source.
    assert_eq!(
        db.save_vectors(&secondary, &[source_vectors], &cancel)
            .unwrap(),
        [SaveVectorsOutcome::Saved],
    );
    let mut augmented = nearest[1..].to_vec();
    augmented.push(other_target);
    assert_eq!(claim_candidates(&db, source), augmented);
}

#[test]
fn claim_vector_batches_use_earlier_saves_and_the_best_comparable_chunk_pair() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let cancel = Cancel::new();
    let target = target(1);
    let memory = db.memory(scope, "evidence");
    let make_claim = |text: &str| db.claim(scope, text, &[memory]);
    let subject = VectorSubjectId::Claim;
    let existing: Vec<_> = (0..10)
        .map(|_| {
            let id = make_claim("one");
            db.vector(&target, subject(id), &[1.0, 1.0]);
            id
        })
        .collect();
    let incomparable = make_claim("one");
    // Seed a stored peer whose dimensions would be rejected by save_vectors.
    db.write(&cancel, |writer| {
        let inserted = writer.execute(
            "INSERT INTO claim_vector(target_id, claim_row_id, chunk_index, start_char, end_char, embedding)
             SELECT ?1, row_id, 0, 0, length(text), ?2 FROM claim WHERE claim_id = ?3",
            params![target.id, encode(&[1.0]), incomparable],
        )?;
        assert_eq!(inserted, 1);
        Ok(())
    })
    .unwrap();
    let peer = make_claim("one two");
    let query = make_claim("two one");
    let rejected = make_claim("one");
    assert_eq!(
        db.save_vectors(
            &target,
            &[
                input(subject(peer), &[&[-1.0, 0.0], &[0.0, -1.0]]),
                input(subject(rejected), &[&[0.0, 0.0]]),
                input(subject(query), &[&[-1.0, 1.0], &[0.0, -1.0]]),
            ],
            &cancel
        )
        .unwrap(),
        [
            SaveVectorsOutcome::Saved,
            SaveVectorsOutcome::Rejected(VectorRejection::NotComparable),
            SaveVectorsOutcome::Saved
        ]
    );
    assert_eq!(
        claim_candidates(&db, query),
        existing[..9]
            .iter()
            .copied()
            .chain([peer])
            .collect::<Vec<_>>(),
    );
}

#[test]
fn a_late_vector_for_an_old_claim_can_add_an_eleventh_candidate_to_a_newer_source() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let target = target(1);
    let evidence = |body, occurred_at| {
        db.memory_with(&TestMemory {
            occurred_at: Some(occurred_at),
            ..TestMemory::new(scope, body)
        })
    };
    let newest = db.claim(scope, "new", &[evidence("newest evidence", 3_000)]);
    let oldest = db.claim(scope, "old", &[evidence("oldest evidence", 1_000)]);
    let peer_evidence = evidence("peer evidence", 2_000);
    let peers: Vec<_> = (0..10)
        .map(|_| {
            let id = db.claim(scope, "peer", &[peer_evidence]);
            db.vector(&target, VectorSubjectId::Claim(id), &[0.0, 1.0]);
            id
        })
        .collect();
    db.vector(&target, VectorSubjectId::Claim(newest), &[1.0, 0.0]);
    assert_eq!(claim_candidates(&db, newest), peers);
    assert_eq!(
        db.save_vectors(
            &target,
            &[input(VectorSubjectId::Claim(oldest), &[&[1.0, 0.0]])],
            &Cancel::new()
        )
        .unwrap(),
        [SaveVectorsOutcome::Saved],
    );
    assert!(claim_candidates(&db, oldest).is_empty());
    assert_eq!(
        claim_candidates(&db, newest),
        std::iter::once(oldest).chain(peers).collect::<Vec<_>>(),
    );
}

#[test]
fn entity_vectors_apply_cosine_floor_and_use_one_best_member_per_other_profile() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let memory = db.memory(scope, "evidence");
    let claim = db.claim(scope, "claim", &[memory]);
    let make = |name: &str| db.entity(scope, name, Some("profile observation"), &[(claim, true)]);
    let same_profile = make("same profile");
    let weaker_member = make("weaker of two");
    let best_member = make("best of two");
    let below = make("below floor");
    let at = make("at floor");
    let above = make("above floor");
    let other_one = make("other one");
    let other_two = make("other two");
    let query = make("query");
    db.join_profile(query, same_profile);
    db.join_profile(best_member, weaker_member);
    let expected = [best_member, at, above, other_one, other_two];
    for (seed, field) in [
        (
            11,
            VectorSubjectId::EntityName as fn(EntityId) -> VectorSubjectId,
        ),
        (12, VectorSubjectId::EntityDescription),
    ] {
        let target = VectorTarget {
            max_chars: 64,
            ..target(seed)
        };
        for (member, vector) in [
            (same_profile, [1.0, 0.0]),
            (weaker_member, [0.9, 0.1]),
            (best_member, [0.95, 0.1]),
            (below, [2.999, 4.0]),
            (at, [3.0, 4.0]),
            (above, [3.001, 4.0]),
            (other_one, [1.0, 0.2]),
            (other_two, [1.0, 0.3]),
        ] {
            db.vector(&target, field(member), &vector);
        }
        db.vector(&target, field(query), &[1.0, 0.0]);
        assert_eq!(entity_peers(&db, query), expected);
    }
}
