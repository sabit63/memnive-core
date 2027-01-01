use super::*;
use crate::ids::InputId;
use crate::model::MemoryAttributes;
use crate::testing::{TestClaim, TestDb, TestMemory};
use crate::{Invalid, InvalidReason};

const ALL: FindTargets = FindTargets {
    memory: true,
    claim: true,
    topic: true,
    entity: true,
};

fn memory_at(db: &TestDb, scope: ScopeId, body: &str, at: i64) -> InputId {
    db.memory_with(&TestMemory {
        occurred_at: Some(at),
        ..TestMemory::new(scope, body)
    })
}

fn last_write(db: &TestDb) -> i64 {
    db.query_i64("SELECT last_write_at FROM core_state")
}

fn memory_ids(page: &FindOutput) -> Vec<InputId> {
    page.hits
        .iter()
        .map(|hit| match &hit.record {
            FindRecord::Memory(attributes) => attributes.input_id,
            record => panic!("expected a Memory, got {record:?}"),
        })
        .collect()
}

#[test]
fn find_validates_source_tag_words_scope_and_limit() {
    let db = TestDb::new();
    let scope = db.scope("validation");
    let cancel = Cancel::new();
    let mut input = FindInput {
        scope_ids: vec![scope],
        ..FindInput::default()
    };
    for (tag, reason) in [
        (String::new(), InvalidReason::Empty),
        ("記".repeat(501), InvalidReason::TooLong),
    ] {
        input.source_tag = Some(tag);
        assert!(matches!(db.find(&input, &cancel),
            Err(Error::Invalid(error)) if error.field == "source_tag" && error.reason == reason));
    }
    input.source_tag = None;
    for limit in [0, 101] {
        input.limit = Some(limit);
        assert!(
            matches!(db.find(&input, &cancel), Err(Error::Invalid(invalid)) if invalid.field == "limit")
        );
    }
    for limit in [1, 100] {
        input.limit = Some(limit);
        assert!(db.find(&input, &cancel).is_ok());
    }
    input.words = Some("alpha\0beta".into());
    assert!(
        matches!(db.find(&input, &cancel), Err(Error::Invalid(invalid)) if invalid.reason == InvalidReason::ContainsNul)
    );
    input.words = Some(String::new());
    assert!(
        matches!(db.find(&input, &cancel), Err(Error::Invalid(invalid)) if invalid.reason == InvalidReason::Empty)
    );
    input.words = None;
    input.scope_ids.push(ScopeId::random());
    assert!(matches!(db.find(&input, &cancel), Err(Error::UnknownScope)));
    cancel.cancel();
    input.limit = Some(0);
    assert!(matches!(db.find(&input, &cancel), Err(Error::Cancelled)));
}

#[test]
fn source_tag_alone_pages_matching_memories_and_combines_with_words() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let save = |body, tag| {
        db.memory_with(&TestMemory {
            source_tag: tag,
            occurred_at: Some(100),
            ..TestMemory::new(scope, body)
        })
    };
    let first = save("needle", Some("explicit"));
    let _ = save("needle", Some("Explicit"));
    let second = save("other words", Some("explicit"));
    let _ = save("needle", None);
    let _ = save("needle", Some("explicitly"));

    let cancel = Cancel::new();
    let mut input = FindInput {
        scope_ids: vec![scope],
        source_tag: Some("explicit".into()),
        limit: Some(1),
        ..FindInput::default()
    };
    let page = db.find(&input, &cancel).unwrap();
    assert_eq!(memory_ids(&page), [second]);
    input.cursor = Some(page.next_cursor.expect("another tagged Memory"));
    input.words = Some(String::new());
    assert!(matches!(
        db.find(&input, &cancel),
        Err(Error::Invalid(invalid)) if invalid.field == "words"
    ));
    input.words = None;
    input.source_tag = Some("Explicit".into());
    assert!(matches!(
        db.find(&input, &cancel),
        Err(Error::InvalidCursor)
    ));
    input.source_tag = Some("explicit".into());
    let page = db.find(&input, &cancel).unwrap();
    assert_eq!(memory_ids(&page), [first]);
    assert!(page.next_cursor.is_none());

    input.cursor = None;
    input.words = Some("needle".into());
    let page = db.find(&input, &cancel).unwrap();
    assert_eq!(memory_ids(&page), [first]);
    assert!(page.next_cursor.is_none());
}

#[test]
fn source_tag_matches_knowledge_through_any_supporting_memory() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let plain = db.memory(scope, "plain evidence");
    let tagged = db.memory_with(&TestMemory {
        source_tag: Some("explicit"),
        ..TestMemory::new(scope, "tagged evidence")
    });
    let plain_claim = db.claim(scope, "plain claim", &[plain]);
    let claim = db.claim(scope, "mixed claim", &[plain, tagged]);
    let _ = db.topic(scope, "plain topic", &[plain_claim]);
    let topic = db.topic(scope, "mixed topic", &[plain_claim, claim]);
    let _ = db.entity(scope, "plain entity", None, &[(plain_claim, true)]);
    let entity = db.entity(
        scope,
        "mixed entity",
        None,
        &[(plain_claim, true), (claim, false)],
    );

    let input = FindInput {
        scope_ids: vec![scope],
        source_tag: Some("explicit".into()),
        targets: FindTargets {
            memory: false,
            ..ALL
        },
        ..FindInput::default()
    };
    let hits = db.find(&input, &Cancel::new()).unwrap().hits;
    assert_eq!(hits.len(), 3);
    assert!(
        hits.iter()
            .any(|hit| matches!(hit.record, FindRecord::Claim { id, .. } if id == claim))
    );
    assert!(
        hits.iter()
            .any(|hit| matches!(hit.record, FindRecord::Topic { id, .. } if id == topic))
    );
    assert!(
        hits.iter()
            .any(|hit| matches!(hit.record, FindRecord::Entity { id, .. } if id == entity))
    );
}

#[test]
fn claim_reads_use_only_evidence_visible_at_the_record_time() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let first = memory_at(&db, scope, "first evidence", 10);
    let later = db.memory_with(&TestMemory {
        occurred_at: Some(20),
        source_tag: Some("later"),
        ..TestMemory::new(scope, "later evidence")
    });
    let claim = db.claim(scope, "claim", &[first, later]);
    let known_at = db.last_write_at();
    let cancel = Cancel::new();
    // Make the evidence time independent of publication to exercise the read boundary.
    db.write(&cancel, |writer| {
        writer.execute(
            "UPDATE memory_input SET saved_at = ? WHERE input_id = ?",
            rusqlite::params![known_at + 1, later],
        )?;
        Ok(())
    })
    .unwrap();

    let mut input = FindInput {
        scope_ids: vec![scope],
        known_at: Some(known_at),
        targets: FindTargets {
            memory: false,
            claim: true,
            topic: false,
            entity: false,
        },
        ..FindInput::default()
    };
    let hits = db.find(&input, &cancel).unwrap().hits;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].at, 10);
    input.source_tag = Some("later".into());
    assert!(db.find(&input, &cancel).unwrap().hits.is_empty());
    let Some(crate::Knowledge::Claim(view)) = db
        .get_knowledge(scope, crate::KnowledgeRef::Claim(claim), known_at, &cancel)
        .unwrap()
    else {
        panic!("expected the published Claim");
    };
    assert_eq!(view.evidence.len(), 1);
    assert_eq!(view.evidence[0].input_id, first);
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
    let _ = db.topic(scope, "topic", &[published, draft]);
    let _ = db.entity(scope, "entity", None, &[(published, true), (draft, false)]);

    let input = FindInput {
        scope_ids: vec![scope],
        source_tag: Some("explicit".into()),
        targets: FindTargets {
            memory: false,
            ..ALL
        },
        ..FindInput::default()
    };
    assert!(db.find(&input, &Cancel::new()).unwrap().hits.is_empty());
}

#[test]
fn find_validates_period_on_first_page_and_continuation() {
    let db = TestDb::new();
    let scope = db.scope("period validation");
    let older = memory_at(&db, scope, "older", 10);
    let newer = memory_at(&db, scope, "newer", 11);
    let cancel = Cancel::new();
    for period in [
        Period {
            from: Some(10),
            to: Some(12),
        },
        Period {
            from: Some(10),
            to: None,
        },
        Period {
            from: None,
            to: Some(12),
        },
    ] {
        let mut input = FindInput {
            scope_ids: vec![scope],
            period: Some(period),
            limit: Some(1),
            ..FindInput::default()
        };
        let first = db.find(&input, &cancel).unwrap();
        assert_eq!(memory_ids(&first), [newer]);
        input.cursor = Some(first.next_cursor.unwrap());
        assert_eq!(memory_ids(&db.find(&input, &cancel).unwrap()), [older]);

        for cursor in [input.cursor.take(), None] {
            input.cursor = cursor;
            for from in [12, 13] {
                input.period = Some(Period {
                    from: Some(from),
                    to: Some(12),
                });
                assert!(
                    matches!(
                        db.find(&input, &cancel),
                        Err(Error::Invalid(Invalid {
                            field: "period",
                            reason: InvalidReason::OutOfRange
                        }))
                    ),
                    "from={from}, continuation={}",
                    input.cursor.is_some()
                );
            }
        }
    }
}

#[test]
fn all_words_and_whole_tokens_are_required_and_represented_memories_are_kept() {
    let db = TestDb::new();
    let scope = db.scope("lexical");
    let other = db.scope("other");
    let conversation_id = Some(crate::ConversationId::random());
    let id = db.memory_with(&TestMemory {
        conversation_id,
        speaker: Some("speaker"),
        occurred_at: Some(10),
        source_tag: Some("source"),
        saved_time_zone: "Asia/Tokyo",
        ..TestMemory::new(scope, "Beta then ALPHA")
    });
    let saved_at = last_write(&db);
    let _ = db.claim(scope, "alpha beta", &[id]);
    db.mark_extracted(&[id]);
    let _ = db.memory(scope, "alpha betamax");
    let _ = db.memory(scope, "beta");
    let _ = db.memory(other, "alpha beta");
    let mut input = FindInput {
        scope_ids: vec![scope],
        words: Some("alpha the beta".into()),
        ..FindInput::default()
    };
    let cancel = Cancel::new();
    let page = db.find(&input, &cancel).unwrap();
    assert_eq!(
        (page.known_at, page.next_cursor),
        (db.last_write_at(), None)
    );
    assert_eq!(page.hits.len(), 1);
    let hit = &page.hits[0];
    assert_eq!(
        (hit.scope_id, hit.at, hit.excerpt.text.as_str()),
        (scope, 10, "Beta then ALPHA")
    );
    assert_eq!(
        hit.record,
        FindRecord::Memory(MemoryAttributes {
            environment_id: TestDb::DEFAULT_ENVIRONMENT,
            conversation_id,
            input_id: id,
            speaker: Some("speaker".into()),
            occurred_at: Some(10),
            saved_at,
            saved_time_zone: "Asia/Tokyo".into(),
            source_tag: Some("source".into()),
        })
    );
    input.words = Some("the and".into());
    input.period = Some(Period::default());
    let page = db.find(&input, &cancel).unwrap();
    assert!(page.hits.is_empty() && page.next_cursor.is_none());
}

#[test]
fn period_is_half_open_with_saved_time_as_fallback_and_no_word_excerpt_starts_at_zero() {
    let db = TestDb::new();
    let scope = db.scope("period");
    let long = "😀".repeat(1_002);
    let saved = db.memory(scope, &long);
    let at = last_write(&db);
    let start = memory_at(&db, scope, "start", at - 1);
    let _ = memory_at(&db, scope, "excluded at end", at + 1);
    let _ = memory_at(&db, scope, "excluded before start", at - 2);
    let input = FindInput {
        scope_ids: vec![scope],
        period: Some(Period {
            from: Some(at - 1),
            to: Some(at + 1),
        }),
        ..FindInput::default()
    };
    let page = db.find(&input, &Cancel::new()).unwrap();
    assert_eq!(memory_ids(&page), [saved, start]);
    let hit = &page.hits[0];
    assert_eq!(hit.at, at);
    assert_eq!(
        (hit.excerpt.start, hit.excerpt.end, hit.excerpt.total),
        (0, 1_000, 1_002)
    );
    assert_eq!(hit.excerpt.text, "😀".repeat(1_000));
}

#[test]
fn excerpt_is_contiguous_and_centered_on_the_first_matching_word() {
    let db = TestDb::new();
    let scope = db.scope("excerpt");
    let body = format!(
        "{}alpha. {}alpha beta.",
        "😀".repeat(1_200),
        "界".repeat(1_500)
    );
    let _ = db.memory(scope, &body);
    let input = FindInput {
        scope_ids: vec![scope],
        words: Some("alpha beta".into()),
        ..FindInput::default()
    };
    let page = db.find(&input, &Cancel::new()).unwrap();
    assert_eq!(page.hits.len(), 1);
    let part = &page.hits[0].excerpt;
    assert_eq!(
        (part.start, part.end, part.total),
        (703, 1_703, body.chars().count())
    );
    assert_eq!(
        part.text,
        body.chars().skip(703).take(1_000).collect::<String>()
    );
}

#[test]
fn a_match_is_a_whole_word_with_its_accents_and_punctuation() {
    let db = TestDb::new();
    let scope = db.scope("accent");
    let body = format!(
        "{}café. {}cafe can't",
        "😀".repeat(1_200),
        "界".repeat(1_500)
    );
    let _ = db.memory(scope, &body);
    let find = |words: &str| {
        db.find(
            &FindInput {
                scope_ids: vec![scope],
                words: Some(words.into()),
                ..FindInput::default()
            },
            &Cancel::new(),
        )
        .unwrap()
        .hits
    };
    // The excerpt sits on the word that was asked for, not on its look-alike.
    let plain = find("cafe");
    assert_eq!(plain.len(), 1);
    assert!(plain[0].excerpt.text.ends_with("cafe can't"));
    let accented = find("café");
    assert_eq!(accented.len(), 1);
    assert_eq!(accented[0].excerpt.start, 702);
    assert!(accented[0].excerpt.text.contains("café"));
    // A part of a word is not a word.
    assert_eq!(find("can't").len(), 1);
    assert!(find("can").is_empty());
    assert!(find("caf").is_empty());
}

#[test]
fn joined_word_parts_find_a_memory_by_its_url_host() {
    let db = TestDb::new();
    let scope = db.scope("URLs");
    let id = db.memory(scope, "see https://github.com/org/repo");
    let input = FindInput {
        scope_ids: vec![scope],
        words: Some("github".into()),
        ..FindInput::default()
    };
    let page = db.find(&input, &Cancel::new()).unwrap();
    assert_eq!(memory_ids(&page), [id]);
}

#[test]
fn mixed_pages_keep_kind_ties_and_entity_matches_across_its_fields_once() {
    let db = TestDb::new();
    let scope = db.scope("mixed");
    let old = memory_at(&db, scope, "alpha beta", 20);
    let newest = memory_at(&db, scope, "alpha beta", 40);
    let evidence = [old, newest];
    let mut claim = TestClaim::new(scope, "alpha beta", &evidence);
    claim.position = Some(Position::Asserted);
    let claim = db.claim_with(&claim);
    let topic = db.topic(scope, "alpha beta", &[claim]);
    let topic_at = last_write(&db);
    let incomplete = db.entity(scope, "alpha", Some("alpha"), &[(claim, false)]);
    let entity = db.entity(scope, "alpha", Some("beta beta"), &[(claim, true)]);
    let entity_at = last_write(&db);
    let profile_only = db.entity(scope, "alpha", None, &[(claim, false)]);
    db.rename_profile(profile_only, "beta");
    db.join_profile(incomplete, profile_only);
    let topic_tie = memory_at(&db, scope, "alpha beta", topic_at);
    let entity_tie = memory_at(&db, scope, "alpha beta", entity_at);
    let mut input = FindInput {
        scope_ids: vec![scope],
        words: Some("alpha beta".into()),
        targets: ALL,
        limit: Some(1),
        ..FindInput::default()
    };
    let cancel = Cancel::new();
    let expected = [
        (RecordKind::Memory, entity_at),
        (RecordKind::Entity, entity_at),
        (RecordKind::Memory, topic_at),
        (RecordKind::Topic, topic_at),
        (RecordKind::Memory, 40),
        (RecordKind::Claim, 40),
        (RecordKind::Memory, 20),
    ];
    let mut hits = Vec::new();
    for expected in expected {
        let page = db.find(&input, &cancel).unwrap();
        assert_eq!(page.hits.len(), 1);
        let hit = page.hits.into_iter().next().unwrap();
        assert_eq!((hit.record.kind(), hit.at), expected);
        hits.push(hit);
        input.cursor = page.next_cursor;
    }
    assert_eq!(input.cursor, None);
    for (index, id) in [(0, entity_tie), (2, topic_tie), (4, newest), (6, old)] {
        assert!(
            matches!(&hits[index].record, FindRecord::Memory(attributes) if attributes.input_id == id)
        );
    }
    assert_eq!(
        hits[1].record,
        FindRecord::Entity {
            id: entity,
            environment_id: TestDb::DEFAULT_ENVIRONMENT
        }
    );
    assert_eq!(hits[1].excerpt.text, "alpha\nbeta beta");
    assert_eq!(
        hits[3].record,
        FindRecord::Topic {
            environment_id: TestDb::DEFAULT_ENVIRONMENT,
            id: topic,
            category: TopicCategory::Semantic
        }
    );
    assert_eq!(
        hits[5].record,
        FindRecord::Claim {
            environment_id: TestDb::DEFAULT_ENVIRONMENT,
            id: claim,
            position: Some(Position::Asserted)
        }
    );

    input.words = None;
    input.period = Some(Period {
        from: Some(40),
        to: Some(41),
    });
    input.limit = Some(20);
    let page = db.find(&input, &cancel).unwrap();
    assert_eq!(page.hits, hits[4..6]);
}

#[test]
fn equal_time_pages_reach_every_memory_and_respect_the_default_page_size() {
    let db = TestDb::new();
    let scope = db.scope("paging ties");
    let stored: Vec<_> = (0..105)
        .map(|_| memory_at(&db, scope, "alpha", 42))
        .collect();
    let mut input = FindInput {
        scope_ids: vec![scope],
        words: Some("alpha".into()),
        ..FindInput::default()
    };
    let cancel = Cancel::new();
    let mut seen = Vec::new();
    for expected_len in [20, 20, 20, 20, 20, 5] {
        let page = db.find(&input, &cancel).unwrap();
        assert_eq!(page.hits.len(), expected_len);
        seen.extend(memory_ids(&page));
        input.cursor = page.next_cursor;
    }
    assert!(input.cursor.is_none());
    assert_eq!(seen, stored.into_iter().rev().collect::<Vec<_>>());
}

#[test]
fn cursor_freezes_the_clamped_record_time() {
    let db = TestDb::new();
    let scope = db.scope("snapshot");
    let old = memory_at(&db, scope, "alpha", 10);
    let mut draft = TestClaim::new(scope, "alpha", std::slice::from_ref(&old));
    draft.published = false;
    let _ = db.claim_with(&draft);
    let published = db.claim(scope, "alpha", &[old]);
    let anchor = memory_at(&db, scope, "alpha", i64::MAX);
    let frozen = last_write(&db);
    let mut input = FindInput {
        scope_ids: vec![scope],
        words: Some("alpha".into()),
        targets: ALL,
        known_at: Some(i64::MAX),
        limit: Some(1),
        ..FindInput::default()
    };
    let cancel = Cancel::new();
    let first = db.find(&input, &cancel).unwrap();
    assert_eq!(first.known_at, frozen);
    assert_eq!(memory_ids(&first), [anchor]);
    input.cursor = first.next_cursor;
    let _ = memory_at(&db, scope, "alpha", 15);
    let _ = db.claim(scope, "alpha", &[old]);
    let _ = db.topic(scope, "alpha", &[published]);
    let _ = db.entity(scope, "alpha", None, &[(published, true)]);
    input.limit = Some(100);
    let rest = db.find(&input, &cancel).unwrap();
    assert_eq!(rest.known_at, frozen);
    assert_eq!(rest.next_cursor, None);
    assert_eq!(rest.hits.len(), 2);
    assert!(
        matches!(&rest.hits[0].record, FindRecord::Memory(attributes) if attributes.input_id == old)
    );
    assert_eq!(
        rest.hits[1].record,
        FindRecord::Claim {
            environment_id: TestDb::DEFAULT_ENVIRONMENT,
            id: published,
            position: None
        }
    );
}

#[test]
fn continuation_survives_forget_of_the_anchor_and_delete_of_a_scope() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let kept = db.scope("kept");
    let dropped = db.scope("dropped");
    let last = memory_at(&db, kept, "alpha", 50);
    let removed = memory_at(&db, kept, "alpha", 50);
    let first_survivor = memory_at(&db, kept, "alpha", 50);
    let in_dropped = memory_at(&db, dropped, "alpha", 50);
    let anchor = memory_at(&db, kept, "alpha", 50);
    let removed_claim = db.claim(kept, "alpha", &[removed]);
    let other_claim = db.claim(dropped, "alpha", &[in_dropped]);
    let survivor_claim = db.claim(kept, "alpha", &[last]);
    let mut input = FindInput {
        scope_ids: vec![kept, dropped],
        words: Some("alpha".into()),
        targets: ALL,
        limit: Some(1),
        ..FindInput::default()
    };
    let cancel = Cancel::new();
    let first = db.find(&input, &cancel).unwrap();
    assert_eq!(memory_ids(&first), [anchor]);
    input.cursor = first.next_cursor;
    assert_eq!(
        db.forget(kept, &[anchor, removed], &cancel).unwrap(),
        [anchor, removed]
    );
    assert_eq!(db.delete_scope(dropped, &cancel).unwrap(), 1);
    assert!(db.memory_row(in_dropped).is_some());
    for id in [first_survivor, last] {
        let page = db.find(&input, &cancel).unwrap();
        assert_eq!(memory_ids(&page), [id]);
        assert_eq!(page.known_at, first.known_at);
        input.cursor = page.next_cursor;
    }
    let page = db.find(&input, &cancel).unwrap();
    assert_eq!(page.hits.len(), 1);
    assert_eq!(
        page.hits[0].record,
        FindRecord::Claim {
            environment_id: TestDb::DEFAULT_ENVIRONMENT,
            id: survivor_claim,
            position: None
        }
    );
    assert!(page.next_cursor.is_none());
    for (scope, id) in [(kept, removed_claim), (dropped, other_claim)] {
        let read = db.get_knowledge(
            scope,
            crate::KnowledgeRef::Claim(id),
            first.known_at,
            &cancel,
        );
        if scope == kept {
            assert!(read.unwrap().is_none());
        } else {
            assert!(matches!(read, Err(Error::UnknownScope)));
        }
    }
    input.cursor = None;
    assert!(matches!(db.find(&input, &cancel), Err(Error::UnknownScope)));
}

#[test]
fn cursor_rejects_known_at_outside_the_database_range() {
    let db = TestDb::new();
    let scope = db.scope("cursor bounds");
    let older = memory_at(&db, scope, "alpha", 1);
    let newer = memory_at(&db, scope, "alpha", 2);
    let cancel = Cancel::new();
    let mut input = FindInput {
        scope_ids: vec![scope],
        words: Some("alpha".into()),
        limit: Some(1),
        ..FindInput::default()
    };
    let first = db.find(&input, &cancel).unwrap();
    assert_eq!(memory_ids(&first), [newer]);
    let original = first.next_cursor.unwrap();
    input.cursor = Some(format!("{original:1025}"));
    assert!(matches!(
        db.find(&input, &cancel),
        Err(Error::InvalidCursor)
    ));
    let mut cursor = super::cursor::Cursor::decode(&original).unwrap();
    for known_at in [-1, i64::MAX] {
        cursor.known_at = known_at;
        input.cursor = Some(cursor.encode().unwrap());
        assert!(
            matches!(db.find(&input, &cancel), Err(Error::InvalidCursor)),
            "known_at: {known_at}"
        );
    }

    input.cursor = Some(original);
    let rest = db.find(&input, &cancel).unwrap();
    assert_eq!(memory_ids(&rest), [older]);
    assert_eq!(rest.known_at, first.known_at);
    assert!(rest.next_cursor.is_none());
}

#[test]
fn cursor_restore_id_requires_32_lowercase_hex_digits() {
    use super::cursor::Cursor;
    use crate::cursor::PageKey;

    let cursor = Cursor {
        requested_at: None,
        known_at: 2,
        memory_max: Some(1),
        last: PageKey {
            at: 1,
            kind: 0,
            row_id: 1,
        },
        restore_id: [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
            0x32, 0x10,
        ],
        fingerprint: [0; 32],
    };
    let encoded = cursor.encode().unwrap();
    let mut json: serde_json::Value =
        serde_json::from_str(encoded.strip_prefix("find:").unwrap()).unwrap();
    assert_eq!(json["restore_id"], "0123456789abcdeffedcba9876543210");
    assert_eq!(
        Cursor::decode(&encoded).unwrap().restore_id,
        cursor.restore_id
    );

    for invalid in [
        "123456789abcdeffedcba9876543210",
        "00123456789abcdeffedcba9876543210",
        "0123456789Abcdeffedcba9876543210",
        "0123456789gbcdeffedcba9876543210",
    ] {
        json["restore_id"] = invalid.into();
        assert!(
            matches!(
                Cursor::decode(&format!("find:{json}")),
                Err(Error::InvalidCursor)
            ),
            "restore_id: {invalid}"
        );
    }
}

#[test]
fn cursor_reports_invalid_conditions_known_at_mismatch_and_restore_separately() {
    let mut db = TestDb::new();
    let scope = db.scope("cursor");
    let other = db.scope("other");
    let _ = db.memory(scope, "alpha beta");
    let _ = db.memory(scope, "alpha beta");
    let cancel = Cancel::new();
    let mut input = FindInput {
        scope_ids: vec![scope, other],
        words: Some("alpha".into()),
        limit: Some(1),
        ..FindInput::default()
    };
    input.cursor = db.find(&input, &cancel).unwrap().next_cursor;
    assert!(
        input
            .cursor
            .as_deref()
            .is_some_and(|cursor| cursor.starts_with("find:"))
    );
    // The Scopes are a set: another order, or a repeat, continues the same find.
    let reordered = FindInput {
        scope_ids: vec![other, scope, other],
        ..input.clone()
    };
    assert_eq!(
        db.find(&reordered, &cancel).unwrap().hits,
        db.find(&input, &cancel).unwrap().hits
    );
    for changed in [
        FindInput {
            scope_ids: vec![scope],
            ..input.clone()
        },
        FindInput {
            words: Some("beta".into()),
            ..input.clone()
        },
        FindInput {
            words: None,
            ..input.clone()
        },
        FindInput {
            period: Some(Period::default()),
            ..input.clone()
        },
        FindInput {
            targets: ALL,
            ..input.clone()
        },
        FindInput {
            cursor: Some("find:{}".into()),
            ..input.clone()
        },
    ] {
        assert!(matches!(
            db.find(&changed, &cancel),
            Err(Error::InvalidCursor)
        ));
    }
    let changed = FindInput {
        known_at: Some(i64::MAX),
        ..input.clone()
    };
    assert!(matches!(
        db.find(&changed, &cancel),
        Err(Error::KnownAtMismatch)
    ));
    let backup = db.directory().join("backup.db");
    db.backup(&backup, &cancel).unwrap();
    db.close();
    Core::restore(db.db_path(), backup).unwrap();
    db.reopen();
    assert!(matches!(
        db.find(&input, &cancel),
        Err(Error::CursorExpired)
    ));
}

#[test]
fn cursor_expires_when_an_earlier_backup_is_restored_after_removing_the_database() {
    let mut db = TestDb::new();
    let scope = db.scope("cursor after restore");
    let older = memory_at(&db, scope, "alpha", 1);
    let newer = memory_at(&db, scope, "alpha", 2);
    let cancel = Cancel::new();
    let backup = db.directory().join("backup.db");
    let backup_last_write = last_write(&db);
    db.backup(&backup, &cancel).unwrap();

    db.close();
    Core::restore(db.db_path(), &backup).unwrap();
    db.reopen();
    let mut input = FindInput {
        scope_ids: vec![scope],
        words: Some("alpha".into()),
        limit: Some(1),
        ..FindInput::default()
    };
    let first = db.find(&input, &cancel).unwrap();
    assert_eq!(memory_ids(&first), [newer]);
    input.cursor = Some(first.next_cursor.unwrap());
    assert_eq!(memory_ids(&db.find(&input, &cancel).unwrap()), [older]);

    db.close();
    std::fs::remove_file(db.db_path()).unwrap();
    Core::restore(db.db_path(), &backup).unwrap();
    db.reopen();
    assert_eq!(last_write(&db), backup_last_write);
    let result = db.find(&input, &cancel);
    assert!(
        matches!(result, Err(Error::CursorExpired)),
        "got {result:?}"
    );
}

#[test]
fn filterless_find_pages_chosen_targets_recorded_by_the_record_time() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let other = db.scope("other");
    let first = memory_at(&db, scope, "old", 1);
    let claim = db.claim(scope, "visible", &[first]);
    let _ = db.topic(scope, "unchecked target", &[claim]);
    let known_at = last_write(&db);
    let second = memory_at(&db, scope, "new", 2);
    let _ = db.claim(scope, "published later", &[second]);
    let _ = memory_at(&db, other, "other Scope", 3);
    let cancel = Cancel::new();
    let mut input = FindInput {
        scope_ids: vec![scope],
        targets: FindTargets {
            claim: true,
            ..Default::default()
        },
        known_at: Some(known_at),
        limit: Some(1),
        ..Default::default()
    };
    let page = db.find(&input, &cancel).unwrap();
    assert_eq!(memory_ids(&page), [first]);
    input.cursor = Some(page.next_cursor.unwrap());
    let _ = memory_at(&db, scope, "saved between pages", 0);
    input.limit = Some(10);
    let page = db.find(&input, &cancel).unwrap();
    assert!(page.next_cursor.is_none());
    let [knowledge] = page.hits.as_slice() else {
        panic!("expected only the Claim recorded by the record time")
    };
    assert!(matches!(knowledge.record, FindRecord::Claim { id, .. } if id == claim));
    input.cursor = None;
    input.words = Some("new".into());
    assert!(db.find(&input, &cancel).unwrap().hits.is_empty());
    input.known_at = None;
    assert_eq!(memory_ids(&db.find(&input, &cancel).unwrap()), [second]);
}
