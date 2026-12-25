use super::*;
use memnive_core::{ApiError, ApiErrorKind, TargetId, VectorTarget};
use std::sync::Mutex;

fn question() -> Question {
    serde_json::from_value(serde_json::json!({
        "question_id":"q","question_type":"multi","question":"Where is the lighthouse?",
        "answer":42,"haystack_session_ids":["a","b"],
        "haystack_dates":["2023/04/10 (Mon) 17:50","2023/04/10 (Mon) 18:50"],
        "haystack_sessions":[[{"role":"user","content":"The lighthouse is in Plymouth.","has_answer":true}],
        [{"role":"assistant","content":"Visit the lighthouse."}]],
        "answer_session_ids":["a","b"]
    })).unwrap()
}

#[test]
fn distinct_sessions_and_binary_gains() {
    let mut q = question();
    let ranked = sessions(["x", "x", "a", "y", "a", "z", "w", "b"].into_iter());
    assert_eq!(ranked, ["x", "a", "y", "z", "w", "b"]);
    let row = score(&q, ranked);
    assert_eq!(row.first_rank, Some(2));
    assert_eq!(row.metrics[..6], [0., 1., 1., 0., 1., 0.5]);
    let expected = (1. / 3f64.log2() + 1. / 7f64.log2()) / (1. + 1. / 3f64.log2());
    assert!((row.metrics[6] - expected).abs() < 1e-12);
    assert_eq!(score(&q, vec!["a"]).metrics[..5], [1., 1., 1., 0., 0.]);
    assert_eq!(score(&q, vec!["x"]).metrics, [0.; 7]);
    q.answer_session_ids.insert("missing".into());
    assert!(q.validate().is_err());
}

#[test]
fn proportional_sample_in_input_order() {
    let questions: Vec<_> = (0..10)
        .map(|i| {
            let mut q = question();
            q.question_id = i.to_string();
            if i < 3 {
                q.question_type = "single".into();
            }
            q
        })
        .collect();
    let draw = || {
        sample(&questions, 4)
            .unwrap()
            .into_iter()
            .map(|q| q.question_id.as_str())
            .collect::<Vec<_>>()
    };
    let ids = draw();
    assert_eq!(ids, draw());
    assert_eq!(ids.len(), 4);
    assert!(ids.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(ids.iter().filter(|&&id| id < "3").count(), 1);
}

struct Fake<'a>(&'a Mutex<Vec<String>>);
impl Embedder for Fake<'_> {
    fn target(&self) -> VectorTarget {
        VectorTarget {
            id: TargetId::from_bytes([1; 32]),
            dimensions: 2,
            max_chars: 2000,
        }
    }
    fn embed(&self, texts: &[&str], _: &Cancel) -> std::result::Result<Vec<Vec<f32>>, ApiError> {
        self.0
            .lock()
            .unwrap()
            .extend(texts.iter().map(|s| s.to_string()));
        if texts.contains(&"fail") {
            return Err(ApiErrorKind::Connection.into());
        }
        Ok(texts.iter().map(|s| vec![1., s.len() as f32]).collect())
    }
}

#[test]
fn cache_resumes_and_repairs_bad_record() -> Result<()> {
    let tmp = TestDb::new();
    let path = tmp.directory().join("cache.db");
    let calls = Mutex::new(Vec::new());
    let open = || cache::Cached::open(&path, Fake(&calls));
    let cancel = Cancel::new();
    let first = open()?.embed(&["a", "bb", "a"], &cancel)?;
    assert_eq!(first[0], first[2]);
    assert_eq!(open()?.embed(&["bb", "a"], &cancel)?, first[1..]);
    rusqlite::Connection::open(&path)?.execute(
        "UPDATE embeddings SET vector=x'01' WHERE vector=?1",
        [first[1]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect::<Vec<_>>()],
    )?;
    assert_eq!(open()?.embed(&["a", "bb", "a"], &cancel)?, first);
    assert_eq!(open()?.embed(&["a", "bb", "a"], &cancel)?, first);
    assert_eq!(*calls.lock().unwrap(), ["a", "bb", "bb"]);
    Ok(())
}

#[test]
fn cache_rejects_core_database_without_changing_it() -> Result<()> {
    let mut core = TestDb::new();
    let path = core.db_path();
    core.close();

    let calls = Mutex::new(Vec::new());
    assert!(cache::Cached::open(&path, Fake(&calls)).is_err());
    drop(memnive_core::Core::open(&path)?);
    Ok(())
}

#[test]
fn production_path_rejects_storage_and_query_failures() -> Result<()> {
    let mut q = question();
    let calls = Mutex::new(Vec::new());
    let model = Fake(&calls);
    assert_eq!(retrieve(&q, Some(&model), 0.73)?.len(), 2);
    q.question = "fail".into();
    assert!(
        retrieve(&q, Some(&model), 0.73)
            .unwrap_err()
            .to_string()
            .contains("query embedding")
    );
    q.haystack_sessions[0][0].content = "fail".into();
    assert!(
        retrieve(&q, Some(&model), 0.73)
            .unwrap_err()
            .to_string()
            .contains("vector step")
    );
    Ok(())
}

#[test]
fn empty_turns_are_skipped_during_retrieval() -> Result<()> {
    let mut q = question();
    q.haystack_sessions[0].push(Turn {
        role: "user".into(),
        content: " \t\n ".into(),
    });

    let retrieved = retrieve(&q, None, 0.73)?;

    assert!(retrieved.contains(&"a"));
    Ok(())
}

#[test]
fn repeated_session_id_is_returned_once() -> Result<()> {
    let mut q = question();
    q.question = "Where is the lighthouse?".into();
    q.haystack_session_ids = vec!["same".into(), "same".into()];
    q.haystack_dates = vec![
        "2023/04/10 (Mon) 17:50".into(),
        "2023/04/11 (Tue) 18:50".into(),
    ];
    q.haystack_sessions = vec![
        vec![Turn {
            role: "user".into(),
            content: "The lighthouse is in Plymouth.".into(),
        }],
        vec![Turn {
            role: "assistant".into(),
            content: "The lighthouse is in Plymouth.".into(),
        }],
    ];
    q.answer_session_ids = HashSet::from(["same".into()]);

    let retrieved = retrieve(&q, None, 0.0)?;

    assert!(retrieved.contains(&"same"));
    assert_eq!(
        retrieved.iter().collect::<HashSet<_>>().len(),
        retrieved.len()
    );
    Ok(())
}
