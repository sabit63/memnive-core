use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::{env, fmt::Write, fs, io::Read, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=vendor");
    println!("cargo:rerun-if-changed=shim.cpp");
    if env::var("CARGO_CFG_TARGET_ENDIAN").as_deref() != Ok("little") {
        panic!("the pinned ICU data supports the migration plan's little-endian targets only");
    }
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read("vendor/manifest.json").expect("ICU manifest"))
            .expect("ICU manifest JSON");
    for (name, metadata) in manifest["files"].as_object().expect("ICU files") {
        let data = fs::read(PathBuf::from("vendor").join(name)).expect("vendored ICU file");
        let mut hash = String::new();
        for byte in Sha256::digest(&data) {
            write!(hash, "{byte:02x}").expect("writing into a String cannot fail");
        }
        assert_eq!(
            hash,
            metadata["sha256"].as_str().unwrap(),
            "vendored ICU checksum: {name}"
        );
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    tar::Archive::new(GzDecoder::new(
        fs::File::open("vendor/icu-common-78.3.tar.gz").unwrap(),
    ))
    .unpack(&out)
    .expect("unpack pinned ICU sources");
    let mut data = Vec::new();
    GzDecoder::new(fs::File::open("vendor/icudt78l.dat.gz").unwrap())
        .read_to_end(&mut data)
        .expect("unpack ICU data");
    fs::write(out.join("icudt78l.dat"), &data).unwrap();
    fs::write(out.join("data.rs"),format!("#[repr(align(16))]\nstruct Aligned([u8; {}]);\nstatic DATA: Aligned = Aligned(*include_bytes!(concat!(env!(\"OUT_DIR\"), \"/icudt78l.dat\")));\n",data.len())).unwrap();
    let common = out.join("source/common");
    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++17")
        .warnings(false)
        .include(&common)
        .include(out.join("source/stubdata"))
        .define("U_COMMON_IMPLEMENTATION", None)
        .define("U_STATIC_IMPLEMENTATION", None)
        .define("U_HAVE_LIB_SUFFIX", "1")
        .define("U_LIB_SUFFIX_C_NAME", "_memnive")
        .define("UCONFIG_NO_FILE_IO", "1")
        .define("U_ENABLE_DYLOAD", "0")
        .define("UCONFIG_NO_LEGACY_CONVERSION", "1")
        .define("UCONFIG_NO_FORMATTING", "1")
        .define("UCONFIG_NO_COLLATION", "1")
        .define("UCONFIG_NO_TRANSLITERATION", "1")
        .define("UCONFIG_NO_REGULAR_EXPRESSIONS", "1")
        .define("UCONFIG_NO_IDNA", "1");
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // ICU contains UTF-8 character literals without a BOM. MSVC otherwise
        // decodes them using the runner's code page (C2015 on Windows CI).
        build.flag("/utf-8");
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // ICU common's Windows timezone helper calls the registry APIs.
        println!("cargo:rustc-link-lib=advapi32");
    }
    for name in fs::read_to_string(common.join("sources.txt"))
        .unwrap()
        .split_whitespace()
    {
        build.file(common.join(name));
    }
    build
        .file(out.join("source/stubdata/stubdata.cpp"))
        .file("shim.cpp")
        .compile("memnive_icu");
}
