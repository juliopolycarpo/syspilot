//! Gives the executable its version resource and embeds the built-in
//! catalog as deflated `postcard` bytes.

use std::path::Path;
use std::{env, fs};

use syspilot_proto::catalog::Catalog;

/// The catalog files, in the order their categories are shown.
const CATALOG_FILES: &[&str] = &[
    "performance",
    "power",
    "privacy",
    "security",
    "updates",
    "reliability",
    "other",
    "edge",
    "region",
];

/// miniz_oxide's strongest level.
const BEST_COMPRESSION: u8 = 10;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    syspilot_resource::embed("SysPilot service", "syspilot-svc", Some("assets/strings.rc"));
    pack_catalog();
}

/// Parses every catalog file, encodes the resulting [`Catalog`] as
/// `postcard` without its descriptions (decision 100), deflates it into `OUT_DIR/catalog.postcard.deflate`, and
/// stops on any error, naming the file when one is at fault, so an executable
/// never carries a missing or broken catalog (decision 91).
fn pack_catalog() {
    let out = env::var("OUT_DIR").expect("(build): expected cargo to set OUT_DIR");
    let manifest = env::var("CARGO_MANIFEST_DIR").expect("(build): expected CARGO_MANIFEST_DIR");
    let directory = Path::new(&manifest).join("../../catalog/tweaks");
    let mut catalog = Catalog::default();
    for name in CATALOG_FILES {
        let source = directory.join(format!("{name}.toml"));
        println!("cargo:rerun-if-changed={}", source.display());
        let text = fs::read_to_string(&source).unwrap_or_else(|error| {
            panic!("(catalog): expected {} to be readable | received: {error}", source.display())
        });
        // Parsed one file at a time so that an error names its file.
        let file = Catalog::parse(&text).unwrap_or_else(|error| {
            panic!(
                "(catalog): expected {} to be a valid catalog | received: {error}",
                source.display()
            )
        });
        catalog.tweaks.extend(file.tweaks);
    }
    // What merging adds is an ID that two files share.
    catalog.validate().unwrap_or_else(|error| {
        panic!("(catalog): expected IDs unique across catalog/tweaks | received: {error}");
    });
    // Checked with its texts, carried without them: the app and the command
    // line have the descriptions.
    let bytes = postcard::to_stdvec(&catalog.without_texts()).unwrap_or_else(|error| {
        panic!("(catalog): expected postcard encoding to succeed | received: {error}");
    });
    let packed_path = Path::new(&out).join("catalog.postcard.deflate");
    let packed = miniz_oxide::deflate::compress_to_vec(&bytes, BEST_COMPRESSION);
    fs::write(&packed_path, packed).unwrap_or_else(|error| {
        panic!("(catalog): expected {} to be writable | received: {error}", packed_path.display())
    });
}
