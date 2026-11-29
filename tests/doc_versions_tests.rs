//! Keeps the docs in step with the JSON export `SCHEMA_VERSION` (#366).
//!
//! Docs state the current version with an explicit phrase: "currently `"X.Y"`", "current version
//! is `"X.Y"`" or "current `schemaVersion` is `"X.Y"`". Only those phrases are checked, so
//! historical mentions such as "added in 1.12" are free text.

use regex::Regex;
use std::path::Path;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

/// Docs that must state the current version at least once.
const REQUIRED: &[&str] = &[
    "README.md",
    "docs/CROSS_LANGUAGE.md",
    "docs/MIGRATION.md",
    "doc/understanding-output.md",
];

fn read(rel: &str) -> String {
    std::fs::read_to_string(Path::new(ROOT).join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// `SCHEMA_VERSION` is private to the crate, so read it from its source line.
fn schema_version() -> String {
    let src = read("src/export/json.rs");
    Regex::new(r#"pub const SCHEMA_VERSION: &str = "(\d+\.\d+)";"#)
        .unwrap()
        .captures(&src)
        .expect("SCHEMA_VERSION constant")[1]
        .to_string()
}

fn current_mentions(text: &str) -> Vec<String> {
    Regex::new(r#"(?i)\bcurrent(?:ly)?(?:\s+(?:schemaVersion|`schemaVersion`|version))?(?:\s+is)?\s+`"?(\d+\.\d+)"?`"#)
        .unwrap()
        .captures_iter(text)
        .map(|c| c[1].to_string())
        .collect()
}

fn markdown_files() -> Vec<String> {
    let mut out = vec!["README.md".to_string()];
    for dir in ["doc", "docs"] {
        for entry in std::fs::read_dir(Path::new(ROOT).join(dir)).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "md") {
                out.push(format!(
                    "{dir}/{}",
                    path.file_name().unwrap().to_string_lossy()
                ));
            }
        }
    }
    out
}

#[test]
fn docs_state_the_current_schema_version() {
    let version = schema_version();
    for rel in markdown_files() {
        for found in current_mentions(&read(&rel)) {
            assert_eq!(
                found, version,
                "{rel} says the current schemaVersion is {found}, but SCHEMA_VERSION is {version}"
            );
        }
    }
    for rel in REQUIRED {
        assert!(
            !current_mentions(&read(rel)).is_empty(),
            "{rel} must state the current schemaVersion, e.g. currently `\"{version}\"`"
        );
    }
}

#[test]
fn historical_mentions_are_ignored() {
    assert!(current_mentions("added in 1.12, later `\"1.13\"`").is_empty());
    assert_eq!(
        current_mentions("The current version is `\"1.32\"`."),
        ["1.32"]
    );
    assert_eq!(current_mentions("(currently `\"1.32\"`)"), ["1.32"]);
}

#[test]
fn schema_is_archived_under_the_current_version() {
    let version = schema_version();
    let dir = Path::new(ROOT).join("docs/schema");
    let archived = dir.join(&version).join("perfratio-export.schema.json");
    assert!(archived.is_file(), "missing {}", archived.display());
    assert_eq!(
        std::fs::read(&archived).unwrap(),
        std::fs::read(dir.join("perfratio-export.schema.json")).unwrap(),
        "docs/schema/{version}/ differs from docs/schema/perfratio-export.schema.json"
    );
}

/// Checks one required doc: it states the current version and every statement is current.
fn assert_doc_is_current(rel: &str) {
    let version = schema_version();
    let found = current_mentions(&read(rel));
    assert!(
        !found.is_empty(),
        "{rel} must state the current schemaVersion, e.g. currently `\"{version}\"`"
    );
    for v in found {
        assert_eq!(
            v, version,
            "{rel} says the current schemaVersion is {v}, but SCHEMA_VERSION is {version}"
        );
    }
}

#[test]
fn readme_states_the_current_schema_version() {
    assert_doc_is_current("README.md");
}

#[test]
fn cross_language_guide_states_the_current_schema_version() {
    assert_doc_is_current("docs/CROSS_LANGUAGE.md");
}

#[test]
fn migration_guide_states_the_current_schema_version() {
    assert_doc_is_current("docs/MIGRATION.md");
}

#[test]
fn understanding_output_states_the_current_schema_version() {
    assert_doc_is_current("doc/understanding-output.md");
}

/// `schemaVersion` followed, on the same line and within a few characters, by a version number.
fn named_versions(text: &str) -> Vec<(u64, u64)> {
    Regex::new(r"schemaVersion[^0-9\n]{0,12}(\d+)\.(\d+)")
        .unwrap()
        .captures_iter(text)
        .map(|c| (c[1].parse().unwrap(), c[2].parse().unwrap()))
        .collect()
}

fn parse_version(v: &str) -> (u64, u64) {
    let (major, minor) = v.split_once('.').unwrap();
    (major.parse().unwrap(), minor.parse().unwrap())
}

#[test]
fn no_doc_names_a_schema_version_newer_than_the_source() {
    let current = parse_version(&schema_version());
    for rel in markdown_files_recursive() {
        for v in named_versions(&read(&rel)) {
            assert!(
                v <= current,
                "{rel} names schemaVersion {}.{}, newer than SCHEMA_VERSION {}.{}",
                v.0,
                v.1,
                current.0,
                current.1
            );
        }
    }
}

#[test]
fn named_versions_are_found_and_compared_numerically() {
    assert_eq!(
        named_versions("`schemaVersion` 1.9 and schemaVersion \"1.10\""),
        [(1, 9), (1, 10)]
    );
    assert!(named_versions("`schemaVersion`.\nSee §2.4").is_empty());
    assert!((1, 10) > (1, 9));
}

/// Markdown files in the README and anywhere under `doc/` and `docs/`.
fn markdown_files_recursive() -> Vec<String> {
    fn walk(dir: &Path, rel: &str, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let child = format!("{rel}/{name}");
            if path.is_dir() {
                walk(&path, &child, out);
            } else if path.extension().is_some_and(|e| e == "md") {
                out.push(child);
            }
        }
    }
    let mut out = vec!["README.md".to_string()];
    for dir in ["doc", "docs"] {
        walk(&Path::new(ROOT).join(dir), dir, &mut out);
    }
    out
}

/// The CI script fails, and names the file, when a required doc is stale.
#[cfg(unix)]
#[test]
fn ci_script_fails_on_a_stale_documented_version() {
    use std::process::Command;
    let tmp = tempfile::tempdir().unwrap();
    let copy = |rel: &str| {
        let dst = tmp.path().join(rel);
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        std::fs::copy(Path::new(ROOT).join(rel), dst).unwrap();
    };
    let version = schema_version();
    for rel in [
        "scripts/check-schema-version.sh",
        "src/export/json.rs",
        "docs/schema/perfratio-export.schema.json",
        "docs/specs/output-schema-contract.md",
        "README.md",
        "docs/CROSS_LANGUAGE.md",
        "docs/MIGRATION.md",
        "doc/understanding-output.md",
    ] {
        copy(rel);
    }
    copy(&format!(
        "docs/schema/{version}/perfratio-export.schema.json"
    ));
    // The script scans tests/*.rs and skips this file, so the copy needs at least it.
    copy("tests/doc_versions_tests.rs");

    let run = || {
        Command::new("bash")
            .arg(tmp.path().join("scripts/check-schema-version.sh"))
            .output()
            .unwrap()
    };
    let ok = run();
    assert!(
        ok.status.success(),
        "the unchanged copy must pass: {}",
        String::from_utf8_lossy(&ok.stderr)
    );

    let readme = tmp.path().join("README.md");
    let text = std::fs::read_to_string(&readme).unwrap();
    let stale = text.replacen(
        &format!("The current version is `\"{version}\"`"),
        "The current version is `\"1.13\"`",
        1,
    );
    assert_ne!(
        text, stale,
        "README.md must contain the current-version sentence"
    );
    std::fs::write(&readme, stale).unwrap();

    let out = run();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("README.md: states current schemaVersion 1.13"),
        "stderr: {stderr}"
    );
}
