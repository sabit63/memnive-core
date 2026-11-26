//! Calls real APIs through the HTTP implementations and runs the knowledge
//! flow on a new database at `target/live-<uuid>.db`. It creates the
//! directory and opens the database before calling an API.
//!
//! ```text
//! OPENAI_API_KEY=... cargo run --offline -p memnive-core --example live
//! ```
//!
//! Embedding defaults to `http://127.0.0.1:5455/v1` with
//! `text-embedding-bge-m3`. Set `MEMNIVE_EMBEDDING_URL` and
//! `MEMNIVE_EMBEDDING_MODEL` to use another Embedding endpoint or model.
//!
//! `MEMNIVE_GENERATION_KIND=openai` (the default) selects `gpt-6-luna`
//! and requires `OPENAI_API_KEY`. `MEMNIVE_GENERATION_KIND=anthropic`
//! selects `claude-haiku-5-5` and requires `ANTHROPIC_API_KEY`.

use memnive_core::{
    ApiKey, CallId, Cancel, ChunkVector, ConversationId, Core, Embedder, GenerationModel,
    Generator, HttpEmbedder, HttpEndpoint, HttpGenerator, LlmCallResult, LlmInputRequest,
    LlmUsageRecord, LlmWorkQuery, Period, QueryVector, RecordKind, SaveInput, SaveLlmOutcome,
    SaveVectorsOutcome, ScopeId, ScopeKind, SearchInput, SearchRecord, SearchScope, Stage,
    SubjectVectors, VectorRejection, VectorSubject, VectorTarget,
};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// The most LLM calls one stage may make, so a loop never runs up a bill.
const MAX_CALLS_PER_STAGE: usize = 12;
/// The most scalars in one chunk of a Vector.
const MAX_CHARS: u32 = 2_000;

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

fn cosine(a: &[f32], b: &[f32]) -> f64 {
    let dot: f64 = a
        .iter()
        .zip(b)
        .map(|(x, y)| f64::from(*x) * f64::from(*y))
        .sum();
    let norm = |v: &[f32]| v.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>().sqrt();
    dot / (norm(a) * norm(b))
}

fn main() {
    let cancel = Cancel::new();

    let model = match env("MEMNIVE_GENERATION_KIND", "openai").as_str() {
        "openai" => GenerationModel::Gpt6Luna,
        "anthropic" => GenerationModel::ClaudeHaiku55,
        other => panic!("MEMNIVE_GENERATION_KIND {other:?} is neither openai nor anthropic"),
    };
    let key_name = model.default_api_key_env();
    let key =
        std::env::var(key_name).unwrap_or_else(|_| panic!("set {key_name} to run generation"));
    let key = ApiKey::new(key).unwrap_or_else(|_| panic!("{key_name} is not a valid API key"));
    let generator = HttpGenerator::new(model, key);

    let db_dir = std::env::current_dir().unwrap().join("target");
    std::fs::create_dir_all(&db_dir).expect("create the live database directory");
    let path = db_dir.join(format!("live-{}.db", uuid::Uuid::new_v4()));
    let core = Core::open(&path).expect("open the live database");

    // Embedding.
    let embedding = HttpEndpoint::new(
        &env("MEMNIVE_EMBEDDING_URL", "http://127.0.0.1:5455/v1"),
        &env("MEMNIVE_EMBEDDING_MODEL", "text-embedding-bge-m3"),
        None,
        120,
    )
    .unwrap();
    let dimensions = HttpEmbedder::probe(&embedding, &cancel).expect("embedding probe");
    println!("embedding: probe returned {dimensions} dimensions");
    let embedder = HttpEmbedder::new(embedding, dimensions, MAX_CHARS).unwrap();
    let texts = [
        "The cat sat on the mat.",
        "A kitten rested on the rug.",
        "Quarterly revenue grew by five percent.",
    ];
    let vectors = embedder.embed(&texts, &cancel).expect("embed");
    println!(
        "embedding: cat~kitten {:.3}, cat~revenue {:.3}",
        cosine(&vectors[0], &vectors[1]),
        cosine(&vectors[0], &vectors[2])
    );

    // Generation.
    generator.probe(&cancel).expect("generation probe");
    println!("generation: probe passed");
    for stage in Stage::ALL {
        println!(
            "generation: {} input limit {} bytes",
            stage.as_str(),
            generator.input_limit_bytes(stage)
        );
    }

    // The knowledge flow on a new database.
    let scope = core
        .create_scope(ScopeKind::Project, "live", &[], &cancel)
        .unwrap();
    let first = ConversationId::from_bytes(*uuid::Uuid::new_v4().as_bytes());
    let second = ConversationId::from_bytes(*uuid::Uuid::new_v4().as_bytes());
    let day = 86_400_000;
    let start = now_ms() - 3 * day;
    for (offset, conversation, speaker, body) in [
        (
            0,
            first,
            "user",
            "来週の設計の打ち合わせは、火曜日の10時に決まった。場所は大阪の本社の5階の会議室。",
        ),
        (
            1,
            first,
            "assistant",
            "了解しました。火曜日の10時に、大阪本社の5階の会議室ですね。",
        ),
        (
            2,
            first,
            "user",
            "それと、田中さんがMemniveの最初のリリースの担当になった。リリースは12月の第2週を目指す。",
        ),
        (
            day,
            second,
            "user",
            "打ち合わせは、火曜日ではなく水曜日の14時に変わった。場所は同じ。",
        ),
        (
            day + 1,
            second,
            "assistant",
            "承知しました。水曜日の14時に変更ですね。",
        ),
    ] {
        core.save(
            &SaveInput {
                scope_id: scope,
                speaker: Some(speaker.to_owned()),
                body: body.to_owned(),
                occurred_at: Some(start + offset),
                source_tag: None,
                conversation_id: Some(conversation),
                dedupe_key: None,
            },
            &cancel,
        )
        .unwrap();
    }
    println!("saved 5 Memories in 2 conversations");

    let target = embedder.target();
    run_stage(&core, &generator, LlmWorkQuery::Plan, scope, &cancel);
    run_stage(&core, &generator, LlmWorkQuery::Contents, scope, &cancel);
    embed_missing(&core, &embedder, &target, scope, &cancel);
    run_stage(
        &core,
        &generator,
        LlmWorkQuery::Entity(target),
        scope,
        &cancel,
    );
    run_stage(
        &core,
        &generator,
        LlmWorkQuery::Claim(target),
        scope,
        &cancel,
    );

    let query = "打ち合わせはいつ、どこで？";
    let vector = embedder
        .embed(&[query], &cancel)
        .expect("query vector")
        .remove(0);
    let output = core
        .search(
            &SearchInput {
                scope_ids: vec![scope],
                query: query.to_owned(),
                query_vector: Some(QueryVector {
                    target,
                    vector,
                    min_similarity: None,
                }),
                scope: SearchScope {
                    kinds: vec![
                        RecordKind::Memory,
                        RecordKind::Claim,
                        RecordKind::Topic,
                        RecordKind::Entity,
                    ],
                    ..SearchScope::default()
                },
                ..SearchInput::default()
            },
            &cancel,
        )
        .unwrap();
    println!("search {query:?}: {} candidates", output.candidates);
    for hit in &output.hits {
        let similarity = hit
            .similarity
            .map_or_else(|| "-".to_owned(), |s| format!("{s:.3}"));
        let text = match &hit.record {
            SearchRecord::Memory { excerpt, .. } => format!("Memory: {}", excerpt.text),
            SearchRecord::Claim { claim, changes, .. } => {
                format!("Claim: {} (changes {})", claim.text, changes.len())
            }
            SearchRecord::Topic(topic) => format!("Topic: {}", topic.title),
            SearchRecord::Entity {
                entity,
                description,
                ..
            } => format!(
                "Entity: {} — {}",
                entity.name,
                description.as_deref().unwrap_or("")
            ),
        };
        println!("  [{similarity}] {text}");
    }

    for row in core
        .llm_usage(
            scope,
            Period {
                from: None,
                to: None,
            },
            &cancel,
        )
        .unwrap()
    {
        println!(
            "usage {:?} {} completed={} calls={} in={} out={} cached={} reasoning={} ms={}",
            row.stage,
            row.model_id,
            row.completed,
            row.calls,
            row.input_tokens,
            row.output_tokens,
            row.cached_input_tokens,
            row.reasoning_output_tokens,
            row.duration_ms
        );
    }
    drop(core);
    println!("database: {}", path.display());
}

/// Runs one stage until no work is left or the call budget is spent.
fn run_stage(
    core: &Core,
    generator: &HttpGenerator,
    query: LlmWorkQuery,
    scope: ScopeId,
    cancel: &Cancel,
) {
    let stage = query.stage();
    let mut calls = 0;
    'stage: loop {
        let listed = core.list_llm_work(query, &[scope], 100, cancel).unwrap();
        if !listed.waiting_for_vectors.is_empty() {
            println!("{stage:?}: waiting for Vectors");
            break;
        }
        if listed.work.is_empty() {
            break;
        }
        let mut progressed = false;
        for item in listed.work {
            if calls == MAX_CALLS_PER_STAGE {
                println!("{stage:?}: stopped after {calls} calls");
                break 'stage;
            }
            let request = LlmInputRequest {
                query,
                scope_id: item.scope_id,
                target_key: item.target_key,
                input_limit_bytes: generator.input_limit_bytes(stage),
            };
            let Some(prepared) = core.prepare_llm_input(&request, cancel).unwrap() else {
                continue;
            };
            let Some(llm_request) = prepared.request else {
                println!("{stage:?}: input does not fit; marking failed");
                progressed |= core.mark_llm_failed(&prepared.ticket, cancel).unwrap();
                continue;
            };
            calls += 1;
            let started_at = now_ms();
            let started = Instant::now();
            let result = generator.generate(&llm_request, cancel);
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap();
            let (usage, call_result) = match &result {
                Ok(reply) => (reply.usage, LlmCallResult::Completed),
                Err(error) => (
                    error.usage,
                    LlmCallResult::Failed {
                        reason: format!("{:?}", error.kind),
                    },
                ),
            };
            core.record_llm_usage(
                &LlmUsageRecord {
                    call_id: CallId::from_bytes(*uuid::Uuid::new_v4().as_bytes()),
                    stage: llm_request.stage,
                    scope_id: item.scope_id,
                    target_key: item.target_key,
                    provider_id: generator.model().provider_id().to_owned(),
                    model_id: generator.model().model_id().to_owned(),
                    started_at,
                    duration_ms,
                    result: call_result,
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    cached_input_tokens: usage.cached_input_tokens,
                    reasoning_output_tokens: usage.reasoning_output_tokens,
                },
                cancel,
            )
            .unwrap();
            let reply = match result {
                Ok(reply) => reply,
                Err(error) => {
                    println!("{stage:?}: call failed: {error}");
                    continue;
                }
            };
            let outcome = core
                .save_llm_response(&prepared.ticket, &reply.text, reply.generator_id, cancel)
                .unwrap();
            println!(
                "{stage:?}: {outcome:?} ({} ms, in {:?} out {:?})",
                duration_ms, usage.input_tokens, usage.output_tokens
            );
            if outcome == SaveLlmOutcome::Invalid {
                let shown: String = reply.text.chars().take(2_000).collect();
                println!("{stage:?}: invalid response:\n{shown}");
                core.mark_llm_failed(&prepared.ticket, cancel).unwrap();
            }
            progressed = true;
        }
        if !progressed {
            break;
        }
    }
}

/// Stores Vectors for every subject kind that lacks them.
fn embed_missing(
    core: &Core,
    embedder: &HttpEmbedder,
    target: &VectorTarget,
    scope: ScopeId,
    cancel: &Cancel,
) {
    for subject in [
        VectorSubject::Memory,
        VectorSubject::Claim,
        VectorSubject::EntityName,
        VectorSubject::EntityDescription,
    ] {
        let mut saved = 0;
        loop {
            let missing = core
                .missing_vector_chunks(target, subject, &[scope], 100, cancel)
                .unwrap();
            if missing.is_empty() {
                break;
            }
            let mut subjects = Vec::new();
            for item in missing {
                let texts: Vec<&str> = item
                    .chunks
                    .iter()
                    .map(|chunk| chunk.text.as_str())
                    .collect();
                let vectors = embedder.embed(&texts, cancel).expect("embed chunks");
                subjects.push(SubjectVectors {
                    subject: item.subject,
                    vectors: item
                        .chunks
                        .iter()
                        .zip(vectors)
                        .map(|(chunk, vector)| ChunkVector {
                            index: chunk.index,
                            vector,
                        })
                        .collect(),
                });
            }
            let outcomes = core.save_vectors(target, &subjects, cancel).unwrap();
            for (item, outcome) in subjects.iter().zip(outcomes) {
                println!("vectors {subject:?}: {outcome:?}");
                match outcome {
                    SaveVectorsOutcome::Saved | SaveVectorsOutcome::AlreadySaved => saved += 1,
                    SaveVectorsOutcome::Rejected(
                        VectorRejection::ChunkMismatch
                        | VectorRejection::DimensionMismatch
                        | VectorRejection::NotComparable,
                    ) => core
                        .mark_vector_failed(target, item.subject, cancel)
                        .unwrap(),
                    SaveVectorsOutcome::Rejected(
                        VectorRejection::SubjectMissing | VectorRejection::ChunkDoesNotFit,
                    ) => {}
                }
            }
        }
        println!("vectors {subject:?}: {saved} subjects");
    }
}
