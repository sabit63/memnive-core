//! Times the operations of the core on a synthetic database.
//!
//! ```text
//! cargo run --release --offline -p memnive-core --example perf --features testing -- 5000 1024
//! ```
//!
//! The first argument is the number of Memories in the Scope, the second the
//! dimensions of every Vector. Claims are half the Memories, Entities a tenth.
//! Each timing reports a median, a single run, or the slowest concurrent save.
//! With `PERF_JAPANESE` set, the texts are Japanese sentences, which the
//! lexical index analyzes with IPADIC; the rare words stay `memo…` and
//! `claim…`.

use memnive_core::testing::{TestClaim, TestDb, TestMemory};
use memnive_core::{
    AcceptedGenerators, CallId, Cancel, ChunkVector, ClaimId, CompleteLlmOutcome, ConversationId,
    EntityId, FindInput, FindTargets, GeneratorId, GroupId, InputId, KnowledgeRef,
    LeaseLlmRequests, LlmCallResult, LlmUsageRecord, LlmWorkQuery, Period, QueryVector, RecordKind,
    RelatedInput, SaveInput, SaveManyOutcome, SaveVectorsOutcome, ScopeId, SearchInput, SearchRef,
    Stage, SubjectVectors, TargetId, TargetKey, VectorSubject, VectorTarget,
};
use memnive_core::{ProfileHistoryInput, ProfilesInput};
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

const SYLLABLES: [&str; 20] = [
    "ka", "mi", "to", "re", "su", "no", "ha", "li", "ve", "do", "pa", "ru", "ne", "go", "shi",
    "ta", "mo", "ke", "bu", "wa",
];
const GENERATOR: GeneratorId = GeneratorId::from_bytes([0; 32]);
const COMMON: &str = "harbor";
const CLAIM_BATCHES_WITH_CONCURRENT_SAVES: usize = 10;
const NOUNS: [&str; 50] = [
    "港",
    "船",
    "会議",
    "資料",
    "東京",
    "大阪",
    "データベース",
    "検索",
    "記憶",
    "予定",
    "天気",
    "電車",
    "駅",
    "友人",
    "家族",
    "料理",
    "仕事",
    "設計",
    "計画",
    "報告",
    "時間",
    "場所",
    "問題",
    "結果",
    "写真",
    "映画",
    "音楽",
    "旅行",
    "買い物",
    "病院",
    "学校",
    "先生",
    "学生",
    "会社",
    "部長",
    "顧客",
    "契約",
    "請求書",
    "メール",
    "電話",
    "エンジン",
    "モデル",
    "精度",
    "画面",
    "ボタン",
    "ファイル",
    "サーバー",
    "ネットワーク",
    "週末",
    "明日",
];
const PARTICLES: [&str; 10] = [
    "は", "が", "を", "に", "で", "と", "の", "から", "まで", "も",
];
const VERBS: [&str; 20] = [
    "確認しました",
    "送りました",
    "作った",
    "読んでいる",
    "書きます",
    "考えている",
    "決めた",
    "見つけた",
    "話した",
    "待っている",
    "使います",
    "変更した",
    "届いた",
    "準備している",
    "始めました",
    "終わった",
    "調べている",
    "買った",
    "行った",
    "来ます",
];

/// Whether the texts are Japanese (`PERF_JAPANESE`).
fn japanese() -> bool {
    static JAPANESE: OnceLock<bool> = OnceLock::new();
    *JAPANESE.get_or_init(|| std::env::var_os("PERF_JAPANESE").is_some())
}

/// A small deterministic generator, so two runs measure the same data.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// A word from a vocabulary of 8,000; low indexes come up far more often.
    fn word(&mut self) -> String {
        let index = (self.unit().powi(3) * 8_000.0) as usize;
        format!(
            "{}{}{}",
            SYLLABLES[index / 400],
            SYLLABLES[index / 20 % 20],
            SYLLABLES[index % 20]
        )
    }

    fn sentence(&mut self, words: usize) -> String {
        if japanese() {
            return self.japanese_sentence(words);
        }
        (0..words)
            .map(|_| self.word())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Nouns with particles, and a verb after every fourth noun; low indexes
    /// come up far more often, as in [`Random::word`].
    fn japanese_sentence(&mut self, words: usize) -> String {
        let mut pick =
            |list: &[&'static str]| list[(self.unit().powi(3) * list.len() as f64) as usize];
        let mut text = String::new();
        for index in 0..words {
            text.push_str(pick(&NOUNS));
            if index % 4 == 3 || index + 1 == words {
                text.push_str(pick(&VERBS));
                text.push('。');
            } else {
                text.push_str(pick(&PARTICLES));
            }
        }
        text
    }

    fn vector(&mut self, dimensions: usize) -> Vec<f32> {
        (0..dimensions)
            .map(|_| (self.unit() * 2.0 - 1.0) as f32)
            .collect()
    }
}

fn timed<T>(run: impl FnOnce() -> T) -> (T, Duration) {
    let start = Instant::now();
    let value = run();
    (value, start.elapsed())
}

/// Prints the median time of `runs` calls and returns the last result.
fn measure<T>(label: &str, runs: usize, mut run: impl FnMut() -> T) -> T {
    let mut times = Vec::with_capacity(runs);
    let mut last = None;
    for _ in 0..runs {
        let (value, time) = timed(&mut run);
        times.push(time);
        last = Some(value);
    }
    times.sort_unstable();
    report(label, times[times.len() / 2]);
    last.expect("at least one run")
}

fn report(label: &str, time: Duration) {
    println!("{label:<58} {:>12.3} ms", time.as_secs_f64() * 1_000.0);
}

fn measure_concurrent_saves(
    db: &TestDb,
    scope: ScopeId,
    finished: &Receiver<()>,
) -> (Duration, Vec<InputId>) {
    let cancel = Cancel::new();
    let input = SaveInput {
        scope_id: scope,
        speaker: None,
        body: "Memory saved during Claim Vector comparison".into(),
        occurred_at: None,
        source_tag: None,
        conversation_id: None,
        dedupe_key: None,
    };
    let mut slowest = Duration::ZERO;
    let mut saved = Vec::new();
    loop {
        let (id, elapsed) = timed(|| db.save(&input, &cancel).expect("save during Claim Vectors"));
        slowest = slowest.max(elapsed);
        saved.push(id);
        // Sample throughout the ten batches while leaving time for the writer to commit.
        if finished.recv_timeout(Duration::from_millis(2)) != Err(RecvTimeoutError::Timeout) {
            return (slowest, saved);
        }
    }
}

struct Data {
    scope: ScopeId,
    target: VectorTarget,
    memories: Vec<InputId>,
    conversations: Vec<ConversationId>,
    claims: Vec<ClaimId>,
    entities: Vec<EntityId>,
}

fn conversation(index: usize) -> ConversationId {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&(index as u64 + 1).to_be_bytes());
    ConversationId::from_bytes(bytes)
}

fn build(db: &TestDb, random: &mut Random, count: usize, dimensions: usize) -> Data {
    let cancel = Cancel::new();
    let scope = db.scope("bench");
    let target = VectorTarget {
        id: TargetId::from_bytes([7; 32]),
        dimensions: u32::try_from(dimensions).expect("dimensions fit"),
        max_chars: 2_000,
    };

    // Memories, through the real batch save: conversations of 20 turns.
    let mut memories = Vec::with_capacity(count);
    let mut conversations = Vec::new();
    let (_, time) = timed(|| {
        for start in (0..count).step_by(100) {
            let inputs = (start..(start + 100).min(count))
                .map(|index| {
                    if index % 20 == 0 {
                        conversations.push(conversation(index / 20));
                    }
                    SaveInput {
                        scope_id: scope,
                        speaker: Some(if index % 2 == 0 { "user" } else { "assistant" }.into()),
                        body: format!("{COMMON} memo{index} {}", random.sentence(60)),
                        occurred_at: Some(1_700_000_000_000 + index as i64 * 60_000),
                        source_tag: None,
                        conversation_id: Some(conversation(index / 20)),
                        dedupe_key: None,
                    }
                })
                .collect::<Vec<_>>();
            for outcome in db.save_many(&inputs, &cancel).expect("save the batch") {
                let memnive_core::SaveManyOutcome::Saved(id) = outcome else {
                    panic!("a Memory was not saved: {outcome:?}");
                };
                memories.push(id);
            }
        }
    });
    report(
        &format!("build: save_many, {count} Memories in batches of 100"),
        time,
    );

    for index in 0..count {
        let mut target_key = [0; 32];
        target_key[..16].copy_from_slice(conversations[index / 20].as_bytes());
        let usage = LlmUsageRecord {
            batch: false,
            call_id: CallId::from_bytes((index as u128 + 1).to_be_bytes()),
            stage: Stage::Plan,
            scope_id: scope,
            target_key: TargetKey::from_bytes(target_key),
            provider_id: "bench-provider".into(),
            model_id: "bench-model".into(),
            started_at: 1_700_000_000_000 + index as i64 * 60_000,
            duration_ms: 100,
            result: LlmCallResult::Completed,
            input_tokens: Some(60),
            output_tokens: Some(20),
            cached_input_tokens: None,
            reasoning_output_tokens: None,
        };
        db.record_llm_usage(&usage, &cancel)
            .expect("record synthetic LLM usage");
    }

    // Memory Vectors, the way a Worker fills them in.
    let mut calls = Vec::new();
    let (_, time) = timed(|| {
        loop {
            let (missing, listed) = timed(|| {
                db.missing_vector_chunks(&target, VectorSubject::Memory, &[scope], 100, &cancel)
                    .expect("list the missing Vectors")
            });
            if missing.is_empty() {
                break;
            }
            let vectors = missing
                .iter()
                .map(|subject| SubjectVectors {
                    subject: subject.subject,
                    vectors: subject
                        .chunks
                        .iter()
                        .map(|chunk| ChunkVector {
                            index: chunk.index,
                            vector: random.vector(dimensions),
                        })
                        .collect(),
                })
                .collect::<Vec<_>>();
            let (_, saved) = timed(|| {
                db.save_vectors(&target, &vectors, &cancel)
                    .expect("save the Vectors")
            });
            calls.push((listed, saved));
        }
    });
    report(
        "build: Memory Vectors, list 100 and save 100 until done",
        time,
    );
    if let (Some(first), Some(last)) = (calls.first(), calls.last()) {
        report("  first missing_vector_chunks(100)", first.0);
        report("  last missing_vector_chunks(100)", last.0);
        report("  first save_vectors(100)", first.1);
        report("  last save_vectors(100)", last.1);
    }

    // Published knowledge, straight into the tables.
    let mut claims = Vec::with_capacity(count / 2);
    let mut entities = Vec::with_capacity(count / 10);
    let (vector_times, time) = timed(|| {
        db.mark_extracted(&memories);
        for index in 0..count / 2 {
            let evidence = [memories[index * 2], memories[index * 2 + 1]];
            let text = format!("{COMMON} claim{index} {}", random.sentence(25));
            let claim = db.claim_with(&TestClaim {
                new_section: index % 10 == 0,
                ..TestClaim::new(scope, &text, &evidence)
            });
            claims.push(claim);
        }
        for chunk in claims.chunks(10) {
            // Claims of one conversation share a section; a Topic takes five.
            let _ = db.topic(
                scope,
                &format!("{COMMON} {}", random.sentence(4)),
                &chunk[..chunk.len().min(5)],
            );
        }
        for index in 0..count / 10 {
            // Every Entity belongs to the section of one conversation. One in
            // ten repeats an earlier name.
            let claim = claims[(index * 5).min(claims.len() - 1)];
            let twin = (index % 10 == 9).then(|| index - 9);
            let name = format!("entity {}", twin.unwrap_or(index));
            let description = format!("{COMMON} {}", random.sentence(12));
            let entity = db.entity(scope, &name, Some(&description), &[(claim, true)]);
            entities.push(entity);
        }
        [
            VectorSubject::Claim,
            VectorSubject::EntityName,
            VectorSubject::EntityDescription,
        ]
        .map(|field| {
            std::thread::scope(|threads| {
                let claim_batches = claims.len().div_ceil(100);
                let concurrent_from =
                    claim_batches.saturating_sub(CLAIM_BATCHES_WITH_CONCURRENT_SAVES);
                let mut concurrent = None;
                let mut times = Vec::new();
                loop {
                    let missing = db
                        .missing_vector_chunks(&target, field, &[scope], 100, &cancel)
                        .expect("list the missing knowledge Vectors");
                    if missing.is_empty() {
                        break;
                    }
                    let vectors = missing
                        .into_iter()
                        .map(|subject| SubjectVectors {
                            subject: subject.subject,
                            vectors: subject
                                .chunks
                                .iter()
                                .map(|chunk| ChunkVector {
                                    index: chunk.index,
                                    vector: random.vector(dimensions),
                                })
                                .collect(),
                        })
                        .collect::<Vec<_>>();
                    if field == VectorSubject::Claim && times.len() == concurrent_from {
                        let (stop, finished) = mpsc::channel();
                        let saves =
                            threads.spawn(move || measure_concurrent_saves(db, scope, &finished));
                        concurrent = Some((stop, saves));
                    }
                    let (outcomes, saved) = timed(|| {
                        db.save_vectors(&target, &vectors, &cancel)
                            .expect("save the knowledge Vectors")
                    });
                    assert!(
                        outcomes
                            .iter()
                            .all(|outcome| *outcome == SaveVectorsOutcome::Saved),
                        "{field:?} Vectors did not all save: {outcomes:?}"
                    );
                    times.push(saved);
                    if let Some((stop, _)) = &concurrent
                        && times.len() == claim_batches
                    {
                        let _ = stop.send(());
                    }
                }
                let concurrent = concurrent.map(|(stop, saves)| {
                    drop(stop);
                    saves.join().expect("measure concurrent saves")
                });
                (field, times, concurrent)
            })
        })
    });
    report(
        &format!(
            "build: {} Claims, {} Entities, their Vectors",
            claims.len(),
            entities.len()
        ),
        time,
    );

    for (field, times, concurrent) in vector_times {
        if let (Some(&first), Some(&last)) = (times.first(), times.last()) {
            report(&format!("  {field:?}: first save_vectors(100)"), first);
            report(&format!("  {field:?}: last save_vectors(100)"), last);
        }
        if let Some((slowest, saved)) = concurrent {
            report("save while Claim Vectors are saved (slowest)", slowest);
            db.forget(scope, &saved, &cancel)
                .expect("remove the Memories used to measure concurrent saves");
        }
    }

    Data {
        scope,
        target,
        memories,
        conversations,
        claims,
        entities,
    }
}

fn reads(db: &TestDb, random: &mut Random, data: &Data, dimensions: usize) {
    let cancel = Cancel::new();
    let scope = data.scope;
    let middle = data.memories.len() / 2;

    measure("get (one Memory)", 5, || {
        db.get(scope, data.memories[middle], &cancel).expect("get")
    });
    measure("get_knowledge (one Claim)", 5, || {
        db.get_knowledge(
            scope,
            KnowledgeRef::Claim(data.claims[data.claims.len() / 2]),
            i64::MAX,
            &cancel,
        )
        .expect("get_knowledge")
    });
    measure("export_memories (100)", 5, || {
        db.export_memories(scope, 100, None, &cancel)
            .expect("export")
    });

    let find = |words: Option<&str>, targets: FindTargets, cursor: Option<String>| {
        db.find(
            &FindInput {
                scope_ids: vec![scope],
                words: words.map(str::to_owned),
                // Without words a period is required; this one holds everything.
                period: words.is_none().then_some(Period {
                    from: Some(0),
                    to: None,
                }),
                targets,
                limit: Some(20),
                cursor,
                ..FindInput::default()
            },
            &cancel,
        )
        .expect("find")
    };
    let memory_only = FindTargets::default;
    let everything = || FindTargets {
        memory: true,
        claim: true,
        topic: true,
        entity: true,
    };
    measure("find: a period and no words, Memories, page 1", 5, || {
        find(None, memory_only(), None)
    });
    let page = measure("find: word in every Memory, page 1", 5, || {
        find(Some(COMMON), memory_only(), None)
    });
    let mut cursor = page.next_cursor;
    for _ in 0..8 {
        cursor = find(Some(COMMON), memory_only(), cursor).next_cursor;
    }
    measure("find: word in every Memory, page 10", 5, || {
        find(Some(COMMON), memory_only(), cursor.clone())
    });
    measure("find: word in one Memory", 5, || {
        find(Some(&format!("memo{middle}")), memory_only(), None)
    });
    measure("find: word in every record, all kinds, page 1", 5, || {
        find(Some(COMMON), everything(), None)
    });
    measure("find: a period and no words, all kinds, page 1", 5, || {
        find(None, everything(), None)
    });

    let search = |query: &str, vector: Option<Vec<f32>>| {
        db.search(
            &SearchInput {
                scope_ids: vec![scope],
                query: query.to_owned(),
                query_vector: vector.map(|vector| QueryVector {
                    target: data.target,
                    vector,
                    min_similarity: Some(0.0),
                }),
                limit: Some(10),
                ..SearchInput::default()
            },
            &cancel,
        )
        .expect("search")
    };
    let related = |record: SearchRef| {
        db.related(&RelatedInput::new(scope, record), &cancel)
            .expect("related")
    };
    measure("related: from one Memory", 5, || {
        related(SearchRef::Memory(data.memories[middle]))
    });
    measure("related: from one Claim", 5, || {
        related(SearchRef::Claim(data.claims[data.claims.len() / 2]))
    });
    measure("related: from one Entity", 5, || {
        related(SearchRef::Entity(data.entities[data.entities.len() / 2]))
    });

    let rare = format!("memo{middle} claim{}", data.claims.len() / 2);
    let output = measure("search: two rare words, lexical only", 5, || {
        search(&rare, None)
    });
    println!("    candidates: {}", output.candidates);
    let common = format!("{COMMON} {}", random.sentence(3));
    let output = measure("search: common words, lexical only", 3, || {
        search(&common, None)
    });
    println!("    candidates: {}", output.candidates);
    let vector = random.vector(dimensions);
    let output = measure("search: common words and a Vector", 3, || {
        search(&common, Some(vector.clone()))
    });
    println!("    candidates: {}", output.candidates);
    let output = measure("search: rare words and a Vector", 3, || {
        search(&rare, Some(vector.clone()))
    });
    println!("    candidates: {}", output.candidates);
}

fn lease(
    db: &TestDb,
    query: LlmWorkQuery,
    scope: ScopeId,
    limit: u32,
    input_limit_bytes: u32,
) -> Vec<memnive_core::LeasedLlmRequest> {
    db.lease_llm_requests(
        &LeaseLlmRequests {
            query,
            scope_ids: &[scope],
            limit,
            input_limit_bytes,
            generator_id: GENERATOR,
            ttl_ms: 60000,
            batch: false,
            plan_ready_before: None,
            contents_kind: Default::default(),
        },
        &Cancel::new(),
    )
    .unwrap()
    .requests
}

fn llm(db: &TestDb, data: &Data) {
    let cancel = Cancel::new();
    let scope = data.scope;
    for query in [LlmWorkQuery::Plan, LlmWorkQuery::Contents] {
        let status = measure(&format!("llm_work_status: {:?}", query.stage()), 3, || {
            db.llm_work_status(query, &[scope], &cancel).unwrap()
        });
        println!("    pending: {}", status.pending_unleased);
    }

    fn entity_name(input: &str) -> &str {
        // Synthetic names have neither line breaks nor Markdown delimiters.
        input
            .lines()
            .find_map(|line| line.strip_prefix("- name: `"))
            .and_then(|name| name.strip_suffix('`'))
            .expect("the source has a name")
    }
    for existing in [false, true] {
        let query = LlmWorkQuery::Entity(data.target);
        let bytes = 65_536
            + include_str!("../src/llm/prompts/entity.txt").len()
            + include_str!("../src/llm/prompts/entity.schema.json").len();
        let (leased, time) = timed(|| lease(db, query, scope, 1, bytes as u32));
        report("lease_llm_requests: Entity", time);
        if let Some(prepared) = leased.into_iter().next() {
            let request = prepared.request.expect("Entity comparisons fit");
            let response = if existing {
                serde_json::json!({"profileId":"p1","name":null})
            } else {
                serde_json::json!({"profileId":null,"name":entity_name(&request.input)})
            };
            let (outcome, time) = timed(|| {
                db.complete_llm_request(
                    prepared.request_id,
                    &response.to_string(),
                    Some(1),
                    &cancel,
                )
            });
            report("complete_llm_request: Entity", time);
            println!("    outcome: {outcome:?}");
        }
    }
    let bytes = 65_536
        + include_str!("../src/llm/prompts/claim.txt").len()
        + include_str!("../src/llm/prompts/claim.schema.json").len();
    let (leased, time) =
        timed(|| lease(db, LlmWorkQuery::Claim(data.target), scope, 1, bytes as u32));
    report("lease_llm_requests: Claim", time);
    if let Some(prepared) = leased.into_iter().next() {
        let request = prepared.request.expect("the Claim comparisons fit");
        // The synthetic benchmark text contains no Markdown headings.
        let judgments: Vec<_> = request
            .input
            .lines()
            .filter_map(|line| line.strip_prefix("### "))
            .filter(|id| id.starts_with('p'))
            .map(|pair| serde_json::json!({"pair": pair, "decision": "outside"}))
            .collect();
        println!("    pairs: {}", judgments.len());
        let response = serde_json::json!({"judgments": judgments}).to_string();
        let (outcome, time) = timed(|| {
            db.complete_llm_request(prepared.request_id, &response, Some(1), &cancel)
                .expect("save the Claim judgments")
        });
        report("complete_llm_request: Claim", time);
        println!("    outcome: {outcome:?}");
        assert_eq!(outcome, memnive_core::CompleteLlmOutcome::Published);
    }
}

/// One Entity whose profile holds `members` Entities, the way a subject
/// named in every conversation grows.
fn related_in_a_large_profile(members: usize) {
    let cancel = Cancel::new();
    let db = TestDb::new();
    let scope = db.scope("related benchmark");
    let evidence = db.memory(scope, "Evidence for the profile.");
    let claim = db.claim(scope, "The subject said something.", &[evidence]);
    let topic = db.topic(scope, "The subject", &[claim]);
    let root = db.entity(scope, "subject", None, &[(claim, true)]);
    for index in 1..members {
        let entity = db.entity(scope, &format!("subject {index}"), None, &[(claim, true)]);
        db.join_profile(entity, root);
    }
    let page = |kinds: Option<Vec<RecordKind>>, limit: u32, cursor: Option<String>| {
        db.related(
            &RelatedInput {
                kinds,
                limit: Some(limit),
                cursor,
                ..RelatedInput::new(scope, SearchRef::Entity(root))
            },
            &cancel,
        )
        .expect("related")
    };
    let label = |what: &str| format!("related: Entity in a profile of {members}, {what}");
    measure(&label("page 1 of 100"), 5, || page(None, 100, None));
    for limit in [100, 20] {
        let (pages, time) = timed(|| {
            let mut pages = vec![page(None, limit, None)];
            while let Some(cursor) = pages.last().and_then(|page| page.next_cursor.clone()) {
                pages.push(page(None, limit, Some(cursor)));
            }
            pages
        });
        report(
            &label(&format!("all {} pages of {limit}", pages.len())),
            time,
        );
        if limit == 100 {
            let last = pages
                .len()
                .checked_sub(2)
                .and_then(|index| pages[index].next_cursor.clone());
            measure(&label("last page of 100"), 5, || {
                page(None, 100, last.clone())
            });
        }
    }
    let topics = measure(&label("its Topics only"), 5, || {
        page(Some(vec![RecordKind::Topic]), 100, None)
    });
    assert_eq!(topics.hits.len(), 1, "the Topic of {topic:?}");
}

fn empty_judgment_queue() {
    const CLAIMS: usize = 20_000;
    const ENTITIES: usize = 4_000;
    let db = TestDb::new();
    let scope = db.scope("empty judgment queue");
    let evidence = db.memory(scope, "Evidence for the benchmark Claims.");
    for index in 0..CLAIMS {
        let claim = db.claim(scope, "Published Claim", &[evidence]);
        if index < ENTITIES {
            let _ = db.entity(
                scope,
                &format!("Entity {index:04}"),
                Some("Published description"),
                &[(claim, true)],
            );
        }
    }
    let target = VectorTarget {
        id: TargetId::from_bytes([7; 32]),
        dimensions: 2,
        max_chars: 2_000,
    };
    db.mark_judgment_vectors_failed(&target, scope);

    let cancel = Cancel::new();
    for query in [LlmWorkQuery::Entity(target), LlmWorkQuery::Claim(target)] {
        let label = format!(
            "llm_work_status: {:?}, empty ({CLAIMS} Claims, {ENTITIES} Entities)",
            query.stage()
        );
        let listed = measure(&label, 5, || {
            db.llm_work_status(query, &[scope], &cancel)
                .expect("list the judgment queue")
        });
        assert!(listed.pending_unleased == 0 && listed.waiting_for_vectors.is_empty());
    }
}

fn claim_failure_with_many_pairs() {
    const PAIRS: usize = 2_000;
    // About 20 candidates of the fixture's size fit in this Markdown budget.
    const MARKDOWN_BYTES: usize = 1_870;
    let mut db = TestDb::new();
    let scope = db.scope("Claim failure benchmark");
    let evidence = db.memory(scope, "Evidence for the benchmark Claims.");
    for index in 0..PAIRS {
        let _ = db.claim(scope, &format!("Candidate {index:04}"), &[evidence]);
    }
    let source = db.claim(scope, "Source Claim", &[evidence]);
    // Seed the accumulated pairs directly, outside the timings and with the core closed.
    db.close();
    let connection = rusqlite::Connection::open(db.db_path()).expect("open the benchmark fixture");
    let inserted = connection
        .execute(
            "INSERT INTO claim_candidate(scope_id, source_claim_row_id, candidate_claim_row_id)
             SELECT s.scope_id, s.row_id, c.row_id
             FROM claim AS s
             CROSS JOIN claim AS c ON c.scope_id = s.scope_id AND c.row_id <> s.row_id
             WHERE s.claim_id = ?",
            [source],
        )
        .expect("seed Claim candidate pairs");
    assert_eq!(inserted, PAIRS);
    drop(connection);
    db.reopen();

    let cancel = Cancel::new();
    let target = VectorTarget {
        id: TargetId::from_bytes([7; 32]),
        dimensions: 2,
        max_chars: 2_000,
    };
    db.mark_judgment_vectors_failed(&target, scope);
    let query = LlmWorkQuery::Claim(target);
    let total_bytes = MARKDOWN_BYTES
        + include_str!("../src/llm/prompts/claim.txt").len()
        + include_str!("../src/llm/prompts/claim.schema.json").len();
    let (mut requests, time) = timed(|| lease(&db, query, scope, 2, total_bytes as u32));
    report("lease_llm_requests: Claim, 2,000 pending pairs", time);
    assert_eq!(requests.len(), 1);
    let prepared = requests.pop().unwrap();
    let packed = prepared
        .request
        .expect("the Claim prefix fits")
        .input
        .lines()
        .filter(|line| line.starts_with("### p"))
        .count();
    println!("    pairs in request: {packed}");
    assert!((18..=22).contains(&packed), "expected about 20 pairs");

    let (marked, time) = timed(|| {
        db.fail_llm_request(prepared.request_id, Some(1), &cancel)
            .expect("mark the packed Claim pairs failed")
    });
    assert_eq!(marked, memnive_core::FailLlmOutcome::MarkedFailed);
    report("fail_llm_request: Claim, 2,000 pending pairs", time);

    let mut requests = lease(&db, query, scope, 2, total_bytes as u32);
    assert_eq!(requests.len(), 1);
    let next = requests.pop().unwrap();
    assert_eq!(next.target_key, prepared.target_key);
    let next = next.request.expect("next Claim prefix fits");
    let first_pending = format!("Candidate {packed:04}");
    assert_eq!(
        next.input
            .lines()
            .find(|line| line.starts_with("Candidate ")),
        Some(first_pending.as_str()),
    );
}

fn outdated_conversations(db: &TestDb) {
    const CONVERSATIONS: usize = 20_000;
    const LIMIT: u32 = 100;
    let cancel = Cancel::new();
    let scope = db.scope("outdated conversations");
    for start in (0..CONVERSATIONS).step_by(LIMIT as usize) {
        let inputs = (start..start + LIMIT as usize)
            .map(|index| SaveInput {
                scope_id: scope,
                speaker: None,
                body: "A Memory with no Claim".into(),
                occurred_at: None,
                source_tag: None,
                conversation_id: Some(conversation(index)),
                dedupe_key: None,
            })
            .collect::<Vec<_>>();
        let outcomes = db.save_many(&inputs, &cancel).expect("save the batch");
        assert!(
            outcomes
                .iter()
                .all(|outcome| matches!(outcome, SaveManyOutcome::Saved(_)))
        );
        let work = lease(db, LlmWorkQuery::Plan, scope, LIMIT, 128 * 1024);
        assert_eq!(work.len(), inputs.len());
        for prepared in work {
            let saved = db
                .complete_llm_request(prepared.request_id, r#"{"claims":[]}"#, Some(1), &cancel)
                .expect("save the plan response");
            assert_eq!(saved, CompleteLlmOutcome::Published);
        }
    }
    let accepted = AcceptedGenerators {
        plan: Some(&[GeneratorId::from_bytes([1; 32])]),
        contents: None,
    };
    let (groups, time) = timed(|| db.list_outdated_conversations(scope, &accepted, LIMIT, &cancel));
    assert_eq!(
        groups.expect("list outdated conversations").len(),
        LIMIT as usize
    );
    report("list_outdated_conversations: 100 of 20,000", time);
}

fn writes(db: &TestDb, random: &mut Random, data: &Data) {
    let cancel = Cancel::new();
    let scope = data.scope;

    let (_, time) = timed(|| {
        db.save(
            &SaveInput {
                scope_id: scope,
                speaker: None,
                body: format!("{COMMON} {}", random.sentence(60)),
                occurred_at: None,
                source_tag: None,
                conversation_id: None,
                dedupe_key: None,
            },
            &cancel,
        )
        .expect("save")
    });
    report("save (one Memory)", time);

    // The fixture publishes the Entity in its own write with its name
    // candidates, which read every earlier Entity of the Scope. It measures
    // that read, not the rest of `complete_llm_request`. The middle Claim's
    // conversation is one the forget and rebuild timings below leave alone.
    let claim = data.claims[data.claims.len() / 2];
    measure(
        &format!("publish one Entity ({} earlier)", data.entities.len()),
        5,
        || {
            db.entity(
                scope,
                &format!("entity {}", random.next()),
                None,
                &[(claim, true)],
            )
        },
    );

    // One unbroken run of letters: the splitter has no word boundary to cut at.
    for length in [20_000, 80_000, 1_000_000] {
        let unbroken = db.memory_with(&TestMemory::new(scope, &"a".repeat(length)));
        let (missing, time) = timed(|| {
            db.missing_vector_chunks(&data.target, VectorSubject::Memory, &[scope], 100, &cancel)
                .expect("list the missing Vectors")
        });
        report(
            &format!("missing_vector_chunks: {length} letters without a break"),
            time,
        );
        println!(
            "    chunks: {}",
            missing
                .iter()
                .map(|subject| subject.chunks.len())
                .sum::<usize>()
        );
        let (_, time) = timed(|| db.forget(scope, &[unbroken], &cancel).expect("forget"));
        report("  forget it again", time);
    }
    // The single Memory saved above is still without a Vector; leave it.

    let backup = db.directory().join("copy.db");
    let (_, time) = timed(|| db.backup(&backup, &cancel).expect("backup"));
    report("backup", time);
    println!(
        "    size: {:.1} MiB",
        std::fs::metadata(&backup).expect("the copy").len() as f64 / 1_048_576.0
    );

    let (_, time) = timed(|| {
        db.forget(scope, &data.memories[..1], &cancel)
            .expect("forget")
    });
    report("forget: 1 Memory with a Claim", time);
    let (_, time) = timed(|| {
        db.forget(scope, &data.memories[100..200], &cancel)
            .expect("forget")
    });
    report("forget: 100 Memories (5 conversations)", time);
    let last = *data.conversations.last().expect("a conversation");
    let (_, time) = timed(|| {
        db.rebuild_conversation(scope, GroupId::from(last), &cancel)
            .expect("rebuild")
    });
    report("rebuild_conversation: 20 Memories", time);
    let foreground_scope = db.scope("writes during deletion");
    let started = Instant::now();
    db.clear_scope(scope, &cancel).expect("clear");
    report("clear_scope: returns", started.elapsed());

    let (slowest, finished) = std::thread::scope(|threads| {
        let saves = threads.spawn(|| {
            let mut slowest = Duration::ZERO;
            for _ in 0..50 {
                let input = SaveInput {
                    scope_id: foreground_scope,
                    speaker: None,
                    body: random.sentence(60),
                    occurred_at: None,
                    source_tag: None,
                    conversation_id: None,
                    dedupe_key: None,
                };
                // Give the sweeper a chance to start a batch between saves.
                std::thread::sleep(Duration::from_millis(2));
                let (_, elapsed) = timed(|| db.save(&input, &cancel).expect("save"));
                slowest = slowest.max(elapsed);
            }
            slowest
        });
        while db
            .pending_scope_deletions(&cancel)
            .expect("count deletions")
            != 0
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        let finished = started.elapsed();
        (saves.join().expect("measure foreground saves"), finished)
    });
    report("save during the deletion (slowest of 50)", slowest);
    report(
        "clear_scope: until the thread has removed everything",
        finished,
    );
    let _ = &data.entities;
}

/// Run independently with `perf profile-reads`; fixture construction is untimed.
fn profile_reads() {
    let cancel = Cancel::new();
    for size in [4_000, 40_000] {
        let db = TestDb::new();
        let scope = db.scope("profile list");
        let evidence = db.memory(scope, "Evidence.");
        let claim = db.claim(scope, "A claim.", &[evidence]);
        for i in 0..size {
            let _ = db.entity(scope, &format!("subject {i}"), None, &[(claim, true)]);
        }
        for words in [None, Some("subject".to_owned())] {
            let label = format!("profiles {size}, words {words:?}");
            let input = ProfilesInput {
                scope_ids: vec![scope],
                words,
                ..Default::default()
            };
            let result = measure(&label, 5, || {
                db.profiles(&input, &cancel).expect("profile list")
            });
            assert_eq!(result.hits.len(), 20);
        }
    }
    for size in [4_000, 20_000] {
        let db = TestDb::new();
        let scope = db.scope("profile history");
        let evidence = db.memory(scope, "Evidence.");
        let claim = db.claim(scope, "A shared claim.", &[evidence]);
        let _topic = db.topic(scope, "Shared topic", &[claim]);
        let root = db.entity(scope, "root", None, &[(claim, true)]);
        for i in 1..size {
            let e = db.entity(scope, &format!("member {i}"), None, &[(claim, true)]);
            db.join_profile(e, root);
        }
        for limit in [20, 100] {
            let label = format!("history {size}, limit {limit}");
            let mut input = ProfileHistoryInput {
                limit: Some(limit),
                ..ProfileHistoryInput::new(scope, root)
            };
            let page = |input: &ProfileHistoryInput| {
                db.profile_history(input, &cancel)
                    .expect("profile history")
                    .expect("anchor")
            };
            measure(&format!("{label}, first"), 5, || page(&input));
            let start = Instant::now();
            let mut total = 0;
            loop {
                let result = page(&input);
                total += result.entities.len();
                let Some(next) = result.next_cursor else {
                    break;
                };
                input.cursor = Some(next);
            }
            assert_eq!(total, size);
            report(&format!("{label}, all"), start.elapsed());
            measure(&format!("{label}, last"), 5, || page(&input));
        }
        if size == 4_000 {
            let long_root = db.entity(scope, "long history", None, &[(claim, true)]);
            for i in 0..20 {
                db.rename_profile(long_root, &format!("version {i}"));
            }
            for i in 0..size - 21 {
                let member = db.entity(scope, &format!("older {i}"), None, &[(claim, true)]);
                db.join_profile(member, long_root);
            }
            let outside = db.entity(scope, "outside", None, &[(claim, true)]);
            for i in 0..20 {
                let distinct = (0..10)
                    .map(|j| {
                        (
                            db.claim(scope, &format!("claim {i} {j}"), &[evidence]),
                            true,
                        )
                    })
                    .collect::<Vec<_>>();
                let entity = db.entity(scope, &format!("returning {i}"), None, &distinct);
                for _ in 0..5 {
                    db.join_profile(entity, long_root);
                    db.join_profile(entity, outside);
                }
                db.join_profile(entity, long_root);
            }
            let input = ProfileHistoryInput::new(scope, long_root);
            let first = measure(
                "history 4000, 5 returns, 21 names, 200 claims, first",
                5,
                || {
                    db.profile_history(&input, &cancel)
                        .expect("profile history")
                        .expect("anchor")
                },
            );
            assert_eq!((first.names.len(), first.claims.len()), (21, 200));
        }
    }
}

fn main() {
    let mut arguments = std::env::args().skip(1);
    let first = arguments.next();
    if first.as_deref() == Some("profile-reads") {
        profile_reads();
        return;
    }
    let count: usize = first.map_or(2_000, |value| {
        value.parse().expect("the number of Memories")
    });
    let dimensions: usize = arguments
        .next()
        .map_or(1_024, |value| value.parse().expect("the dimensions"));
    assert!(
        count >= 400 && count.is_multiple_of(20),
        "use a multiple of 20, at least 400"
    );
    println!("== {count} Memories, {dimensions} dimensions ==");

    let db = TestDb::new();
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    let data = build(&db, &mut random, count, dimensions);
    println!(
        "    database: {:.1} MiB",
        std::fs::metadata(db.db_path()).expect("the database").len() as f64 / 1_048_576.0
    );
    if std::env::var_os("PERF_KEEP").is_some() {
        // Leaves the database behind, to look at query plans with other tools.
        println!("    kept: {}", db.db_path().display());
        std::mem::forget(db);
        return;
    }
    reads(&db, &mut random, &data, dimensions);
    // A tenth of the Memories, as many as the Entities; and half of them.
    related_in_a_large_profile(count / 10);
    related_in_a_large_profile(count / 2);
    llm(&db, &data);
    empty_judgment_queue();
    claim_failure_with_many_pairs();
    writes(&db, &mut random, &data);
    outdated_conversations(&db);
}
