use super::{
    Backend, grapheme_segments, nfkc_casefold, sentence_segments, with_backend, word_boundaries,
    word_segments,
};
use crate::text::{split, words};
use std::collections::BTreeSet;
use std::fmt::{Debug, Write as _};
use std::hint::black_box;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{env, fs, io};

const REFERENCE: Backend = Backend::Icu4c;
const ALTERNATIVES: [Backend; 4] = [
    Backend::Icu4x,
    Backend::Icu4xDictionary,
    Backend::Icu4xAlphanumeric,
    Backend::Uax29,
];
const MAX_CASEFOLD_EXAMPLES: usize = 1_000;
const MAX_SEGMENTATION_EXAMPLES: usize = 12;
const TIMING_RUNS: usize = 3;

#[test]
#[ignore]
fn probe_nfkc_casefold() {
    let mut compared = 0;
    let mut different = 0;
    let mut input = String::with_capacity(8);
    for scalar in (0..=0x10ffff).filter_map(char::from_u32) {
        input.clear();
        input.push(scalar);
        for mark in [None, Some('\u{0301}'), Some('\u{3099}'), Some('\u{0345}')] {
            input.extend(mark);
            let reference = with_backend(REFERENCE, || nfkc_casefold(&input)).unwrap();
            let candidate = with_backend(Backend::Icu4x, || nfkc_casefold(&input)).unwrap();
            compared += 1;
            if reference != candidate {
                different += 1;
                if different <= MAX_CASEFOLD_EXAMPLES {
                    println!(
                        "  \"{}\": ICU4C=\"{}\" shared=\"{}\"",
                        escaped(&input),
                        escaped(&reference),
                        escaped(&candidate)
                    );
                }
            }
            input.truncate(scalar.len_utf8());
        }
    }
    println!("ICU4C vs shared casefold: compared={compared}, different={different}");
}

fn escaped(text: &str) -> String {
    let mut escaped = String::new();
    for ch in text.chars() {
        write!(escaped, "\\u{{{:04X}}}", u32::from(ch)).expect("writing to a String cannot fail");
    }
    escaped
}

struct Input {
    name: String,
    text: String,
}

fn inputs() -> io::Result<Vec<Input>> {
    let mut inputs: Vec<_> = include_str!("probe_samples.txt")
        .trim_end_matches('\n')
        .split("\n\n")
        .filter(|sample| !sample.is_empty())
        .enumerate()
        .map(|(index, text)| Input {
            name: format!("sample {}", index + 1),
            text: text.to_owned(),
        })
        .collect();

    if let Some(corpus) = env::var_os("MEMNIVE_PROBE_CORPUS") {
        // Cargo runs package tests from the package directory.
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("memnive-core is in the workspace crates directory");
        let mut paths = Vec::new();
        for directory in env::split_paths(&corpus).filter(|path| !path.as_os_str().is_empty()) {
            corpus_paths(&root.join(directory), &mut paths)?;
        }
        paths.sort_unstable();
        paths.dedup();
        for path in paths {
            let text = fs::read_to_string(&path).map_err(|error| corpus_error(&path, &error))?;
            let name = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .display()
                .to_string();
            inputs.push(Input { name, text });
        }
    }
    Ok(inputs)
}

fn corpus_paths(directory: &Path, paths: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(directory).map_err(|error| corpus_error(directory, &error))? {
        let entry = entry.map_err(|error| corpus_error(directory, &error))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|error| corpus_error(&path, &error))?;
        if kind.is_dir() {
            corpus_paths(&path, paths)?;
        } else if kind.is_file()
            && matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("md" | "rs" | "txt")
            )
        {
            paths.push(path);
        }
    }
    Ok(())
}

fn corpus_error(path: &Path, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

type Segment = fn(&str) -> Result<Vec<&str>, i32>;

#[test]
#[ignore]
fn probe_segmentation() -> io::Result<()> {
    let inputs = inputs()?;
    for backend in ALTERNATIVES {
        println!("ICU4C vs {backend:?}");
        for (name, segment) in [
            ("word_segments", word_segments as Segment),
            ("word_boundaries", word_boundaries),
            ("sentence_segments", sentence_segments),
            ("grapheme_segments", grapheme_segments),
        ] {
            compare_sequences(&inputs, backend, name, |text| {
                segment(text).map(|parts| {
                    parts
                        .into_iter()
                        .map(|part| byte_range(text, part))
                        .collect()
                })
            });
        }
        compare_words(&inputs, backend);
        compare_sequences(&inputs, backend, "tokens", |text| {
            words::tokens(text)
                .map(|tokens| {
                    tokens
                        .into_iter()
                        .map(|token| (byte_range(text, token.text), token.key))
                        .collect()
                })
                .map_err(|error| error.to_string())
        });
        for (name, limit) in [("split(200)", 200), ("split(1000)", 1_000)] {
            compare_sequences(&inputs, backend, name, |text| {
                split::split(text, |part| part.len() <= limit).map(|parts| {
                    parts
                        .into_iter()
                        .map(|part| byte_range(text, part).end)
                        .collect()
                })
            });
        }
    }
    Ok(())
}

fn byte_range(text: &str, part: &str) -> Range<usize> {
    let start = part.as_ptr() as usize - text.as_ptr() as usize;
    start..start + part.len()
}

fn compare_sequences<T: Debug + PartialEq, E: Debug + PartialEq>(
    inputs: &[Input],
    backend: Backend,
    name: &str,
    measure: impl Fn(&str) -> Result<Vec<T>, E>,
) {
    let mut different = 0;
    for input in inputs {
        let reference = with_backend(REFERENCE, || measure(&input.text));
        let candidate = with_backend(backend, || measure(&input.text));
        if reference == candidate {
            continue;
        }
        different += 1;
        if different > MAX_SEGMENTATION_EXAMPLES {
            continue;
        }
        println!("  {name} ({})", input.name);
        match (reference, candidate) {
            (Ok(reference), Ok(candidate)) => {
                let index = reference
                    .iter()
                    .zip(&candidate)
                    .position(|(left, right)| left != right)
                    .unwrap_or_else(|| reference.len().min(candidate.len()));
                println!("    first difference at index {index}");
                println!("    ICU4C   {:?}", nearby(&reference, index));
                println!("    {backend:?} {:?}", nearby(&candidate, index));
            }
            (reference, candidate) => {
                println!("    ICU4C   {:?}", reference.as_ref().map(Vec::len));
                println!("    {backend:?} {:?}", candidate.as_ref().map(Vec::len));
            }
        }
    }
    println!("{name}: compared={}, different={different}", inputs.len());
}

fn nearby<T>(items: &[T], index: usize) -> &[T] {
    &items[index.saturating_sub(2)..(index + 3).min(items.len())]
}

fn compare_words(inputs: &[Input], backend: Backend) {
    let mut different = 0;
    let mut different_outside_japanese = 0;
    let mut reference_total = 0;
    let mut reference_only_total = 0;
    let mut candidate_only_total = 0;
    for input in inputs {
        let (reference, reference_outside) = with_backend(REFERENCE, || word_sets(input));
        let (candidate, candidate_outside) = with_backend(backend, || word_sets(input));
        reference_total += reference.len();
        different_outside_japanese += usize::from(reference_outside != candidate_outside);
        if reference != candidate {
            different += 1;
            let reference_only: Vec<_> = reference.difference(&candidate).collect();
            let candidate_only: Vec<_> = candidate.difference(&reference).collect();
            reference_only_total += reference_only.len();
            candidate_only_total += candidate_only.len();
            if different <= MAX_SEGMENTATION_EXAMPLES {
                println!("  words ({})", input.name);
                println!("    ICU4C only   {reference_only:?}");
                println!("    {backend:?} only {candidate_only:?}");
            }
        }
    }
    println!("words: compared={}, different={different}", inputs.len());
    println!(
        "  ICU4C total={reference_total}, ICU4C only={reference_only_total}, \
         {backend:?} only={candidate_only_total}"
    );
    println!("  different outside Japanese runs={different_outside_japanese}");
}

fn word_sets(input: &Input) -> (BTreeSet<String>, BTreeSet<String>) {
    let terms: BTreeSet<_> = words::words(&input.text)
        .unwrap_or_else(|error| panic!("words ({}): {error}", input.name))
        .into_iter()
        .collect();
    // Japanese run tokens are slices of the original run. Keep the keys of
    // the other tokens only when they also pass the normal term filter.
    let outside_japanese = words::tokens(&input.text)
        .unwrap_or_else(|error| panic!("tokens ({}): {error}", input.name))
        .into_iter()
        .filter(|token| !words::is_japanese(token.text) && terms.contains(&token.key))
        .map(|token| token.key)
        .collect();
    (terms, outside_japanese)
}

#[test]
#[ignore]
fn probe_speed() -> io::Result<()> {
    let inputs = inputs()?;
    let bytes: usize = inputs.iter().map(|input| input.text.len()).sum();
    println!(
        "{} inputs, {bytes} bytes, best of {TIMING_RUNS} runs",
        inputs.len()
    );
    // Every backend normalizes the reference's words, so the timings compare
    // the normalizers alone.
    let segments: Vec<_> = with_backend(REFERENCE, || {
        inputs
            .iter()
            .flat_map(|input| word_segments(&input.text).unwrap())
            .collect()
    });
    let segment_bytes: usize = segments.iter().map(|segment| segment.len()).sum();
    println!(
        "nfkc_casefold input: {} words, {segment_bytes} bytes",
        segments.len()
    );
    for backend in [REFERENCE].into_iter().chain(ALTERNATIVES) {
        with_backend(backend, || {
            let words = best_time(|| {
                for input in &inputs {
                    black_box(words::words(&input.text).unwrap());
                }
            });
            let word_segments_time = best_time(|| {
                for input in &inputs {
                    black_box(word_segments(&input.text).unwrap());
                }
            });
            let sentences = best_time(|| {
                for input in &inputs {
                    black_box(sentence_segments(&input.text).unwrap());
                }
            });
            let casefold = best_time(|| {
                for segment in &segments {
                    black_box(nfkc_casefold(segment).unwrap());
                }
            });
            println!("  {backend:?}");
            println!(
                "    words={words:?}, word_segments={word_segments_time:?}, sentence_segments={sentences:?}"
            );
            println!("    nfkc_casefold={casefold:?}");
        });
    }
    Ok(())
}

fn best_time(mut run: impl FnMut()) -> Duration {
    (0..TIMING_RUNS)
        .map(|_| {
            let start = Instant::now();
            run();
            start.elapsed()
        })
        .min()
        .expect("at least one timing run")
}
