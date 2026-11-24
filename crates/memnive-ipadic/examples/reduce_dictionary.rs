//! Writes the reduced IPADIC in `vendor/` from Lindera's build of IPADIC.
//!
//! memnive reads three fields of a word: its part of speech, whether it is
//! non-independent (非自立, the first subcategory) and its base form. The
//! reduced dictionary keeps the part of speech, keeps the first subcategory
//! only where it is 非自立, keeps the base form only where it differs from
//! the word's own surface, writes every other field as `*` and stores each
//! distinct entry once. Whether a base form is the surface is checked for
//! every word by looking the base form up in the dictionary, so nothing is
//! guessed. The files that segmentation reads (the
//! trie, the word entries and costs, the connection matrix, the character
//! and unknown-word definitions and the metadata) are copied unchanged, so
//! the reduced dictionary segments every text as the original does.
//!
//! To regenerate the vendored files, download the archive named in
//! `vendor/manifest.json` and run:
//!
//! ```text
//! cargo run --release -p memnive-ipadic --example reduce_dictionary -- \
//!     lindera-ipadic-7.0.0.zip crates/memnive-ipadic/vendor
//! ```
//!
//! The output is the same bytes on every run.

use lindera_dictionary::dictionary::Dictionary;
use lindera_dictionary::dictionary::character_definition::CharacterDefinition;
use lindera_dictionary::dictionary::connection_cost_matrix::ConnectionCostMatrix;
use lindera_dictionary::dictionary::metadata::Metadata;
use lindera_dictionary::dictionary::prefix_dictionary::PrefixDictionary;
use lindera_dictionary::dictionary::unknown_dictionary::UnknownDictionary;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::fmt::Write as _;
use std::io::{Cursor, Read, Write as _};
use std::path::Path;
use std::sync::Arc;
use std::{env, fs};

const SOURCE_URL: &str =
    "https://github.com/lindera/lindera/releases/download/v7.0.0/lindera-ipadic-7.0.0.zip";
const SOURCE_SHA256: &str = "92d9fae076aa0872dfceac53e89bbf6ab822f36a5eafc2b34a51cf2b949b8b33";
/// The directory inside both archives; `embedded_dictionary!` reads it.
const DIRECTORY: &str = "lindera-ipadic";
/// The reduced archive, as `build.rs` names it.
const ARCHIVE: &str = "lindera-ipadic-7.0.0-reduced.zip";
/// The files segmentation reads, copied unchanged.
const COPIED: [&str; 7] = [
    "char_def.bin",
    "dict.trie",
    "dict.vals",
    "dict.valsidx",
    "matrix.mtx",
    "metadata.json",
    "unk.bin",
];
const PART_OF_SPEECH: usize = 0;
const SUBCATEGORY: usize = 1;
const BASE_FORM: usize = 6;
/// The only first subcategory memnive reads.
const NON_INDEPENDENT: &str = "非自立";
/// The detail fields of an IPADIC entry, after the four common columns.
const DETAIL_FIELDS: usize = 9;

fn main() -> Result<(), Box<dyn Error>> {
    let args = env::args().collect::<Vec<_>>();
    let [_, source, vendor] = args.as_slice() else {
        return Err(
            "usage: reduce_dictionary <lindera-ipadic-7.0.0.zip> <vendor directory>".into(),
        );
    };
    let source = fs::read(source)?;
    if sha256(&source) != SOURCE_SHA256 {
        return Err(format!("the source archive is not {SOURCE_URL}").into());
    }
    let mut archive = zip::ZipArchive::new(Cursor::new(source))?;
    let mut read = |name: &str| -> Result<Vec<u8>, Box<dyn Error>> {
        let mut data = Vec::new();
        archive
            .by_name(&format!("{DIRECTORY}/{name}"))?
            .read_to_end(&mut data)?;
        Ok(data)
    };
    let mut contents = BTreeMap::new();
    for name in COPIED {
        contents.insert(name, read(name)?);
    }
    let notice = read("NOTICE.txt")?;
    let original = dictionary(&contents, read("dict.wordsidx")?, read("dict.words")?)?;

    let reduced = reduce(&original);
    let check = dictionary(&contents, reduced.index.clone(), reduced.words.clone())?;
    for (word_id, expected) in reduced.expected.iter().enumerate() {
        let fields = check.word_details(word_id);
        assert_eq!(
            fields,
            expected.split('\0').collect::<Vec<_>>(),
            "word {word_id}"
        );
    }
    contents.insert("dict.words", reduced.words);
    contents.insert("dict.wordsidx", reduced.index);

    let vendor = Path::new(vendor);
    let packed = pack(&contents)?;
    fs::write(vendor.join(ARCHIVE), &packed)?;
    fs::write(vendor.join("NOTICE.txt"), &notice)?;
    let entry = |data: &[u8]| serde_json::json!({ "sha256": sha256(data), "bytes": data.len() });
    let manifest = serde_json::json!({
        "lindera": "7.0.0",
        "sourceUrl": SOURCE_URL,
        "sourceSha256": SOURCE_SHA256,
        "reduction": "examples/reduce_dictionary.rs: part of speech, the first subcategory where it is 非自立, and base forms that differ from the surface; every other detail field is *",
        "files": {
            ARCHIVE: entry(&packed),
            "NOTICE.txt": entry(&notice),
        },
        "contents": contents
            .iter()
            .map(|(name, data)| ((*name).to_owned(), entry(data)))
            .collect::<serde_json::Map<_, _>>(),
    });
    fs::write(
        vendor.join("manifest.json"),
        serde_json::to_string_pretty(&manifest)? + "\n",
    )?;
    println!(
        "{} words: {} base forms kept, {} equal to the surface; {} distinct entries; \
         {ARCHIVE} is {} bytes",
        reduced.expected.len(),
        reduced.kept,
        reduced.dropped,
        reduced.distinct,
        packed.len()
    );
    Ok(())
}

/// A dictionary from the copied files and a pair of detail files.
fn dictionary(
    contents: &BTreeMap<&str, Vec<u8>>,
    words_index: Vec<u8>,
    words: Vec<u8>,
) -> Result<Dictionary, Box<dyn Error>> {
    let file = |name: &str| contents[name].clone();
    Ok(Dictionary {
        prefix_dictionary: Arc::new(PrefixDictionary::load(
            file("dict.trie"),
            file("dict.valsidx"),
            file("dict.vals"),
            words_index,
            words,
        )?),
        connection_cost_matrix: Arc::new(ConnectionCostMatrix::load(file("matrix.mtx"))?),
        character_definition: Arc::new(CharacterDefinition::load(&contents["char_def.bin"])?),
        unknown_dictionary: Arc::new(UnknownDictionary::load(&contents["unk.bin"])?),
        metadata: Arc::new(Metadata::load(&contents["metadata.json"])?),
    })
}

struct Reduced {
    words: Vec<u8>,
    index: Vec<u8>,
    /// The NUL-joined fields each word must read back as.
    expected: Vec<String>,
    kept: usize,
    dropped: usize,
    distinct: usize,
}

/// The detail files with only the fields memnive reads, each entry once.
///
/// An entry is a little-endian `u32` length and the NUL-joined fields;
/// the index holds one little-endian `u32` offset per word id.
fn reduce(dictionary: &Dictionary) -> Reduced {
    let count = dictionary.prefix_dictionary.word_count();
    let mut offsets: HashMap<String, u32> = HashMap::new();
    let mut reduced = Reduced {
        words: Vec::new(),
        index: Vec::with_capacity(count * 4),
        expected: Vec::with_capacity(count),
        kept: 0,
        dropped: 0,
        distinct: 0,
    };
    for word_id in 0..count {
        let details = dictionary.word_details(word_id);
        assert_eq!(details.len(), DETAIL_FIELDS, "word {word_id}");
        let mut base = details[BASE_FORM];
        if base != "*" {
            // The base form is the surface when looking it up finds this word.
            let surface = dictionary
                .prefix_dictionary
                .find_surface(base)
                .iter()
                .any(|entry| entry.word_id().id() as usize == word_id);
            if surface {
                base = "*";
                reduced.dropped += 1;
            } else {
                reduced.kept += 1;
            }
        }
        let mut fields = ["*"; DETAIL_FIELDS];
        fields[PART_OF_SPEECH] = details[PART_OF_SPEECH];
        if details[SUBCATEGORY] == NON_INDEPENDENT {
            fields[SUBCATEGORY] = NON_INDEPENDENT;
        }
        fields[BASE_FORM] = base;
        let joined = fields.join("\0");
        let offset = if let Some(offset) = offsets.get(&joined) {
            *offset
        } else {
            let offset = u32::try_from(reduced.words.len()).expect("dict.words fits in u32");
            let length = u32::try_from(joined.len()).expect("an entry fits in u32");
            reduced.words.extend(length.to_le_bytes());
            reduced.words.extend(joined.as_bytes());
            offsets.insert(joined.clone(), offset);
            offset
        };
        reduced.index.extend(offset.to_le_bytes());
        reduced.expected.push(joined);
    }
    reduced.distinct = offsets.len();
    reduced
}

/// A zip of the files, in name order, with fixed times and permissions so
/// that the same files always give the same bytes.
fn pack(contents: &BTreeMap<&str, Vec<u8>>) -> Result<Vec<u8>, Box<dyn Error>> {
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .compression_level(Some(9))
        .last_modified_time(zip::DateTime::DEFAULT)
        .unix_permissions(0o644);
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in contents {
        writer.start_file(format!("{DIRECTORY}/{name}"), options)?;
        writer.write_all(data)?;
    }
    Ok(writer.finish()?.into_inner())
}

fn sha256(data: &[u8]) -> String {
    let mut hash = String::new();
    for byte in Sha256::digest(data) {
        write!(hash, "{byte:02x}").expect("writing into a String cannot fail");
    }
    hash
}
