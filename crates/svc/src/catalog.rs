//! The tweak catalog compiled into the service.
//!
//! The catalog is embedded rather than read from disk: what the service may
//! change as LocalSystem is then fixed by the binary, and there is no
//! catalog file whose permissions could be gotten wrong.

use syspilot_proto::catalog::{Catalog, CatalogError};

/// The catalog files, deflated by `build.rs`, in the order their categories
/// are shown. The text is 126 KB and the deflated form a fifth of that, which
/// keeps the executable within its size budget (decision 79).
const SOURCES: &[&[u8]] = include!(concat!(env!("OUT_DIR"), "/catalog_sources.rs"));

/// Entries whose ID changed, as (old, new). A profile that enables an old ID
/// is carried over to the new one, and what was applied stays applied.
pub const RENAMED: &[(&str, &str)] = &[
    ("performance.disk-idle-timeout-ac", "power.disk-idle-timeout-ac"),
    ("performance.core-parking-ac", "power.core-parking-ac"),
    ("performance.power-throttling", "power.power-throttling"),
    ("performance.processor-minimum-state-ac", "power.processor-minimum-state-ac"),
];

/// The retired entry that turned fast startup off. The Power page's fast
/// startup switch replaced it: a profile that enabled it keeps fast startup
/// off through the power settings instead.
pub const RETIRED_FAST_STARTUP_OFF: &str = "reliability.fast-startup";

/// Parses the embedded catalog.
pub fn builtin() -> Result<Catalog, CatalogError> {
    // One file is inflated at a time and dropped once parsed, so the peak is
    // the largest file (27 KB) rather than the whole text.
    let mut failure = None;
    let texts = SOURCES.iter().map_while(|packed| match inflate(packed) {
        Ok(text) => Some(text),
        Err(error) => {
            failure = Some(error);
            None
        }
    });
    let catalog = Catalog::parse_all(texts);
    match failure {
        Some(error) => Err(error),
        None => catalog,
    }
}

/// Inflates one embedded catalog file.
fn inflate(packed: &[u8]) -> Result<String, CatalogError> {
    let bytes = miniz_oxide::inflate::decompress_to_vec(packed).map_err(|error| {
        CatalogError::Syntax(format!(
            "(embedded catalog): expected valid deflate data | received: {:?}",
            error.status
        ))
    })?;
    String::from_utf8(bytes).map_err(|error| {
        CatalogError::Syntax(format!("(embedded catalog): expected UTF-8 text | received: {error}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn embedded_catalog_is_valid_and_not_empty() {
        let catalog = builtin().unwrap();
        assert!(catalog.tweaks.len() >= 50, "received: {} tweaks", catalog.tweaks.len());
    }

    #[test]
    fn renamed_and_retired_ids_name_entries_that_are_gone_or_there() {
        let catalog = builtin().unwrap();
        for (old, new) in RENAMED {
            assert_eq!(
                catalog.get(old).map(|tweak| tweak.id.as_str()),
                None,
                "(renamed {old}): expected the old id gone"
            );
            assert_eq!(
                catalog.get(new).map(|tweak| tweak.id.as_str()),
                Some(*new),
                "(renamed {old}): expected {new} in the catalog"
            );
        }
        assert_eq!(
            catalog.get(RETIRED_FAST_STARTUP_OFF).map(|tweak| tweak.id.as_str()),
            None,
            "(retired {RETIRED_FAST_STARTUP_OFF}): expected it gone"
        );
    }

    /// A catalog file that is added to the directory but not to `SOURCES`
    /// would silently be missing from the product.
    #[test]
    fn every_catalog_file_is_embedded() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../catalog/tweaks");
        let mut on_disk = 0;
        for entry in std::fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|extension| extension == "toml") {
                // Compare without line endings, which git may convert.
                let text = std::fs::read_to_string(&path).unwrap().replace("\r\n", "\n");
                let embedded = SOURCES
                    .iter()
                    .any(|packed| inflate(packed).unwrap().replace("\r\n", "\n") == text);
                assert!(embedded, "(SOURCES): expected {} to be embedded", path.display());
                on_disk += 1;
            }
        }
        assert_eq!(on_disk, SOURCES.len(), "SOURCES names a file that is not in the directory");
    }

    #[test]
    fn inflate_gives_back_the_text_that_was_deflated() {
        let text = "[[tweak]]\nid = \"privacy.x\"\n".repeat(40);
        let packed = miniz_oxide::deflate::compress_to_vec(text.as_bytes(), 10);
        assert!(packed.len() < text.len(), "(deflate): expected a shorter form");
        assert_eq!(inflate(&packed).unwrap(), text, "(inflate): expected the original text");
    }

    #[test]
    fn inflate_names_data_that_is_not_deflate() {
        // A stored block that promises more bytes than follow.
        let error = inflate(&[0x01, 0xff, 0x00, 0x00, 0xff, b'a']).unwrap_err();
        let CatalogError::Syntax(message) = error else {
            panic!("(inflate): expected a Syntax error | received: {error:?}");
        };
        assert!(
            message.starts_with("(embedded catalog): expected valid deflate data | received: "),
            "(inflate): expected the shape | received: {message}"
        );
    }

    #[test]
    fn inflate_names_text_that_is_not_utf8() {
        let packed = miniz_oxide::deflate::compress_to_vec(&[0xff, 0xfe, 0x41], 10);
        let CatalogError::Syntax(message) = inflate(&packed).unwrap_err() else {
            panic!("(inflate): expected a Syntax error");
        };
        assert!(
            message.starts_with("(embedded catalog): expected UTF-8 text | received: "),
            "(inflate): expected the shape | received: {message}"
        );
    }
}
