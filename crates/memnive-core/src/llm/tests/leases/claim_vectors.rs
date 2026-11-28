//! Compare Claim candidate edges from the sequential and batch extraction paths.
use super::super::{EMPTY_CONTENTS, target};
use super::extraction::{FixtureGenerator, publish_chunks};
use super::{claim, extracted, memory};
use crate::testing::TestDb;
use crate::*;
use std::collections::BTreeSet;

const COUNT: usize = 12;

fn candidate_pairs(
    swap: Option<(usize, usize)>,
    vector: fn(usize) -> [f32; 2],
) -> BTreeSet<(u32, u32)> {
    let db = TestDb::new();
    let scopes = [db.scope("scope")];
    let cancel = Cancel::new();
    let group = ConversationId::random();
    for i in 0..COUNT {
        memory(
            &db,
            scopes[0],
            group,
            &format!("Memory{i:02} ").repeat(20),
            Some(i as i64),
        );
    }
    let generator = FixtureGenerator(|request: &LlmRequest| match request.stage {
        Stage::Plan => {
            let i = (0..COUNT)
                .find(|i| request.input.contains(&format!("Memory{i:02} ")))
                .unwrap();
            extracted(&[claim("c1", &i.to_string(), &["m1"])])
        }
        Stage::Contents => EMPTY_CONTENTS.to_owned(),
        _ => panic!("unexpected stage"),
    });
    publish_chunks(&db, &scopes, COUNT, swap, &generator);

    let target = target(1);
    loop {
        let missing = db
            .missing_vector_chunks(&target, VectorSubject::Claim, &scopes, 5, &cancel)
            .unwrap();
        if missing.is_empty() {
            break;
        }
        let subjects: Vec<_> = missing
            .iter()
            .map(|item| {
                let i = item.chunks[0].text.parse().unwrap();
                SubjectVectors {
                    subject: item.subject,
                    vectors: vec![ChunkVector {
                        index: 0,
                        vector: vector(i).to_vec(),
                    }],
                }
            })
            .collect();
        assert_eq!(
            db.save_vectors(&target, &subjects, &cancel).unwrap(),
            vec![SaveVectorsOutcome::Saved; subjects.len()]
        );
    }
    db.read(&cancel, |r| {
        let mut q = r.prepare(
            "SELECT CAST(source.text AS INTEGER), CAST(peer.text AS INTEGER)
            FROM claim_candidate p JOIN claim source ON source.row_id = p.source_claim_row_id
            JOIN claim peer ON peer.row_id = p.candidate_claim_row_id",
        )?;
        Ok(q.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    })
    .unwrap()
}

fn compare_with_sequential(
    swap: (usize, usize),
    vector: fn(usize) -> [f32; 2],
    omitted: (u32, u32),
) {
    let sequential = candidate_pairs(None, vector);
    let mut expected: BTreeSet<_> = (0..COUNT as u32)
        .flat_map(|i| (0..i).map(move |j| (i, j)))
        .collect();
    expected.remove(&omitted);
    assert_eq!(sequential, expected);
    let batch = candidate_pairs(Some(swap), vector);
    assert_eq!(
        batch,
        sequential,
        "only in batch: {:?}; only in sequential: {:?}",
        &batch - &sequential,
        &sequential - &batch
    );
}

#[test]
fn batch_claim_vectors_match_run_llm_step_with_distinct_scores() {
    compare_with_sequential((10, 11), |i| [1.0, (i * i) as f32 / 100.0], (11, 0));
}

#[test]
fn batch_claim_vectors_match_run_llm_step_with_tied_scores() {
    compare_with_sequential((0, 10), |_| [1.0, 0.0], (11, 10));
}
