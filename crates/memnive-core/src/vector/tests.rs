use rusqlite::params;
use std::sync::Barrier;

use crate::testing::{TestClaim, TestDb, entity_peers};
use crate::{
    ApiError, ApiErrorKind, Core, Embedder, LlmWorkQuery, SaveInput, VectorMark, VectorPolicy,
    VectorStep, VectorStepOutcome, VectorStepReport,
};

use super::math::encode;
use super::{
    Cancel, ChunkVector, EntityId, Error, Invalid, InvalidReason, MissingVectors,
    SaveVectorsOptions, SaveVectorsOutcome, ScopeId, SubjectVectors, TargetId, VectorChunk,
    VectorRejection, VectorSubject, VectorSubjectId, VectorTarget,
};

pub(super) fn target(value: u8) -> VectorTarget {
    VectorTarget {
        id: TargetId::from_bytes([value; 32]),
        dimensions: 2,
        max_chars: 4,
    }
}

pub(super) type Reply = std::result::Result<Vec<Vec<f32>>, ApiError>;

pub(super) fn embedder(reply: impl Fn(&[&str], &Cancel) -> Reply + Send + Sync) -> impl Embedder {
    struct Fake<F>(F);
    impl<F: Fn(&[&str], &Cancel) -> Reply + Send + Sync> Embedder for Fake<F> {
        fn target(&self) -> VectorTarget {
            target(1)
        }

        fn embed(&self, texts: &[&str], cancel: &Cancel) -> Reply {
            (self.0)(texts, cancel)
        }
    }
    Fake(reply)
}

pub(super) fn good(texts: &[&str], _: &Cancel) -> Reply {
    Ok(vec![vec![1.0, 0.0]; texts.len()])
}

pub(super) fn subjects(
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
            let details = statement.query_map(params![target.id, scope_json, 10_i64], |row| {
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
            "SEARCH s USING COVERING INDEX sqlite_autoindex_memory_input_2 (scope_id=?)",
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
        VectorSubject::EntityAlias => "entity_alias_vector WHERE target_id = ?",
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
    for ((subject, text), (first, last, _, _)) in
        subjects.into_iter().zip(texts).zip(expected_pieces)
    {
        let expected = vec![MissingVectors {
            subject,
            chunks: vec![
                VectorChunk {
                    index: 0,
                    text: first.to_owned(),
                },
                VectorChunk {
                    index: 1,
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
            VectorSubjectId::EntityAlias(_) => {
                "INSERT INTO entity_alias_vector(target_id, alias_row_id, chunk_index, start_char, end_char, embedding)
                 SELECT ?1, row_id, 0, 0, 4, ?2 FROM entity_alias WHERE alias_id = ?3"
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

    assert_eq!(count(100), 4);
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
fn an_oversized_grapheme_is_listed_in_scalar_chunks_and_saved() {
    let db = TestDb::new();
    let scope = db.scope("p");
    // One grapheme of two scalars, wider than the target's chunk size.
    let oversized = subjects(&db, scope, ["a\u{301}"; 4]);
    let target = VectorTarget {
        max_chars: 1,
        ..target(1)
    };
    let cancel = Cancel::new();

    for subject in oversized {
        let targets = db.count("vector_target");
        let listed = db
            .missing_vector_chunks(&target, subject.subject(), &[scope], 10, &cancel)
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0]
                .chunks
                .iter()
                .map(|chunk| chunk.text.as_str())
                .collect::<Vec<_>>(),
            ["a", "\u{301}"]
        );
        assert_eq!(db.count("vector_target"), targets, "listing reads only");
        assert_eq!(db.count("vector_failure"), 0, "listing reads only");

        let batch = [input(subject, &[&[1.0, 0.0], &[0.0, 1.0]])];
        assert_eq!(
            db.save_vectors(&target, &batch, &cancel).unwrap(),
            [SaveVectorsOutcome::Saved]
        );
        assert_eq!(
            stored_chunks(&db, target.id, subject.subject())
                .into_iter()
                .map(|(index, start, end, _)| (index, start, end))
                .collect::<Vec<_>>(),
            [(0, 0, 1), (1, 1, 2)]
        );
        assert!(pending(&db, &target, subject, &[scope], 10).is_empty());
    }
}

#[test]
fn an_oversized_grapheme_holds_back_judgment_work_until_its_vectors_are_saved() {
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

    let name = VectorSubjectId::EntityName(source);
    assert_eq!(pending(&db, &target, name, &[scope], 1), [name]);
    let batch = [input(name, &[&[1.0, 0.0], &[0.0, 1.0]])];
    assert_eq!(
        db.save_vectors(&target, &batch, &cancel).unwrap(),
        [SaveVectorsOutcome::Saved]
    );

    let ready = db.list_llm_work(query, &[scope], 1, &cancel).unwrap();
    assert_eq!(ready.work.len(), 1);
    assert!(ready.waiting_for_vectors.is_empty());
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
fn check_vector_target_validates_without_registering() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let valid = target(1);
    db.check_vector_target(&valid, &cancel).unwrap();
    for invalid in [
        VectorTarget {
            dimensions: 0,
            ..valid
        },
        VectorTarget {
            max_chars: 0,
            ..valid
        },
    ] {
        assert!(matches!(
            db.check_vector_target(&invalid, &cancel),
            Err(Error::Invalid(_))
        ));
    }
    assert_eq!(db.count("vector_target"), 0);
}

#[test]
fn check_vector_target_preserves_registered_parameters() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let subject = VectorSubjectId::Memory(db.memory(db.scope("p"), "text"));
    let original = target(1);
    db.mark_vector_failed(&original, subject, &cancel).unwrap();
    db.check_vector_target(&original, &cancel).unwrap();
    db.check_vector_target(&target(2), &cancel).unwrap();
    for changed in [
        VectorTarget {
            dimensions: 3,
            ..original
        },
        VectorTarget {
            max_chars: 5,
            ..original
        },
    ] {
        assert!(matches!(
            db.check_vector_target(&changed, &cancel),
            Err(Error::VectorTargetMismatch)
        ));
        assert_eq!(db.count("vector_target"), 1);
        db.check_vector_target(&original, &cancel).unwrap();
    }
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
fn alias_steps_embed_independent_subjects_without_creating_identity_candidates() {
    let db = TestDb::new();
    let scope = db.scope("aliases");
    let cancel = Cancel::new();
    let t = target(1);
    let [memory, claim, name, description] = subjects(&db, scope, ["a", "b", "c", "d"]);
    let VectorSubjectId::EntityName(owner) = name else {
        unreachable!()
    };
    let VectorSubjectId::Claim(id) = claim else {
        unreachable!()
    };
    let peer = db.entity(scope, "peer", None, &[(id, true)]);
    for subject in [
        memory,
        claim,
        name,
        description,
        VectorSubjectId::EntityName(peer),
    ] {
        db.mark_vector_failed(&t, subject, &cancel).unwrap();
    }
    let first = db.entity_alias(owner, "echo");
    let second = db.entity_alias(owner, "bell");
    let third = db.entity_alias(peer, "echo");
    let aliases = [first, second, third].map(VectorSubjectId::EntityAlias);
    assert_eq!(pending(&db, &t, aliases[0], &[scope], 10), aliases);
    let embed = embedder(|texts, cancel| {
        assert_eq!(texts, ["echo", "bell", "echo"]);
        good(texts, cancel)
    });
    let step = db
        .run_vector_step(
            &[scope],
            &embed,
            &|_, _| true,
            &VectorPolicy::default(),
            &cancel,
        )
        .unwrap();
    assert_eq!(
        step,
        VectorStep::Ran(VectorStepReport {
            scope_id: scope,
            subject: VectorSubject::EntityAlias,
            calls: 1,
            outcome: VectorStepOutcome::Saved {
                saved: 3,
                marked: vec![]
            }
        })
    );
    assert_eq!(
        stored_chunks(&db, t.id, VectorSubject::EntityAlias).len(),
        3
    );
    assert!(entity_peers(&db, owner).is_empty());
    assert_eq!(db.count("entity_candidate"), 0);
}

#[test]
fn alias_failures_and_vectors_are_scoped_to_one_alias_and_target() {
    let db = TestDb::new();
    let scope = db.scope("aliases");
    let cancel = Cancel::new();
    let claim = db.claim(scope, "a", &[db.memory(scope, "a")]);
    let owner = db.entity(scope, "a", None, &[(claim, true)]);
    let [saved, failed] =
        ["echo", "bell"].map(|name| VectorSubjectId::EntityAlias(db.entity_alias(owner, name)));
    let [a, b] = [target(1), target(2)];
    let summary = |id| {
        db.vector_failure_summary(id, VectorSubject::EntityAlias, scope, &cancel)
            .unwrap()
            .count
    };
    for t in [&a, &b] {
        db.mark_vector_failed(t, saved, &cancel).unwrap();
        db.mark_vector_failed(t, failed, &cancel).unwrap();
        assert_eq!(summary(t.id), 2);
        db.vector(t, saved, &[1.0, 0.0]);
        assert_eq!(summary(t.id), 1);
        assert!(pending(&db, t, failed, &[scope], 10).is_empty());
    }
    assert_eq!(db.delete_vectors(a.id, &cancel).unwrap(), 1);
    assert_eq!(summary(a.id), 0);
    assert_eq!(summary(b.id), 1);
    assert_eq!(pending(&db, &a, saved, &[scope], 10), [saved, failed]);
    assert_eq!(db.clear_vector_failures(b.id, &cancel).unwrap(), 1);
    assert_eq!(pending(&db, &b, saved, &[scope], 10), [failed]);
    assert_eq!(db.delete_vectors_except(None, &cancel).unwrap(), 1);
    assert_eq!(db.count("entity_alias_vector"), 0);
    assert_eq!(db.count("entity_alias_vector_failure"), 0);
    assert_eq!(db.count("entity_alias"), 2);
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
fn invalid_entity_similarity_floor_rejects_the_batch_and_valid_floors_save_claim_vectors() {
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
    assert_eq!(db.count("claim_vector"), 2);
}

#[test]
fn corrupt_peer_embedding_prevents_saving_new_entity_vectors() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let cancel = Cancel::new();
    let [_, _, peer, _] = subjects(&db, scope, ["p"; 4]);
    let [_, _, next, _] = subjects(&db, scope, ["n"; 4]);
    let target = target(1);
    db.vector(&target, peer, &[1.0, 0.0]);
    db.write(&cancel, |w| {
        w.execute("UPDATE entity_vector SET embedding = ?", [encode(&[1.0])])?;
        Ok(())
    })
    .unwrap();
    assert!(matches!(
        db.save_vectors(&target, &[input(next, &[&[1.0, 0.0]])], &cancel),
        Err(Error::Corrupt("incomparable stored Vector"))
    ));
    assert_eq!(db.count("entity_vector"), 1);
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
            "UPDATE entity SET known_from = NULL, environment_id = NULL WHERE entity_id = ?",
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
                environment_id: TestDb::DEFAULT_ENVIRONMENT,
                time_zone: None,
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
}

#[test]
fn forgetting_a_peer_between_comparison_and_write_leaves_its_slot_empty() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let target = target(1);
    let name = VectorSubjectId::EntityName;
    let entity = |memory, label: &str| {
        let claim = db.claim(scope, label, &[memory]);
        db.entity(scope, label, None, &[(claim, true)])
    };
    let peers: Vec<_> = (0..6)
        .map(|i| {
            let memory = db.memory(scope, "peer evidence");
            let peer = entity(memory, &format!("p{i}"));
            db.vector(&target, name(peer), &[1.0, 0.0]);
            (peer, memory)
        })
        .collect();
    let source = entity(db.memory(scope, "source evidence"), "new");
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
            &[input(name(source), &[&[1.0, 0.0]])],
            &Cancel::new()
        )
        .unwrap(),
        [SaveVectorsOutcome::Saved]
    );
    assert_eq!(
        entity_peers(&db, source),
        peers[1..5]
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
fn deleting_vectors_between_read_and_write_keeps_the_new_vector() {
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
    assert_eq!(
        db.query_i64("SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
}

#[test]
fn forgetting_a_prepared_subject_leaves_no_vector_for_it() {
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
        input(surviving, &[&[1.0, 0.0]]),
    ];
    assert_eq!(
        db.save_vectors(&target, &batch, &Cancel::new()).unwrap(),
        [
            SaveVectorsOutcome::Rejected(VectorRejection::SubjectMissing),
            SaveVectorsOutcome::Saved,
        ]
    );
    assert_eq!(db.count("claim_vector"), 1);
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
fn chunk_order_preserves_stored_spans() {
    let target = target(1);
    let snapshot = |reverse| {
        let db = TestDb::new();
        let scope = db.scope("local");
        let memory = db.memory(scope, "evidence");
        let source = db.claim(scope, "one two", &[memory]);
        let mut batch = input(VectorSubjectId::Claim(source), &[&[1.0, 0.0], &[0.0, 1.0]]);
        if reverse {
            batch.vectors.reverse();
        }
        assert_eq!(
            db.save_vectors(&target, &[batch], &Cancel::new()).unwrap(),
            [SaveVectorsOutcome::Saved]
        );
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
fn concurrent_vector_saves_see_all_earlier_saves() {
    let target = target(1);
    for round in 1..=20 {
        let db = TestDb::new();
        let scope = db.scope("local");
        let memory = db.memory(scope, "evidence");
        let claim = db.claim(scope, "text", &[memory]);
        // Distinct names give no name pairs, and each save keeps up to five
        // earlier peers, so all 15 pairs exist only if every save saw the others.
        let names: Vec<_> = ["amy", "bob", "cal", "dan", "eve", "fay"]
            .into_iter()
            .map(|name| VectorSubjectId::EntityName(db.entity(scope, name, None, &[(claim, true)])))
            .collect();
        assert_eq!(db.count("entity_candidate"), 0, "round {round}");
        let start = Barrier::new(2);
        let db = &db;
        let start = &start;
        std::thread::scope(|threads| {
            for half in names.chunks(3) {
                threads.spawn(move || {
                    let cancel = Cancel::new();
                    start.wait();
                    for &name in half {
                        assert_eq!(
                            db.save_vectors(&target, &[input(name, &[&[1.0, 0.0]])], &cancel)
                                .unwrap(),
                            [SaveVectorsOutcome::Saved],
                            "round {round}, Entity {name:?}"
                        );
                    }
                });
            }
        });
        assert_eq!(db.count("entity_candidate"), 15, "round {round}");
    }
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

#[test]
fn split_step_releases_the_database_during_embedding_and_matches_run() {
    let mut db = TestDb::new();
    let scope = db.scope("project");
    let _ = db.memory(scope, "abcdefgh");
    let target = target(1);
    let policy = VectorPolicy {
        texts_per_call: 1,
        ..Default::default()
    };
    let cancel = Cancel::new();
    let prepared = db
        .prepare_vector_step(&[scope], &target, &policy, &cancel)
        .unwrap()
        .unwrap();
    assert_eq!(prepared.scope_id(), scope);
    assert_eq!(prepared.subject(), VectorSubject::Memory);
    assert_eq!(prepared.target(), target);
    let path = db.db_path();
    db.close();

    let fake = embedder(|texts, cancel| {
        std::thread::scope(|threads| {
            threads.spawn(|| {
                let other = Core::open(&path).unwrap();
                assert!(
                    other
                        .prepare_vector_step(&[scope], &target, &policy, cancel)
                        .unwrap()
                        .is_some()
                );
            });
        });
        good(texts, cancel)
    });
    let completed = prepared.embed(&fake, &|_, _| true, &cancel).unwrap();
    assert_eq!(completed.calls(), 2);
    assert_eq!(completed.finished_report(), None);
    cancel.cancel();
    db.reopen();
    let report = db.commit_vector_step(&completed).unwrap();
    assert_eq!(report.calls, 2);
    assert_eq!(
        report.outcome,
        VectorStepOutcome::Saved {
            saved: 1,
            marked: vec![]
        }
    );
    let chunks = stored_chunks(&db, target.id, VectorSubject::Memory);
    let cancel = Cancel::new();
    assert!(
        db.prepare_vector_step(&[scope], &target, &policy, &cancel)
            .unwrap()
            .is_none()
    );

    assert_eq!(db.delete_vectors(target.id, &cancel).unwrap(), 2);
    let step = db
        .run_vector_step(&[scope], &embedder(good), &|_, _| true, &policy, &cancel)
        .unwrap();
    assert_eq!(step, VectorStep::Ran(report));
    assert_eq!(stored_chunks(&db, target.id, VectorSubject::Memory), chunks);
}

#[test]
fn split_step_discarded_after_deletion_while_closed() {
    let mut db = TestDb::new();
    let scope = db.scope("project");
    let target = target(1);
    let old = db.memory(scope, "old");
    db.vector(&target, VectorSubjectId::Memory(old), &[1.0, 0.0]);
    let _ = db.memory(scope, "new");
    let cancel = Cancel::new();
    let prepared = db
        .prepare_vector_step(&[scope], &target, &VectorPolicy::default(), &cancel)
        .unwrap()
        .unwrap();
    db.close();
    let completed = prepared
        .embed(&embedder(good), &|_, _| true, &cancel)
        .unwrap();
    {
        let other = Core::open(db.db_path()).unwrap();
        assert_eq!(other.delete_vectors(target.id, &cancel).unwrap(), 1);
    }
    db.reopen();
    let report = db.commit_vector_step(&completed).unwrap();
    assert_eq!(report.outcome, VectorStepOutcome::Stale);
    assert_eq!(db.count("memory_vector"), 0);
    assert_eq!(db.count("vector_target"), 0);
}

#[test]
fn split_step_checks_database_identity_and_target_registration_at_commit() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let id = db.memory(scope, "work");
    let cancel = Cancel::new();
    let complete = || {
        db.prepare_vector_step(&[scope], &target(1), &VectorPolicy::default(), &cancel)
            .unwrap()
            .unwrap()
            .embed(&embedder(good), &|_, _| true, &cancel)
            .unwrap()
    };
    let other = TestDb::new();
    assert_eq!(
        other.commit_vector_step(&complete()).unwrap().outcome,
        VectorStepOutcome::Stale
    );

    let completed = complete();
    let conflicting = VectorTarget {
        max_chars: 8,
        ..target(1)
    };
    db.mark_vector_failed(&conflicting, VectorSubjectId::Memory(id), &cancel)
        .unwrap();
    assert!(matches!(
        db.commit_vector_step(&completed),
        Err(Error::VectorTargetMismatch)
    ));
    assert_eq!(db.count("memory_vector"), 0);
}

#[test]
fn split_step_reports_denial_and_provider_failure_without_writes() {
    let mut db = TestDb::new();
    let scope = db.scope("project");
    let _ = db.memory(scope, "work");
    let cancel = Cancel::new();
    let before = db.last_write_at();
    let fake = embedder(|_, _| Err(ApiErrorKind::Timeout.into()));
    for (admit, calls, outcome) in [
        (false, 0, VectorStepOutcome::NotAdmitted),
        (
            true,
            1,
            VectorStepOutcome::ApiFailed(ApiErrorKind::Timeout.into()),
        ),
    ] {
        let prepared = db
            .prepare_vector_step(&[scope], &target(1), &VectorPolicy::default(), &cancel)
            .unwrap()
            .unwrap();
        db.close();
        let completed = prepared.embed(&fake, &|_, _| admit, &cancel).unwrap();
        assert_eq!(completed.calls(), calls);
        let report = completed.finished_report().unwrap();
        assert_eq!(
            report,
            VectorStepReport {
                scope_id: scope,
                subject: VectorSubject::Memory,
                calls,
                outcome,
            }
        );
        db.reopen();
        assert_eq!(db.commit_vector_step(&completed).unwrap(), report);
        assert_eq!(db.last_write_at(), before);
        assert_eq!(db.count("vector_target"), 0);
        assert_eq!(db.count("memory_vector"), 0);
        assert_eq!(db.count("vector_failure"), 0);
    }
}

#[test]
fn split_step_retries_and_probes_before_marking_failed_inputs() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let rejected = db.memory(scope, "bad");
    let zero = db.memory(scope, "zero");
    let cancel = Cancel::new();
    let fake = embedder(|texts, cancel| {
        if texts.contains(&"bad") {
            return Err(ApiErrorKind::HttpStatus(422).into());
        }
        if texts == ["zero"] {
            return Ok(vec![vec![0.0; 2]]);
        }
        assert_eq!(texts, [crate::api::PROBE_TEXT]);
        good(texts, cancel)
    });
    let prepared = db
        .prepare_vector_step(&[scope], &target(1), &VectorPolicy::default(), &cancel)
        .unwrap()
        .unwrap();
    let completed = prepared.embed(&fake, &|_, _| true, &cancel).unwrap();
    assert_eq!(db.count("vector_failure"), 0);
    let report = db.commit_vector_step(&completed).unwrap();
    assert_eq!(report.calls, 4);
    assert_eq!(
        report.outcome,
        VectorStepOutcome::Saved {
            saved: 0,
            marked: vec![
                (VectorSubjectId::Memory(zero), VectorMark::NotComparable),
                (
                    VectorSubjectId::Memory(rejected),
                    VectorMark::InputRejected(422)
                ),
            ],
        }
    );
    assert_eq!(db.count("vector_failure"), 2);
    assert_eq!(db.count("memory_vector"), 0);
}

#[test]
fn split_step_rejects_a_different_embedder_target_before_admission() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let _ = db.memory(scope, "work");
    let cancel = Cancel::new();
    let fake = embedder(|_, _| panic!("unexpected Embedding call"));
    for target in [
        target(2),
        VectorTarget {
            dimensions: 3,
            ..target(1)
        },
        VectorTarget {
            max_chars: 8,
            ..target(1)
        },
    ] {
        let prepared = db
            .prepare_vector_step(&[scope], &target, &VectorPolicy::default(), &cancel)
            .unwrap()
            .unwrap();
        assert!(matches!(
            prepared.embed(&fake, &|_, _| panic!("unexpected admission"), &cancel),
            Err(Error::Invalid(Invalid {
                field: "embedder.target",
                ..
            }))
        ));
    }
}

#[test]
fn split_step_is_stale_after_restoring_the_same_records() {
    let mut db = TestDb::new();
    let scope = db.scope("project");
    let _ = db.memory(scope, "good");
    let _ = db.memory(scope, "zero");
    let cancel = Cancel::new();
    let copy = db.directory().join("copy.db");
    db.backup(&copy, &cancel).unwrap();
    let prepared = db
        .prepare_vector_step(&[scope], &target(1), &VectorPolicy::default(), &cancel)
        .unwrap()
        .unwrap();
    db.close();
    let fake = embedder(|texts, _| {
        Ok(texts
            .iter()
            .map(|&text| {
                if text == "zero" {
                    vec![0.0; 2]
                } else {
                    vec![1.0; 2]
                }
            })
            .collect())
    });
    let completed = prepared.embed(&fake, &|_, _| true, &cancel).unwrap();
    Core::restore(db.db_path(), &copy).unwrap();
    db.reopen();
    assert_eq!(
        db.commit_vector_step(&completed).unwrap().outcome,
        VectorStepOutcome::Stale
    );
    assert_eq!(db.count("memory_vector"), 0);
    assert_eq!(db.count("vector_target"), 0);
    assert_eq!(db.count("vector_failure"), 0);
}

#[test]
fn split_step_retries_a_failed_write_without_embedding_again() {
    let mut db = TestDb::new();
    let scope = db.scope("project");
    let _ = db.memory(scope, "work");
    let cancel = Cancel::new();
    let completed = db
        .prepare_vector_step(&[scope], &target(1), &VectorPolicy::default(), &cancel)
        .unwrap()
        .unwrap()
        .embed(&embedder(good), &|_, _| true, &cancel)
        .unwrap();
    db.write(&cancel, |writer| {
        writer.execute_batch(
            "CREATE TEMP TRIGGER fail_save BEFORE INSERT ON memory_vector
             BEGIN SELECT raise(ABORT, 'failed save'); END",
        )?;
        Ok(())
    })
    .unwrap();
    assert!(matches!(
        db.commit_vector_step(&completed),
        Err(Error::Sqlite(_))
    ));
    assert_eq!(db.count("memory_vector"), 0);
    assert_eq!(db.count("vector_target"), 0);
    // Reopening drops the temporary trigger.
    db.reopen();
    let report = db.commit_vector_step(&completed).unwrap();
    assert_eq!(report.calls, 1);
    assert_eq!(
        report.outcome,
        VectorStepOutcome::Saved {
            saved: 1,
            marked: vec![]
        }
    );
    assert_eq!(db.count("memory_vector"), 1);
}
