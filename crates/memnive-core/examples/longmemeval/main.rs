//! Session retrieval only. See docs/evaluation/search-and-embedding.md.
mod cache;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::thread;

use chrono::NaiveDateTime;
use memnive_core::testing::TestDb;
use memnive_core::{
    ApiKey, Cancel, ConversationId, Embedder, HttpEmbedder, HttpEndpoint, LIMIT_RANGE, SaveInput,
    SearchInput, SearchRecord, SemanticSearch, VectorPolicy, VectorStep, VectorStepOutcome,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Deserialize)]
struct Turn {
    role: String,
    content: String,
}

// Ignore answer and has_answer entirely.
#[derive(Deserialize)]
struct Question {
    question_id: String,
    question_type: String,
    question: String,
    haystack_dates: Vec<String>,
    haystack_session_ids: Vec<String>,
    haystack_sessions: Vec<Vec<Turn>>,
    answer_session_ids: HashSet<String>,
}

impl Question {
    fn validate(&self) -> Result<()> {
        let ids = &self.haystack_session_ids;
        if ids.len() != self.haystack_dates.len() || ids.len() != self.haystack_sessions.len() {
            return Err(format!("{}: inconsistent haystack lengths", self.question_id).into());
        }
        if self.answer_session_ids.is_empty()
            || !self.answer_session_ids.iter().all(|id| ids.contains(id))
        {
            return Err(format!("{}: missing evidence in haystack", self.question_id).into());
        }
        Ok(())
    }
}

// Largest remainders allocate the exact sample size. Hash ordering avoids
// taking a potentially biased prefix within each type.
fn sample(questions: &[Question], n: usize) -> Result<Vec<&Question>> {
    let total = questions.len();
    if n == 0 || n > total {
        return Err(format!("sample must be in 1..={total}").into());
    }
    let mut groups = BTreeMap::new();
    for (i, q) in questions.iter().enumerate() {
        groups
            .entry(&q.question_type)
            .or_insert_with(Vec::new)
            .push(i);
    }
    let mut groups: Vec<_> = groups.into_values().collect();
    groups.sort_by_key(|g| std::cmp::Reverse(g.len() * n % total));
    let extra = n - groups.iter().map(|g| g.len() * n / total).sum::<usize>();
    let mut indices = Vec::with_capacity(n);
    for (i, mut group) in groups.into_iter().enumerate() {
        let count = group.len() * n / total + usize::from(i < extra);
        group.sort_by_cached_key(|&j| Sha256::digest(questions[j].question_id.as_bytes()));
        indices.extend(group.into_iter().take(count));
    }
    indices.sort_unstable();
    Ok(indices.into_iter().map(|i| &questions[i]).collect())
}

fn sessions<'a>(hits: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    hits.filter(|id| seen.insert(*id)).collect()
}

fn retrieve<'a>(
    q: &'a Question,
    embedder: Option<&dyn Embedder>,
    min: f64,
) -> Result<Vec<&'a str>> {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.create_scope("evaluation", &[], &[], &cancel)?;
    let mut ids = HashMap::new();
    for (position, ((id, date), turns)) in q
        .haystack_session_ids
        .iter()
        .zip(&q.haystack_dates)
        .zip(&q.haystack_sessions)
        .enumerate()
    {
        let time = NaiveDateTime::parse_from_str(date, "%Y/%m/%d (%a) %H:%M")?
            .and_utc()
            .timestamp_millis();
        let conversation = ConversationId::from_bytes((position as u128).to_be_bytes());
        ids.insert(conversation, id.as_str());
        for turn in turns {
            // Empty turns cannot be stored.
            if turn.content.trim().is_empty() {
                continue;
            }
            db.save(
                &SaveInput {
                    scope_id: scope,
                    environment_id: TestDb::DEFAULT_ENVIRONMENT,
                    time_zone: Some("UTC".into()),
                    speaker: Some(turn.role.clone()),
                    body: turn.content.clone(),
                    occurred_at: Some(time),
                    conversation_id: Some(conversation),
                    source_tag: None,
                    dedupe_key: None,
                },
                &cancel,
            )?;
        }
    }
    if let Some(model) = embedder {
        while let VectorStep::Ran(step) = db.run_vector_step(
            &[scope],
            model,
            &|_, _| true,
            &VectorPolicy::default(),
            &cancel,
        )? {
            if !matches!(&step.outcome, VectorStepOutcome::Saved{saved,marked} if *saved>0 && marked.is_empty())
            {
                return Err(format!("vector step failed: {:?}", step.outcome).into());
            }
        }
    }
    let output = db.search(
        &SearchInput {
            scope_ids: vec![scope],
            query: q.question.clone(),
            limit: Some(*LIMIT_RANGE.end()),
            min_similarity: Some(min),
            ..SearchInput::default()
        },
        embedder,
        &cancel,
    )?;
    if embedder.is_some() && output.semantic != SemanticSearch::Used {
        return Err(format!("query embedding: {:?}", output.semantic).into());
    }
    Ok(sessions(output.hits.iter().filter_map(
        |hit| match &hit.record {
            SearchRecord::Memory { attributes, .. } => {
                attributes.conversation_id.map(|id| ids[&id])
            }
            _ => None,
        },
    )))
}

#[derive(Serialize)]
struct Row<'a> {
    question_id: &'a str,
    question_type: &'a str,
    first_rank: Option<usize>,
    top_sessions: Vec<&'a str>,
    #[serde(skip)]
    metrics: [f64; 7],
}

fn score<'a>(q: &'a Question, mut ranked: Vec<&'a str>) -> Row<'a> {
    let ranks: Vec<_> = ranked
        .iter()
        .enumerate()
        .filter(|(_, id)| q.answer_session_ids.contains(**id))
        .map(|(i, _)| i + 1)
        .collect();
    let first_rank = ranks.first().copied();
    let hit = |k| f64::from(first_rank.is_some_and(|r| r <= k));
    let all = |k| {
        f64::from(
            ranks.len() == q.answer_session_ids.len() && ranks.last().is_some_and(|&r| r <= k),
        )
    };
    let gain = |r: usize| 1.0 / ((r + 1) as f64).log2();
    let dcg = ranks
        .iter()
        .copied()
        .take_while(|&r| r <= 10)
        .map(gain)
        .sum::<f64>();
    let ideal = (1..=q.answer_session_ids.len().min(10))
        .map(gain)
        .sum::<f64>();
    ranked.truncate(10);
    Row {
        question_id: &q.question_id,
        question_type: &q.question_type,
        first_rank,
        top_sessions: ranked,
        metrics: [
            hit(1),
            hit(5),
            hit(10),
            all(5),
            all(10),
            first_rank.map_or(0., |r| 1. / r as f64),
            dcg / ideal,
        ],
    }
}

fn report(rows: &[Row<'_>]) {
    let mut totals = BTreeMap::new();
    for row in rows {
        for name in ["ALL", row.question_type] {
            let (n, sums) = totals.entry(name).or_insert((0, [0.; 7]));
            *n += 1;
            for (sum, value) in sums.iter_mut().zip(row.metrics) {
                *sum += value;
            }
        }
    }
    println!(
        "{:30}    n Hit@1  Hit@5 Hit@10 RecallAll@5 RecallAll@10   MRR NDCG@10",
        "type"
    );
    for (name, (n, sums)) in totals {
        let [a, b, c, d, e, f, g] = sums.map(|s| s / f64::from(n));
        println!("{name:30} {n:4} {a:.3} {b:6.3} {c:6.3} {d:11.3} {e:12.3} {f:5.3} {g:7.3}");
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let data = args
        .next()
        .ok_or("usage: longmemeval DATA [--cache FILE] [--sample N] [--jobs N] [--jsonl FILE]")?;
    let mut cache = None;
    let mut jsonl = None;
    let mut size = None;
    let mut jobs = 4usize;
    while let Some(flag) = args.next() {
        let value = args.next().ok_or("missing option value")?;
        match flag.as_str() {
            "--cache" => cache = Some(value),
            "--jsonl" => jsonl = Some(value),
            "--sample" => size = Some(value.parse()?),
            "--jobs" => jobs = value.parse()?,
            _ => return Err(format!("unknown option {flag}").into()),
        }
    }
    if jobs == 0 {
        return Err("jobs must be positive".into());
    }
    let bytes = std::fs::read(data)?;
    let mut hash = String::new();
    for byte in Sha256::digest(&bytes) {
        use std::fmt::Write;
        write!(hash, "{byte:02x}")?;
    }
    let mut questions: Vec<Question> = serde_json::from_slice(&bytes)?;
    drop(bytes);
    let total = questions.len();
    questions.retain(|q| !q.question_id.ends_with("_abs"));
    let excluded = total - questions.len();
    for q in &questions {
        q.validate()?;
    }
    let selected = sample(&questions, size.unwrap_or(questions.len()))?;
    let min = env("MEMNIVE_EMBEDDING_MIN_SIMILARITY").map_or(Ok(0.73), |s| s.parse::<f64>())?;
    if !(0.0..=1.0).contains(&min) {
        return Err("min similarity must be in 0..=1".into());
    }
    let model = env("MEMNIVE_EMBEDDING_MODEL").unwrap_or_else(|| "text-embedding-bge-m3".into());
    let cached = if let Some(path) = cache {
        let url = env("MEMNIVE_EMBEDDING_URL").unwrap_or_else(|| "http://127.0.0.1:5455/v1".into());
        let key = env("MEMNIVE_EMBEDDING_API_KEY")
            .map(ApiKey::new)
            .transpose()?;
        let endpoint = HttpEndpoint::new(&url, &model, key, 120)?;
        let dims = HttpEmbedder::probe(&endpoint, &Cancel::new())?;
        Some(cache::Cached::open(
            &path,
            HttpEmbedder::new(endpoint, dims, 2000)?,
        )?)
    } else {
        None
    };
    let embedder = cached.as_ref().map(|c| c as &dyn Embedder);
    let mut out = jsonl
        .map(|path| {
            File::create_new(&path).map_err(|error| {
                std::io::Error::new(
                    error.kind(),
                    format!("cannot create JSONL output {path}: {error}"),
                )
            })
        })
        .transpose()?;
    let mut rows = Vec::new();
    for batch in selected.chunks(jobs) {
        thread::scope(|scope| -> Result<()> {
            let handles: Vec<_> = batch
                .iter()
                .map(|&q| scope.spawn(move || retrieve(q, embedder, min)))
                .collect();
            for (q, handle) in batch.iter().zip(handles) {
                let ranked = handle
                    .join()
                    .expect("evaluation worker panicked")
                    .map_err(|e| format!("{}: {e}", q.question_id))?;
                let row = score(q, ranked);
                if let Some(file) = &mut out {
                    serde_json::to_writer(&mut *file, &row)?;
                    writeln!(file)?;
                }
                rows.push(row);
            }
            Ok(())
        })?;
    }
    report(&rows);
    let model = if cached.is_some() { &model } else { "none" };
    println!(
        "sha256={hash} model={model} min_similarity={min} evaluated={} total={total} excluded_abs={excluded}",
        rows.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests;
