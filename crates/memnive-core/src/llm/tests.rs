mod contract;

use super::entity::judge::fixtures::{built, total_limit};
use super::plan::PlanInput;
use super::{
    Built, LlmInputRequest, LlmWork, PreparedLlmInput, SaveLlmOutcome,
    SaveLlmOutcome::{Invalid, Published, Saved, Stale},
    Ticket,
};
use crate::ids::{ConversationId, GroupId, InputId, ScopeId, TargetKey};
use crate::testing::{TestDb, TestMemory};
use crate::time::bounds::timestamp;
use crate::{Cancel, EntityDecision, Error, Stage};
use rusqlite::params;
use serde_json::{Value, json};

const LIMIT: u32 = 65_536;
const EMPTY_PLAN: &str = r#"{"claims":[],"carryoverMemoryIds":[]}"#;
const EMPTY_CONTENTS: &str = r#"{"topics":[],"entities":[]}"#;

fn memory(
    db: &TestDb,
    scope: ScopeId,
    conversation: ConversationId,
    body: &str,
    occurred_at: Option<i64>,
) -> InputId {
    db.memory_with(&TestMemory {
        conversation_id: Some(conversation),
        occurred_at,
        ..TestMemory::new(scope, body)
    })
}

fn list(db: &TestDb, stage: Stage, scopes: &[ScopeId], limit: u32) -> Vec<LlmWork> {
    db.list_llm_work(stage, scopes, limit, &Cancel::new())
        .unwrap()
}

fn request(stage: Stage, scope_id: ScopeId, target_key: TargetKey, limit: u32) -> LlmInputRequest {
    LlmInputRequest {
        stage,
        scope_id,
        target_key,
        input_limit_bytes: total_limit(stage, limit),
    }
}

fn prepare(
    db: &TestDb,
    stage: Stage,
    scope: ScopeId,
    key: TargetKey,
    limit: u32,
) -> PreparedLlmInput {
    db.prepare_llm_input(&request(stage, scope, key, limit), &Cancel::new())
        .unwrap()
        .unwrap()
}

fn plan(db: &TestDb, prepared: &PreparedLlmInput) -> PlanInput {
    let Built::Plan(prepared) = built(db, prepared) else {
        panic!("expected Plan input");
    };
    prepared.input
}

fn model_value(db: &TestDb, prepared: &PreparedLlmInput) -> Value {
    match built(db, prepared) {
        Built::Plan(prepared) => super::markdown::value(&prepared.input),
        Built::Contents(prepared) => super::markdown::value(&prepared.input),
        _ => panic!("expected Plan or Contents input"),
    }
    .unwrap()
}

fn save(db: &TestDb, ticket: &Ticket, response: impl AsRef<str>) -> SaveLlmOutcome {
    db.save_llm_response(ticket, response.as_ref(), &Cancel::new())
        .unwrap()
}

fn claim(id: &str, text: &str, evidence: &[&str]) -> Value {
    json!({
        "id":id, "text":text, "position":null,
        "validTime":{"from":{"kind":"unknown"},"to":{"kind":"unknown"}},
        "occurredTime":null, "memoryIds":evidence,
    })
}

fn extracted(claims: &[Value], carryover: &[&str]) -> String {
    json!({"claims":claims,"carryoverMemoryIds":carryover}).to_string()
}

fn organized(id: &str, title: &str) -> String {
    json!({
        "topics":[{"id":"d1","title":title,"category":"semantic","claimIds":[id]}],
        "entities":[{"id":"e1","name":"Example","description":"Summary",
            "claimIds":[id],"targetClaimIds":[id]}],
    })
    .to_string()
}

#[test]
fn list_is_scope_qualified_ordered_limited_and_uses_standalone_groups() {
    let db = TestDb::new();
    let a = db.scope("alpha");
    let b = db.scope("beta");
    let conversation = ConversationId::from_bytes([1; 16]);
    let first = memory(&db, a, conversation, "first in alpha", Some(20));
    memory(&db, a, conversation, "second in alpha", Some(10));
    let standalone = db.memory(a, "no conversation");
    memory(&db, b, conversation, "first in beta", None);
    let extracted = db.memory(b, "already finished");
    db.mark_extracted(&[extracted]);
    let group = TargetKey::of_group(conversation.into());
    let standalone_key = TargetKey::of_group(standalone.into());
    let work = list(&db, Stage::Plan, &[b, a, b], 100);
    assert_eq!(work, list(&db, Stage::Plan, &[a, b], 100));
    assert_eq!(list(&db, Stage::Plan, &[a, b], 2), work[..2]);
    let alpha = list(&db, Stage::Plan, &[a], 3);
    assert_eq!(
        alpha.iter().map(|w| w.target_key).collect::<Vec<_>>(),
        [group, standalone_key]
    );
    assert_eq!(list(&db, Stage::Plan, &[b], 100)[0].target_key, group);
    let saved_at = db
        .read(&Cancel::new(), |reader| {
            Ok(reader.query_row(
                "SELECT saved_at FROM memory_input WHERE input_id = ?",
                [first],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(alpha[0].first_pending_saved_at, Some(saved_at));
    assert!(list(&db, Stage::Contents, &[a, b], 100).is_empty());
    assert!(matches!(
        db.list_llm_work(Stage::Plan, &[a], 0, &Cancel::new()),
        Err(Error::Invalid(_)),
    ));
    assert!(matches!(
        db.list_llm_work(
            Stage::Plan,
            &[ScopeId::from_bytes([0; 16])],
            100,
            &Cancel::new()
        ),
        Err(Error::UnknownScope),
    ));
}

#[test]
fn plan_applies_the_limit_after_ordering_by_saved_time_scope_and_group() {
    let db = TestDb::new();
    let mut scopes = [db.scope("alpha"), db.scope("beta")];
    scopes.sort_unstable_by_key(|scope| *scope.as_bytes());
    let [a, b] = scopes;
    let group = |byte| ConversationId::from_bytes([byte; 16]);
    let rows = [
        (memory(&db, a, group(3), "latest", Some(1)), 30),
        (memory(&db, a, group(2), "tied second", Some(2)), 20),
        (memory(&db, b, group(1), "earliest", Some(5)), 10),
        (memory(&db, a, group(1), "tied first", Some(4)), 20),
        (memory(&db, b, group(2), "tied across scopes", Some(3)), 20),
    ];
    // TestDb saves with the writer clock. Set fixed timestamps to cover ties.
    db.write(&Cancel::new(), |writer| {
        for (id, saved_at) in rows {
            writer.check()?;
            writer.execute(
                "UPDATE memory_input SET saved_at = ? WHERE input_id = ?",
                params![saved_at, id],
            )?;
        }
        Ok(())
    })
    .unwrap();

    let selected = list(&db, Stage::Plan, &[b, a, b], 4);
    assert_eq!(
        selected
            .iter()
            .map(|work| (work.scope_id, work.target_key, work.first_pending_saved_at))
            .collect::<Vec<_>>(),
        [
            (b, TargetKey::of_group(group(1).into()), Some(10)),
            (a, TargetKey::of_group(group(1).into()), Some(20)),
            (a, TargetKey::of_group(group(2).into()), Some(20)),
            (b, TargetKey::of_group(group(2).into()), Some(20)),
        ]
    );
    assert_eq!(list(&db, Stage::Plan, &[a, b], 1), selected[..1]);
}

#[test]
fn short_conversation_publishes_time_evidence_links_and_fts_together() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let conversation = ConversationId::from_bytes([2; 16]);
    let first_date = timestamp("2026-11-01T03:00:00Z").unwrap();
    let second = memory(
        &db,
        scope,
        conversation,
        "後から話した",
        Some(first_date + 10_000),
    );
    let first = db.memory_with(&TestMemory {
        conversation_id: Some(conversation),
        speaker: Some("担当者"),
        occurred_at: Some(first_date),
        saved_time_zone: "Asia/Tokyo",
        ..TestMemory::new(scope, "😀先に話した")
    });
    let key = TargetKey::of_group(conversation.into());
    let prepared = prepare(&db, Stage::Plan, scope, key, LIMIT);
    let input = plan(&db, &prepared);
    assert!(!input.has_more);
    assert_eq!(input.memories[0].text, "😀先に話した");
    assert_eq!(
        input.memories[0].observed_at.as_deref(),
        Some("2026-11-01T12:00:00+09:00")
    );
    assert_eq!(input.memories[1].text, "後から話した");
    assert_eq!(prepared, prepare(&db, Stage::Plan, scope, key, LIMIT));
    assert_eq!(db.count("extraction_draft"), 0);
    assert_eq!(db.count("claim"), 0);

    let mut timed = claim("c9", "Grapefruit deployment", &["m2", "m1"]);
    timed["position"] = json!("performed");
    timed["validTime"] = json!({
        "from":{"kind":"relative","basisMemoryId":"m1","offsetDays":1},
        "to":{"kind":"absolute","value":"2026-11-03T00:00:00Z"},
    });
    timed["occurredTime"] = json!({"from":"2026-11-01","to":"2026-11-02","basisMemoryId":"m1"});
    let output = extracted(&[timed, claim("c5", "Other finding", &["m2"])], &[]);
    assert_eq!(save(&db, &prepared.ticket, &output), Saved);
    assert_eq!(save(&db, &prepared.ticket, &output), Stale);
    assert_eq!(db.query_i64("SELECT revision FROM extraction_draft"), 1);
    assert_eq!(
        db.query_i64(
            "SELECT count(*) FROM claim WHERE known_from IS NULL AND section_row_id IS NULL"
        ),
        2
    );
    assert_eq!(db.count("knowledge_text"), 0);
    assert_eq!(db.count("extraction_done"), 0);
    assert!(list(&db, Stage::Plan, &[scope], 100).is_empty());
    assert_eq!(
        list(&db, Stage::Contents, &[scope], 100),
        [LlmWork {
            scope_id: scope,
            target_key: key,
            first_pending_saved_at: None
        }]
    );
    let first_claim = db.query_i64("SELECT min(row_id) FROM claim");
    db.read(&Cancel::new(), |reader| {
        let mut statement = reader.prepare(
            "SELECT m.input_id, e.start_char, e.end_char FROM claim_evidence e
             JOIN memory_input m ON m.row_id = e.input_row_id WHERE claim_row_id = ? ORDER BY position",
        )?;
        let evidence = statement.query_map([first_claim], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<(InputId, i64, i64)>>>()?;
        assert_eq!(evidence, [(second, 0, 6), (first, 0, 6)]);
        let when = |axis: &str| reader.query_row(
            "SELECT basis_position, resolved_at FROM claim_time WHERE claim_row_id = ? AND axis = ?",
            params![first_claim, axis], |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, i64>(1)?)),
        );
        assert_eq!(when("valid_from")?, (Some(1), timestamp("2026-11-01T15:00:00Z").unwrap()));
        assert_eq!(when("valid_to")?, (None, timestamp("2026-11-03T00:00:00Z").unwrap()));
        assert_eq!(when("occurred_from")?, (Some(1), timestamp("2026-10-31T15:00:00Z").unwrap()));
        assert_eq!(when("occurred_to")?, (Some(1), timestamp("2026-11-01T15:00:00Z").unwrap()));
        Ok(())
    }).unwrap();
    let contents = prepare(&db, Stage::Contents, scope, key, LIMIT);
    let model = model_value(&db, &contents);
    assert_eq!(model["claims"][0]["id"], "c1");
    assert_eq!(model["claims"][0]["position"], "performed");
    assert_eq!(
        model["claims"][0]["validTime"]["from"],
        json!({"kind":"relative","basisMemoryId":"m1","offsetDays":1})
    );
    assert!(model["claims"][0].get("memoryIds").is_none());
    let output = json!({
        "topics":[{"id":"d1","title":"Citrus","category":"episodic","claimIds":["c2","c1"]}],
        "entities":[{"id":"e1","name":"Orchard","description":"Botany","claimIds":["c1","c2"],"targetClaimIds":["c1"]}],
    }).to_string();
    assert_eq!(save(&db, &contents.ticket, &output), Published);
    assert_eq!(save(&db, &contents.ticket, output), Stale);
    assert_eq!(db.count("extraction_done"), 2);
    assert_eq!(db.count("extraction_draft"), 0);
    assert_eq!(db.count("section"), 1);
    assert_eq!(db.count("knowledge_text"), 5);
    assert_eq!(db.query_i64("SELECT count(*) FROM knowledge_fts WHERE terms MATCH 'grapefruit OR citrus OR orchard OR botany'"), 4);
    assert_eq!(
        db.query_i64("SELECT claim_row_id FROM topic_member WHERE position = 1"),
        first_claim
    );
    assert_eq!(
        db.query_i64("SELECT claim_row_id FROM entity_claim WHERE is_target = 1"),
        first_claim
    );
    assert_eq!(db.query_i64("SELECT count(DISTINCT known_from) FROM (SELECT known_from FROM claim UNION ALL SELECT known_from FROM topic UNION ALL SELECT known_from FROM entity)"), 1);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM claim WHERE known_from IS NOT NULL"),
        2
    );
    assert!(list(&db, Stage::Contents, &[scope], 100).is_empty());
}

#[test]
fn bounded_round_leaves_later_rows_for_the_next_round_even_with_earlier_utterances() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let other_scope = db.scope("other");
    let conversation = ConversationId::from_bytes([3; 16]);
    let first = memory(&db, scope, conversation, "initial", Some(30));
    let other = db.memory(other_scope, "database high water mark");
    let key = TargetKey::of_group(conversation.into());
    let initial = prepare(&db, Stage::Plan, scope, key, LIMIT);
    assert_eq!(initial.ticket.max_input_row_id, db.memory_row(other));
    let late = memory(&db, scope, conversation, "arrived later", Some(10));
    assert_eq!(
        save(
            &db,
            &initial.ticket,
            extracted(&[claim("c1", "first Claim", &["m1"])], &[])
        ),
        Saved
    );
    assert!(list(&db, Stage::Plan, &[scope], 100).is_empty());
    let contents = prepare(&db, Stage::Contents, scope, key, LIMIT);
    assert_eq!(
        save(&db, &contents.ticket, organized("c1", "First topic")),
        Published
    );
    assert_eq!(
        db.query_i64("SELECT input_row_id FROM extraction_done"),
        db.memory_row(first).unwrap()
    );
    let old_topic = db.query_i64("SELECT row_id FROM topic");
    let old_entity = db.query_i64("SELECT row_id FROM entity");
    let next = prepare(&db, Stage::Plan, scope, key, LIMIT);
    assert_eq!(next.ticket.max_input_row_id, db.memory_row(late));
    assert_eq!(plan(&db, &next).memories[0].text, "arrived later");
    assert_eq!(plan(&db, &next).memories.len(), 1);
    assert_eq!(
        save(
            &db,
            &next.ticket,
            extracted(&[claim("c1", "another Claim", &["m1"])], &[])
        ),
        Saved
    );
    let contents = prepare(&db, Stage::Contents, scope, key, LIMIT);
    assert_eq!(
        save(&db, &contents.ticket, organized("c1", "Second topic")),
        Published
    );
    assert_eq!(db.count("section"), 2);
    assert_eq!(
        db.query_i64("SELECT row_id FROM topic WHERE title = 'First topic'"),
        old_topic
    );
    assert_eq!(db.query_i64("SELECT min(row_id) FROM entity"), old_entity);
    assert_eq!(db.count("entity"), 2);
    assert_eq!(db.count("extraction_done"), 2);
}

#[test]
fn carries_whole_memories_first_and_only_claims_with_fresh_evidence_are_added() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let conversation = ConversationId::from_bytes([4; 16]);
    let a = "文".repeat(50);
    let b = "次".repeat(50);
    let c = "終".repeat(50);
    let first = memory(&db, scope, conversation, &a, None);
    let second = memory(&db, scope, conversation, &b, None);
    memory(&db, scope, conversation, &c, None);
    let key = TargetKey::of_group(conversation.into());

    let limit = 625;
    let initial = prepare(&db, Stage::Plan, scope, key, limit);
    assert!(plan(&db, &initial).has_more);
    assert_eq!(plan(&db, &initial).memories.len(), 1);
    assert_eq!(plan(&db, &initial).memories[0].text, a);
    assert!(plan(&db, &initial).memories[0].fragment.is_none());
    assert_eq!(save(&db, &initial.ticket, extracted(&[], &["m1"])), Saved);
    assert_eq!(
        db.query_i64("SELECT input_row_id FROM extraction_carryover"),
        db.memory_row(first).unwrap()
    );
    assert_eq!(db.query_i64("SELECT read_char FROM extraction_draft"), 50);
    assert_eq!(list(&db, Stage::Plan, &[scope], 100).len(), 1);
    assert!(prepare(&db, Stage::Plan, scope, key, 400).request.is_none());
    let next = prepare(&db, Stage::Plan, scope, key, limit);
    assert!(next.ticket.max_input_row_id.is_none());
    assert_eq!(next, prepare(&db, Stage::Plan, scope, key, limit));
    assert!(plan(&db, &next).has_more);
    assert_eq!(plan(&db, &next).carryover_memory_ids, ["m1"]);
    assert!(plan(&db, &next).memories[0].fragment.is_none());
    assert!(
        next.request
            .as_ref()
            .unwrap()
            .input
            .contains("## ` carryoverMemoryIds `\n\n- ` m1 `\n")
    );
    assert_eq!(
        plan(&db, &next)
            .memories
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>(),
        [&a, &b]
    );
    assert_eq!(
        save(
            &db,
            &next.ticket,
            extracted(
                &[
                    claim("c1", "retained only", &["m1"]),
                    claim("c2", "new and retained", &["m2", "m1"]),
                ],
                &["m2"]
            )
        ),
        Saved
    );
    assert_eq!(save(&db, &next.ticket, EMPTY_PLAN), Stale);
    assert_eq!(db.query_i64("SELECT revision FROM extraction_draft"), 2);
    assert_eq!(db.count("claim"), 1);
    assert_eq!(
        db.query_i64("SELECT input_row_id FROM claim_evidence WHERE position = 0"),
        db.memory_row(second).unwrap()
    );

    let last = prepare(&db, Stage::Plan, scope, key, limit);
    assert!(!plan(&db, &last).has_more);
    assert_eq!(
        plan(&db, &last)
            .memories
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>(),
        [&b, &c]
    );
    assert_eq!(save(&db, &last.ticket, EMPTY_PLAN), Saved);
    let contents = prepare(&db, Stage::Contents, scope, key, LIMIT);
    assert_eq!(save(&db, &contents.ticket, EMPTY_CONTENTS), Published);
    assert_eq!(db.count("extraction_done"), 3);
    assert_eq!(db.count("extraction_carryover"), 0);
    assert_eq!(db.count("claim"), 1);
    assert_eq!(db.count("topic"), 0);
}

#[test]
fn oversized_carryover_writes_nothing_and_the_same_ticket_accepts_less() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let conversation = ConversationId::from_bytes([8; 16]);
    let first = "a".repeat(150);
    let middle = "b".repeat(20);
    let last = "c".repeat(150);
    for text in [&first, &middle, &last] {
        memory(&db, scope, conversation, text, None);
    }
    let key = TargetKey::of_group(conversation.into());
    let limit = 525;
    let initial = prepare(&db, Stage::Plan, scope, key, limit);
    assert!(plan(&db, &initial).has_more);
    assert_eq!(plan(&db, &initial).memories.len(), 2);
    let claims = [claim("c1", "new knowledge", &["m1"])];
    assert_eq!(
        save(&db, &initial.ticket, extracted(&claims, &["m1", "m2"])),
        Invalid
    );
    for table in [
        "extraction_draft",
        "extraction_carryover",
        "claim",
        "claim_evidence",
    ] {
        assert_eq!(db.count(table), 0, "{table}");
    }
    assert_eq!(prepare(&db, Stage::Plan, scope, key, limit), initial);
    assert_eq!(
        save(&db, &initial.ticket, extracted(&claims, &["m2"])),
        Saved
    );
    assert_eq!(db.count("claim"), 1);

    let next = prepare(&db, Stage::Plan, scope, key, limit);
    let input = plan(&db, &next);
    assert!(!input.has_more);
    assert_eq!(input.carryover_memory_ids, ["m1"]);
    assert_eq!(input.memories[0].text, middle);
    assert_eq!(input.memories[1].text, last);
    assert!(next.request.as_ref().unwrap().input.len() <= limit as usize);
    assert_eq!(save(&db, &next.ticket, extracted(&[], &["m1"])), Invalid);
    assert_eq!(prepare(&db, Stage::Plan, scope, key, limit), next);
    assert_eq!(save(&db, &next.ticket, EMPTY_PLAN), Saved);
}

#[test]
fn carryover_leaves_room_for_a_fragment_of_an_oversized_next_memory() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let conversation = ConversationId::from_bytes([9; 16]);
    memory(&db, scope, conversation, "held", None);
    let body = "次の文。".repeat(60);
    memory(&db, scope, conversation, &body, None);
    let key = TargetKey::of_group(conversation.into());

    let tight = prepare(&db, Stage::Plan, scope, key, 425);
    assert_eq!(plan(&db, &tight).memories.len(), 1);
    let response = extracted(&[], &["m1"]);
    assert_eq!(save(&db, &tight.ticket, &response), Invalid);
    assert_eq!(db.count("extraction_draft"), 0);

    let limit = 550;
    let initial = prepare(&db, Stage::Plan, scope, key, limit);
    assert_eq!(plan(&db, &initial).memories.len(), 1);
    assert_eq!(save(&db, &initial.ticket, &response), Saved);
    let next = prepare(&db, Stage::Plan, scope, key, limit);
    let input = plan(&db, &next);
    assert_eq!(input.carryover_memory_ids, ["m1"]);
    assert_eq!(input.memories[0].text, "held");
    assert!(!input.memories[1].text.is_empty());
    assert!(body.starts_with(&input.memories[1].text));
    assert!(input.memories[1].fragment.as_ref().unwrap().continues_after);
    assert!(next.request.as_ref().unwrap().input.len() <= limit as usize);
}

#[test]
fn oversized_memory_resumes_at_scalar_boundaries_without_losing_text() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let body = "😀界。".repeat(69);
    let id = db.memory(scope, &body);
    let key = TargetKey::of_group(id.into());
    let mut rebuilt = String::new();
    let mut chunks = 0;
    for _ in 0..20 {
        let prepared = prepare(&db, Stage::Plan, scope, key, 510);
        let input = plan(&db, &prepared);
        assert!(prepared.request.as_ref().unwrap().input.len() <= 510);
        let fragment = input.memories[0].fragment.as_ref().unwrap();
        assert_eq!(fragment.start_byte, rebuilt.len());
        assert_eq!(fragment.continues_after, input.has_more);
        assert_eq!(fragment.continues_before, !rebuilt.is_empty());
        rebuilt.push_str(&input.memories[0].text);
        chunks += 1;
        assert_eq!(
            save(
                &db,
                &prepared.ticket,
                extracted(&[claim("c1", "clause", &["m1"])], &[])
            ),
            Saved
        );
        assert_eq!(
            db.query_i64("SELECT read_char FROM extraction_draft"),
            rebuilt.chars().count() as i64
        );
        if !input.has_more {
            break;
        }
    }
    assert!(chunks > 2);
    assert_eq!(rebuilt, body);
    let contents = prepare(&db, Stage::Contents, scope, key, LIMIT);
    assert_eq!(save(&db, &contents.ticket, EMPTY_CONTENTS), Published);
    assert_eq!(db.count("claim_evidence"), chunks);
    assert_eq!(
        db.query_i64("SELECT sum(end_char - start_char) FROM claim_evidence"),
        body.chars().count() as i64
    );
}

#[test]
fn no_claims_publishes_directly_and_never_requires_contents() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let id = db.memory(scope, "no extractable claim");
    let key = TargetKey::of_group(id.into());
    let prepared = prepare(&db, Stage::Plan, scope, key, LIMIT);
    assert_eq!(save(&db, &prepared.ticket, EMPTY_PLAN), Published);
    assert_eq!(save(&db, &prepared.ticket, EMPTY_PLAN), Stale);
    assert_eq!(db.count("extraction_done"), 1);
    assert_eq!(db.count("extraction_draft"), 0);
    assert_eq!(db.count("section"), 0);
    assert_eq!(db.count("knowledge_fts"), 0);
    assert!(list(&db, Stage::Contents, &[scope], 100).is_empty());
    assert!(list(&db, Stage::Plan, &[scope], 100).is_empty());
}

#[test]
fn contents_groups_are_private_until_the_last_response_and_do_not_share_claims() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let id = db.memory(scope, "many independent claims");
    let key = TargetKey::of_group(id.into());
    let prepared = prepare(&db, Stage::Plan, scope, key, LIMIT);
    let text = "large claim ".repeat(92);
    assert_eq!(
        save(
            &db,
            &prepared.ticket,
            extracted(
                &[claim("c8", &text, &["m1"]), claim("c1", &text, &["m1"])],
                &[]
            )
        ),
        Saved
    );
    let first = prepare(&db, Stage::Contents, scope, key, 1400);
    assert_eq!(
        model_value(&db, &first)["claims"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        save(&db, &first.ticket, organized("c2", "Wrong section")),
        Invalid
    );
    assert_eq!(
        save(&db, &first.ticket, organized("c1", "First section")),
        Saved
    );
    assert_eq!(save(&db, &first.ticket, EMPTY_CONTENTS), Stale);
    assert_eq!(db.query_i64("SELECT revision FROM extraction_draft"), 2);
    assert_eq!(
        db.query_i64("SELECT organized_claim_row_id FROM extraction_draft"),
        db.query_i64("SELECT min(row_id) FROM claim")
    );
    assert_eq!(
        db.query_i64("SELECT count(*) FROM claim WHERE section_row_id IS NULL"),
        1
    );
    assert_eq!(
        db.query_i64("SELECT count(*) FROM topic WHERE known_from IS NULL"),
        1
    );
    assert_eq!(
        db.query_i64("SELECT count(*) FROM entity WHERE known_from IS NULL"),
        1
    );
    assert_eq!(db.count("knowledge_fts"), 0);
    assert_eq!(db.count("entity_candidate"), 0);
    assert_eq!(db.count("extraction_done"), 0);
    let second = prepare(&db, Stage::Contents, scope, key, 1400);
    assert_eq!(model_value(&db, &second)["claims"][0]["id"], "c2");
    assert_eq!(
        save(&db, &second.ticket, organized("c1", "Wrong section")),
        Invalid
    );
    assert_eq!(
        save(&db, &second.ticket, organized("c2", "Second section")),
        Published
    );
    assert_eq!(db.count("section"), 2);
    assert_eq!(db.count("topic"), 2);
    assert_eq!(db.count("entity"), 2);
    assert_eq!(db.count("entity_candidate"), 1);
    assert_eq!(db.count("knowledge_fts"), 8);
    assert_eq!(db.count("extraction_done"), 1);
}

#[test]
fn contents_publication_links_all_normalized_names_in_its_scope() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let foreign = db.scope("foreign");
    for seed_scope in [scope, foreign] {
        let memory = db.memory(seed_scope, "existing evidence");
        let claim = db.claim(seed_scope, "existing claim", &[memory]);
        let _ = db.entity(
            seed_scope,
            "  EXAMPLE\u{3000}Service ",
            None,
            &[(claim, true)],
        );
    }
    let memory = db.memory(scope, "new evidence");
    let key = TargetKey::of_group(memory.into());
    let plan = prepare(&db, Stage::Plan, scope, key, LIMIT);
    assert_eq!(
        save(
            &db,
            &plan.ticket,
            extracted(&[claim("c1", "new claim", &["m1"])], &[])
        ),
        Saved
    );
    let contents = prepare(&db, Stage::Contents, scope, key, LIMIT);
    assert_eq!(
        save(
            &db,
            &contents.ticket,
            json!({
                "topics": [],
                "entities": [
                    {"id":"e1","name":"Example Service","description":null,"claimIds":["c1"],"targetClaimIds":[]},
                    {"id":"e2","name":"example   service","description":null,"claimIds":["c1"],"targetClaimIds":[]}
                ]
            }).to_string(),
        ),
        Published
    );

    let pairs = db
        .read(&Cancel::new(), |reader| {
            let mut select = reader.prepare(
                "SELECT l.name, r.name FROM entity_candidate AS p
             JOIN entity AS l ON l.row_id = p.left_entity_row_id
             JOIN entity AS r ON r.row_id = p.right_entity_row_id
             WHERE l.scope_id = ? AND r.scope_id = ?
             ORDER BY p.left_entity_row_id, p.right_entity_row_id",
            )?;
            Ok(select
                .query_map([scope, scope], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    assert_eq!(
        pairs,
        [
            ("  EXAMPLE\u{3000}Service ".into(), "Example Service".into()),
            (
                "  EXAMPLE\u{3000}Service ".into(),
                "example   service".into()
            ),
            ("Example Service".into(), "example   service".into()),
        ],
    );
    assert_eq!(db.count("entity_candidate"), 3);
}

#[test]
fn plan_rejects_bad_schema_references_and_limits_without_writing() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let id = db.memory(scope, "source");
    let prepared = prepare(
        &db,
        Stage::Plan,
        scope,
        TargetKey::of_group(id.into()),
        LIMIT,
    );
    let good = claim("c1", "supported", &["m1"]);
    let mut cases = vec![
        "{".to_owned(),
        "[[],[]]".to_owned(),
        extracted(
            &[json!(["c1", "text", null, good["validTime"], null, ["m1"]])],
            &[],
        ),
        extracted(&[claim("c0", "bad ID", &["m1"])], &[]),
        extracted(&[good.clone(), good.clone()], &[]),
        extracted(&[claim("c1", "unknown evidence", &["m2"])], &[]),
        extracted(&[claim("c1", "duplicated evidence", &["m1", "m1"])], &[]),
        extracted(&[claim("c1", "empty evidence", &[])], &[]),
        extracted(&[claim("c1", &"界".repeat(5462), &["m1"])], &[]),
        extracted(&[claim("c1", "text\0text", &["m1"])], &[]),
        extracted(&[], &["m1"]),
    ];
    for removed in ["position", "occurredTime"] {
        let mut bad = good.clone();
        bad.as_object_mut().unwrap().remove(removed);
        cases.push(extracted(&[bad], &[]));
    }
    for (field, invalid) in [
        ("validTime", json!([{"kind":"unknown"},{"kind":"unknown"}])),
        ("occurredTime", json!(["2026-11-01", "2026-11-02", "m1"])),
    ] {
        let mut bad = good.clone();
        bad[field] = invalid;
        cases.push(extracted(&[bad], &[]));
    }
    for invalid_bound in [
        json!(["unknown"]),
        json!({"kind":"unknown","extra":true}),
        json!({"kind":"relative","basisMemoryId":"m2","offsetDays":1}),
        json!({"kind":"relative","basisMemoryId":"m1","offsetDays":"1"}),
        json!({"kind":"relative","basisMemoryId":"m1","offsetDays":1.5}),
        json!({"kind":"relative","basisMemoryId":"m1","offsetDays":9_007_199_254_740_992_i64}),
        json!({"kind":"absolute","value":"2026-02-30"}),
        json!({"kind":"absolute","value":"2026-03-01t08:00:00z"}),
    ] {
        let mut bad = good.clone();
        bad["validTime"]["from"] = invalid_bound;
        cases.push(extracted(&[bad], &[]));
    }
    for response in cases {
        assert_eq!(
            save(&db, &prepared.ticket, &response),
            Invalid,
            "{response}"
        );
        assert_eq!(db.count("extraction_draft"), 0);
        assert_eq!(db.count("claim"), 0);
        assert_eq!(db.count("extraction_done"), 0);
    }
    assert_eq!(save(&db, &prepared.ticket, extracted(&[good], &[])), Saved);
}

#[test]
fn contents_rejects_bad_schema_references_and_limits_without_creating_a_section() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let id = db.memory(scope, "source");
    let key = TargetKey::of_group(id.into());
    let first = prepare(&db, Stage::Plan, scope, key, LIMIT);
    assert_eq!(
        save(
            &db,
            &first.ticket,
            extracted(
                &[claim("c1", "one", &["m1"]), claim("c2", "two", &["m1"])],
                &[]
            )
        ),
        Saved
    );
    let prepared = prepare(&db, Stage::Contents, scope, key, LIMIT);
    let good: Value = serde_json::from_str(&organized("c1", "title")).unwrap();
    let mut bad = vec![
        json!([[], []]),
        json!({"topics":[["d1","title","semantic",["c1"]]],"entities":[]}),
        json!({"topics":[],"entities":[["e1","name",null,["c1"],[]]]}),
    ];
    for (pointer, value) in [
        ("/topics/0/title", json!("😀".repeat(513))),
        ("/topics/0/title", json!("one\0two")),
        ("/topics/0/claimIds", json!(["c1", "c1"])),
        ("/entities/0/name", json!("😀".repeat(513))),
        ("/entities/0/description", json!("界".repeat(5462))),
        ("/entities/0/targetClaimIds", json!(["c2"])),
        ("/entities/0/targetClaimIds", json!(["c1", "c1"])),
        ("/entities/0/claimIds", json!(["c9"])),
        ("/entities/0/id", json!("e00")),
    ] {
        let mut response = good.clone();
        *response.pointer_mut(pointer).unwrap() = value;
        bad.push(response);
    }
    let mut missing_nullable = good.clone();
    missing_nullable["entities"][0]
        .as_object_mut()
        .unwrap()
        .remove("description");
    bad.push(missing_nullable);
    let mut extra_field = good.clone();
    extra_field["topics"][0]["body"] = json!("not in the schema");
    bad.push(extra_field);
    let mut duplicate = good.clone();
    duplicate["topics"] = json!([good["topics"][0], good["topics"][0]]);
    bad.push(duplicate);
    for response in bad {
        assert_eq!(
            save(&db, &prepared.ticket, response.to_string()),
            Invalid,
            "{response}"
        );
        assert_eq!(db.count("section"), 0);
        assert_eq!(db.count("topic"), 0);
        assert_eq!(db.count("entity"), 0);
        assert_eq!(db.query_i64("SELECT revision FROM extraction_draft"), 1);
    }
    assert_eq!(
        save(&db, &prepared.ticket, organized("c1", &"😀".repeat(512))),
        Published
    );
}

#[test]
fn forget_rebuilds_only_surviving_claims_and_invalidates_the_previous_section_ticket() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let conversation = ConversationId::from_bytes([5; 16]);
    let a = memory(&db, scope, conversation, "A", None);
    let b = memory(&db, scope, conversation, "B", None);
    let c = memory(&db, scope, conversation, "C", None);
    db.mark_extracted(&[a, b, c]);
    let ca = db.claim(scope, "Claim A", &[a]);
    let cb = db.claim(scope, "Claim B", &[b]);
    let cc = db.claim(scope, "Claim C", &[c]);
    let _ = db.topic(scope, "Old topic", &[ca, cb, cc]);
    let _ = db.entity(
        scope,
        "Old entity",
        None,
        &[(ca, true), (cb, false), (cc, false)],
    );
    let original_known_from = db.query_i64("SELECT known_from FROM claim WHERE text = 'Claim C'");
    let section = db.query_i64("SELECT row_id FROM section");
    let key = TargetKey::of_section(section);
    let cancel = Cancel::new();
    assert_eq!(db.forget(scope, &[a], &cancel).unwrap(), [a]);
    let mark = LlmWork {
        scope_id: scope,
        target_key: key,
        first_pending_saved_at: None,
    };
    assert_eq!(
        list(&db, Stage::Contents, &[scope], 100),
        std::slice::from_ref(&mark)
    );
    let too_small = prepare(&db, Stage::Contents, scope, key, 124);
    assert!(too_small.request.is_none());
    assert!(
        db.mark_llm_failed(&too_small.ticket, "INPUT_LIMIT_EXCEEDED", &cancel)
            .unwrap()
    );
    assert!(list(&db, Stage::Contents, &[scope], 100).is_empty());
    assert_eq!(
        db.clear_llm_failures(Stage::Contents, scope, &cancel)
            .unwrap(),
        1
    );
    let prepared = prepare(&db, Stage::Contents, scope, key, LIMIT);
    let model = model_value(&db, &prepared);
    assert_eq!(model["claims"].as_array().unwrap().len(), 2);
    assert_eq!(model["claims"][0]["text"], "Claim B");
    assert_eq!(model["claims"][1]["text"], "Claim C");
    assert_eq!(db.count("extraction_draft"), 0);
    assert_eq!(db.count("topic"), 0);
    assert_eq!(db.count("entity"), 0);
    assert_eq!(db.count("knowledge_fts"), 2);
    assert_eq!(db.forget(scope, &[b], &cancel).unwrap(), [b]);
    assert_eq!(save(&db, &prepared.ticket, EMPTY_CONTENTS), Stale);
    assert!(
        !db.mark_llm_failed(&prepared.ticket, "outdated", &cancel)
            .unwrap()
    );
    assert_eq!(list(&db, Stage::Contents, &[scope], 100), [mark]);
    let next = prepare(&db, Stage::Contents, scope, key, LIMIT);
    let model = model_value(&db, &next);
    assert_eq!(model["claims"].as_array().unwrap().len(), 1);
    assert_eq!(model["claims"][0]["text"], "Claim C");
    assert_eq!(
        save(&db, &next.ticket, organized("c1", "New topic")),
        Published
    );
    assert_eq!(save(&db, &next.ticket, EMPTY_CONTENTS), Stale);
    assert_eq!(db.count("section_rebuild"), 0);
    assert_eq!(db.count("extraction_draft"), 0);
    assert_eq!(db.count("claim"), 1);
    assert_eq!(
        db.query_i64("SELECT known_from FROM claim"),
        original_known_from
    );
    assert_eq!(db.query_i64("SELECT section_row_id FROM topic"), section);
    assert_eq!(db.query_i64("SELECT section_row_id FROM entity"), section);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM topic WHERE known_from IS NOT NULL"),
        1
    );
    assert_eq!(
        db.query_i64(
            "SELECT count(*) FROM knowledge_fts WHERE terms MATCH 'new OR example OR summary'"
        ),
        3
    );
    assert!(list(&db, Stage::Contents, &[scope], 100).is_empty());
    assert!(list(&db, Stage::Plan, &[scope], 100).is_empty());
}

#[test]
fn rebuilding_a_section_publishes_new_name_pairs_after_forgetting_old_ones() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let conversation = ConversationId::random();
    let erased = memory(&db, scope, conversation, "erased", None);
    let kept = memory(&db, scope, conversation, "kept", None);
    let other = db.memory(scope, "other");
    db.mark_extracted(&[erased, kept, other]);
    let erased_claim = db.claim(scope, "erased claim", &[erased]);
    let kept_claim = db.claim(scope, "kept claim", &[kept]);
    let other_claim = db.claim(scope, "other claim", &[other]);
    let _ = db.entity(
        scope,
        "Example",
        None,
        &[(erased_claim, true), (kept_claim, false)],
    );
    let _ = db.entity(scope, "  EXAMPLE ", None, &[(other_claim, true)]);
    let work = list(&db, Stage::Entity, &[scope], 10);
    assert_eq!(work.len(), 1);
    let cancel = Cancel::new();
    assert_eq!(db.forget(scope, &[erased], &cancel).unwrap(), [erased]);
    assert_eq!(db.count("entity_candidate"), 0);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );

    let rebuild = list(&db, Stage::Contents, &[scope], 10);
    assert_eq!(rebuild.len(), 1);
    let contents = prepare(&db, Stage::Contents, scope, rebuild[0].target_key, LIMIT);
    assert_eq!(
        save(&db, &contents.ticket, organized("c1", "Rebuilt topic")),
        Published
    );
    let next = list(&db, Stage::Entity, &[scope], 10);
    assert_eq!(next.len(), 1);
    assert_ne!(next, work);
    assert_eq!(db.count("entity_candidate"), 1);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
}

#[test]
fn failed_marks_validate_the_ticket_and_clear_only_one_stage_and_scope() {
    let db = TestDb::new();
    let a = db.scope("alpha");
    let b = db.scope("beta");
    let alpha = db.memory(a, "alpha source");
    let other_alpha = db.memory(a, "another alpha source");
    let beta = db.memory(b, "beta source");
    let alpha = TargetKey::of_group(alpha.into());
    let other_alpha = TargetKey::of_group(other_alpha.into());
    let beta = TargetKey::of_group(beta.into());
    let cancel = Cancel::new();
    let prepared = prepare(&db, Stage::Plan, a, alpha, 1);
    assert_eq!(prepared, prepare(&db, Stage::Plan, a, alpha, 1));
    assert!(prepared.request.is_none());
    assert_eq!(save(&db, &prepared.ticket, EMPTY_PLAN), Invalid);
    for reason in ["", "invalid\0reason", &"界".repeat(65)] {
        assert!(matches!(
            db.mark_llm_failed(&prepared.ticket, reason, &cancel),
            Err(Error::Invalid(_))
        ));
    }
    assert_eq!(db.count("llm_failure"), 0);
    let mut wrong_fingerprint = prepared.ticket.clone();
    wrong_fingerprint.input_fingerprint = [0; 32];
    assert!(
        !db.mark_llm_failed(&wrong_fingerprint, "stale input", &cancel)
            .unwrap()
    );
    assert_eq!(save(&db, &wrong_fingerprint, EMPTY_PLAN), Stale);
    assert!(
        db.mark_llm_failed(&prepared.ticket, &"界".repeat(64), &cancel)
            .unwrap()
    );
    let beta = prepare(&db, Stage::Plan, b, beta, 1);
    assert!(
        db.mark_llm_failed(&beta.ticket, "INPUT_LIMIT_EXCEEDED", &cancel)
            .unwrap()
    );
    let other_alpha = prepare(&db, Stage::Plan, a, other_alpha, LIMIT);
    assert_eq!(
        save(
            &db,
            &other_alpha.ticket,
            extracted(&[claim("c1", "result", &["m1"])], &[])
        ),
        Saved
    );
    let contents = prepare(&db, Stage::Contents, a, other_alpha.ticket.target_key(), 1);
    assert!(
        db.mark_llm_failed(&contents.ticket, "INPUT_LIMIT_EXCEEDED", &cancel)
            .unwrap()
    );
    assert!(list(&db, Stage::Plan, &[a, b], 100).is_empty());
    assert!(list(&db, Stage::Contents, &[a, b], 100).is_empty());
    assert_eq!(db.clear_llm_failures(Stage::Plan, a, &cancel).unwrap(), 1);
    assert_eq!(db.clear_llm_failures(Stage::Plan, a, &cancel).unwrap(), 0);
    assert_eq!(list(&db, Stage::Plan, &[a, b], 100)[0].target_key, alpha);
    assert!(list(&db, Stage::Contents, &[a], 100).is_empty());
    assert!(list(&db, Stage::Plan, &[b], 100).is_empty());
    assert_eq!(
        db.clear_llm_failures(Stage::Contents, a, &cancel).unwrap(),
        1
    );
    assert_eq!(
        list(&db, Stage::Contents, &[a], 100)[0].target_key,
        other_alpha.ticket.target_key()
    );
    assert_eq!(db.count("llm_failure"), 1);
}

#[test]
fn first_plan_ticket_stales_when_a_later_memory_in_its_range_is_forgotten() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let conversation = ConversationId::from_bytes([6; 16]);
    let text = "x".repeat(150);
    memory(&db, scope, conversation, &text, None);
    memory(&db, scope, conversation, &text, None);
    let third = memory(&db, scope, conversation, &text, None);
    let key = TargetKey::of_group(conversation.into());
    let prepared = prepare(&db, Stage::Plan, scope, key, 400);
    assert!(plan(&db, &prepared).has_more);
    assert_eq!(plan(&db, &prepared).memories.len(), 1);
    assert_eq!(db.forget(scope, &[third], &Cancel::new()).unwrap(), [third]);
    assert_eq!(save(&db, &prepared.ticket, EMPTY_PLAN), Stale);
    assert!(
        !db.mark_llm_failed(&prepared.ticket, "stale", &Cancel::new())
            .unwrap()
    );
    assert_eq!(db.count("extraction_draft"), 0);
    assert_eq!(db.count("llm_failure"), 0);
}

#[test]
fn new_draft_id_invalidates_a_ticket_even_at_the_same_revision_and_read_position() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let conversation = ConversationId::from_bytes([7; 16]);
    let group: GroupId = conversation.into();
    let key = TargetKey::of_group(group);
    for _ in 0..2 {
        memory(&db, scope, conversation, &"x".repeat(150), None);
    }
    let first = prepare(&db, Stage::Plan, scope, key, 400);
    assert_eq!(save(&db, &first.ticket, EMPTY_PLAN), Saved);
    let obsolete = prepare(&db, Stage::Plan, scope, key, 400);
    let obsolete_input = plan(&db, &obsolete);
    db.rebuild_conversation(scope, group, &Cancel::new())
        .unwrap();
    let first = prepare(&db, Stage::Plan, scope, key, 400);
    assert_eq!(save(&db, &first.ticket, EMPTY_PLAN), Saved);
    let current = prepare(&db, Stage::Plan, scope, key, 400);
    assert_eq!(obsolete_input, plan(&db, &current));
    assert_eq!(obsolete.request, current.request);
    assert_ne!(obsolete.ticket, current.ticket);
    assert_eq!(save(&db, &obsolete.ticket, EMPTY_PLAN), Stale);
    assert_eq!(save(&db, &current.ticket, EMPTY_PLAN), Published);
}

#[test]
fn relative_boundary_without_utterance_stays_unresolved() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let id = db.memory(scope, "missing utterance time");
    let prepared = prepare(
        &db,
        Stage::Plan,
        scope,
        TargetKey::of_group(id.into()),
        LIMIT,
    );
    assert!(plan(&db, &prepared).memories[0].observed_at.is_none());
    let mut result = claim("c1", "claim", &["m1"]);
    for days in [
        200_000_000,
        -9_007_199_254_740_991_i64,
        9_007_199_254_740_991,
    ] {
        result["validTime"]["to"] =
            json!({"kind":"relative","basisMemoryId":"m1","offsetDays":days});
        assert_eq!(
            save(&db, &prepared.ticket, extracted(&[result.clone()], &[])),
            Invalid
        );
        assert_eq!(db.count("extraction_draft"), 0);
        assert_eq!(db.count("claim"), 0);
    }
    result["validTime"]["to"] = json!({"kind":"relative","basisMemoryId":"m1","offsetDays":-1.0});
    let output = extracted(&[result], &[]);
    assert_eq!(save(&db, &prepared.ticket, output), Saved);
    assert_eq!(db.query_i64("SELECT count(*) FROM claim_time WHERE offset_days = -1 AND basis_position = 0 AND resolved_at IS NULL"), 1);
}

fn assert_exact_markdown(
    db: &TestDb,
    stage: Stage,
    scope: ScopeId,
    key: TargetKey,
    expected: &str,
) -> PreparedLlmInput {
    let all = prepare(db, stage, scope, key, LIMIT);
    let request = all.request.as_ref().unwrap();
    let body = &request.input;
    assert!(body.starts_with("# Input data\n"), "{stage:?}");
    assert!(body.contains(expected), "{stage:?}");
    let overhead = request.instructions.len() + request.response_schema.len();
    let bytes = u32::try_from(overhead + body.len()).unwrap();
    let with_limit = |input_limit_bytes| {
        let request = LlmInputRequest {
            stage,
            scope_id: scope,
            target_key: key,
            input_limit_bytes,
        };
        db.prepare_llm_input(&request, &Cancel::new())
            .unwrap()
            .unwrap()
    };
    let too_small = with_limit(bytes - 1);
    // An oversized Plan Memory may fit after splitting.
    if let Some(request) = &too_small.request {
        assert_eq!(stage, Stage::Plan);
        assert!(plan(db, &too_small).has_more);
        assert!(overhead + request.input.len() < bytes as usize);
    }
    let exact = with_limit(bytes);
    assert_eq!(all.request, exact.request, "{stage:?}");
    assert_eq!(exact, with_limit(bytes), "{stage:?}");
    let no_body = with_limit(u32::try_from(overhead - 1).unwrap());
    assert!(no_body.request.is_none(), "{stage:?}");
    assert_eq!(no_body.ticket.stage(), stage);
    assert_eq!(no_body.ticket.target_key(), key);
    exact
}

#[test]
fn json_can_fit_while_markdown_exceeds_the_budget() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let id = db.memory(scope, "短い");
    let key = TargetKey::of_group(id.into());
    let full = assert_exact_markdown(&db, Stage::Plan, scope, key, "短い");
    let json_bytes = serde_json::to_vec(&model_value(&db, &full)).unwrap().len();
    assert!(json_bytes < full.request.as_ref().unwrap().input.len());
    let too_small = prepare(&db, Stage::Plan, scope, key, json_bytes.try_into().unwrap());
    assert!(too_small.request.is_none());
}

#[test]
fn plan_and_contents_accept_markdown_that_fits_when_json_does_not() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let text = "\"\\\r\n😀".repeat(250) + "  ```\r\n末尾  ";
    let id = db.memory(scope, &text);
    let key = TargetKey::of_group(id.into());
    let fence = format!("````text\n{text}\n````\n");
    let plan = assert_exact_markdown(&db, Stage::Plan, scope, key, &fence);
    assert!(
        plan.request.as_ref().unwrap().input.len()
            < serde_json::to_vec(&model_value(&db, &plan)).unwrap().len()
    );
    assert_eq!(
        save(
            &db,
            &plan.ticket,
            extracted(&[claim("c1", &text, &["m1"])], &[])
        ),
        Saved
    );

    let contents = assert_exact_markdown(&db, Stage::Contents, scope, key, &fence);
    assert!(
        contents.request.as_ref().unwrap().input.len()
            < serde_json::to_vec(&model_value(&db, &contents))
                .unwrap()
                .len()
    );
    assert_eq!(save(&db, &contents.ticket, EMPTY_CONTENTS), Published);
}

#[test]
fn all_judgment_stages_return_the_measured_markdown() {
    use super::entity::judge::fixtures::{entity, target};

    let db = TestDb::new();
    let scope = db.scope("scope");
    let (_, older, a) = entity(&db, scope, "Beacon", Some("A service"));
    let (_, newer, b) = entity(&db, scope, "Beacon", None);
    let work = list(&db, Stage::Entity, &[scope], 1);
    assert_exact_markdown(&db, Stage::Entity, scope, work[0].target_key, "A service");

    db.entity_judgment(a, b, EntityDecision::Same);
    let work = list(&db, Stage::Profile, &[scope], 1);
    assert_exact_markdown(
        &db,
        Stage::Profile,
        scope,
        work[0].target_key,
        "## ` entities `",
    );
    let target = target(1);
    for claim in [older, newer] {
        db.vector(&target, crate::VectorSubjectId::Claim(claim), &[1.0, 0.0]);
    }
    let work = list(&db, Stage::Claim, &[scope], 1);
    assert_exact_markdown(&db, Stage::Claim, scope, work[0].target_key, "Beacon claim");
}

#[test]
fn preparation_returns_none_for_forgotten_published_rebuilt_and_malformed_targets() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let cancel = Cancel::new();
    let prepare_work = |stage, work: &LlmWork| {
        db.prepare_llm_input(&request(stage, scope, work.target_key, LIMIT), &cancel)
            .unwrap()
    };

    let forgotten = db.memory(scope, "forget this");
    let work = list(&db, Stage::Plan, &[scope], 1);
    db.forget(scope, &[forgotten], &cancel).unwrap();
    assert!(prepare_work(Stage::Plan, &work[0]).is_none());

    let conversation = ConversationId::from_bytes([8; 16]);
    memory(&db, scope, conversation, "extract this", None);
    let work = list(&db, Stage::Plan, &[scope], 1);
    let plan = prepare_work(Stage::Plan, &work[0]).unwrap();
    let response = extracted(&[claim("c1", "one claim", &["m1"])], &[]);
    assert_eq!(save(&db, &plan.ticket, &response), Saved);
    let contents_work = list(&db, Stage::Contents, &[scope], 1);
    let contents = prepare_work(Stage::Contents, &contents_work[0]).unwrap();
    assert_eq!(save(&db, &contents.ticket, EMPTY_CONTENTS), Published);
    assert!(prepare_work(Stage::Contents, &contents_work[0]).is_none());
    assert!(prepare_work(Stage::Plan, &work[0]).is_none());

    db.rebuild_conversation(scope, conversation.into(), &cancel)
        .unwrap();
    let plan = prepare_work(Stage::Plan, &work[0]).unwrap();
    assert_eq!(save(&db, &plan.ticket, &response), Saved);
    let contents_work = list(&db, Stage::Contents, &[scope], 1);
    db.rebuild_conversation(scope, conversation.into(), &cancel)
        .unwrap();
    assert!(prepare_work(Stage::Contents, &contents_work[0]).is_none());
    assert!(prepare_work(Stage::Plan, &work[0]).is_some());

    let malformed = TargetKey::from_bytes([255; 32]);
    for stage in [
        Stage::Plan,
        Stage::Contents,
        Stage::Entity,
        Stage::Profile,
        Stage::Claim,
    ] {
        let request = request(stage, scope, malformed, LIMIT);
        assert!(db.prepare_llm_input(&request, &cancel).unwrap().is_none());
    }
}

#[test]
fn plan_omits_utterance_times_out_of_range_in_the_saved_zone() {
    const MAX_UTC: i64 = 8_210_266_876_799_999;
    let db = TestDb::new();
    let scope = db.scope("time boundaries");
    for (at, fits) in [
        (MAX_UTC, [false, false, true, true]),
        (MAX_UTC - 3_600_000, [false, false, true, true]),
        (i64::MAX, [false; 4]),
        (0, [true; 4]),
    ] {
        for (zone, fits) in ["Asia/Tokyo", "+14:00", "-12:00", "UTC"]
            .into_iter()
            .zip(fits)
        {
            let conversation = ConversationId::random();
            let _ = db.memory_with(&TestMemory {
                conversation_id: Some(conversation),
                occurred_at: Some(at),
                saved_time_zone: zone,
                ..TestMemory::new(scope, "utterance")
            });
            let key = TargetKey::of_group(conversation.into());
            let prepared = prepare(&db, Stage::Plan, scope, key, LIMIT);
            assert_eq!(
                plan(&db, &prepared).memories[0].observed_at.is_some(),
                fits,
                "{at} in {zone}"
            );
        }
    }
}
