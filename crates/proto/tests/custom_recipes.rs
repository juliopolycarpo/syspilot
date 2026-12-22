//! Checks that every recipe in `docs/custom-recipes.md` is a custom action
//! the service accepts, so a reader who pastes one into a profile gets no
//! validation error.

use std::fs;
use std::path::{Path, PathBuf};

use syspilot_proto::profile::Profile;

fn recipes_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("docs")
        .join("custom-recipes.md")
}

/// The body of every fenced ```toml block in `markdown`, in order.
fn toml_blocks(markdown: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut current: Option<String> = None;
    for line in markdown.lines() {
        match (&mut current, line.trim_end()) {
            (None, "```toml") => current = Some(String::new()),
            (Some(_), "```") => blocks.extend(current.take()),
            (Some(block), _) => {
                block.push_str(line);
                block.push('\n');
            }
            (None, _) => {}
        }
    }
    blocks
}

#[test]
fn every_recipe_is_a_valid_custom_action() {
    let path = recipes_path();
    let markdown = fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("(recipes {}): expected a readable file | received: {error}", path.display())
    });
    let blocks = toml_blocks(&markdown);
    assert!(!blocks.is_empty(), "(recipes): expected ```toml blocks | received: none");
    for (index, block) in blocks.iter().enumerate() {
        // A recipe is the [[custom]] table a reader adds to an exported profile.
        let profile =
            Profile::parse_written(&format!("schema = 1\n{block}")).unwrap_or_else(|error| {
                panic!(
                    "(recipe {index}): expected a valid custom action | received: {error}\n{block}"
                )
            });
        assert_eq!(
            profile.custom.len(),
            1,
            "(recipe {index}): expected exactly one [[custom]] table | received: {}",
            profile.custom.len()
        );
    }
}

#[test]
fn toml_blocks_skips_other_fences_and_keeps_toml_bodies() {
    let markdown = "text\n```console\n> run\n```\n```toml\na = 1\n```\n```toml\nb = 2\n```\n";
    assert_eq!(toml_blocks(markdown), vec!["a = 1\n".to_owned(), "b = 2\n".to_owned()]);
}
