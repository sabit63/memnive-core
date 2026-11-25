//! Runs the search ranking evaluation suite and manages the precomputed
//! local-model vector cache under `crates/memnive-core/search-cases/`.
//!
//! ```text
//! # Evaluate using the bundled precomputed vectors (offline):
//! cargo run --offline -p memnive-core --example search_eval --features testing
//!
//! # Verbose per-query ranks and assertion diagnostics:
//! cargo run --offline -p memnive-core --example search_eval --features testing -- --verbose
//!
//! # Regenerate `search-cases/vectors.json` from a local OpenAI-compatible embedding server:
//! MEMNIVE_EMBEDDING_URL=http://127.0.0.1:5455/v1 \
//! MEMNIVE_EMBEDDING_MODEL=ibm-granite/granite-embedding-107m-multilingual \
//! cargo run --offline -p memnive-core --example search_eval --features testing -- --embed
//!
//! # Verify the checked-in `vectors.json` against the live local embedding server:
//! cargo run --offline -p memnive-core --example search_eval --features testing -- --verify-vectors
//! ```

use std::collections::BTreeMap;

use memnive_core::testing::search_eval::{
    EvalWorkspace, QueryEvalResult, calibrate_min_similarity, cases_dir, generate_vector_cache,
    load_specs, load_vector_cache, summarize, verify_vector_cache,
};
use memnive_core::{ApiKey, Cancel, ExplainChannel, HttpEmbedder, HttpEndpoint, SearchEvalOptions};

const MAX_CHARS: u32 = 2_000;
const DEFAULT_EMBEDDING_URL: &str = "http://127.0.0.1:5455/v1";
const DEFAULT_EMBEDDING_MODEL: &str = "text-embedding-bge-m3";
const DEFAULT_MIN_SIMILARITY: f64 = 0.78;

fn env_opt(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn parse_min_similarity(value: &str) -> Result<f64, String> {
    let threshold = value
        .parse::<f64>()
        .map_err(|error| format!("invalid MEMNIVE_EMBEDDING_MIN_SIMILARITY: {error}"))?;
    if !(0.0..=1.0).contains(&threshold) {
        return Err(format!(
            "MEMNIVE_EMBEDDING_MIN_SIMILARITY must be in 0..=1, got {value}"
        ));
    }
    Ok(threshold)
}

fn build_embedder(cancel: &Cancel) -> Result<(HttpEmbedder, String, Option<String>), String> {
    let url = env_opt("MEMNIVE_EMBEDDING_URL").unwrap_or_else(|| DEFAULT_EMBEDDING_URL.to_owned());
    let model =
        env_opt("MEMNIVE_EMBEDDING_MODEL").unwrap_or_else(|| DEFAULT_EMBEDDING_MODEL.to_owned());
    let revision = env_opt("MEMNIVE_EMBEDDING_REVISION");
    let api_key = env_opt("MEMNIVE_EMBEDDING_API_KEY")
        .map(ApiKey::new)
        .transpose()
        .map_err(|error| format!("invalid MEMNIVE_EMBEDDING_API_KEY: {error}"))?;
    let endpoint = HttpEndpoint::new(&url, &model, api_key, 120)
        .map_err(|error| format!("invalid embedding endpoint: {error}"))?;
    let dimensions = HttpEmbedder::probe(&endpoint, cancel)
        .map_err(|error| format!("probe {url} ({model}) failed: {error}"))?;
    let embedder = HttpEmbedder::new(endpoint, dimensions, MAX_CHARS)
        .map_err(|error| format!("create HttpEmbedder: {error}"))?;
    println!("embedding: probed {url} model={model} dimensions={dimensions}");
    Ok((embedder, model, revision))
}

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let mut do_embed = false;
    let mut do_verify = false;
    let mut verbose = false;
    let mut baseline_only = false;
    let mut compare_baseline = false;
    let mut category_filter = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--embed" => do_embed = true,
            "--verify-vectors" => do_verify = true,
            "--verbose" | "-v" => verbose = true,
            "--baseline" => baseline_only = true,
            "--compare-baseline" => compare_baseline = true,
            "--category" => {
                i += 1;
                let Some(cat) = args.get(i) else {
                    return Err("--category requires a value".to_owned());
                };
                category_filter = Some(cat.clone());
            }
            "--help" | "-h" => {
                println!(
                    "Usage: search_eval [--embed | --verify-vectors] [--baseline | --compare-baseline] [--verbose] [--category <name>]"
                );
                return Ok(());
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
        i += 1;
    }

    let dir = cases_dir();
    let cancel = Cancel::new();

    if do_embed {
        let explicit_min = env_opt("MEMNIVE_EMBEDDING_MIN_SIMILARITY")
            .as_deref()
            .map(parse_min_similarity)
            .transpose()?;
        let (corpus, queries) = load_specs(&dir)?;
        let (embedder, model, revision) = build_embedder(&cancel)?;

        let mut cache = generate_vector_cache(
            &embedder,
            &model,
            revision,
            explicit_min.unwrap_or(DEFAULT_MIN_SIMILARITY),
            &corpus,
            &queries,
            &cancel,
        )?;
        if let Some((min_pos, max_neg, suggested)) =
            calibrate_min_similarity(&cache, &corpus, &queries)
        {
            println!(
                "calibration: min_positive_sim={min_pos:.4}, max_bg_neg_sim={max_neg:.4}, suggested_min_similarity={suggested:.2}"
            );
            if explicit_min.is_none() {
                cache.min_similarity = suggested;
            }
        }
        let out_path = dir.join("vectors.json");
        let json = serde_json::to_string_pretty(&cache)
            .map_err(|error| format!("serialize vectors.json: {error}"))?;
        std::fs::write(&out_path, format!("{json}\n"))
            .map_err(|error| format!("write {}: {error}", out_path.display()))?;
        println!(
            "wrote {} ({} entries, {} dims, min_similarity={:.2})",
            out_path.display(),
            cache.entries.len(),
            cache.dimensions,
            cache.min_similarity
        );
    }

    if do_verify {
        let (corpus, queries) = load_specs(&dir)?;
        let Some(cache) = load_vector_cache(&dir, &corpus, &queries)? else {
            return Err("search-cases/vectors.json does not exist; run --embed first".to_owned());
        };
        let (embedder, _, _) = build_embedder(&cancel)?;
        let report = verify_vector_cache(&embedder, &cache, &corpus, &queries, &cancel)?;
        println!(
            "verify: checked={} entries, min_cosine={:.6}, max_abs_diff={:.6e}",
            report.checked, report.min_cosine, report.max_abs_diff
        );
        return Ok(());
    }

    let workspace = EvalWorkspace::load_from_dir(&dir)?;
    match &workspace.vector_cache {
        Some(cache) => println!(
            "vectors: loaded {} entries (model={}, dims={}, min_similarity={:.2})",
            cache.entries.len(),
            cache.model,
            cache.dimensions,
            cache.min_similarity
        ),
        None => println!(
            "vectors: none (search-cases/vectors.json not present; running lexical/graph only)"
        ),
    }

    if compare_baseline {
        let base_results = workspace
            .evaluate_all_with_options(category_filter.as_deref(), SearchEvalOptions::baseline())?;
        let cur_results = workspace.evaluate_all(category_filter.as_deref())?;
        print_comparison(&base_results, &cur_results);
        print_report(&cur_results, verbose);
    } else {
        let options = if baseline_only {
            SearchEvalOptions::baseline()
        } else {
            SearchEvalOptions::default()
        };
        let results = workspace.evaluate_all_with_options(category_filter.as_deref(), options)?;
        print_report(&results, verbose);
    }
    Ok(())
}

fn channel_tag(channel: ExplainChannel) -> &'static str {
    match channel {
        ExplainChannel::Lexical => "Lex",
        ExplainChannel::Semantic => "Sem",
        ExplainChannel::Relation => "Rel",
        ExplainChannel::Correction => "Cor",
        ExplainChannel::Overlap => "Ovl",
        ExplainChannel::Recency => "Rec",
        ExplainChannel::Proximity => "Prx",
    }
}

fn print_comparison(baseline: &[QueryEvalResult], current: &[QueryEvalResult]) {
    let mut by_phase = BTreeMap::<&str, (Vec<QueryEvalResult>, Vec<QueryEvalResult>)>::new();
    for (b, c) in baseline.iter().zip(current) {
        let entry = by_phase.entry(c.target_phase.as_str()).or_default();
        entry.0.push(b.clone());
        entry.1.push(c.clone());
    }
    println!(
        "\n{:<18} {:>11} {:>15} {:>15} {:>11}",
        "TargetPhase", "Pass (B->C)", "MRR (B->C)", "NDCG@5 (B->C)", "Pairs"
    );
    println!("{}", "-".repeat(76));
    for (phase, (b_group, c_group)) in &by_phase {
        let b = summarize(b_group);
        let c = summarize(c_group);
        println!(
            "{:<18} {:>2}/{:<2}->{:>2}/{:<2}  {:.3}->{:.3} ({:+.3})  {:.3}->{:.3} ({:+.3})  {:>2}/{:<2}->{:>2}/{:<2}",
            phase,
            b.passed,
            b.executed,
            c.passed,
            c.executed,
            b.mrr,
            c.mrr,
            c.mrr - b.mrr,
            b.ndcg5,
            c.ndcg5,
            c.ndcg5 - b.ndcg5,
            b.pairs_passed,
            b.pairs_total,
            c.pairs_passed,
            c.pairs_total,
        );
    }
    let b = summarize(baseline);
    let c = summarize(current);
    println!("{}", "-".repeat(76));
    println!(
        "{:<18} {:>2}/{:<2}->{:>2}/{:<2}  {:.3}->{:.3} ({:+.3})  {:.3}->{:.3} ({:+.3})  {:>2}/{:<2}->{:>2}/{:<2}",
        "OVERALL",
        b.passed,
        b.executed,
        c.passed,
        c.executed,
        b.mrr,
        c.mrr,
        c.mrr - b.mrr,
        b.ndcg5,
        c.ndcg5,
        c.ndcg5 - b.ndcg5,
        b.pairs_passed,
        b.pairs_total,
        c.pairs_passed,
        c.pairs_total,
    );
}

fn print_report(results: &[QueryEvalResult], verbose: bool) {
    let mut by_category = BTreeMap::<&str, Vec<&QueryEvalResult>>::new();
    let mut by_phase = BTreeMap::<&str, Vec<&QueryEvalResult>>::new();
    for result in results {
        by_category
            .entry(result.category.as_str())
            .or_default()
            .push(result);
        by_phase
            .entry(result.target_phase.as_str())
            .or_default()
            .push(result);
    }

    println!(
        "\n{:<18} {:>5} {:>5} {:>7} {:>7} {:>7} {:>7} {:>9}",
        "Category", "Pass", "Pend", "MRR", "NDCG@5", "NDCG@10", "Rec@10", "Pairs"
    );
    println!("{}", "-".repeat(75));
    for (category, group) in &by_category {
        let owned = group.iter().copied().cloned().collect::<Vec<_>>();
        let s = summarize(&owned);
        println!(
            "{:<18} {:>2}/{:<2} {:>5} {:>7.3} {:>7.3} {:>7.3} {:>7.3} {:>4}/{:<4}",
            category,
            s.passed,
            s.executed,
            s.pending,
            s.mrr,
            s.ndcg5,
            s.ndcg10,
            s.recall10,
            s.pairs_passed,
            s.pairs_total
        );
    }
    let overall = summarize(results);
    println!("{}", "-".repeat(75));
    println!(
        "{:<18} {:>2}/{:<2} {:>5} {:>7.3} {:>7.3} {:>7.3} {:>7.3} {:>4}/{:<4}",
        "OVERALL",
        overall.passed,
        overall.executed,
        overall.pending,
        overall.mrr,
        overall.ndcg5,
        overall.ndcg10,
        overall.recall10,
        overall.pairs_passed,
        overall.pairs_total
    );

    println!(
        "\n{:<18} {:>5} {:>5} {:>7} {:>7} {:>9}",
        "TargetPhase", "Pass", "Pend", "MRR", "NDCG@5", "Pairs"
    );
    println!("{}", "-".repeat(58));
    for (phase, group) in &by_phase {
        let owned = group.iter().copied().cloned().collect::<Vec<_>>();
        let s = summarize(&owned);
        println!(
            "{:<18} {:>2}/{:<2} {:>5} {:>7.3} {:>7.3} {:>4}/{:<4}",
            phase, s.passed, s.executed, s.pending, s.mrr, s.ndcg5, s.pairs_passed, s.pairs_total
        );
    }

    if verbose {
        println!("\nDetailed query results:");
        for result in results {
            if let Some(pending) = result.pending_feature {
                println!(
                    "  [PENDING] {:<20} ({}, {}) awaiting {pending}",
                    result.id, result.category, result.target_phase
                );
                continue;
            }
            let status = if result.failures.is_empty() {
                "PASS"
            } else {
                "FAIL"
            };
            println!(
                "  [{status:<4}] {:<20} ({}, {}) mrr={:.3} ndcg@5={:.3} candidates={}",
                result.id,
                result.category,
                result.target_phase,
                result.mrr.unwrap_or(1.0),
                result.ndcg5.unwrap_or(1.0),
                result.candidates
            );
            for (idx, hit) in result.hits.iter().take(6).enumerate() {
                let channels = hit
                    .channels
                    .iter()
                    .map(|c| format!("{}#{}", channel_tag(c.channel), c.rank))
                    .collect::<Vec<_>>()
                    .join(" ");
                let priority = match hit.correction_priority {
                    memnive_core::CorrectionPriority::Ordinary => "",
                    memnive_core::CorrectionPriority::Predecessor => " full-match=predecessor",
                    memnive_core::CorrectionPriority::Direct => " full-match=direct",
                };
                println!(
                    "      #{}: {:<22} fused={:.5} [{}] lex={:.3} sim={} unverified={}{priority}",
                    idx + 1,
                    hit.id,
                    hit.fused,
                    channels,
                    hit.lexical,
                    hit.similarity
                        .map_or_else(|| "-".to_owned(), |v| format!("{v:.3}")),
                    hit.unverified
                );
            }
            for failure in &result.failures {
                println!("      ! {failure}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_min_similarity;

    #[test]
    fn embedding_threshold_accepts_only_numbers_in_the_unit_interval() {
        for (input, expected) in [("0", 0.0), ("0.73", 0.73), ("1", 1.0)] {
            assert_eq!(parse_min_similarity(input), Ok(expected));
        }
        for input in ["-0.1", "2", "NaN", "inf", "invalid"] {
            assert!(parse_min_similarity(input).is_err(), "accepted {input}");
        }
    }
}
