//! Verifies the vendored dictionary and unpacks it for embedding.

use sha2::{Digest, Sha256};
use std::{env, fmt::Write, fs, path::PathBuf};

/// Lindera's 7.0.0 build of IPADIC, reduced by `examples/reduce_dictionary.rs`.
const ARCHIVE: &str = "lindera-ipadic-7.0.0-reduced.zip";

fn main() {
    println!("cargo:rerun-if-changed=vendor");
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read("vendor/manifest.json").expect("IPADIC manifest"))
            .expect("IPADIC manifest JSON");
    let files = manifest["files"].as_object().expect("IPADIC files");
    assert!(
        files.contains_key(ARCHIVE),
        "missing checksum for {ARCHIVE}"
    );
    let contents = manifest["contents"].as_object().expect("IPADIC contents");
    assert!(!contents.is_empty(), "missing unpacked IPADIC checksums");
    for (name, metadata) in files {
        let data = fs::read(PathBuf::from("vendor").join(name)).expect("vendored IPADIC file");
        assert_eq!(
            sha256(&data),
            metadata["sha256"].as_str().unwrap(),
            "vendored IPADIC checksum: {name}"
        );
    }
    let out = env::var("OUT_DIR").expect("OUT_DIR must be present and valid UTF-8");
    zip::ZipArchive::new(fs::File::open(PathBuf::from("vendor").join(ARCHIVE)).unwrap())
        .expect("open the pinned IPADIC archive")
        .extract(&out)
        .expect("unpack the pinned IPADIC archive");
    for (name, metadata) in contents {
        let data = fs::read(std::path::Path::new(&out).join("lindera-ipadic").join(name))
            .expect("unpacked IPADIC file");
        assert_eq!(
            sha256(&data),
            metadata["sha256"].as_str().unwrap(),
            "unpacked IPADIC checksum: {name}"
        );
    }
    // `lindera_dictionary::embedded_dictionary!` reads the files from here.
    println!("cargo:rustc-env=LINDERA_WORK_DIR={out}");
}

fn sha256(data: &[u8]) -> String {
    let mut hash = String::new();
    for byte in Sha256::digest(data) {
        write!(hash, "{byte:02x}").expect("writing into a String cannot fail");
    }
    hash
}
