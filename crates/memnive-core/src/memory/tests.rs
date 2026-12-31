use super::{
    EXPORT_MEMORIES_SQL, ExportPage, ExportPosition, ExportedMemory, SaveInput, SaveManyOutcome,
    content_hash,
};
use crate::db::known_at;
use crate::testing::{TestDb, TestMemory};
use crate::time::zone::system_time_zone;
use crate::{
    Cancel, ConversationId, Error, InputId, Invalid, InvalidReason, MAX_DEDUPE_KEYS, ScopeId,
};
use rusqlite::params;

fn input(scope_id: ScopeId, body: impl Into<String>) -> SaveInput {
    SaveInput {
        environment_id: TestDb::DEFAULT_ENVIRONMENT,
        time_zone: None,
        scope_id,
        speaker: None,
        body: body.into(),
        occurred_at: None,
        source_tag: None,
        conversation_id: None,
        dedupe_key: None,
    }
}

#[test]
fn export_query_walks_row_ids_without_sorting() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let details = db
        .read(&Cancel::new(), |reader| {
            let mut statement =
                reader.prepare_cached(&format!("EXPLAIN QUERY PLAN {EXPORT_MEMORIES_SQL}"))?;
            let details = statement
                .query_map(params![scope, 0_i64, 1_i64], |row| row.get::<_, String>(3))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(details)
        })
        .unwrap();

    assert_eq!(
        details,
        ["SEARCH memory_input USING INTEGER PRIMARY KEY (rowid>?)"],
        "expected a row ID range walk"
    );
    assert!(
        details.iter().all(|detail| !detail.contains("TEMP B-TREE")),
        "unexpected temporary sort in {details:#?}"
    );
}

#[test]
fn save_commits_the_verbatim_body_attributes_and_fts_row() {
    let mut db = TestDb::new();
    let scope = db.scope("project");
    let cancel = Cancel::new();
    let input = SaveInput {
        speaker: Some(" 葵 ".into()),
        occurred_at: Some(0),
        source_tag: Some(" capture ".into()),
        conversation_id: Some(ConversationId::random()),
        ..input(scope, "  lighthouse 🌊\r\n\n終わり\n ")
    };
    let id = db.save(&input, &cancel).unwrap();
    db.reopen();

    let memory = db.get(scope, id, &cancel).unwrap().unwrap();
    assert_eq!(memory.scope_id, scope);
    assert_eq!(memory.body, input.body);
    assert_eq!(memory.attributes.input_id, id);
    assert_eq!(memory.attributes.speaker, input.speaker);
    assert_eq!(memory.attributes.occurred_at, Some(0));
    assert_eq!(memory.attributes.source_tag, input.source_tag);
    assert_eq!(memory.attributes.saved_time_zone, system_time_zone());
    let (write_time, owner, conversation) = db
        .read(&cancel, |reader| {
            let (owner, conversation): (Option<String>, Option<ConversationId>) = reader
                .query_row(
                    "SELECT owner, conversation_id FROM memory_input WHERE input_id = ?",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
            Ok((known_at(reader, None)?, owner, conversation))
        })
        .unwrap();
    assert_eq!(memory.attributes.saved_at, write_time);
    assert_eq!(owner, input.speaker);
    assert_eq!(conversation, input.conversation_id);
    assert_eq!(
        db.query_i64(
            "SELECT count(*) FROM memory_input AS m JOIN memory_fts ON m.row_id = memory_fts.rowid
             WHERE memory_fts MATCH 'lighthouse'"
        ),
        1
    );
    assert_eq!(
        db.query_i64(
            "SELECT count(*) FROM memory_input WHERE dedupe_key IS NULL AND content_hash IS NULL"
        ),
        1
    );
}

#[test]
fn get_many_checks_the_scope_even_for_an_empty_batch() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    assert!(
        db.get_many(db.global_scope(), &[], &cancel)
            .unwrap()
            .is_empty()
    );
    let id = InputId::random();
    for ids in [&[][..], &[id]] {
        assert!(matches!(
            db.get_many(ScopeId::random(), ids, &cancel),
            Err(Error::UnknownScope)
        ));
    }
}

#[test]
fn get_many_returns_only_requested_memories_in_scope_once() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let cancel = Cancel::new();
    let first = db.memory(scope, "first");
    let second = db.memory(scope, "second");
    let _ = db.memory(scope, "unrequested");
    let other = db.memory(db.scope("other"), "other");
    let ids = [second, other, InputId::random(), first, second];
    let memories = db.get_many(scope, &ids, &cancel).unwrap();
    assert_eq!(memories.len(), 2);
    for id in [first, second] {
        assert!(memories.contains(&db.get(scope, id, &cancel).unwrap().unwrap()));
    }
}

#[test]
fn get_many_deduplicates_across_chunks() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let cancel = Cancel::new();
    let inputs = vec![input(scope, "memory"); 501];
    let mut ids: Vec<_> = db
        .save_many(&inputs, &cancel)
        .unwrap()
        .into_iter()
        .map(|outcome| {
            let SaveManyOutcome::Saved(id) = outcome else {
                panic!("unexpected save outcome {outcome:?}");
            };
            id
        })
        .collect();
    ids.sort_unstable();
    let mut requested = ids.clone();
    requested.push(ids[499]);
    let mut found: Vec<_> = db
        .get_many(scope, &requested, &cancel)
        .unwrap()
        .into_iter()
        .map(|memory| memory.attributes.input_id)
        .collect();
    found.sort_unstable();
    assert_eq!(found, ids);
}

#[test]
fn save_accepts_scalar_limits_whitespace_and_reads_the_whole_body() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let cancel = Cancel::new();
    let max_body = format!("{}😀", " ".repeat(1_048_575));
    let input = SaveInput {
        speaker: Some("😀".repeat(128)),
        source_tag: Some("界".repeat(500)),
        ..input(scope, max_body)
    };
    let id = db.save(&input, &cancel).unwrap();
    let memory = db.get(scope, id, &cancel).unwrap().unwrap();
    assert_eq!(memory.body, input.body);
    assert_eq!(memory.attributes.speaker, input.speaker);
    assert_eq!(memory.attributes.source_tag, input.source_tag);

    let whitespace = SaveInput {
        body: " \n\t".into(),
        ..input
    };
    let whitespace_id = db.save(&whitespace, &cancel).unwrap();
    assert_ne!(id, whitespace_id);
    assert_eq!(
        db.get(scope, whitespace_id, &cancel).unwrap().unwrap().body,
        whitespace.body
    );
    assert_eq!(db.count("memory_fts"), 2);
}

#[test]
fn save_rejects_each_invalid_field_and_unknown_scope() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let cancel = Cancel::new();
    let valid = input(scope, "x");
    for (field, max) in [("body", 1_048_576), ("speaker", 128), ("source_tag", 500)] {
        for (text, reason) in [
            (String::new(), InvalidReason::Empty),
            ("x\0y".into(), InvalidReason::ContainsNul),
            ("😀".repeat(max + 1), InvalidReason::TooLong),
        ] {
            let mut invalid = valid.clone();
            match field {
                "body" => invalid.body = text,
                "speaker" => invalid.speaker = Some(text),
                "source_tag" => invalid.source_tag = Some(text),
                _ => unreachable!("the test only enumerates text fields"),
            }
            assert!(
                matches!(
                    db.save(&invalid, &cancel),
                    Err(Error::Invalid(got)) if got == Invalid::new(field, reason)
                ),
                "{field} {reason:?}"
            );
        }
    }
    let negative_time = SaveInput {
        occurred_at: Some(-1),
        ..valid.clone()
    };
    assert!(matches!(
        db.save(&negative_time, &cancel),
        Err(Error::Invalid(Invalid {
            field: "occurred_at",
            reason: InvalidReason::OutOfRange
        }))
    ));
    assert!(matches!(
        db.save(&input(ScopeId::random(), "unknown"), &cancel),
        Err(Error::UnknownScope)
    ));
    assert_eq!(db.count("memory_input"), 0);
    assert_eq!(db.count("memory_fts"), 0);
}

#[test]
fn save_rejects_a_conversation_id_used_as_an_input_id_in_the_same_scope() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let cancel = Cancel::new();
    let existing = db.memory(scope, "existing input");
    let reserved = SaveInput {
        conversation_id: Some(ConversationId::from_bytes(*existing.as_bytes())),
        ..input(scope, "new input")
    };
    assert!(matches!(
        db.save(&reserved, &cancel),
        Err(Error::Invalid(Invalid {
            field: "conversation_id",
            reason: InvalidReason::Reserved
        }))
    ));
    assert_eq!(db.count("memory_input"), 1);
}

#[test]
fn save_accepts_a_conversation_id_used_as_an_input_id_in_another_scope() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let other = db.scope("other");
    let cancel = Cancel::new();
    let existing = db.memory(scope, "existing input");
    let conversation = ConversationId::from_bytes(*existing.as_bytes());
    let new = SaveInput {
        conversation_id: Some(conversation),
        ..input(other, "new input")
    };
    let id = db.save(&new, &cancel).unwrap();
    let page = db.export_memories(other, 1, None, &cancel).unwrap();
    assert_eq!(page.memories[0].attributes.input_id, id);
    assert_eq!(
        page.memories[0].attributes.conversation_id,
        Some(conversation)
    );
}

#[test]
fn save_dedupes_by_scope_and_hashes_every_content_field() {
    use sha2::{Digest, Sha256};

    let db = TestDb::new();
    let scope = db.scope("project");
    let other = db.scope("other");
    let cancel = Cancel::new();
    let first = SaveInput {
        dedupe_key: Some(b"request-A".to_vec()),
        ..input(scope, "note")
    };
    let id = db.save(&first, &cancel).unwrap();
    assert_eq!(db.save(&first, &cancel).unwrap(), id);

    let stored = db
        .read(&cancel, |reader| {
            Ok(reader.query_row(
                "SELECT dedupe_key, content_hash FROM memory_input WHERE input_id = ?",
                [id],
                |row| Ok((row.get::<_, [u8; 32]>(0)?, row.get::<_, [u8; 32]>(1)?)),
            )?)
        })
        .unwrap();
    let key_hash: [u8; 32] = Sha256::digest(b"request-A").into();
    assert_eq!(stored, (key_hash, content_hash(&first)));
    assert_ne!(
        stored.1,
        content_hash(&SaveInput {
            speaker: Some(String::new()),
            ..first.clone()
        })
    );

    for different in [
        SaveInput {
            speaker: Some("Aoi".into()),
            ..first.clone()
        },
        SaveInput {
            body: "note\n".into(),
            ..first.clone()
        },
        SaveInput {
            occurred_at: Some(0),
            ..first.clone()
        },
        SaveInput {
            source_tag: Some("capture".into()),
            ..first.clone()
        },
        SaveInput {
            conversation_id: Some(ConversationId::random()),
            ..first.clone()
        },
    ] {
        assert!(matches!(db.save(&different, &cancel), Err(Error::Conflict)));
    }
    let cross_scope = SaveInput {
        scope_id: other,
        body: "other content".into(),
        ..first
    };
    assert_ne!(db.save(&cross_scope, &cancel).unwrap(), id);
    assert_eq!(db.count("memory_input"), 2);
    assert_eq!(db.count("memory_fts"), 2);
}

#[test]
fn save_observed_now_takes_the_saved_time_and_a_resend_returns_the_first_id() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let cancel = Cancel::new();
    let times = |id: InputId| -> (Option<i64>, i64) {
        db.read(&cancel, |reader| {
            Ok(reader.query_row(
                "SELECT occurred_at, saved_at FROM memory_input WHERE input_id = ?",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .unwrap()
    };
    let unstated = SaveInput {
        dedupe_key: Some(b"request-A".to_vec()),
        ..input(scope, "note")
    };
    let id = db.save_observed_now(&unstated, &cancel).unwrap();
    let (occurred, saved) = times(id);
    assert_eq!(occurred, Some(saved));
    // The saved time is not content: a resend finds the first input.
    assert_eq!(db.save_observed_now(&unstated, &cancel).unwrap(), id);
    assert_eq!(times(id), (occurred, saved));

    let stated = SaveInput {
        occurred_at: Some(7),
        dedupe_key: Some(b"request-B".to_vec()),
        ..input(scope, "note")
    };
    let id = db.save_observed_now(&stated, &cancel).unwrap();
    assert_eq!(times(id).0, Some(7));
}

#[test]
fn retries_reuse_the_original_conversation_including_null_only_when_requested() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let cancel = Cancel::new();
    let a = Some(ConversationId::random());
    let b = Some(ConversationId::random());
    for (key, original, incoming) in [(1, a, b), (2, None, b), (3, a, None)] {
        let mut note = SaveInput {
            conversation_id: original,
            dedupe_key: Some(vec![key]),
            ..input(scope, "note")
        };
        let id = db.save_observed_now(&note, &cancel).unwrap();
        note.conversation_id = incoming;
        assert!(matches!(
            db.save_observed_now(&note, &cancel),
            Err(Error::Conflict)
        ));
        assert_eq!(
            db.save_observed_now_reusing_conversation(&note, &cancel)
                .unwrap(),
            id
        );
        let memory = db.get(scope, id, &cancel).unwrap().unwrap();
        assert_eq!(memory.attributes.conversation_id, original);
    }
}

#[test]
fn reusing_a_conversation_still_compares_every_other_content_field() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let cancel = Cancel::new();
    let save = |note: &SaveInput| db.save_observed_now_reusing_conversation(note, &cancel);
    let mut retry = SaveInput {
        conversation_id: Some(ConversationId::random()),
        dedupe_key: Some(vec![1]),
        ..input(scope, "note")
    };
    let id = save(&retry).unwrap();
    let saved = db
        .get(scope, id, &cancel)
        .unwrap()
        .unwrap()
        .attributes
        .saved_at;
    retry.conversation_id = None;
    assert_eq!(save(&retry).unwrap(), id);
    for changed in [
        SaveInput {
            body: "other".into(),
            ..retry.clone()
        },
        SaveInput {
            speaker: Some("Aoi".into()),
            ..retry.clone()
        },
        SaveInput {
            source_tag: Some("capture".into()),
            ..retry.clone()
        },
        SaveInput {
            occurred_at: Some(saved),
            ..retry
        },
    ] {
        assert!(matches!(save(&changed), Err(Error::Conflict)));
    }
}

#[test]
fn reusing_a_conversation_checks_reserved_ids_before_deduplication_and_ownership_after() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let cancel = Cancel::new();
    let save = |note: &SaveInput| db.save_observed_now_reusing_conversation(note, &cancel);
    let mut note = SaveInput {
        conversation_id: Some(ConversationId::random()),
        dedupe_key: Some(vec![1]),
        ..input(scope, "note")
    };
    let id = save(&note).unwrap();
    let second_env = db.environment("second");
    let other_conversation = Some(ConversationId::random());
    // Seed a conversation owned by the second environment.
    let other_env_note = SaveInput {
        environment_id: second_env,
        conversation_id: other_conversation,
        dedupe_key: None,
        ..input(scope, "other")
    };
    save(&other_env_note).unwrap();

    // Matching key succeeds across environments and even with a conversation
    // owned by another environment because ownership is checked after dedupe.
    note.environment_id = second_env;
    assert_eq!(save(&note).unwrap(), id);
    note.environment_id = input(scope, "note").environment_id;
    note.conversation_id = other_conversation;
    assert_eq!(save(&note).unwrap(), id);

    // An unseen key targeting a conversation owned by another environment fails.
    let new_key_foreign_conversation = SaveInput {
        dedupe_key: Some(vec![2]),
        ..note.clone()
    };
    assert!(matches!(
        save(&new_key_foreign_conversation),
        Err(Error::Invalid(Invalid {
            field: "conversation_id",
            reason: InvalidReason::Reserved
        }))
    ));

    // Reserved input ID checks still run before deduplication.
    note.conversation_id = Some(ConversationId::from_bytes(*id.as_bytes()));
    assert!(matches!(
        save(&note),
        Err(Error::Invalid(Invalid {
            field: "conversation_id",
            reason: InvalidReason::Reserved
        }))
    ));
}

#[test]
fn forgetting_removes_the_conversation_used_for_retries() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let cancel = Cancel::new();
    let save = |note: &SaveInput| db.save_observed_now_reusing_conversation(note, &cancel);
    let mut note = SaveInput {
        conversation_id: Some(ConversationId::random()),
        dedupe_key: Some(vec![1]),
        ..input(scope, "note")
    };
    let id = save(&note).unwrap();
    assert_eq!(db.forget(scope, &[id], &cancel).unwrap(), [id]);
    note.conversation_id = Some(ConversationId::random());
    let new_id = save(&note).unwrap();
    assert_ne!(new_id, id);
    let memory = db.get(scope, new_id, &cancel).unwrap().unwrap();
    assert_eq!(memory.attributes.conversation_id, note.conversation_id);
    assert_eq!(
        memory.attributes.occurred_at,
        Some(memory.attributes.saved_at)
    );
}

#[test]
fn dedupe_scopes_returns_live_scopes_in_order_for_each_input_key() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let cancel = Cancel::new();
    let mut scopes = [db.scope("project"), db.scope("other")];
    scopes.sort_unstable();
    let [first, second] = scopes;
    let shared = vec![0, 255];
    let unique = Vec::new();
    for (scope, key) in [(second, &shared), (first, &shared), (second, &unique)] {
        db.save(
            &SaveInput {
                dedupe_key: Some(key.clone()),
                ..input(scope, "note")
            },
            &cancel,
        )
        .unwrap();
    }
    let keys = [unique, shared.clone(), vec![42], shared];
    assert_eq!(
        db.dedupe_scopes(&keys, &cancel).unwrap(),
        [vec![second], scopes.to_vec(), vec![], scopes.to_vec()]
    );
    let borrowed_keys: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
    assert_eq!(
        db.dedupe_scopes(&borrowed_keys, &cancel).unwrap(),
        db.dedupe_scopes(&keys, &cancel).unwrap()
    );
    db.delete_scope(second, &cancel).unwrap();
    assert_eq!(db.count("memory_input"), 3);
    assert_eq!(
        db.dedupe_scopes(&keys, &cancel).unwrap(),
        [vec![], vec![first], vec![], vec![first]]
    );
}

#[test]
fn dedupe_scopes_converts_each_key_once_across_a_deletion() {
    struct Key<F>(F);
    impl<F: Fn()> AsRef<[u8]> for Key<F> {
        fn as_ref(&self) -> &[u8] {
            (self.0)();
            b"shared"
        }
    }

    let db = TestDb::new();
    let scope = db.scope("deleted");
    let cancel = Cancel::new();
    let mut saved = input(scope, "memory");
    saved.dedupe_key = Some(b"shared".to_vec());
    db.save(&saved, &cancel).unwrap();

    let calls = std::cell::Cell::new(0);
    let key = Key(|| {
        let previous = calls.replace(calls.get() + 1);
        if previous == 0 {
            db.delete_scope(scope, &cancel).unwrap();
        }
    });
    assert_eq!(db.dedupe_scopes(&[key], &cancel).unwrap(), [vec![]]);
    assert_eq!(calls.get(), 1);
}

#[test]
fn dedupe_scopes_checks_the_batch_limit_and_cancellation() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let keys = vec![vec![42]; MAX_DEDUPE_KEYS + 1];
    assert!(
        db.dedupe_scopes::<Vec<u8>>(&[], &cancel)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db.dedupe_scopes(&keys[..MAX_DEDUPE_KEYS], &cancel).unwrap(),
        vec![Vec::<ScopeId>::new(); MAX_DEDUPE_KEYS]
    );
    assert!(matches!(
        db.dedupe_scopes(&keys, &cancel),
        Err(Error::Invalid(Invalid {
            field: "keys",
            reason: InvalidReason::TooLong
        }))
    ));
    cancel.cancel();
    assert!(matches!(
        db.dedupe_scopes(&keys[..1], &cancel),
        Err(Error::Cancelled)
    ));
}

#[test]
#[ignore = "times 50,000 dedupe keys across 30 Scopes"]
fn dedupe_scopes_perf() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scopes: Vec<_> = (0..30).map(|i| db.scope(&format!("scope-{i}"))).collect();
    let keys: Vec<_> = (0..50_000_u32).map(|i| i.to_le_bytes().to_vec()).collect();
    let inputs: Vec<_> = keys
        .iter()
        .zip(scopes.iter().cycle())
        .map(|(key, &scope)| SaveInput {
            dedupe_key: Some(key.clone()),
            ..input(scope, "note")
        })
        .collect();
    for batch in inputs.chunks(MAX_DEDUPE_KEYS) {
        db.save_many(batch, &cancel).unwrap();
    }
    let rows = db.count("memory_input");
    assert_eq!(rows, 50_000);
    let start = std::time::Instant::now();
    let mut results = Vec::with_capacity(keys.len());
    for batch in keys.chunks(MAX_DEDUPE_KEYS) {
        results.extend(db.dedupe_scopes(batch, &cancel).unwrap());
    }
    let elapsed = start.elapsed();
    println!(
        "dedupe_scopes: {} keys, {} scopes, {rows} memory_input rows, {elapsed:?}",
        keys.len(),
        scopes.len()
    );
    assert_eq!(results.len(), keys.len());
    for (found, scope) in results.iter().zip(scopes.iter().cycle()) {
        assert_eq!(found.as_slice(), std::slice::from_ref(scope));
    }
}

#[test]
fn save_many_returns_input_order_and_shares_one_commit() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let cancel = Cancel::new();
    let first = SaveInput {
        dedupe_key: Some(vec![]),
        ..input(scope, "first")
    };
    let different = SaveInput {
        body: "different".into(),
        ..first.clone()
    };
    let outcomes = db
        .save_many(
            &[
                input(scope, ""),
                first.clone(),
                different,
                first,
                input(scope, "last"),
            ],
            &cancel,
        )
        .unwrap();
    let [
        SaveManyOutcome::Invalid(invalid),
        SaveManyOutcome::Saved(first),
        SaveManyOutcome::Conflict,
        SaveManyOutcome::Duplicate(duplicate),
        SaveManyOutcome::Saved(last),
    ] = outcomes.as_slice()
    else {
        panic!("unexpected save_many result {outcomes:?}");
    };
    assert_eq!(*invalid, Invalid::new("body", InvalidReason::Empty));
    assert_eq!(first, duplicate);
    assert_ne!(first, last);
    let first = db.get(scope, *first, &cancel).unwrap().unwrap();
    let last = db.get(scope, *last, &cancel).unwrap().unwrap();
    assert_eq!(first.body, "first");
    assert_eq!(last.body, "last");
    assert_eq!(first.attributes.saved_at, last.attributes.saved_at);
    assert_eq!(db.count("memory_input"), 2);
    assert_eq!(db.count("memory_fts"), 2);
}

#[test]
fn save_many_skips_only_the_input_with_an_unknown_scope() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let cancel = Cancel::new();
    let known = input(scope, "first");
    let unknown = input(ScopeId::random(), "unknown");
    let outcomes = db
        .save_many(&[known.clone(), unknown.clone(), known], &cancel)
        .unwrap();
    assert!(matches!(
        outcomes[..],
        [
            SaveManyOutcome::Saved(_),
            SaveManyOutcome::Invalid(Invalid {
                field: "scope_id",
                reason: InvalidReason::Unknown
            }),
            SaveManyOutcome::Saved(_),
        ]
    ));
    assert_eq!(db.count("memory_input"), 2);
    assert_eq!(db.count("memory_fts"), 2);
    // `save` still reports it as an unknown Scope.
    assert!(matches!(
        db.save(&unknown, &cancel),
        Err(Error::UnknownScope)
    ));
}

#[test]
fn get_checks_both_scope_and_id() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let other = db.scope("other");
    let id = db.memory_with(&TestMemory::new(scope, "only in project"));
    let cancel = Cancel::new();
    assert_eq!(db.get(other, id, &cancel).unwrap(), None);
    assert_eq!(db.get(scope, InputId::random(), &cancel).unwrap(), None);
    assert!(matches!(
        db.get(ScopeId::random(), id, &cancel),
        Err(Error::UnknownScope)
    ));
}

#[test]
fn export_pages_in_row_order_with_full_attributes() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let other = db.scope("other");
    let cancel = Cancel::new();
    let saved = TestMemory {
        speaker: Some("葵"),
        occurred_at: Some(100),
        source_tag: Some(" capture "),
        conversation_id: Some(ConversationId::random()),
        saved_time_zone: "Asia/Tokyo",
        ..TestMemory::new(scope, " first\r\n ")
    };
    let first = db.memory_with(&saved);
    let _ = db.memory_with(&TestMemory::new(other, "other"));
    let second = db.memory_with(&TestMemory {
        occurred_at: Some(0),
        ..TestMemory::new(scope, "second")
    });
    let third = db.memory_with(&TestMemory::new(scope, "third"));
    let page = db.export_memories(scope, 1, None, &cancel).unwrap();
    assert_eq!(
        page.memories,
        [ExportedMemory {
            attributes: db.get(scope, first, &cancel).unwrap().unwrap().attributes,
            body: saved.body.into(),
        }]
    );
    let next = page.next.unwrap();
    assert_eq!(Some(next.to_i64()), db.memory_row(first));
    let page = db
        .export_memories(
            scope,
            2,
            Some(ExportPosition::from_i64(next.to_i64())),
            &cancel,
        )
        .unwrap();
    let ids: Vec<_> = page
        .memories
        .iter()
        .map(|memory| memory.attributes.input_id)
        .collect();
    assert_eq!(ids, [second, third]);
    assert_eq!(page.next, None);

    let empty = db.scope("empty");
    assert_eq!(
        db.export_memories(empty, 100, None, &cancel).unwrap(),
        ExportPage {
            memories: vec![],
            next: None
        }
    );
    for limit in [0, 101] {
        assert!(
            matches!(
                db.export_memories(scope, limit, None, &cancel),
                Err(Error::Invalid(Invalid {
                    field: "limit",
                    reason: InvalidReason::OutOfRange
                }))
            ),
            "limit {limit}"
        );
    }
    assert!(matches!(
        db.export_memories(ScopeId::random(), 1, None, &cancel),
        Err(Error::UnknownScope)
    ));
}

#[test]
fn saves_check_the_conversation_environment_after_deduplication() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("one");
    let second = db.environment("second");
    let base = SaveInput {
        environment_id: second,
        conversation_id: Some(ConversationId::random()),
        dedupe_key: Some(vec![42]),
        time_zone: Some("Pacific/Auckland".into()),
        ..input(scope, "one")
    };
    let unknown = Invalid::new("environment_id", InvalidReason::Unknown);
    let malformed = Invalid::new("time_zone", InvalidReason::Malformed);
    let reserved = Invalid::new("conversation_id", InvalidReason::Reserved);
    let bad_id = SaveInput {
        environment_id: crate::EnvironmentId::random(),
        ..base.clone()
    };
    let bad_zone = SaveInput {
        time_zone: Some("missing/zone".into()),
        ..base.clone()
    };
    assert!(matches!(db.save(&bad_id, &cancel), Err(Error::Invalid(e)) if e == unknown));
    assert!(matches!(db.save(&bad_zone, &cancel), Err(Error::Invalid(e)) if e == malformed));
    let other_device = SaveInput {
        environment_id: TestDb::DEFAULT_ENVIRONMENT,
        ..base.clone()
    };
    let next = SaveInput {
        time_zone: None,
        dedupe_key: None,
        ..base.clone()
    };
    let results = db
        .save_many(
            &[base.clone(), bad_id, bad_zone, other_device.clone(), next],
            &cancel,
        )
        .unwrap();
    let [
        SaveManyOutcome::Saved(first),
        SaveManyOutcome::Invalid(a),
        SaveManyOutcome::Invalid(b),
        SaveManyOutcome::Duplicate(duplicate),
        SaveManyOutcome::Saved(next),
    ] = results.as_slice()
    else {
        panic!("unexpected outcomes: {results:?}")
    };
    assert_eq!((*a, *b), (unknown, malformed));
    assert_eq!(duplicate, first);
    let reserved_id = SaveInput {
        conversation_id: Some(ConversationId::from_bytes(*first.as_bytes())),
        ..other_device.clone()
    };
    assert!(matches!(db.save(&reserved_id, &cancel), Err(Error::Invalid(e)) if e == reserved));
    let conflict = SaveInput {
        body: "changed".into(),
        ..other_device.clone()
    };
    assert!(matches!(db.save(&conflict, &cancel), Err(Error::Conflict)));
    for dedupe_key in [None, Some(vec![43])] {
        let new = SaveInput {
            dedupe_key,
            ..other_device.clone()
        };
        assert!(matches!(db.save(&new, &cancel), Err(Error::Invalid(e)) if e == reserved));
    }
    let attributes = |id| db.get(scope, id, &cancel).unwrap().unwrap().attributes;
    assert_eq!(attributes(*first).saved_time_zone, "Pacific/Auckland");
    assert_eq!(attributes(*next).saved_time_zone, system_time_zone());
    let exported = db.export_memories(scope, 10, None, &cancel).unwrap();
    assert_eq!(exported.memories.len(), 2);
    assert!(
        exported
            .memories
            .iter()
            .all(|m| m.attributes.environment_id == second)
    );
    let another_scope = SaveInput {
        scope_id: db.scope("two"),
        ..other_device
    };
    db.save(&another_scope, &cancel).unwrap();
    let standalone = SaveInput {
        conversation_id: None,
        dedupe_key: Some(vec![1]),
        ..base
    };
    let original = db.save(&standalone, &cancel).unwrap();
    assert_eq!(
        db.save(
            &SaveInput {
                environment_id: TestDb::DEFAULT_ENVIRONMENT,
                time_zone: None,
                ..standalone
            },
            &cancel
        )
        .unwrap(),
        original
    );
}
