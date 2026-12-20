//! The version is declared in six places; this makes `Cargo.toml` the one
//! that counts.
//!
//! `.claude-plugin/plugin.json`, `plugin.json` (Agent Plugins 1.0), and
//! `.cursor-plugin/plugin.json` tell each host what it installed,
//! `marketplace.json` tells Claude Code what is on offer (twice - once for the
//! marketplace, once for the plugin entry), and `Cargo.toml` builds the binary
//! that `omh doctor` reports. Nothing reads all six, so a release that updates
//! only some of them produces a plugin whose reported version disagrees with
//! the binary it ships, and the only symptom is a confusing bug report months
//! later.
//!
//! An integration test rather than a build script: a build script that failed
//! here would block compiling the very code needed to fix it.

use std::path::{Path, PathBuf};

/// Every place a version is written, and the JSON path to it.
const DECLARATIONS: [(&str, &[&str]); 5] = [
    (".claude-plugin/plugin.json", &["version"]),
    (".claude-plugin/marketplace.json", &["version"]),
    (
        ".claude-plugin/marketplace.json",
        &["plugins", "0", "version"],
    ),
    ("plugin.json", &["version"]),
    (".cursor-plugin/plugin.json", &["version"]),
];

fn repo_root() -> PathBuf {
    // CARGO_MANIFEST_DIR is <repo>/crates/harness-cli.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the crate lives two directories below the repository root")
        .to_path_buf()
}

/// Walk a JSON document by the given path, where a numeric segment indexes an
/// array.
fn dig<'a>(value: &'a serde_json::Value, path: &[&str]) -> Option<&'a serde_json::Value> {
    let mut current = value;
    for segment in path {
        current = match segment.parse::<usize>() {
            Ok(index) => current.get(index)?,
            Err(_) => current.get(segment)?,
        };
    }
    Some(current)
}

#[test]
fn every_declared_version_matches_the_crate() {
    let expected = env!("CARGO_PKG_VERSION");
    let root = repo_root();
    let mut wrong = Vec::new();

    for (file, path) in DECLARATIONS {
        let full = root.join(file);
        let raw = std::fs::read_to_string(&full)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", full.display()));
        let document: serde_json::Value = serde_json::from_str(&raw)
            .unwrap_or_else(|error| panic!("{} is not valid JSON: {error}", full.display()));

        match dig(&document, path).and_then(serde_json::Value::as_str) {
            Some(found) if found == expected => {}
            Some(found) => wrong.push(format!("{file} {} = {found:?}", path.join("."))),
            None => wrong.push(format!("{file} has no {}", path.join("."))),
        }
    }

    assert!(
        wrong.is_empty(),
        "Cargo.toml says {expected}, but:\n  {}\n\nUpdate them together - Cargo.toml is the source.",
        wrong.join("\n  ")
    );
}

/// A guard on the guard: if a version moves to a new file or key, this test
/// keeps passing while silently checking nothing. Counting the declarations
/// found in the manifests makes that visible.
#[test]
fn no_version_is_declared_outside_the_known_places() {
    let root = repo_root();
    let mut found = Vec::new();

    for file in [
        ".claude-plugin/plugin.json",
        ".claude-plugin/marketplace.json",
        "plugin.json",
        ".cursor-plugin/plugin.json",
    ] {
        let raw = std::fs::read_to_string(root.join(file)).expect("manifest is readable");
        let count = raw.matches("\"version\"").count();
        found.push((file, count));
    }

    let declared: usize = found.iter().map(|(_, count)| count).sum();
    let checked = DECLARATIONS.len();

    assert_eq!(
        declared, checked,
        "the manifests declare {declared} versions but only {checked} are checked: {found:?}. \
         Add the new one to DECLARATIONS."
    );
}
