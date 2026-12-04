//! Gives the executable its version resource and compresses the built-in
//! catalog into it (decision 79).

use std::fmt::Write as _;
use std::path::Path;
use std::{env, fs};

/// The catalog files, in the order their categories are shown.
const CATALOG_FILES: &[&str] =
    &["performance", "power", "privacy", "security", "reliability", "other", "edge", "region"];

/// miniz_oxide's strongest level.
const BEST_COMPRESSION: u8 = 10;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    syspilot_resource::embed("SysPilot service", "syspilot-svc", Some("assets/strings.rc"));
    compress_catalog();
}

/// Writes each catalog file, deflated, and `catalog_sources.rs`, which lists
/// them for `src/catalog.rs` to include. A build that can't read or write a
/// file stops with the path, so an executable never carries a missing catalog.
fn compress_catalog() {
    let out = env::var("OUT_DIR").expect("(build): expected cargo to set OUT_DIR");
    let manifest = env::var("CARGO_MANIFEST_DIR").expect("(build): expected CARGO_MANIFEST_DIR");
    let directory = Path::new(&manifest).join("../../catalog/tweaks");
    let mut listing = String::from("&[\n");
    for name in CATALOG_FILES {
        let source = directory.join(format!("{name}.toml"));
        println!("cargo:rerun-if-changed={}", source.display());
        let text = fs::read(&source).unwrap_or_else(|error| {
            panic!("(catalog): expected {} to be readable | received: {error}", source.display())
        });
        let packed = Path::new(&out).join(format!("{name}.toml.deflate"));
        fs::write(&packed, miniz_oxide::deflate::compress_to_vec(&text, BEST_COMPRESSION))
            .unwrap_or_else(|error| {
                panic!(
                    "(catalog): expected {} to be writable | received: {error}",
                    packed.display()
                )
            });
        // `include_bytes!` takes a literal path, so the generated file spells
        // it out; the path's backslashes are escaped by `{:?}`.
        let _ = writeln!(listing, "    include_bytes!({:?}),", packed.display().to_string());
    }
    listing.push_str("]\n");
    let generated = Path::new(&out).join("catalog_sources.rs");
    fs::write(&generated, listing).unwrap_or_else(|error| {
        panic!("(catalog): expected {} to be writable | received: {error}", generated.display())
    });
}
