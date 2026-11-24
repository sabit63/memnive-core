use sha2::{Digest, Sha256};
use std::{env, fmt::Write, fs, path::PathBuf};

/// The Lindera 7.0.0 build of IPADIC, as Lindera publishes it.
const ARCHIVE: &str = "lindera-ipadic-7.0.0.zip";

fn main() {
    println!("cargo:rerun-if-changed=vendor");
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read("vendor/manifest.json").expect("IPADIC manifest"))
            .expect("IPADIC manifest JSON");
    for (name, metadata) in manifest["files"].as_object().expect("IPADIC files") {
        let data = fs::read(PathBuf::from("vendor").join(name)).expect("vendored IPADIC file");
        let mut hash = String::new();
        for byte in Sha256::digest(&data) {
            write!(hash, "{byte:02x}").expect("writing into a String cannot fail");
        }
        assert_eq!(
            hash,
            metadata["sha256"].as_str().unwrap(),
            "vendored IPADIC checksum: {name}"
        );
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    zip::ZipArchive::new(fs::File::open(PathBuf::from("vendor").join(ARCHIVE)).unwrap())
        .expect("open the pinned IPADIC archive")
        .extract(&out)
        .expect("unpack the pinned IPADIC archive");
    // `lindera_dictionary::embedded_dictionary!` reads the files from here.
    println!("cargo:rustc-env=LINDERA_WORK_DIR={}", out.display());
}
