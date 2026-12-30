//! Checks on `.github/workflows` that nothing else would notice failing:
//!
//! - Only the job that runs `gh release` can write to the repository. A job's
//!   token is read by every step and action it runs, so a compromised build
//!   script could use a write permission the job only needs for its last step
//!   (#390).
//! - Every action is pinned to a full commit, and to one commit in all the
//!   workflows. A tag or branch can be moved by whoever owns the action.
//! - `pr-title.yml` accepts the commit types `cliff.toml` groups, no more and
//!   no fewer. A type on one side only either rejects a title git-cliff would
//!   accept or lets in one that fails the next release.
//!
//! The workflows' structure is read by indentation, with no YAML parser.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// A line that is neither blank nor a comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Line<'a> {
    indent: usize,
    text: &'a str,
}

/// The lines of a workflow without comments: a `#` starts one at the start of
/// a line or after a space.
fn lines(text: &str) -> Vec<Line<'_>> {
    text.lines()
        .filter_map(|raw| {
            let comment = raw.char_indices().find(|(at, unit)| {
                *unit == '#' && raw[..*at].chars().next_back().is_none_or(char::is_whitespace)
            });
            let line = comment.map_or(raw, |(at, _)| &raw[..at]);
            let text = line.trim();
            (!text.is_empty()).then(|| Line { indent: line.len() - line.trim_start().len(), text })
        })
        .collect()
}

/// `text` as YAML reads it for our purposes: `"write"` is `write`.
fn unquoted(text: &str) -> String {
    text.replace(['\'', '"'], "")
}

/// What the `permissions` key at `lines[index]` grants: its inline value as
/// it is written (`write-all`, `{ contents: write }`), or the `scope: value`
/// lines below it.
fn grants(lines: &[Line], index: usize) -> Vec<String> {
    let inline = lines[index].text.trim_start_matches("permissions:").trim();
    if !inline.is_empty() {
        return vec![unquoted(inline)];
    }
    lines[index + 1..]
        .iter()
        .take_while(|line| line.indent > lines[index].indent)
        .map(|line| unquoted(line.text))
        .collect()
}

/// Whether a grant is a write: `write-all` and `contents: write` are,
/// `read-all`, `{}` and `contents: read` are not.
fn is_write(grant: &str) -> bool {
    grant
        .split(|unit: char| unit.is_whitespace() || ":,{}".contains(unit))
        .any(|word| word.eq_ignore_ascii_case("write") || word.eq_ignore_ascii_case("write-all"))
}

fn is_contents_write(grant: &str) -> bool {
    grant
        .split_once(':')
        .is_some_and(|(scope, value)| scope.trim() == "contents" && value.trim() == "write")
}

/// Whether a line runs `gh release`.
fn runs_release(text: &str) -> bool {
    let outside_a_word = |unit: char| !unit.is_alphanumeric() && unit != '_';
    let words: Vec<&str> = text.split_whitespace().collect();
    words.windows(2).any(|pair| {
        pair[0].rsplit(outside_a_word).next() == Some("gh")
            && pair[1].split(outside_a_word).next() == Some("release")
    })
}

/// Every failure of one workflow's permissions. `name` names it.
fn permission_failures(name: &str, text: &str) -> Vec<String> {
    let lines = lines(text);
    let mut failures = Vec::new();
    let top_level =
        |key: &str| lines.iter().position(|line| line.indent == 0 && line.text.starts_with(key));
    match top_level("permissions:") {
        None => failures.push(format!(
            "({name} permissions): expected a top-level permissions key | received: none, so each job gets the repository's default token"
        )),
        Some(index) => failures.extend(
            grants(&lines, index).iter().filter(|grant| is_write(grant)).map(|grant| {
                format!("({name} permissions): expected no write at the top level | received: {grant}")
            }),
        ),
    }
    let Some(jobs) = top_level("jobs:") else { return failures };
    let jobs: &[Line] = &lines[jobs + 1..];
    let end = jobs.iter().position(|line| line.indent == 0).unwrap_or(jobs.len());
    let jobs = &jobs[..end];
    let Some(first) = jobs.first() else { return failures };

    // The jobs are the keys one level below `jobs:`; a job's body runs to the
    // next key at that level.
    let mut releasers = Vec::new();
    let is_job = |line: &Line| line.indent == first.indent;
    let starts = (0..jobs.len()).filter(|index| is_job(&jobs[*index]));
    for start in starts {
        let job = jobs[start].text.trim_end_matches(':');
        let body = &jobs[start + 1..];
        let body = &body[..body.iter().position(is_job).unwrap_or(body.len())];
        let Some(own) = body.first() else { continue };
        // The job's own keys sit at its first line's indent.
        let granted: Vec<String> = (0..body.len())
            .filter(|index| {
                body[*index].indent == own.indent && body[*index].text.starts_with("permissions:")
            })
            .flat_map(|index| grants(body, index))
            .collect();
        let writes: Vec<&String> = granted.iter().filter(|grant| is_write(grant)).collect();
        if !body.iter().any(|line| runs_release(line.text)) {
            failures.extend(writes.iter().map(|grant| {
                format!("({name} {job} permissions): expected a read-only job, as it doesn't run gh release | received: {grant}")
            }));
            continue;
        }
        releasers.push(job);
        if !writes.iter().any(|grant| is_contents_write(grant)) {
            let received: Vec<&str> = writes.iter().map(|grant| grant.as_str()).collect();
            let received =
                if received.is_empty() { "none".to_owned() } else { received.join("; ") };
            failures.push(format!(
                "({name} {job} permissions): expected contents: write on the job that runs gh release | received: {received}"
            ));
        }
        failures.extend(writes.iter().filter(|grant| !is_contents_write(grant)).map(|grant| {
            format!("({name} {job} permissions): expected only contents: write | received: {grant}")
        }));
    }
    if releasers.len() > 1 {
        failures.push(format!(
            "({name} jobs): expected one job to run gh release | received: {}",
            releasers.join(", ")
        ));
    }
    failures
}

/// The action of every `uses:` in a workflow, but for the local ones
/// (`./...`), which are part of the checkout.
fn used_actions(text: &str) -> Vec<String> {
    lines(text)
        .into_iter()
        .filter_map(|line| {
            let key = line.text.strip_prefix('-').map_or(line.text, str::trim_start);
            Some(unquoted(key.strip_prefix("uses:")?.trim()))
        })
        .filter(|action| !action.starts_with("./"))
        .collect()
}

/// Every action of one workflow that is not pinned to a commit.
fn unpinned_failures(name: &str, text: &str) -> Vec<String> {
    let is_commit = |pin: &str| {
        pin.len() == 40 && pin.bytes().all(|unit| matches!(unit, b'0'..=b'9' | b'a'..=b'f'))
    };
    used_actions(text)
        .into_iter()
        .filter(|action| !action.split_once('@').is_some_and(|(_, pin)| is_commit(pin)))
        .map(|action| {
            format!("({name} uses): expected owner/repo@<40-hex commit> | received: {action}")
        })
        .collect()
}

/// Every action the `workflows` (name to text) pin to more than one commit.
/// One in a folder of a repository, as in `actions/cache/restore`, counts as
/// that repository's.
fn several_pins_failures(workflows: &BTreeMap<String, String>) -> Vec<String> {
    let mut pins: BTreeMap<String, Vec<(String, &str)>> = BTreeMap::new();
    for (name, text) in workflows {
        for action in used_actions(text) {
            let Some((path, pin)) = action.split_once('@') else { continue };
            let repository = path.split('/').take(2).collect::<Vec<_>>().join("/");
            let known = pins.entry(repository).or_default();
            if !known.iter().any(|(other, _)| other == pin) {
                known.push((pin.to_owned(), name));
            }
        }
    }
    if pins.is_empty() {
        return vec![
            "(action pins): expected uses: owner/name@commit lines in the workflows | received: none"
                .to_owned(),
        ];
    }
    pins.into_iter()
        .filter(|(_, pins)| pins.len() > 1)
        .map(|(action, pins)| {
            let received: Vec<String> =
                pins.iter().map(|(pin, name)| format!("{pin} in {name}")).collect();
            format!(
                "(action pins): expected one commit for {action} | received: {}",
                received.join(", ")
            )
        })
        .collect()
}

/// The commit types of the `pattern='^(a|b)...'` line in pr-title.yml.
fn title_types(workflow: &str) -> Option<BTreeSet<&str>> {
    let line = workflow.lines().find_map(|line| line.trim_start().strip_prefix("pattern='^("))?;
    Some(line.split_once(')')?.0.split('|').collect())
}

/// The types cliff.toml puts in a changelog group, as in
/// `{ message = "^(build|ci)", group = "..." }`. A parser with `skip` or with
/// the catch-all `.*` is not a type.
fn grouped_types(cliff: &str) -> Result<BTreeSet<String>, String> {
    let table: toml::Table =
        cliff.parse().map_err(|error| format!("(cliff.toml): cannot read it: {error}"))?;
    let parsers = table.get("git").and_then(|git| git.get("commit_parsers"));
    Ok(parsers
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter(|parser| parser.get("group").is_some())
        .filter_map(|parser| parser.get("message")?.as_str()?.strip_prefix('^'))
        .flat_map(|types| types.trim_matches(['(', ')']).split('|'))
        .map(str::to_owned)
        .collect())
}

/// Every difference between the types of pr-title.yml and cliff.toml.
fn title_type_failures(workflow: &str, cliff: &str) -> Vec<String> {
    let grouped = match grouped_types(cliff) {
        Ok(grouped) => grouped,
        Err(error) => return vec![error],
    };
    let Some(title) = title_types(workflow) else {
        return vec![
            "(PR title types): expected a pattern='^(type|type)...' line in pr-title.yml | received: none"
                .to_owned(),
        ];
    };
    if grouped.is_empty() {
        return vec![
            "(PR title types): expected commit parsers with a group in cliff.toml | received: none"
                .to_owned(),
        ];
    }
    let mut failures = Vec::new();
    let refused: Vec<&str> =
        grouped.iter().map(String::as_str).filter(|kind| !title.contains(kind)).collect();
    if !refused.is_empty() {
        failures.push(format!(
            "(PR title types): expected pr-title.yml to accept every type cliff.toml groups | received: not accepted: {}",
            refused.join(", ")
        ));
    }
    let ungrouped: Vec<&str> =
        title.iter().copied().filter(|kind| !grouped.contains(*kind)).collect();
    if !ungrouped.is_empty() {
        failures.push(format!(
            "(PR title types): expected every type of pr-title.yml to be grouped in cliff.toml | received: not grouped: {}",
            ungrouped.join(", ")
        ));
    }
    failures
}

fn read(path: &Path) -> Result<String, String> {
    fs::read_to_string(path)
        .map_err(|error| format!("(workflows): cannot read {}: {error}", path.display()))
}

/// The workflow files of a folder: GitHub reads both .yml and .yaml.
fn workflow_files(folder: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = fs::read_dir(folder)
        .map_err(|error| format!("(workflows): cannot list {}: {error}", folder.display()))?;
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|kind| kind == "yml" || kind == "yaml"))
        .collect();
    files.sort();
    Ok(files)
}

/// Every failure of the workflow `only`, for trying a file from another
/// revision, or of the repository's workflows and what they mirror.
fn failures(repository: &Path, only: Option<&Path>) -> Result<Vec<String>, String> {
    let folder = repository.join(".github").join("workflows");
    let files = match only {
        Some(file) => vec![file.to_path_buf()],
        None => workflow_files(&folder)?,
    };
    let mut workflows = BTreeMap::new();
    for file in files {
        let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
        workflows.insert(name, read(&file)?);
    }
    let mut failures: Vec<String> = workflows
        .iter()
        .flat_map(|(name, text)| {
            permission_failures(name, text).into_iter().chain(unpinned_failures(name, text))
        })
        .collect();
    if only.is_none() {
        failures.extend(several_pins_failures(&workflows));
        failures.extend(title_type_failures(
            &read(&folder.join("pr-title.yml"))?,
            &read(&repository.join("cliff.toml"))?,
        ));
    }
    Ok(failures)
}

/// Checks the repository's workflows, or `only` one.
pub fn check(repository: &Path, only: Option<&Path>) -> Result<(), String> {
    let failures = failures(repository, only)?;
    if failures.is_empty() {
        println!("workflows: all checks passed");
        Ok(())
    } else {
        Err(failures.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository_root;
    use crate::scratch::ScratchDir;

    #[test]
    fn the_repository_passes() {
        assert_eq!(failures(&repository_root(), None), Ok(Vec::new()));
    }

    const GOOD: &str = "\
name: Release
permissions:
  contents: read   # comment
jobs:
  package:
    runs-on: windows-latest
    steps:
      - run: cargo build
  publish:
    needs: package
    permissions:
      contents: write
    steps:
      - run: gh release create v1
";
    const READ_ONLY_JOB: &str = "(bad package permissions): expected a read-only job, as it doesn't run gh release | received: ";
    const NO_TOP_WRITE: &str = "(bad permissions): expected no write at the top level | received: ";

    /// [`GOOD`] with `from` replaced, which must be in it.
    fn changed(from: &str, to: &str) -> String {
        assert!(GOOD.contains(from), "{from:?} is not in the workflow");
        GOOD.replace(from, to)
    }

    fn with_job_permissions(permissions: &str) -> String {
        changed("  package:\n", &format!("  package:\n    permissions:{permissions}\n"))
    }

    #[test]
    fn a_workflow_with_one_writing_release_job_passes() {
        assert_eq!(permission_failures("good", GOOD), Vec::<String>::new());
        let empty_top =
            changed("permissions:\n  contents: read   # comment\n", "permissions: {}\n");
        assert_eq!(permission_failures("good", &empty_top), Vec::<String>::new());
    }

    #[test]
    fn a_write_outside_the_release_job_is_found() {
        let double_indent = |text: &str| -> String {
            text.lines()
                .map(|line| {
                    let indent = line.len() - line.trim_start().len();
                    format!("{}{line}\n", " ".repeat(indent))
                })
                .collect()
        };
        let block = with_job_permissions("\n      packages: write");
        for (case, text, expected) in [
            (
                "at the top",
                changed("contents: read", "contents: write"),
                format!("{NO_TOP_WRITE}contents: write"),
            ),
            (
                "write-all at the top",
                changed("\n  contents: read   # comment", " write-all"),
                format!("{NO_TOP_WRITE}write-all"),
            ),
            (
                "no top level",
                changed("permissions:\n  contents: read   # comment\n", ""),
                "(bad permissions): expected a top-level permissions key | received: none, so each job gets the repository's default token".to_owned(),
            ),
            ("a build job", block.clone(), format!("{READ_ONLY_JOB}packages: write")),
            ("four spaces a level", double_indent(&block), format!("{READ_ONLY_JOB}packages: write")),
            (
                "inline",
                with_job_permissions(" { contents: write }"),
                format!("{READ_ONLY_JOB}{{ contents: write }}"),
            ),
            (
                "quoted",
                with_job_permissions("\n      packages: \"write\""),
                format!("{READ_ONLY_JOB}packages: write"),
            ),
            (
                "quoted inline",
                with_job_permissions(" { contents: 'write' }"),
                format!("{READ_ONLY_JOB}{{ contents: write }}"),
            ),
            (
                "gh release only in a comment",
                changed("gh release create v1", "echo ok # gh release later"),
                "(bad publish permissions): expected a read-only job, as it doesn't run gh release | received: contents: write".to_owned(),
            ),
            (
                "another write on the release job",
                changed("      contents: write\n", "      contents: write\n      id-token: write\n"),
                "(bad publish permissions): expected only contents: write | received: id-token: write".to_owned(),
            ),
        ] {
            assert_eq!(permission_failures("bad", &text), [expected], "{case}");
        }
    }

    #[test]
    fn one_job_releases_and_it_can_write() {
        let no_write = "expected contents: write on the job that runs gh release | received: none";
        let read_only = changed("contents: write", "contents: read");
        assert_eq!(
            permission_failures("bad", &read_only),
            [format!("(bad publish permissions): {no_write}")]
        );
        let two = changed("run: cargo build", "run: gh release view v1");
        assert_eq!(
            permission_failures("bad", &two),
            [
                format!("(bad package permissions): {no_write}"),
                "(bad jobs): expected one job to run gh release | received: package, publish"
                    .to_owned()
            ]
        );
        let one_job = "permissions:\n  contents: write\njobs:\n  package:\n    steps:\n      - run: cargo build\n      - run: gh release create v1\n";
        assert_eq!(
            permission_failures("bad", one_job),
            [
                format!("{NO_TOP_WRITE}contents: write"),
                format!("(bad package permissions): {no_write}")
            ]
        );
    }

    #[test]
    fn actions_are_pinned_to_a_full_commit() {
        let sha = "fbc6f3992d24b796d5a048ff273f7fcc4a7b6c09";
        let steps = |checkout: &str| {
            format!(
                "jobs:\n  build:\n    steps:\n      - uses: {checkout} # v5\n      - name: Upload\n        uses: \"actions/upload-artifact@{sha}\"\n      - uses: ./.github/actions/local\n      - run: echo uses: nothing@v1\n"
            )
        };
        let good = steps(&format!("actions/checkout@{sha}"));
        assert_eq!(unpinned_failures("good", &good), Vec::<String>::new());
        for wrong in [
            "actions/checkout@v5".to_owned(),
            "actions/checkout@main".to_owned(),
            "actions/checkout@fbc6f39".to_owned(),
            format!("actions/checkout@{}", sha.to_uppercase()),
            "actions/checkout".to_owned(),
            "docker://alpine:3.20".to_owned(),
        ] {
            assert_eq!(
                unpinned_failures("bad", &steps(&wrong)),
                [format!("(bad uses): expected owner/repo@<40-hex commit> | received: {wrong}")]
            );
        }
    }

    #[test]
    fn an_action_has_one_commit_everywhere() {
        let pinned = "- uses: some/tool@aaaa # v1\n- uses: other/cache/restore@cccc # v2\n- name: Named\n  uses: other/cache/save@cccc\n- uses: ./.github/actions/local\n";
        let check = |files: &[(&str, String)]| {
            several_pins_failures(
                &files.iter().map(|(name, text)| ((*name).to_owned(), text.clone())).collect(),
            )
        };
        let same = pinned.to_owned();
        assert_eq!(
            check(&[("a.yml", same.clone()), ("b.yml", same.clone())]),
            Vec::<String>::new()
        );
        assert_eq!(
            check(&[("a.yml", same.clone()), ("b.yml", same.replace("aaaa", "bbbb"))]),
            [
                "(action pins): expected one commit for some/tool | received: aaaa in a.yml, bbbb in b.yml"
            ]
        );
        assert_eq!(
            check(&[("a.yml", same.replace("save@cccc", "save@dddd"))]),
            [
                "(action pins): expected one commit for other/cache | received: cccc in a.yml, dddd in a.yml"
            ]
        );
        assert_eq!(
            check(&[("a.yml", "jobs: {}".to_owned())]),
            [
                "(action pins): expected uses: owner/name@commit lines in the workflows | received: none"
            ]
        );
    }

    #[test]
    fn title_types_and_changelog_groups_are_the_same() {
        let title = r"          pattern='^(feat|fix|revert)(\([a-z0-9-]+\))?!?: [^ ]'";
        let cliff = r#"[git]
commit_parsers = [
    { message = "^chore: release ", skip = true },
    { message = "^feat", group = "<!-- 0 -->Features" },
    { message = "^fix", group = "<!-- 1 -->Fixes" },
    { message = "^(revert)", group = "<!-- 3 -->Reverted" },
    { message = ".*", group = "<!-- 9 -->Other" },
]
"#;
        assert_eq!(title_type_failures(title, cliff), Vec::<String>::new());
        assert_eq!(
            title_type_failures(title, &cliff.replace("^(revert)", "^(revert|build|ci)")),
            [
                "(PR title types): expected pr-title.yml to accept every type cliff.toml groups | received: not accepted: build, ci"
            ]
        );
        assert_eq!(
            title_type_failures(&title.replace("feat|", "feat|style|"), cliff),
            [
                "(PR title types): expected every type of pr-title.yml to be grouped in cliff.toml | received: not grouped: style"
            ]
        );
        assert_eq!(
            title_type_failures("on: pull_request", cliff),
            [
                "(PR title types): expected a pattern='^(type|type)...' line in pr-title.yml | received: none"
            ]
        );
        assert_eq!(
            title_type_failures(title, "[git]"),
            [
                "(PR title types): expected commit parsers with a group in cliff.toml | received: none"
            ]
        );
    }

    #[test]
    fn one_file_can_be_checked_alone() {
        let scratch = ScratchDir::create("workflows-test").unwrap();
        for name in ["a.yml", "b.yaml", "c.txt"] {
            fs::write(scratch.path().join(name), "jobs: {}\n").unwrap();
        }
        let names: Vec<String> = workflow_files(scratch.path())
            .unwrap()
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a.yml", "b.yaml"]);
        let message = check(&repository_root(), Some(&scratch.path().join("a.yml"))).unwrap_err();
        assert!(message.starts_with("(a.yml permissions): "), "{message}");
    }
}
