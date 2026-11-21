use super::*;
use crate::error::Error;
use crate::ids::{CallId, ClaimId, ConversationId, EntityId, TargetId};
use crate::testing::{TestClaim, TestDb, TestMemory};
use crate::text::index::KnowledgeText;
use crate::vector::VectorSubjectId;
use crate::{
    AliasKind, ChunkVector, ClaimDecision, EntityDecision, FindInput, KnowledgeRef, LlmCallResult,
    LlmInputRequest, LlmUsageRecord, Period, PromptFingerprint, SaveInput, SaveLlmOutcome,
    SaveVectorsOutcome, ScopeAlias, ScopeKind, ScopeUpdate, SearchInput, SubjectVectors, TimeAxis,
    TimeBound, TopicCategory, VectorRejection, VectorSubject, VectorTarget,
};
use rusqlite::types::Value;
use std::cell::Cell;
use std::sync::mpsc;

struct Graph {
    claim: ClaimId,
    topic: TopicId,
    entity: EntityId,
    peer: EntityId,
    section: i64,
}

fn graph(db: &TestDb, scope: ScopeId, memory: InputId, label: &str) -> Graph {
    let claim = db.claim_with(&TestClaim {
        new_section: true,
        ..TestClaim::new(scope, &format!("{label} claim"), &[memory])
    });
    let topic = db.topic(scope, &format!("{label} topic"), &[claim]);
    let entity = db.entity(
        scope,
        &format!("{label} entity"),
        Some(label),
        &[(claim, true)],
    );
    let peer = db.entity(scope, &format!("{label} ENTITY"), None, &[(claim, false)]);
    db.entity_judgment(entity, peer, EntityDecision::Same);
    db.profile(
        scope,
        &format!("{label} profile"),
        Some(label),
        &[entity, peer],
    );
    let section = scalar(
        db,
        "SELECT section_row_id FROM claim WHERE claim_id = ?",
        [claim],
    );
    for byte in [1, 2] {
        let target = VectorTarget {
            id: TargetId::from_bytes([byte; 32]),
            dimensions: 2,
            max_chars: 64,
        };
        for subject in [
            VectorSubjectId::Memory(memory),
            VectorSubjectId::Claim(claim),
            VectorSubjectId::EntityName(entity),
            VectorSubjectId::EntityDescription(entity),
        ] {
            db.vector(&target, subject, &[1.0, 0.0]);
        }
    }
    db.mark_extracted(&[memory]);
    db.write(&Cancel::new(), |w| {
        for byte in [3, 4] {
            let target_id = TargetId::from_bytes([byte; 32]);
            w.execute("INSERT OR IGNORE INTO vector_target VALUES (?, 2, 64)", [target_id])?;
            w.execute(
                "INSERT INTO vector_failure SELECT ?1, row_id FROM memory_input WHERE input_id = ?2",
                params![target_id, memory],
            )?;
            w.execute(
                "INSERT INTO claim_vector_failure SELECT ?1, row_id FROM claim WHERE claim_id = ?2",
                params![target_id, claim],
            )?;
            for field in ["name", "description"] {
                w.execute(
                    "INSERT INTO entity_vector_failure SELECT ?1, row_id, ?2 FROM entity WHERE entity_id = ?3",
                    params![target_id, field, entity],
                )?;
            }
        }
        w.execute("INSERT INTO section_rebuild(section_row_id) VALUES (?)", [section])?;
        Ok(())
    })
    .unwrap();
    llm_failure(db, scope, Stage::Contents, TargetKey::of_section(section));
    Graph {
        claim,
        topic,
        entity,
        peer,
        section,
    }
}

fn conversation_memory(
    db: &TestDb,
    scope: ScopeId,
    conversation: ConversationId,
    body: &str,
) -> InputId {
    db.memory_with(&TestMemory {
        conversation_id: Some(conversation),
        ..TestMemory::new(scope, body)
    })
}

fn llm_failure(db: &TestDb, scope: ScopeId, stage: Stage, key: TargetKey) {
    db.write(&Cancel::new(), |w| {
        w.execute(
            "INSERT INTO llm_failure VALUES (?, ?, ?)",
            params![stage.as_str(), scope, key],
        )?;
        Ok(())
    })
    .unwrap();
}

fn group_failures(db: &TestDb, scope: ScopeId, group: GroupId) {
    for stage in [Stage::Plan, Stage::Contents] {
        llm_failure(db, scope, stage, TargetKey::of_group(group));
    }
}

fn scope_metadata(db: &TestDb, scope: ScopeId, group: GroupId, alias: &str) {
    db.write(&Cancel::new(), |w| {
        w.execute("INSERT INTO scope_alias VALUES (?, 'display_name', ?)", params![scope, alias])?;
        w.execute(
            "INSERT INTO llm_usage(call_id, scope_id, stage, target_key, provider_id,
             model_id, started_at, duration_ms, result) VALUES (?, ?, ?, ?, 'test', 'model', ?, 1, 'completed')",
            params![CallId::random(), scope, Stage::Plan.as_str(), TargetKey::of_group(group), w.now()],
        )?;
        Ok(())
    })
    .unwrap();
}

fn draft(db: &TestDb, scope: ScopeId, pending: InputId, carryover: InputId) {
    let organized = db.claim_with(&TestClaim {
        published: false,
        ..TestClaim::new(scope, "private organized claim", &[pending])
    });
    let _ = db.claim_with(&TestClaim {
        published: false,
        ..TestClaim::new(scope, "private unsectioned claim", &[pending])
    });
    let group = db.group_of(pending);
    let pending_row = db.memory_row(pending).unwrap();
    let carryover_row = db.memory_row(carryover).unwrap();
    db.write(&Cancel::new(), |w| {
        w.execute("INSERT INTO section(scope_id, group_id) VALUES (?, ?)", params![scope, group])?;
        let section = w.last_insert_rowid();
        let claim: i64 = w.query_row(
            "UPDATE claim SET section_row_id = ? WHERE claim_id = ? RETURNING row_id",
            params![section, organized],
            |row| row.get(0),
        )?;
        w.execute(
            "INSERT INTO topic(topic_id, scope_id, section_row_id, title, category)
             VALUES (?, ?, ?, 'private topic', ?)",
            params![TopicId::random(), scope, section, TopicCategory::Semantic.as_str()],
        )?;
        w.execute("INSERT INTO topic_member VALUES (?, 0, ?)", params![w.last_insert_rowid(), claim])?;
        w.execute(
            "INSERT INTO entity(entity_id, scope_id, section_row_id, name) VALUES (?, ?, ?, 'private entity')",
            params![EntityId::random(), scope, section],
        )?;
        w.execute("INSERT INTO entity_claim VALUES (?, ?, 1)", params![w.last_insert_rowid(), claim])?;
        w.execute(
            "INSERT INTO llm_failure VALUES (?, ?, ?)",
            params![Stage::Contents.as_str(), scope, TargetKey::of_section(section)],
        )?;
        w.execute(
            "INSERT INTO extraction_draft VALUES (?, ?, randomblob(16), 1, ?, ?, 1, 1, ?)",
            params![scope, group, pending_row.max(carryover_row), carryover_row, claim],
        )?;
        w.execute(
            "INSERT INTO extraction_carryover VALUES (?, ?, 0, ?, 0, 1)",
            params![scope, group, carryover_row],
        )?;
        Ok(())
    })
    .unwrap();
}

struct Fixture {
    scope: ScopeId,
    foreign: ScopeId,
    group: GroupId,
    erased: InputId,
    kept: InputId,
    pending: InputId,
    outside_memory: InputId,
    foreign_input: InputId,
    doomed: ClaimId,
    surviving_claim: ClaimId,
    main: Graph,
    emptied: Graph,
    outside: Graph,
    foreign_graph: Graph,
}

impl Fixture {
    fn new(db: &TestDb, scope: ScopeId) -> Self {
        let reused = ConversationId::from_bytes([1; 16]);
        let other = ConversationId::from_bytes([2; 16]);
        let group = GroupId::from(reused);
        let foreign = db.scope("foreign");
        let kept = conversation_memory(db, scope, reused, "preserved original");
        let erased = conversation_memory(db, scope, reused, "purgeoriginal");
        let pending = conversation_memory(db, scope, reused, "pending original");
        let outside_memory = conversation_memory(db, scope, other, "outside original");
        let foreign_input = conversation_memory(db, foreign, reused, "foreign original");

        let main = graph(db, scope, kept, "purgetopic");
        let surviving_claim = db.claim(scope, "independent sibling claim", &[kept]);
        let doomed = db.claim(scope, "purgeclaim", &[kept, erased]);
        db.claim_time(
            doomed,
            TimeAxis::ValidFrom,
            &TimeBound::Relative {
                basis: 1,
                offset_days: 2,
                resolved_at: None,
            },
        );
        db.claim_judgment(main.claim, surviving_claim, ClaimDecision::Corrects);
        db.claim_judgment(main.claim, doomed, ClaimDecision::Corrects);
        db.claim_judgment(doomed, surviving_claim, ClaimDecision::Withdraws);
        db.write(&Cancel::new(), |w| {
            w.execute("UPDATE claim_judgment SET known_to = ?", [w.now()])?;
            w.execute("UPDATE entity_judgment SET known_to = ?", [w.now()])?;
            w.execute("UPDATE entity_profile SET known_to = ?", [w.now()])?;
            Ok(())
        })
        .unwrap();
        db.claim_judgment(main.claim, surviving_claim, ClaimDecision::Withdraws);
        db.claim_judgment(main.claim, doomed, ClaimDecision::Withdraws);
        db.entity_judgment(main.entity, main.peer, EntityDecision::Same);

        let emptied = graph(db, scope, erased, "emptied");
        let outside = graph(db, scope, outside_memory, "outside");
        let foreign_graph = graph(db, foreign, foreign_input, "foreign");
        db.entity_judgment(main.entity, outside.entity, EntityDecision::Same);
        db.profile(
            scope,
            "shared",
            Some("shared explanation"),
            &[main.entity, outside.entity],
        );

        for (scope, group) in [(scope, group), (scope, other.into()), (foreign, group)] {
            group_failures(db, scope, group);
        }
        let foreign_pending =
            conversation_memory(db, foreign, reused, "foreign unpublished source");
        draft(db, scope, pending, erased);
        draft(db, foreign, foreign_pending, foreign_pending);
        scope_metadata(db, scope, group, "editable");
        scope_metadata(db, foreign, group, "foreign alias");
        Self {
            scope,
            foreign,
            group,
            erased,
            kept,
            pending,
            outside_memory,
            foreign_input,
            doomed,
            surviving_claim,
            main,
            emptied,
            outside,
            foreign_graph,
        }
    }
}

type Snapshot = Vec<(&'static str, Vec<Vec<Value>>)>;

const SCOPED: &[(&str, &str)] = &[
    ("scope", "scope_id = ?1"),
    ("scope_alias", "scope_id = ?1"),
    ("llm_usage", "scope_id = ?1"),
    ("memory_input", "scope_id = ?1"),
    ("memory_fts", "rowid IN inputs"),
    ("memory_vector", "input_row_id IN inputs"),
    ("vector_failure", "input_row_id IN inputs"),
    ("extraction_done", "input_row_id IN inputs"),
    ("extraction_draft", "scope_id = ?1"),
    ("extraction_carryover", "scope_id = ?1"),
    ("section", "scope_id = ?1"),
    ("section_rebuild", "section_row_id IN sections"),
    ("llm_failure", "scope_id = ?1"),
    ("claim", "scope_id = ?1"),
    ("claim_evidence", "claim_row_id IN claims"),
    ("claim_time", "claim_row_id IN claims"),
    ("claim_vector", "claim_row_id IN claims"),
    ("claim_vector_failure", "claim_row_id IN claims"),
    ("claim_judgment", "source_claim_row_id IN claims"),
    ("claim_candidate", "source_claim_row_id IN claims"),
    ("topic", "scope_id = ?1"),
    ("topic_member", "topic_row_id IN topics"),
    ("entity", "scope_id = ?1"),
    ("entity_claim", "entity_row_id IN entities"),
    ("entity_vector", "entity_row_id IN entities"),
    ("entity_vector_failure", "entity_row_id IN entities"),
    ("entity_candidate", "left_entity_row_id IN entities"),
    ("entity_judgment", "left_entity_row_id IN entities"),
    ("entity_profile", "scope_id = ?1"),
    ("entity_profile_member", "profile_row_id IN profiles"),
    ("knowledge_text", "row_id IN knowledge"),
    ("knowledge_fts", "rowid IN knowledge"),
];

const SCOPE_ROWS: &str = "WITH
    inputs AS (SELECT row_id FROM memory_input WHERE scope_id = ?1),
    sections AS (SELECT row_id FROM section WHERE scope_id = ?1),
    claims AS (SELECT row_id FROM claim WHERE scope_id = ?1),
    topics AS (SELECT row_id FROM topic WHERE scope_id = ?1),
    entities AS (SELECT row_id FROM entity WHERE scope_id = ?1),
    profiles AS (SELECT row_id FROM entity_profile WHERE scope_id = ?1)";

const KNOWLEDGE_ROWS: &str = ",
    knowledge AS (SELECT row_id FROM knowledge_text WHERE
        (kind = ?2 AND record_row_id IN claims) OR
        (kind = ?3 AND record_row_id IN topics) OR
        (kind IN (?4, ?5) AND record_row_id IN entities) OR
        (kind IN (?6, ?7) AND record_row_id IN profiles))";

fn snapshot(db: &TestDb, scope: Option<ScopeId>) -> Snapshot {
    db.read(&Cancel::new(), |r| {
        let mut snapshot = Vec::new();
        for &(table, filter) in SCOPED.iter().chain(
            [
                ("core_state", ""),
                ("sqlite_sequence", ""),
                ("vector_target", ""),
            ]
            .iter(),
        ) {
            let columns = if table.ends_with("_fts") {
                "rowid, *"
            } else {
                "*"
            };
            let data = if let Some(scope) = scope {
                if filter.is_empty() {
                    continue;
                }
                let args = params![
                    scope,
                    KnowledgeText::Claim.as_str(),
                    KnowledgeText::TopicTitle.as_str(),
                    KnowledgeText::EntityName.as_str(),
                    KnowledgeText::EntityDescription.as_str(),
                    KnowledgeText::ProfileName.as_str(),
                    KnowledgeText::ProfileDescription.as_str(),
                ];
                let (knowledge, args) = if table.starts_with("knowledge_") {
                    (KNOWLEDGE_ROWS, args)
                } else {
                    ("", &args[..1])
                };
                table_rows(
                    r,
                    &format!("{SCOPE_ROWS}{knowledge} SELECT {columns} FROM {table} WHERE {filter} ORDER BY 1"),
                    args,
                )?
            } else {
                table_rows(r, &format!("SELECT {columns} FROM {table} ORDER BY 1"), [])?
            };
            snapshot.push((table, data));
        }
        Ok(snapshot)
    })
    .unwrap()
}

fn table_rows(
    db: &rusqlite::Connection,
    sql: &str,
    params: impl Params,
) -> Result<Vec<Vec<Value>>> {
    let mut statement = db.prepare(sql)?;
    let columns = statement.column_count();
    let mut rows = statement.query(params)?;
    let mut data: Vec<Vec<Value>> = Vec::new();
    while let Some(row) = rows.next()? {
        data.push(
            (0..columns)
                .map(|column| row.get(column))
                .collect::<rusqlite::Result<_>>()?,
        );
    }
    Ok(data)
}

fn scalar(db: &TestDb, sql: &str, bindings: impl Params + Copy) -> i64 {
    db.read(&Cancel::new(), |r| {
        Ok(r.query_row(sql, bindings, |row| row.get(0))?)
    })
    .unwrap()
}

fn scope_count(snapshot: &Snapshot, table: &str) -> usize {
    snapshot
        .iter()
        .find(|(name, _)| *name == table)
        .unwrap()
        .1
        .len()
}

fn assert_integrity(db: &TestDb) {
    assert_eq!(
        db.query_i64("SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
    assert_eq!(
        db.query_i64(
            "SELECT count(*) FROM memory_fts WHERE rowid NOT IN (SELECT row_id FROM memory_input)"
        ),
        0
    );
    assert_eq!(db.count("memory_fts"), db.count("memory_input"));
    assert_eq!(db.query_i64("SELECT count(*) FROM knowledge_fts WHERE rowid NOT IN (SELECT row_id FROM knowledge_text)"), 0);
    assert_eq!(db.count("knowledge_fts"), db.count("knowledge_text"));
    let found = scalar(
        db,
        "SELECT count(*) FROM knowledge_text AS k WHERE CASE
          WHEN kind = ?1 THEN record_row_id IN (SELECT row_id FROM claim WHERE known_from IS NOT NULL)
          WHEN kind = ?2 THEN record_row_id IN (SELECT row_id FROM topic WHERE known_from IS NOT NULL)
          WHEN kind IN (?3, ?4) THEN record_row_id IN (SELECT row_id FROM entity WHERE known_from IS NOT NULL)
          WHEN kind IN (?5, ?6) THEN record_row_id IN (SELECT row_id FROM entity_profile)
          ELSE 0 END",
        params![KnowledgeText::Claim.as_str(), KnowledgeText::TopicTitle.as_str(),
            KnowledgeText::EntityName.as_str(), KnowledgeText::EntityDescription.as_str(),
            KnowledgeText::ProfileName.as_str(), KnowledgeText::ProfileDescription.as_str()],
    );
    assert_eq!(found, db.count("knowledge_text"));
}

#[test]
fn forget_removes_evidence_and_discards_the_whole_draft() {
    let db = TestDb::new();
    let f = Fixture::new(&db, db.scope("erase"));
    let foreign_before = snapshot(&db, Some(f.foreign));
    assert_eq!(db.count("claim_candidate"), 3);
    let original_count = db.count("memory_input");
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM section_rebuild WHERE section_row_id = ?",
            [f.main.section],
        ),
        1
    );
    let cancel = Cancel::new();
    let ids = [InputId::random(), f.erased, f.foreign_input, f.erased];
    assert_eq!(db.forget(f.scope, &ids, &cancel).unwrap(), [f.erased]);
    assert_eq!(db.count("memory_input"), original_count - 1);
    assert_eq!(db.memory_row(f.erased), None);
    assert!(db.memory_row(f.kept).is_some());
    assert!(db.memory_row(f.pending).is_some());
    assert_eq!(
        db.query_i64("SELECT count(*) FROM memory_fts WHERE memory_fts MATCH 'purgeoriginal'"),
        0
    );
    assert_eq!(
        db.query_i64(
            "SELECT count(*) FROM knowledge_fts WHERE knowledge_fts MATCH 'purgeclaim OR emptied'"
        ),
        0
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM knowledge_fts JOIN knowledge_text ON knowledge_text.row_id = knowledge_fts.rowid
             WHERE knowledge_fts MATCH 'purgetopic' AND kind != ?",
            [KnowledgeText::Claim.as_str()],
        ),
        0
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM claim WHERE claim_id = ?",
            [f.doomed]
        ),
        0
    );
    for claim in [f.main.claim, f.surviving_claim, f.outside.claim] {
        assert_eq!(
            scalar(
                &db,
                "SELECT count(*) FROM claim WHERE claim_id = ?",
                [claim]
            ),
            1
        );
    }
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM claim_judgment
             JOIN claim AS source ON source.row_id = source_claim_row_id
             JOIN claim AS candidate ON candidate.row_id = candidate_claim_row_id
             WHERE source.claim_id = ? AND candidate.claim_id = ?",
            params![f.main.claim, f.surviving_claim],
        ),
        2
    );
    let remaining = snapshot(&db, Some(f.scope));
    for (table, count) in [
        ("claim", 3),
        ("claim_evidence", 3),
        ("claim_time", 6),
        ("claim_judgment", 2),
        ("claim_candidate", 1),
        ("claim_vector", 4),
        ("claim_vector_failure", 4),
        ("topic", 1),
        ("topic_member", 1),
        ("entity", 2),
        ("entity_claim", 2),
        ("entity_candidate", 1),
        ("entity_judgment", 1),
        ("entity_profile", 1),
        ("entity_profile_member", 2),
        ("entity_vector", 4),
        ("entity_vector_failure", 4),
        // The draft under way is gone; an empty one with a new ID replaces it.
        ("extraction_draft", 1),
        ("extraction_carryover", 0),
        ("extraction_done", 2),
        ("memory_vector", 4),
        ("vector_failure", 4),
        ("llm_failure", 3),
        ("section", 2),
        ("section_rebuild", 2),
    ] {
        assert_eq!(scope_count(&remaining, table), count, "{table}");
    }
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM topic WHERE topic_id = ?",
            [f.outside.topic]
        ),
        1
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM section WHERE row_id = ?",
            [f.emptied.section]
        ),
        0
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM section_rebuild WHERE section_row_id = ?",
            [f.main.section],
        ),
        1
    );
    assert_eq!(snapshot(&db, Some(f.foreign)), foreign_before);
    assert_integrity(&db);

    let after = snapshot(&db, None);
    assert!(db.forget(f.scope, &ids, &cancel).unwrap().is_empty());
    assert_eq!(snapshot(&db, None), after);
}

#[test]
fn a_foreign_key_error_rolls_back_the_entire_forget() {
    let db = TestDb::new();
    let f = Fixture::new(&db, db.scope("rollback"));
    let input = db.memory_row(f.erased).unwrap();
    let cancel = Cancel::new();
    db.write(&cancel, |w| {
        let foreign_keys: bool = w.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
        assert!(foreign_keys);
        // Inject a reference the public API does not allow so that the
        // final Memory deletion fails after the earlier cleanup statements.
        w.execute(
            "UPDATE claim_evidence SET input_row_id = ?, end_char = 1
             WHERE claim_row_id = (SELECT row_id FROM claim WHERE claim_id = ?)",
            params![input, f.foreign_graph.claim],
        )?;
        Ok(())
    })
    .unwrap();
    let before = snapshot(&db, None);
    let result = db.forget(f.scope, &[f.erased], &cancel);
    assert!(matches!(
        result,
        Err(Error::Sqlite(error))
            if error.extended_code() == Some(rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY)
    ));
    assert_eq!(snapshot(&db, None), before);
    assert_integrity(&db);
}

fn check_scope_erasure(clear: bool) {
    let db = TestDb::new();
    let scope = if clear {
        db.global_scope()
    } else {
        db.scope("delete")
    };
    let f = Fixture::new(&db, scope);
    let cancel = Cancel::new();
    let foreign_before = snapshot(&db, Some(f.foreign));
    let own_before = snapshot(&db, Some(scope));
    assert_eq!(scope_count(&own_before, "claim_candidate"), 3);
    if clear {
        let before = snapshot(&db, None);
        assert!(matches!(
            db.delete_scope(scope, &cancel),
            Err(Error::GlobalScopeUndeletable)
        ));
        assert_eq!(snapshot(&db, None), before);
        assert_eq!(db.clear_scope(scope, &cancel).unwrap(), 4);
        assert_eq!(db.clear_scope(scope, &cancel).unwrap(), 0);
    } else {
        assert_eq!(db.delete_scope(scope, &cancel).unwrap(), 4);
    }
    db.wait_for_scope_deletions();
    let own_after = snapshot(&db, Some(scope));
    for ((table, before), (_, after)) in own_before.iter().zip(&own_after) {
        if clear && ["scope", "scope_alias", "llm_usage"].contains(table) {
            assert_eq!(after, before, "{table}");
        } else {
            assert!(after.is_empty(), "{table}");
        }
    }
    assert_eq!(snapshot(&db, Some(f.foreign)), foreign_before);
    for &(table, _) in SCOPED {
        assert_eq!(
            db.count(table),
            (scope_count(&foreign_before, table) + scope_count(&own_after, table)) as i64,
            "no unowned rows remain in {table}"
        );
    }
    assert_eq!(db.count("vector_target"), 4);
    assert_integrity(&db);
}

#[test]
fn clear_scope_erases_a_global_scopes_contents_and_keeps_its_metadata() {
    check_scope_erasure(true);
}

#[test]
fn delete_scope_erases_every_owned_row() {
    check_scope_erasure(false);
}

#[test]
fn a_deleted_scope_is_unknown_even_while_its_records_still_exist() {
    let mut db = TestDb::new();
    // Leave the physical rows in place throughout the visibility checks.
    db.stop_scope_sweeper();
    let cancel = Cancel::new();
    let alias = ScopeAlias {
        kind: AliasKind::DisplayName,
        value: "Harbor alias".into(),
    };
    let create = || {
        db.create_scope(
            ScopeKind::Project,
            "harbor",
            std::slice::from_ref(&alias),
            &cancel,
        )
        .unwrap()
    };
    let scope = create();
    let input = SaveInput {
        scope_id: scope,
        speaker: None,
        body: "harbor lighthouse".into(),
        occurred_at: None,
        source_tag: None,
        conversation_id: None,
        dedupe_key: None,
    };
    let memory = db.save(&input, &cancel).unwrap();
    let published = graph(&db, scope, memory, "harbor");
    let pending = db.memory(scope, "harbor pending");
    let group = db.group_of(pending);
    let prompt = PromptFingerprint::from_bytes([1; 32]);
    let request = LlmInputRequest {
        stage: Stage::Plan,
        scope_id: scope,
        target_key: TargetKey::of_group(group),
        prompt,
        input_limit_bytes: 65_536,
    };
    let ticket = db
        .prepare_llm_input(&request, &cancel)
        .unwrap()
        .unwrap()
        .ticket;
    let usage = LlmUsageRecord {
        call_id: CallId::random(),
        stage: Stage::Plan,
        scope_id: scope,
        target_key: request.target_key,
        provider_id: "provider".into(),
        model_id: "model".into(),
        started_at: 0,
        duration_ms: 1,
        result: LlmCallResult::Completed,
        input_tokens: None,
        output_tokens: None,
        cached_input_tokens: None,
        reasoning_output_tokens: None,
    };
    db.record_llm_usage(&usage, &cancel).unwrap();
    let target = VectorTarget {
        id: TargetId::from_bytes([5; 32]),
        dimensions: 2,
        max_chars: 64,
    };
    let missing = db
        .missing_vector_chunks(&target, VectorSubject::Memory, &[scope], 10, &cancel)
        .unwrap();
    assert_eq!(missing.len(), 2);
    let mut vectors: Vec<_> = missing
        .into_iter()
        .map(|subject| SubjectVectors {
            subject: subject.subject,
            vectors: subject
                .chunks
                .iter()
                .map(|chunk| ChunkVector {
                    index: chunk.index,
                    vector: vec![1.0, 0.0],
                })
                .collect(),
        })
        .collect();
    for subject in [
        VectorSubjectId::Claim(published.claim),
        VectorSubjectId::EntityName(published.entity),
        VectorSubjectId::EntityDescription(published.entity),
    ] {
        vectors.push(SubjectVectors {
            subject,
            vectors: vec![ChunkVector {
                index: 0,
                vector: vec![1.0, 0.0],
            }],
        });
    }

    assert_eq!(db.delete_scope(scope, &cancel).unwrap(), 2);
    assert_eq!(db.pending_scope_deletions(&cancel).unwrap(), 1);
    assert_eq!(db.count("memory_input"), 2);
    assert!(db.list_scopes(&cancel).unwrap().is_empty());
    let replacement = create();
    assert_ne!(replacement, scope);
    let before = snapshot(&db, None);

    fn unknown<T: std::fmt::Debug>(result: Result<T>) {
        let error = result.expect_err("the hidden Scope must be rejected");
        assert!(matches!(error, Error::UnknownScope), "{error:?}");
    }
    unknown(db.save(&input, &cancel));
    let absent_input = SaveInput {
        scope_id: ScopeId::random(),
        ..input.clone()
    };
    assert_eq!(
        db.save_many(&[input], &cancel).unwrap(),
        db.save_many(&[absent_input], &cancel).unwrap()
    );
    unknown(db.get(scope, memory, &cancel));
    unknown(db.find(
        &FindInput {
            scope_ids: vec![replacement, scope],
            words: Some("harbor".into()),
            ..FindInput::default()
        },
        &cancel,
    ));
    unknown(db.search(
        &SearchInput {
            scope_ids: vec![replacement, scope],
            query: "harbor".into(),
            ..SearchInput::default()
        },
        &cancel,
    ));
    unknown(db.export_memories(scope, 10, None, &cancel));
    unknown(db.forget(scope, &[memory], &cancel));
    unknown(db.get_knowledge(scope, KnowledgeRef::Claim(published.claim), 0, &cancel));
    unknown(db.missing_vector_chunks(&target, VectorSubject::Memory, &[scope], 10, &cancel));
    unknown(db.list_llm_work(Stage::Plan, &[scope], prompt, 10, &cancel));
    unknown(db.prepare_llm_input(&request, &cancel));
    unknown(db.rebuild_conversation(scope, group, &cancel));
    unknown(db.rebuild_topic(scope, published.topic, &cancel));
    unknown(db.clear_scope(scope, &cancel));
    unknown(db.delete_scope(scope, &cancel));
    unknown(db.update_scope(scope, &ScopeUpdate::default(), &cancel));
    unknown(db.record_llm_usage(&usage, &cancel));
    unknown(db.llm_usage(scope, Period::default(), &cancel));
    unknown(db.clear_llm_failures(Stage::Plan, scope, &cancel));

    assert_eq!(
        db.save_llm_response(&ticket, "{}", &cancel).unwrap(),
        SaveLlmOutcome::Stale
    );
    assert!(!db.mark_llm_failed(&ticket, &cancel).unwrap());
    assert_eq!(
        db.save_vectors(&target, &vectors, &cancel).unwrap(),
        vec![SaveVectorsOutcome::Rejected(VectorRejection::SubjectMissing); vectors.len()]
    );
    for vector in vectors {
        db.mark_vector_failed(&target, vector.subject, &cancel)
            .unwrap();
    }
    assert_eq!(snapshot(&db, None), before);
}

#[test]
fn hidden_scope_usage_is_purged_in_bounded_writes_before_removing_the_scope() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let cancel = Cancel::new();
    let scope = db.scope("usage to purge");
    let mut usage = LlmUsageRecord {
        call_id: CallId::random(),
        stage: Stage::Plan,
        scope_id: scope,
        target_key: TargetKey::of_group(GroupId::random()),
        provider_id: "provider".into(),
        model_id: "model".into(),
        started_at: 0,
        duration_ms: 1,
        result: LlmCallResult::Completed,
        input_tokens: None,
        output_tokens: None,
        cached_input_tokens: None,
        reasoning_output_tokens: None,
    };
    let batch_size = scopes::BATCH_SIZE;
    for _ in 0..3 * batch_size + 1 {
        usage.call_id = CallId::random();
        db.record_llm_usage(&usage, &cancel).unwrap();
    }
    assert_eq!(db.delete_scope(scope, &cancel).unwrap(), 0);
    for (previous, remaining) in [
        (None, 2 * batch_size + 1),
        (Some(scope), batch_size + 1),
        (Some(scope), 1),
    ] {
        db.write(&cancel, |w| {
            assert!(
                matches!(scopes::purge_batch(w, previous)?, scopes::Batch::More(id) if id == scope)
            );
            Ok(())
        })
        .unwrap();
        assert_eq!(db.count("llm_usage"), remaining);
        assert_eq!(db.pending_scope_deletions(&cancel).unwrap(), 1);
    }
    db.write(&cancel, |w| {
        assert!(matches!(
            scopes::purge_batch(w, Some(scope))?,
            scopes::Batch::Finished
        ));
        Ok(())
    })
    .unwrap();
    assert_eq!(db.count("llm_usage"), 0);
    assert_eq!(db.count("scope"), 0);
    assert_integrity(&db);
}

#[test]
fn reopening_resumes_a_partially_purged_scope() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let cancel = Cancel::new();
    let scope = db.scope("partial");
    for _ in 0..321 {
        let _ = db.memory(scope, "text to purge");
    }
    assert_eq!(db.delete_scope(scope, &cancel).unwrap(), 321);
    db.write(&cancel, |w| {
        assert!(matches!(scopes::purge_batch(w, None)?, scopes::Batch::More(id) if id == scope));
        Ok(())
    })
    .unwrap();
    assert_eq!(db.count("memory_input"), 221);
    assert_eq!(db.pending_scope_deletions(&cancel).unwrap(), 1);
    db.close();
    db.reopen();
    db.wait_for_scope_deletions();
    assert_eq!(db.count("memory_input"), 0);
    assert_eq!(db.count("memory_fts"), 0);
    assert_eq!(db.count("scope"), 0);
    assert_integrity(&db);
}

fn check_rebuild(by_topic: bool) {
    let db = TestDb::new();
    let f = Fixture::new(&db, db.scope("rebuild"));
    let cancel = Cancel::new();
    let own_before = snapshot(&db, Some(f.scope));
    assert_eq!(scope_count(&own_before, "claim_candidate"), 3);
    let foreign_before = snapshot(&db, Some(f.foreign));

    if by_topic {
        let before = snapshot(&db, None);
        assert_eq!(
            db.rebuild_topic(f.scope, f.foreign_graph.topic, &cancel)
                .unwrap(),
            None
        );
        assert_eq!(
            db.rebuild_topic(f.scope, TopicId::random(), &cancel)
                .unwrap(),
            None
        );
        assert_eq!(snapshot(&db, None), before);
        assert_eq!(
            db.rebuild_topic(f.scope, f.main.topic, &cancel).unwrap(),
            Some(2),
            "the Topic of the draft is deleted but not counted"
        );
        assert_eq!(
            db.rebuild_topic(f.scope, f.main.topic, &cancel).unwrap(),
            None
        );
    } else {
        assert_eq!(
            db.rebuild_conversation(f.scope, f.group, &cancel).unwrap(),
            2,
            "the Topic of the draft is deleted but not counted"
        );
        assert_eq!(
            db.rebuild_conversation(f.scope, f.group, &cancel).unwrap(),
            0
        );
    }

    let own_after = snapshot(&db, Some(f.scope));
    for ((table, before), (_, after)) in own_before.iter().zip(&own_after) {
        if [
            "scope",
            "scope_alias",
            "llm_usage",
            "memory_input",
            "memory_fts",
            "memory_vector",
            "vector_failure",
        ]
        .contains(table)
        {
            assert_eq!(after, before, "{table}");
        }
    }
    for (table, count) in [
        ("claim", 1),
        ("claim_evidence", 1),
        ("claim_time", 2),
        ("claim_judgment", 0),
        ("claim_candidate", 0),
        ("claim_vector", 2),
        ("claim_vector_failure", 2),
        ("topic", 1),
        ("topic_member", 1),
        ("entity", 2),
        ("entity_claim", 2),
        ("entity_candidate", 1),
        ("entity_judgment", 1),
        ("entity_profile", 1),
        ("entity_profile_member", 2),
        ("entity_vector", 4),
        ("entity_vector_failure", 4),
        // The rebuild leaves one empty draft with a new ID in place of the old one.
        ("extraction_draft", 1),
        ("extraction_carryover", 0),
        ("extraction_done", 1),
        ("llm_failure", 3),
        ("section", 1),
        ("section_rebuild", 1),
    ] {
        assert_eq!(scope_count(&own_after, table), count, "{table}");
    }
    let outside_row = db.memory_row(f.outside_memory).unwrap();
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM extraction_done WHERE input_row_id = ?",
            [outside_row]
        ),
        1
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM topic WHERE topic_id = ?",
            [f.outside.topic]
        ),
        1
    );
    assert_eq!(snapshot(&db, Some(f.foreign)), foreign_before);
    assert_integrity(&db);
}

#[test]
fn rebuild_conversation_erases_only_derived_rows_of_the_group() {
    check_rebuild(false);
}

#[test]
fn rebuild_topic_resolves_the_group_in_the_requested_scope() {
    check_rebuild(true);
}

#[test]
fn a_memory_without_a_conversation_is_its_own_group() {
    let db = TestDb::new();
    let scope = db.scope("standalone");
    let solo = db.memory(scope, "standalone");
    let other = db.memory(scope, "separate");
    let solo_graph = graph(&db, scope, solo, "solo");
    let other_graph = graph(&db, scope, other, "other");
    let group = GroupId::from(solo);
    group_failures(&db, scope, group);
    let cancel = Cancel::new();
    assert_eq!(db.rebuild_conversation(scope, group, &cancel).unwrap(), 1);
    assert!(db.memory_row(solo).is_some());
    assert_eq!(
        db.rebuild_topic(scope, solo_graph.topic, &cancel).unwrap(),
        None
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM topic WHERE topic_id = ?",
            [other_graph.topic]
        ),
        1
    );

    // The rebuild left an empty draft; replace it with one that is under way.
    assert_eq!(
        db.query_i64(
            "SELECT count(*) FROM extraction_draft
             WHERE revision = 1 AND read_input_row_id IS NULL AND read_complete = 0"
        ),
        1
    );
    db.write(&cancel, |w| {
        w.execute("DELETE FROM extraction_draft", [])?;
        Ok(())
    })
    .unwrap();
    draft(&db, scope, solo, solo);
    group_failures(&db, scope, group);
    assert_eq!(
        db.forget(scope, &[other, solo, other], &cancel).unwrap(),
        [other, solo]
    );
    assert_eq!(db.count("extraction_draft"), 0);
    assert_eq!(db.count("extraction_carryover"), 0);
    assert_eq!(db.count("section"), 0);
    assert_eq!(db.count("llm_failure"), 0);
    assert_integrity(&db);
}

#[test]
fn forget_clears_the_group_failures_even_without_a_draft() {
    let db = TestDb::new();
    let scope = db.scope("failed before a draft");
    let group = ConversationId::from_bytes([3; 16]);
    let input = conversation_memory(&db, scope, group, "discard this");
    let remaining = conversation_memory(&db, scope, group, "keep this");
    let other = ConversationId::from_bytes([4; 16]);
    let _ = conversation_memory(&db, scope, other, "another conversation");
    llm_failure(&db, scope, Stage::Plan, TargetKey::of_group(group.into()));
    llm_failure(
        &db,
        scope,
        Stage::Contents,
        TargetKey::of_group(group.into()),
    );
    llm_failure(&db, scope, Stage::Plan, TargetKey::of_group(other.into()));
    assert_eq!(db.forget(scope, &[input], &Cancel::new()).unwrap(), [input]);
    assert!(db.memory_row(remaining).is_some());
    // Only the marks of the conversation that lost a Memory are gone.
    assert_eq!(db.count("llm_failure"), 1);
    assert_integrity(&db);
}

#[test]
fn every_operation_rejects_an_unknown_scope() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let unknown = ScopeId::random();
    assert!(matches!(
        db.forget(unknown, &[], &cancel),
        Err(Error::UnknownScope)
    ));
    assert!(matches!(
        db.delete_scope(unknown, &cancel),
        Err(Error::UnknownScope)
    ));
    assert!(matches!(
        db.clear_scope(unknown, &cancel),
        Err(Error::UnknownScope)
    ));
    assert!(matches!(
        db.rebuild_conversation(unknown, GroupId::random(), &cancel),
        Err(Error::UnknownScope)
    ));
    assert!(matches!(
        db.rebuild_topic(unknown, TopicId::random(), &cancel),
        Err(Error::UnknownScope)
    ));
}

fn read_runs_during(db: &TestDb, write: impl FnOnce() + Send) -> usize {
    let (read_started, start_write) = mpsc::channel();
    let (write_done, resume_read) = mpsc::channel();
    let runs = Cell::new(0);
    std::thread::scope(|threads| {
        threads.spawn(move || {
            start_write.recv().unwrap();
            write();
            write_done.send(()).unwrap();
        });
        db.read(&Cancel::new(), |r| {
            r.query_row("SELECT count(*) FROM memory_input", [], |row| {
                row.get::<_, i64>(0)
            })?;
            runs.set(runs.get() + 1);
            if runs.get() == 1 {
                read_started.send(()).unwrap();
                resume_read.recv().unwrap();
            }
            Ok(())
        })
        .unwrap();
    });
    runs.get()
}

#[test]
fn a_read_retries_only_when_an_operation_deletes_rows() {
    let db = TestDb::new();
    let scope = db.scope("snapshots");
    let input = db.memory(scope, "remember this");
    let group = db.group_of(input);
    db.mark_extracted(&[input]);
    let cancel = Cancel::new();
    assert_eq!(
        read_runs_during(&db, || {
            assert_eq!(db.rebuild_conversation(scope, group, &cancel).unwrap(), 0);
        }),
        2,
        "removing only the extraction marker still deletes a row"
    );
    assert_eq!(
        read_runs_during(&db, || {
            assert_eq!(db.rebuild_conversation(scope, group, &cancel).unwrap(), 0);
        }),
        2,
        "a second rebuild replaces the empty draft the first one left"
    );
    assert_eq!(
        read_runs_during(&db, || {
            assert_eq!(db.forget(scope, &[input], &cancel).unwrap(), [input]);
        }),
        2
    );
    assert_eq!(
        read_runs_during(&db, || {
            assert!(db.forget(scope, &[input], &cancel).unwrap().is_empty());
        }),
        1
    );
    assert_eq!(
        read_runs_during(&db, || {
            assert_eq!(db.clear_scope(scope, &cancel).unwrap(), 0);
        }),
        1
    );
    assert_eq!(
        read_runs_during(&db, || {
            assert_eq!(db.delete_scope(scope, &cancel).unwrap(), 0);
        }),
        2,
        "hiding an empty Scope still invalidates snapshots"
    );
}

#[test]
fn purging_hidden_rows_does_not_repeat_a_read() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let cancel = Cancel::new();
    let scope = db.scope("purged");
    let _ = db.memory(scope, "purge this");
    assert_eq!(db.delete_scope(scope, &cancel).unwrap(), 1);
    assert_eq!(
        read_runs_during(&db, || {
            db.sweep_hidden_scopes(&cancel).unwrap();
            assert!(db.truncate_is_pending());
        }),
        1
    );
    assert!(!db.truncate_is_pending());
    assert_eq!(db.pending_scope_deletions(&cancel).unwrap(), 0);
}

#[test]
fn forgetting_the_last_pending_memory_leaves_no_draft_behind() {
    use crate::{LlmInputRequest, PromptFingerprint};

    let db = TestDb::new();
    let scope = db.scope("finished and pending");
    let conversation = ConversationId::from_bytes([5; 16]);
    let finished = conversation_memory(&db, scope, conversation, "already extracted");
    let pending = conversation_memory(&db, scope, conversation, "under way");
    let kept = conversation_memory(&db, scope, conversation, "still waiting");
    db.mark_extracted(&[finished]);
    draft(&db, scope, pending, pending);
    let cancel = Cancel::new();

    // Work is left, so a new draft replaces the discarded one.
    assert_eq!(db.forget(scope, &[pending], &cancel).unwrap(), [pending]);
    assert_eq!(db.count("extraction_draft"), 1);

    // Nothing is left to extract: a draft would only fix a range without work.
    assert_eq!(db.forget(scope, &[kept], &cancel).unwrap(), [kept]);
    assert_eq!(db.count("extraction_draft"), 0);

    // A Memory saved afterwards is read by the next `plan`.
    let _ = conversation_memory(&db, scope, conversation, "said afterwards");
    let prompt = PromptFingerprint::from_bytes([1; 32]);
    let work = db
        .list_llm_work(Stage::Plan, &[scope], prompt, 10, &cancel)
        .unwrap();
    assert_eq!(work.len(), 1);
    let prepared = db
        .prepare_llm_input(
            &LlmInputRequest {
                stage: Stage::Plan,
                scope_id: scope,
                target_key: work[0].target_key,
                prompt,
                input_limit_bytes: 65_536,
            },
            &cancel,
        )
        .unwrap()
        .unwrap();
    assert!(prepared.markdown.unwrap().contains("said afterwards"));
    assert_integrity(&db);
}

#[test]
fn deleting_one_claim_removes_its_candidates_in_both_directions() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let evidence = db.memory(scope, "evidence");
    let [old, deleted, new] =
        ["first", "second", "third"].map(|text| db.claim(scope, text, &[evidence]));
    let target = VectorTarget {
        id: TargetId::from_bytes([1; 32]),
        dimensions: 2,
        max_chars: 64,
    };
    for id in [old, deleted, new] {
        db.vector(&target, VectorSubjectId::Claim(id), &[1.0, 0.0]);
    }
    assert_eq!(db.count("claim_candidate"), 3);
    let row = scalar(
        &db,
        "SELECT row_id FROM claim WHERE claim_id = ?",
        [deleted],
    );
    db.write(&Cancel::new(), |writer| {
        writer.mark_deleted();
        records::delete_claim(writer, row)
    })
    .unwrap();
    assert_eq!(db.count("claim"), 2);
    assert_eq!(db.count("claim_candidate"), 1);
    assert_integrity(&db);
}
