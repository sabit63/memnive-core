//! Evaluates Memory retrieval on a disposable copy of an existing Core database.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::path::{Path, PathBuf};

use memnive_core::{
    ApiError, ApiKey, Cancel, Core, Embedder, HttpEmbedder, HttpEndpoint, InputId, LIMIT_RANGE,
    RecordKind, RerankParams, ScopeId, SearchEvalOptions, SearchExplainOutput, SearchInput,
    SearchRecord, SearchScope, SemanticSearch, VectorTarget,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Deserialize;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const HELP: &str = "\
search_db --db <database copy> --cases <JSON file> [options]
  --ignore <path>          Forget these Memory input IDs on a temporary DB copy (JSON array)
  --scope <UUID>           Search this scope (repeatable, default all)
  --target <hex ID>        Registered vector target (required when several exist)
  --min-similarity <0..1>  Semantic candidate threshold (default 0.73)
  --limit <5..100>         Results per query (default 10)
  --compare                Also run with only Memory reranking disabled
  --verbose                Show ranked records and Memory previews
  --embedding-url <URL>    Default http://127.0.0.1:5455/v1
  --embedding-model <name> Default text-embedding-bge-m3
  --pool <N> --k1 <x> --b <x> --sigma <x>
  --w-sem <x> --w-bm25 <x> --w-prox <x> --w-syn <x>
  --propagation <x> --full-length <chars> --channel-weight <x>";

struct Args {
    db: PathBuf,
    cases: PathBuf,
    ignore: Option<PathBuf>,
    scopes: Vec<ScopeId>,
    target: Option<String>,
    minimum: f64,
    limit: u32,
    compare: bool,
    verbose: bool,
    url: String,
    model: String,
    params: RerankParams,
}

impl Args {
    fn parse() -> Result<Option<Self>> {
        let mut options = Self {
            db: PathBuf::new(),
            cases: PathBuf::new(),
            ignore: None,
            scopes: Vec::new(),
            target: None,
            minimum: 0.73,
            limit: 10,
            compare: false,
            verbose: false,
            url: "http://127.0.0.1:5455/v1".into(),
            model: "text-embedding-bge-m3".into(),
            params: RerankParams::DEFAULT,
        };
        let mut args = std::env::args().skip(1);
        while let Some(flag) = args.next() {
            let mut value = || {
                args.next()
                    .ok_or_else(|| format!("{flag} requires a value"))
            };
            match flag.as_str() {
                "--help" | "-h" => {
                    println!("{HELP}");
                    return Ok(None);
                }
                "--db" => options.db = value()?.into(),
                "--cases" => options.cases = value()?.into(),
                "--ignore" => options.ignore = Some(value()?.into()),
                "--scope" => options.scopes.push(value()?.parse()?),
                "--target" => options.target = Some(value()?),
                "--min-similarity" => options.minimum = value()?.parse()?,
                "--limit" => options.limit = value()?.parse()?,
                "--compare" => options.compare = true,
                "--verbose" => options.verbose = true,
                "--embedding-url" => options.url = value()?,
                "--embedding-model" => options.model = value()?,
                "--pool" => options.params.pool = value()?.parse()?,
                "--k1" => options.params.k1 = value()?.parse()?,
                "--b" => options.params.b = value()?.parse()?,
                "--sigma" => options.params.sigma = value()?.parse()?,
                "--w-sem" => options.params.w_sem = value()?.parse()?,
                "--w-bm25" => options.params.w_bm25 = value()?.parse()?,
                "--w-prox" => options.params.w_prox = value()?.parse()?,
                "--w-syn" => options.params.w_syn = value()?.parse()?,
                "--propagation" => options.params.propagation = value()?.parse()?,
                "--full-length" => options.params.full_length = value()?.parse()?,
                "--channel-weight" => options.params.channel_weight = value()?.parse()?,
                _ => return Err(format!("unknown option {flag}").into()),
            }
        }
        if options.db.as_os_str().is_empty() || options.cases.as_os_str().is_empty() {
            return Err("--db and --cases are required".into());
        }
        let limits = 5..=*LIMIT_RANGE.end();
        if !limits.contains(&options.limit) {
            return Err(format!("--limit must be in {limits:?}").into());
        }
        Ok(Some(options))
    }
}

// A restored target may have a caller-chosen ID independent of the endpoint URL.
struct RegisteredEmbedder {
    http: HttpEmbedder,
    target: VectorTarget,
}
impl Embedder for RegisteredEmbedder {
    fn target(&self) -> VectorTarget {
        self.target
    }
    fn embed(
        &self,
        texts: &[&str],
        cancel: &Cancel,
    ) -> std::result::Result<Vec<Vec<f32>>, ApiError> {
        self.http.embed(texts, cancel)
    }
}

fn embedder(db: &Connection, args: &Args) -> Result<RegisteredEmbedder> {
    let mut stmt = db.prepare("SELECT lower(hex(target_id)), target_id, dimensions, max_chars FROM vector_target ORDER BY target_id")?;
    let targets = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                VectorTarget {
                    id: row.get(1)?,
                    dimensions: row.get(2)?,
                    max_chars: row.get(3)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let target = match (&args.target, targets.as_slice()) {
        (_, []) => return Err("the database has no registered vector target".into()),
        (None, [(_, target)]) => *target,
        (Some(id), _) => {
            targets
                .iter()
                .find(|(hex, _)| hex.eq_ignore_ascii_case(id))
                .ok_or_else(|| format!("unknown target {id}"))?
                .1
        }
        (None, _) => {
            return Err(format!(
                "select --target from {}",
                targets
                    .iter()
                    .map(|(id, _)| id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
            .into());
        }
    };
    let key = std::env::var("MEMNIVE_EMBEDDING_API_KEY")
        .ok()
        .filter(|s| !s.is_empty())
        .map(ApiKey::new)
        .transpose()?;
    let endpoint = HttpEndpoint::new(&args.url, &args.model, key, 120)?;
    let http = HttpEmbedder::new(endpoint, target.dimensions, target.max_chars)?;
    Ok(RegisteredEmbedder { http, target })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    id: String,
    query: String,
    relevant: Vec<String>,
    kinds: Option<Vec<String>>,
}

impl Case {
    fn kinds(&self) -> Result<Vec<RecordKind>> {
        let Some(kinds) = &self.kinds else {
            return Ok(vec![RecordKind::Memory]);
        };
        kinds
            .iter()
            .map(|kind| match kind.as_str() {
                "memory" => Ok(RecordKind::Memory),
                "claim" => Ok(RecordKind::Claim),
                "topic" => Ok(RecordKind::Topic),
                "entity" => Ok(RecordKind::Entity),
                _ => Err(format!("{}: unknown kind {kind}", self.id).into()),
            })
            .collect()
    }
}

#[derive(Default)]
struct Metrics {
    hit1: f64,
    hit5: f64,
    rr: f64,
    ndcg5: f64,
}

impl Metrics {
    fn measure(
        output: &SearchExplainOutput,
        relevant: &HashSet<InputId>,
    ) -> Option<(Option<usize>, Self)> {
        if relevant.is_empty() {
            return None;
        }
        let mut first = None;
        let mut dcg = 0.0;
        for (i, entry) in output.hits.iter().enumerate() {
            if let SearchRecord::Memory { attributes, .. } = &entry.hit.record
                && relevant.contains(&attributes.input_id)
            {
                first.get_or_insert(i + 1);
                if i < 5 {
                    dcg += 1.0 / ((i + 2) as f64).log2();
                }
            }
        }
        let ideal: f64 = (0..relevant.len().min(5))
            .map(|i| 1.0 / ((i + 2) as f64).log2())
            .sum();
        Some((
            first,
            Self {
                hit1: f64::from(first == Some(1)),
                hit5: f64::from(first.is_some_and(|n| n <= 5)),
                rr: first.map_or(0.0, |n| 1.0 / n as f64),
                ndcg5: dcg / ideal,
            },
        ))
    }
    fn add(&mut self, other: &Self) {
        self.hit1 += other.hit1;
        self.hit5 += other.hit5;
        self.rr += other.rr;
        self.ndcg5 += other.ndcg5;
    }
    fn diff(&self, other: &Self) -> Self {
        Self {
            hit1: self.hit1 - other.hit1,
            hit5: self.hit5 - other.hit5,
            rr: self.rr - other.rr,
            ndcg5: self.ndcg5 - other.ndcg5,
        }
    }
    fn print(&self, id: &str, mode: &str, rank: Option<usize>, count: usize) {
        let scale = count as f64;
        println!(
            "{id}\t{mode}\t{}\t{:.4}\t{:.4}\t{:.4}\t{:.4}",
            rank.map_or_else(|| "-".into(), |r| r.to_string()),
            self.hit1 / scale,
            self.hit5 / scale,
            self.rr / scale,
            self.ndcg5 / scale
        );
    }
}

fn print_hits(db: &Connection, out: &SearchExplainOutput) -> Result<()> {
    let mut prefix =
        db.prepare_cached("SELECT substr(body, 1, 80) FROM memory_input WHERE input_id = ?")?;
    for (i, entry) in out.hits.iter().enumerate() {
        print!("  #{} ", i + 1);
        match &entry.hit.record {
            SearchRecord::Memory {
                attributes,
                excerpt,
            } => {
                let body: String = prefix.query_row([attributes.input_id], |r| r.get(0))?;
                println!(
                    "input_id={} speaker={:?} saved_at={} {body:?}",
                    attributes.input_id,
                    attributes.speaker.as_deref().unwrap_or("-"),
                    attributes.saved_at
                );
                let head: String = excerpt.text.chars().take(80).collect();
                println!(
                    "     excerpt {}..{} of {} {head:?}",
                    excerpt.start, excerpt.end, excerpt.total
                );
            }
            SearchRecord::Claim { claim, .. } => println!("claim {} {:?}", claim.id, claim.text),
            SearchRecord::Topic(topic) => println!("topic {} {:?}", topic.id, topic.title),
            SearchRecord::Entity { entity, .. } => {
                println!("entity {} {:?}", entity.id, entity.name);
            }
        }
    }
    Ok(())
}

struct TemporaryDatabase {
    directory: PathBuf,
    path: PathBuf,
}

impl TemporaryDatabase {
    fn copy_from(source: &Path) -> Result<Self> {
        let db = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let directory =
            std::env::temp_dir().join(format!("memnive-search-{}", uuid::Uuid::new_v4()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir(&directory)?;
        let copy = Self {
            path: directory.join("core.db"),
            directory,
        };
        let destination = copy
            .path
            .to_str()
            .ok_or("temporary database path is not UTF-8")?;
        db.execute("VACUUM INTO ?1", [destination])?;
        Ok(copy)
    }
}

impl Drop for TemporaryDatabase {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.directory) {
            eprintln!(
                "could not remove temporary directory {}: {error}",
                self.directory.display()
            );
        }
    }
}

fn forget_ignored(
    core: &Core,
    db: &Connection,
    ids: &HashSet<InputId>,
    cancel: &Cancel,
) -> Result<usize> {
    // A hidden Scope may still have rows awaiting the Core's background deletion.
    let mut lookup = db.prepare(
        "SELECT m.scope_id FROM memory_input AS m JOIN scope AS s ON s.scope_id = m.scope_id
         WHERE m.input_id = ? AND s.name IS NOT NULL",
    )?;
    let mut by_scope: HashMap<ScopeId, Vec<InputId>> = HashMap::new();
    for &id in ids {
        if let Some(scope) = lookup.query_row([id], |row| row.get(0)).optional()? {
            by_scope.entry(scope).or_default().push(id);
        }
    }
    let mut removed = 0;
    for (scope, ids) in by_scope {
        removed += core.forget(scope, &ids, cancel)?.len();
    }
    Ok(removed)
}

fn main() -> Result<()> {
    let Some(mut args) = Args::parse()? else {
        return Ok(());
    };
    let cases: Vec<Case> = serde_json::from_slice(&std::fs::read(&args.cases)?)?;
    if cases.is_empty() {
        return Err("cases must contain at least one query".into());
    }
    let mut ignored = HashSet::<InputId>::new();
    if let Some(path) = &args.ignore {
        let ids: Vec<String> = serde_json::from_slice(&std::fs::read(path)?)?;
        for id in ids {
            ignored.insert(
                id.parse()
                    .map_err(|error| format!("--ignore: invalid input ID {id:?}: {error}"))?,
            );
        }
    }
    let copy = args
        .ignore
        .as_ref()
        .map(|_| TemporaryDatabase::copy_from(&args.db))
        .transpose()?;
    let path = copy
        .as_ref()
        .map_or(args.db.as_path(), |copy| copy.path.as_path());
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let embedder = embedder(&db, &args)?;
    let core = Core::open(path)?;
    let cancel = Cancel::new();
    if copy.is_some() {
        let removed = forget_ignored(&core, &db, &ignored, &cancel)?;
        let missing = ignored.len() - removed;
        if args.verbose || missing > 0 {
            println!("ignored={removed} missing={missing}");
        }
    }
    if args.scopes.is_empty() {
        args.scopes = core
            .list_scopes(&cancel)?
            .into_iter()
            .map(|s| s.id)
            .collect();
    }
    let (mut on, mut off) = (Metrics::default(), Metrics::default());
    let mut graded = 0;
    println!("case\tmode\tfirstRelevant\tHit@1\tHit@5\tMRR\tNDCG@5");
    for case in &cases {
        let input = SearchInput {
            scope_ids: args.scopes.clone(),
            query: case.query.clone(),
            min_similarity: Some(args.minimum),
            limit: Some(args.limit),
            query_vector_cache: args.compare,
            scope: SearchScope {
                kinds: case.kinds()?,
                ..SearchScope::default()
            },
            ..SearchInput::default()
        };
        let mut relevant: HashSet<InputId> = case
            .relevant
            .iter()
            .map(|id| id.parse())
            .collect::<std::result::Result<_, _>>()?;
        relevant.retain(|id| !ignored.contains(id));
        let evaluate = |mode, rerank| -> Result<Option<Metrics>> {
            let out = core.search_explain(
                &input,
                Some(&embedder),
                SearchEvalOptions {
                    rerank,
                    ..SearchEvalOptions::default()
                },
                &cancel,
            )?;
            if let SemanticSearch::Failed(error) = out.semantic {
                return Err(format!("{}: query embedding failed: {error:?}", case.id).into());
            }
            let scores = if let Some((rank, scores)) = Metrics::measure(&out, &relevant) {
                scores.print(&case.id, mode, rank, 1);
                Some(scores)
            } else {
                println!("{}\t{mode}\t採点なし", case.id);
                None
            };
            if args.verbose {
                print_hits(&db, &out)?;
            }
            Ok(scores)
        };
        let scores = evaluate("on", Some(args.params))?;
        if let Some(scores) = &scores {
            on.add(scores);
            graded += 1;
        }
        if args.compare {
            let previous = evaluate("off", None)?;
            if let (Some(scores), Some(previous)) = (scores, previous) {
                off.add(&previous);
                scores.diff(&previous).print(&case.id, "on-off", None, 1);
            }
        }
    }
    if graded == 0 {
        println!("ALL\t採点できる問いがないため平均なし");
        return Ok(());
    }
    on.print("ALL", "on", None, graded);
    if args.compare {
        off.print("ALL", "off", None, graded);
        on.diff(&off).print("ALL", "on-off", None, graded);
    }
    Ok(())
}
