//! Gives the executable its version resource and embeds the built-in
//! catalog as deflated `postcard` bytes.

use std::path::Path;
use std::{env, fs};

use syspilot_proto::catalog::Catalog;

/// The catalog files, in the order their categories are shown.
const CATALOG_FILES: &[&str] =
    &["performance", "power", "privacy", "security", "reliability", "other", "edge", "region"];

/// miniz_oxide's strongest level.
const BEST_COMPRESSION: u8 = 10;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    syspilot_resource::embed("SysPilot service", "syspilot-svc", Some("assets/strings.rc"));
    pack_catalog();
}

/// Parses every catalog file, encodes the resulting [`Catalog`] as
/// `postcard`, deflates it into `OUT_DIR/catalog.postcard.deflate`, and
/// stops with the path on any error so an executable never carries a missing
/// or broken catalog.
fn pack_catalog() {
    let out = env::var("OUT_DIR").expect("(build): expected cargo to set OUT_DIR");
    let manifest = env::var("CARGO_MANIFEST_DIR").expect("(build): expected CARGO_MANIFEST_DIR");
    let directory = Path::new(&manifest).join("../../catalog/tweaks");
    let mut texts = Vec::with_capacity(CATALOG_FILES.len());
    for name in CATALOG_FILES {
        let source = directory.join(format!("{name}.toml"));
        println!("cargo:rerun-if-changed={}", source.display());
        let text = fs::read_to_string(&source).unwrap_or_else(|error| {
            panic!("(catalog): expected {} to be readable | received: {error}", source.display())
        });
        texts.push(text);
    }
    let catalog = Catalog::parse_all(texts).unwrap_or_else(|error| {
        panic!("(catalog): expected valid built-in catalog | received: {error}");
    });
    let bytes = postcard::to_stdvec(&catalog).unwrap_or_else(|error| {
        panic!("(catalog): expected postcard encoding to succeed | received: {error}");
    });
    let packed_path = Path::new(&out).join("catalog.postcard.deflate");
    let packed = miniz_oxide::deflate::compress_to_vec(&bytes, BEST_COMPRESSION);
    fs::write(&packed_path, packed).unwrap_or_else(|error| {
        panic!("(catalog): expected {} to be writable | received: {error}", packed_path.display())
    });
}
