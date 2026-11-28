//! Run the same model replies through sequential steps or reordered batch completions.
use super::{GENERATOR, attach, spec};
use crate::testing::TestDb;
use crate::*;

pub(super) struct FixtureGenerator<F>(pub(super) F);

fn markdown_limit(stage: Stage) -> u32 {
    match stage {
        Stage::Plan => 400,
        Stage::Contents => 3000,
        Stage::Entity => 800,
        Stage::Claim => panic!("unexpected Claim judgment"),
    }
}

impl<F: Fn(&LlmRequest) -> String + Send + Sync> Generator for FixtureGenerator<F> {
    fn provider_id(&self) -> &str {
        "local"
    }
    fn model_id(&self) -> &str {
        "test"
    }
    fn generator_id(&self, _: Stage) -> GeneratorId {
        GENERATOR
    }
    fn input_limit_bytes(&self, stage: Stage) -> u32 {
        markdown_limit(stage) + crate::llm::prompt::for_stage(stage).byte_len() as u32
    }
    fn generate(&self, request: &LlmRequest, _: &Cancel) -> std::result::Result<Reply, ApiError> {
        assert_eq!(
            request.input_limit_bytes,
            self.input_limit_bytes(request.stage)
        );
        Ok(Reply {
            text: (self.0)(request),
            usage: TokenUsage::default(),
            stop_reason: None,
            generator_id: GENERATOR,
        })
    }
}

pub(super) fn publish_chunks(
    db: &TestDb,
    scopes: &[ScopeId],
    plan_chunks: usize,
    swap: Option<(usize, usize)>,
    generator: &dyn Generator,
) {
    let cancel = Cancel::new();
    for (query, count) in [
        (LlmWorkQuery::Plan, plan_chunks),
        (LlmWorkQuery::Contents, 1),
    ] {
        if let Some((a, b)) = swap {
            let lease = spec(scopes, query, markdown_limit(query.stage()));
            let mut requests = db.lease_llm_requests(&lease, &cancel).unwrap().requests;
            assert_eq!(requests.len(), count);
            attach(
                db,
                &requests.iter().map(|r| r.request_id).collect::<Vec<_>>(),
            );
            if query == LlmWorkQuery::Plan {
                requests.swap(a, b);
            }
            for r in requests {
                let reply = generator
                    .generate(r.request.as_ref().unwrap(), &cancel)
                    .unwrap();
                let result = db
                    .complete_llm_request(r.request_id, &reply.text, GENERATOR, None, &cancel)
                    .unwrap();
                assert_eq!(
                    result,
                    if query == LlmWorkQuery::Contents {
                        CompleteLlmOutcome::Published
                    } else {
                        CompleteLlmOutcome::Saved
                    }
                );
            }
        } else {
            let policy = LlmPolicy {
                plan_min_age_ms: 0,
                ..LlmPolicy::default()
            };
            for _ in 0..count {
                let LlmStep::Ran(report) = db
                    .run_llm_step(query, scopes, generator, &|_| true, &policy, &cancel)
                    .unwrap()
                else {
                    panic!("expected generation")
                };
                assert_eq!(
                    report.outcome,
                    if query == LlmWorkQuery::Contents {
                        LlmStepOutcome::Published
                    } else {
                        LlmStepOutcome::Saved
                    }
                );
            }
        }
    }
}
