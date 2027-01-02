//! Entity judgment must see the same evidence and budget after reordered Plan replies.
use super::super::target;
use super::extraction::{FixtureGenerator, publish_chunks};
use super::{claim, extracted, memory};
use crate::testing::TestDb;
use crate::*;
use std::sync::OnceLock;

const SHORT: &str = "Example short evidence.";
const CONTENTS: &str = r#"{"topics":[],"entities":[
    {"id":"e1","name":"Example","aliases":["evidence"],"description":null,"claimIds":["c1"],"targetClaimIds":[]},
    {"id":"e2","name":"Example","aliases":["evidence"],"description":null,"claimIds":["c1","c2"],"targetClaimIds":["c1","c2"]}
]}"#;

fn entity_step(
    memory_order: [&str; 2],
    swap: Option<(usize, usize)>,
) -> (LlmStepOutcome, Option<String>) {
    let db = TestDb::new();
    let scopes = [db.scope("scope")];
    let group = ConversationId::random();
    for (i, marker) in memory_order.iter().enumerate() {
        memory(
            &db,
            scopes[0],
            group,
            &format!("{marker} ").repeat(35),
            Some(i as i64),
        );
    }

    let captured = OnceLock::new();
    let generator = FixtureGenerator(|request: &LlmRequest| match request.stage {
        Stage::Plan => {
            let text = if request.input.contains("short ") {
                SHORT.to_owned()
            } else {
                assert!(request.input.contains("long "));
                "Example long evidence. ".repeat(64)
            };
            extracted(&[claim("c1", &text, &["m1"])])
        }
        Stage::Contents => CONTENTS.to_owned(),
        Stage::Entity => {
            captured
                .set(request.input.clone())
                .expect("one Entity call");
            r#"{"profileId":"p1","name":null}"#.to_owned()
        }
    });

    publish_chunks(&db, &scopes, 2, swap, &generator);
    let target = target(1);
    db.mark_judgment_vectors_failed(&target, scopes[0]);
    let LlmStep::Ran(report) = db
        .run_llm_step(
            LlmWorkQuery::Entity(target),
            &scopes,
            &generator,
            &|_| true,
            &LlmPolicy::default(),
            &Cancel::new(),
        )
        .unwrap()
    else {
        panic!("expected an Entity judgment step")
    };
    (report.outcome, captured.into_inner())
}

#[test]
fn batch_entity_evidence_matches_run_llm_step_when_short_claim_is_first() {
    let order = ["short", "long"];
    let sequential = entity_step(order, None);
    assert_eq!(sequential.0, LlmStepOutcome::Published);
    let input = sequential.1.as_ref().unwrap();
    let (source, _) = input.split_once("## candidates").unwrap();
    assert!(source.contains(SHORT));
    assert!(!input.contains("aliases"));
    assert!(!input.contains("Example long evidence."));
    assert_eq!(entity_step(order, Some((0, 1))), sequential);
}

#[test]
fn batch_entity_evidence_matches_run_llm_step_when_long_claim_is_first() {
    let order = ["long", "short"];
    let sequential = entity_step(order, None);
    assert_eq!(
        sequential,
        (LlmStepOutcome::Marked(LlmMarkReason::InputTooLarge), None)
    );
    assert_eq!(entity_step(order, Some((0, 1))), sequential);
}
