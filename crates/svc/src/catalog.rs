//! The tweak catalog compiled into the service.
//!
//! The catalog is embedded rather than read from disk: what the service may
//! change as LocalSystem is then fixed by the binary, and there is no
//! catalog file whose permissions could be gotten wrong.

use syspilot_proto::catalog::{Catalog, CatalogError};

/// The built-in catalog, parsed at build time, serialized as `postcard`, and
/// deflated by `build.rs`.
const PACKED_CATALOG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/catalog.postcard.deflate"));

/// Entries whose ID changed, as (old, new). A profile that enables an old ID
/// is carried over to the new one, and what was applied stays applied.
pub const RENAMED: &[(&str, &str)] = &[
    ("performance.disk-idle-timeout-ac", "power.disk-idle-timeout-ac"),
    ("performance.core-parking-ac", "power.core-parking-ac"),
    ("performance.power-throttling", "power.power-throttling"),
    ("performance.processor-minimum-state-ac", "power.processor-minimum-state-ac"),
    ("reliability.storage-sense-weekly", "reliability.storage-sense-cadence"),
    ("reliability.crash-dump-automatic", "reliability.crash-dump"),
    ("edge.tracking-prevention-strict", "edge.tracking-prevention"),
    ("reliability.update-no-auto-restart", "updates.no-auto-restart"),
    ("reliability.update-active-hours", "updates.active-hours"),
    ("reliability.update-ask-before-download", "updates.ask-before-download"),
    ("reliability.update-exclude-drivers", "updates.exclude-drivers"),
    ("reliability.update-defer-feature", "updates.defer-feature"),
];

/// The retired entry that turned fast startup off. The Power page's fast
/// startup switch replaced it: a profile that enabled it keeps fast startup
/// off through the power settings instead.
pub const RETIRED_FAST_STARTUP_OFF: &str = "reliability.fast-startup";

/// Decodes the embedded catalog. Its entries have no descriptions but their
/// titles (decision 100).
pub fn builtin() -> Result<Catalog, CatalogError> {
    decode(PACKED_CATALOG)
}

/// Inflates and decodes one embedded catalog blob.
fn decode(packed: &[u8]) -> Result<Catalog, CatalogError> {
    let bytes = miniz_oxide::inflate::decompress_to_vec(packed).map_err(|error| {
        CatalogError::Syntax(format!(
            "(embedded catalog): expected valid deflate data | received: {:?}",
            error.status
        ))
    })?;
    postcard::from_bytes(&bytes).map_err(|error| {
        CatalogError::Syntax(format!(
            "(embedded catalog): expected valid postcard data | received: {error}"
        ))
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

    /// A catalog file that is added to the directory but not to
    /// `CATALOG_FILES` in `build.rs` would silently be missing from the
    /// product.
    #[test]
    fn every_catalog_file_is_embedded() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../catalog/tweaks");
        let mut texts = Vec::new();
        for entry in std::fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|extension| extension == "toml") {
                texts.push(std::fs::read_to_string(&path).unwrap());
            }
        }
        let from_disk = Catalog::parse_all(texts).unwrap().without_texts();
        let embedded = builtin().unwrap();
        assert_eq!(
            embedded.tweaks.len(),
            from_disk.tweaks.len(),
            "(embedded catalog): expected every file under catalog/tweaks to be embedded"
        );
        for tweak in &from_disk.tweaks {
            assert_eq!(
                embedded.get(&tweak.id),
                Some(tweak),
                "(embedded catalog): expected tweak {} to match disk",
                tweak.id
            );
        }
    }

    #[test]
    fn decode_round_trips_a_deflated_postcard_catalog() {
        let catalog = builtin().unwrap();
        let raw = postcard::to_stdvec(&catalog).unwrap();
        let packed = miniz_oxide::deflate::compress_to_vec(&raw, 10);
        assert!(packed.len() < raw.len(), "(deflate): expected a shorter form");
        assert_eq!(decode(&packed).unwrap(), catalog, "(decode): expected the original catalog");
    }

    #[test]
    fn decode_names_data_that_is_not_deflate() {
        let error = decode(&[0x01, 0xff, 0x00, 0x00, 0xff, b'a']).unwrap_err();
        let CatalogError::Syntax(message) = error else {
            panic!("(decode): expected a Syntax error | received: {error:?}");
        };
        assert!(
            message.starts_with("(embedded catalog): expected valid deflate data | received: "),
            "(decode): expected the shape | received: {message}"
        );
    }

    #[test]
    fn decode_names_data_that_is_not_postcard() {
        let packed = miniz_oxide::deflate::compress_to_vec(&[0xff, 0xfe, 0x41], 10);
        let CatalogError::Syntax(message) = decode(&packed).unwrap_err() else {
            panic!("(decode): expected a Syntax error");
        };
        assert!(
            message.starts_with("(embedded catalog): expected valid postcard data | received: "),
            "(decode): expected the shape | received: {message}"
        );
    }
}
