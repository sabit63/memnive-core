//! Replays the labeled Entity cases through the real Vector save path.
//! See docs/evaluation/entity-thresholds.md for the model settings and interpretation.

use std::collections::{HashMap, HashSet};
use std::env;

use crate::llm::entity::input::{EntityComparison, EntityInput, ProfileComparison};
use crate::testing::{TestDb, entity_peers};
use crate::{
    ApiKey, Cancel, ChunkVector, Embedder, EntityId, HttpEmbedder, HttpEndpoint,
    SaveVectorsOptions, SaveVectorsOutcome, Stage, SubjectVectors, VectorSubjectId,
};

use super::prompt_cases::load_cases;

struct Case {
    id: String,
    input: EntityInput,
    expected: Option<String>,
}

struct Embeddings {
    client: HttpEmbedder,
    cache: HashMap<String, Vec<f32>>,
}

impl Embeddings {
    fn save(&mut self, db: &TestDb, entity: EntityId, member: &EntityComparison, floor: f64) {
        let cancel = Cancel::new();
        let mut subjects = Vec::new();
        for (subject, text) in [
            (
                VectorSubjectId::EntityName(entity),
                Some(member.name.as_str()),
            ),
            (
                VectorSubjectId::EntityDescription(entity),
                member.description.as_deref(),
            ),
        ] {
            if let Some(text) = text {
                let vector = self.cache.entry(text.to_owned()).or_insert_with(|| {
                    self.client
                        .embed(&[text], &cancel)
                        .expect("embed the fixture text")
                        .remove(0)
                });
                subjects.push(SubjectVectors {
                    subject,
                    vectors: vec![ChunkVector {
                        index: 0,
                        vector: vector.clone(),
                    }],
                });
            }
        }
        let options = SaveVectorsOptions {
            entity_min_similarity: Some(floor),
        };
        let outcomes = db
            .save_vectors_with_options(&self.client.target(), &subjects, options, &cancel)
            .expect("save the Entity vectors");
        assert_eq!(outcomes, vec![SaveVectorsOutcome::Saved; subjects.len()]);
    }
}

// Ordinals distinguish each background profile from the case's own p1, p2, etc.
fn measure(
    case: &Case,
    background: &[&ProfileComparison],
    embeddings: &mut Embeddings,
    floor: f64,
) -> (bool, usize) {
    let db = TestDb::new();
    let scope = db.scope("case");
    let claim = db.claim(scope, "claim", &[db.memory(scope, "evidence")]);
    let publish = |m: &EntityComparison| {
        db.entity(scope, &m.name, m.description.as_deref(), &[(claim, true)])
    };
    let mut memberships = HashMap::new();
    for (ordinal, profile) in background
        .iter()
        .copied()
        .chain(&case.input.candidates)
        .enumerate()
    {
        let mut creator = None;
        for member in &profile.members {
            let id = publish(member);
            if let Some(first) = creator {
                db.join_profile(id, first);
            } else {
                creator = Some(id);
                if member.name != profile.name {
                    db.rename_profile(id, &profile.name);
                }
            }
            embeddings.save(&db, id, member, floor);
            memberships.insert(id, ordinal);
        }
    }
    let source = publish(&case.input.source);
    embeddings.save(&db, source, &case.input.source, floor);
    let selected: HashSet<_> = entity_peers(&db, source)
        .iter()
        .map(|e| memberships[e])
        .collect();
    let hit = case
        .input
        .candidates
        .iter()
        .enumerate()
        .any(|(i, profile)| {
            case.expected.as_ref() == Some(&profile.id)
                && selected.contains(&(background.len() + i))
        });
    (hit, selected.len())
}

#[test]
#[ignore = "requires a configured embedding endpoint"]
fn measure_entity_candidate_thresholds() {
    let model = env::var("MEMNIVE_EMBEDDING_MODEL").expect("set MEMNIVE_EMBEDDING_MODEL");
    let url =
        env::var("MEMNIVE_EMBEDDING_URL").unwrap_or_else(|_| "http://127.0.0.1:5455/v1".into());
    let api_key = env::var("MEMNIVE_EMBEDDING_API_KEY")
        .ok()
        .map(ApiKey::new)
        .transpose()
        .expect("valid API key");
    let endpoint = HttpEndpoint::new(&url, &model, api_key, 120).expect("valid embedding endpoint");
    let dimensions =
        HttpEmbedder::probe(&endpoint, &Cancel::new()).expect("probe embedding dimensions");
    let client = HttpEmbedder::new(endpoint, dimensions, 2000).expect("valid embedding target");
    let mut embeddings = Embeddings {
        client,
        cache: HashMap::new(),
    };
    let cases: Vec<_> = load_cases(
        Some(Stage::Entity),
        include_str!("../../../prompt-cases/entity.json"),
    )
    .expect("load the fixtures")
    .into_iter()
    .map(|c| Case {
        id: c.id + c.variant.as_deref().unwrap_or(""),
        input: serde_json::from_value(c.input).expect("valid Entity input"),
        expected: serde_json::from_value(c.expect["profileId"].clone())
            .expect("valid expected profile"),
    })
    .collect();
    let mut names = HashSet::new();
    let background: Vec<_> = cases
        .iter()
        .filter(|c| c.expected.is_none())
        .filter_map(|c| c.input.candidates.first())
        .filter(|p| names.insert(&p.name))
        .take(8)
        .collect();
    assert_eq!(background.len(), 8);
    println!("model={model} dimensions={dimensions}");
    for (group, extra) in [("original", &[][..]), ("background", background.as_slice())] {
        for floor in [0.80, 0.85, 0.90] {
            let mut candidates = 0;
            let mut expected = 0;
            let mut misses = Vec::new();
            for c in cases
                .iter()
                .filter(|c| extra.is_empty() || c.expected.is_some())
            {
                let (hit, count) = measure(c, extra, &mut embeddings, floor);
                candidates += count;
                if c.expected.is_some() {
                    expected += 1;
                    if !hit {
                        misses.push(&c.id);
                    }
                }
            }
            let retained = expected - misses.len();
            println!(
                "{group} floor={floor:.2} retained={retained}/{expected} candidates={candidates} missed={misses:?}"
            );
        }
    }
}
