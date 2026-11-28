use super::super::{EMPTY_CONTENTS, target};
use super::extraction::{FixtureGenerator, publish_chunks};
use super::{claim, extracted, memory};
use crate::testing::TestDb;
use crate::*;
use std::sync::OnceLock;

fn claim_judgment_input(swap: Option<(usize, usize)>) -> String {
    let db = TestDb::new();
    let scopes = [db.scope("scope")];
    let group = ConversationId::random();
    let texts = ["EarlierA", "EarlierB", "Latest"];
    for (i, text) in texts.iter().enumerate() {
        memory(
            &db,
            scopes[0],
            group,
            &format!("{text} ").repeat(30),
            Some(i as i64),
        );
    }

    let captured = OnceLock::new();
    let generator = FixtureGenerator(|request: &LlmRequest| match request.stage {
        Stage::Plan => {
            let text = texts
                .iter()
                .find(|text| request.input.contains(**text))
                .unwrap();
            extracted(&[claim("c1", text, &["m1"])])
        }
        Stage::Contents => EMPTY_CONTENTS.to_owned(),
        Stage::Claim if request.input.contains("Latest") => {
            captured
                .set(request.input.clone())
                .expect("one judgment for Latest");
            r#"{"judgments":[{"pair":"p1","decision":"corrects"},{"pair":"p2","decision":"outside"}]}"#.to_owned()
        }
        Stage::Claim => r#"{"judgments":[{"pair":"p1","decision":"outside"}]}"#.to_owned(),
        Stage::Entity => panic!("unexpected Entity judgment"),
    });

    publish_chunks(&db, &scopes, texts.len(), swap, &generator);
    let target = target(1);
    let cancel = Cancel::new();
    for item in db
        .missing_vector_chunks(&target, VectorSubject::Claim, &scopes, 3, &cancel)
        .unwrap()
    {
        db.vector(&target, item.subject, &[1.0, 0.0]);
    }
    // EarlierB has one candidate and Latest has both earlier Claims.
    for _ in 0..2 {
        let LlmStep::Ran(report) = db
            .run_llm_step(
                LlmWorkQuery::Claim(target),
                &scopes,
                &generator,
                &|_| true,
                &LlmPolicy::default(),
                &cancel,
            )
            .unwrap()
        else {
            panic!("expected a Claim judgment")
        };
        assert_eq!(report.outcome, LlmStepOutcome::Published);
    }
    captured.into_inner().expect("input for Latest")
}

#[test]
fn batch_claim_judgment_input_matches_run_llm_step_after_reversed_plan_replies() {
    let sequential = claim_judgment_input(None);
    let (source, candidates) = sequential.split_once("## candidates").unwrap();
    assert!(source.contains("Latest"));
    let (first, second) = candidates.split_once("### p2").unwrap();
    assert!(first.contains("### p1") && first.contains("EarlierA"));
    assert!(second.contains("EarlierB"));
    assert_eq!(claim_judgment_input(Some((0, 1))), sequential);
}
