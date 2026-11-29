//! Keeps the docs in step with the JSON export `SCHEMA_VERSION` (#366).
//!
//! The rules are in `docs/specs/doc-schema-version-check.md` and are the same as in
//! `scripts/check-schema-version.sh`, which CI runs without a build:
//!
//! - A *version mention* is `schemaVersion`, `schema_version` or "schema version" (any case,
//!   optional backticks or quotes) followed on the same line, within 16 non-digit characters,
//!   by `MAJOR.MINOR`. A *current statement* is "currently", "current [schemaVersion|schema
//!   version|version] [is]" followed by `` `"X.Y"` ``.
//! - A value with more than 4 digits in a part, or a third part (`1.2.3`), is malformed. A bare
//!   number (an issue id such as `#240`) or `1.x` is not a version and is skipped.
//! - Every current statement, in any file, names `SCHEMA_VERSION`.
//! - In the four required docs every version mention names `SCHEMA_VERSION`, unless its line
//!   carries `<!-- schema-version: historical -->`, and each has a current statement.
//! - In every other Markdown file a version mention may be older (history) but not newer.
//!
//! Files: `README.md` and every `*.md` under `doc/` and `docs/`, recursively.

use regex::Regex;
use std::path::{Path, PathBuf};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

/// Docs that must state the current version, and in which every mention must be current.
const REQUIRED: &[&str] = &[
    "README.md",
    "docs/CROSS_LANGUAGE.md",
    "docs/MIGRATION.md",
    "doc/understanding-output.md",
];

const HISTORICAL_MARK: &str = "<!-- schema-version: historical -->";

/// `SCHEMA_VERSION` is private to the crate, so read it from its source line.
fn schema_version_in(root: &Path) -> String {
    let src = std::fs::read_to_string(root.join("src/export/json.rs")).unwrap();
    Regex::new(r#"pub const SCHEMA_VERSION: &str = "(\d+\.\d+)";"#)
        .unwrap()
        .captures(&src)
        .expect("SCHEMA_VERSION constant")[1]
        .to_string()
}

fn schema_version() -> String {
    schema_version_in(Path::new(ROOT))
}

#[derive(Debug, PartialEq)]
enum Token {
    Version(u32, u32),
    Malformed,
    Skip,
}

/// Classifies a captured token without overflowing on huge numbers.
fn classify(token: &str) -> Token {
    let t = token.strip_suffix('.').unwrap_or(token);
    let valid = Regex::new(r"^(\d{1,4})\.(\d{1,4})$").unwrap();
    if let Some(c) = valid.captures(t) {
        return Token::Version(c[1].parse().unwrap(), c[2].parse().unwrap());
    }
    if Regex::new(r"\.\d").unwrap().is_match(t) {
        Token::Malformed
    } else {
        Token::Skip
    }
}

fn current_tokens(line: &str) -> Vec<String> {
    Regex::new(
        r#"(?i)current(?:ly)?(?: (?:`?schema(?:version|_version| version)`?|version))?(?: is)? `"?([0-9][0-9.]*)"?`"#,
    )
    .unwrap()
    .captures_iter(line)
    .map(|c| c[1].to_string())
    .collect()
}

fn mention_tokens(line: &str) -> Vec<String> {
    Regex::new(r#"(?i)schema[ _]?version`?"?[^0-9\n]{0,16}([0-9][0-9.]*)"#)
        .unwrap()
        .captures_iter(line)
        .map(|c| c[1].to_string())
        .collect()
}

/// `README.md` and every `*.md` under `doc/` and `docs/`, recursively, relative to `root`.
fn markdown_files(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if path.extension().is_some_and(|e| e == "md") {
                let rel = path.strip_prefix(root).unwrap();
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut out = vec!["README.md".to_string()];
    for dir in ["doc", "docs"] {
        walk(root, &root.join(dir), &mut out);
    }
    out.sort();
    out.dedup();
    out
}

/// Every rule violation under `root`, one message per problem; empty means the docs agree.
fn check_tree(root: &Path, version: &str) -> Vec<String> {
    let current = match classify(version) {
        Token::Version(a, b) => (a, b),
        _ => panic!("SCHEMA_VERSION {version} is not MAJOR.MINOR"),
    };
    let mut problems = Vec::new();
    for rel in REQUIRED {
        if !root.join(rel).is_file() {
            problems.push(format!("{rel}: missing"));
        }
    }
    for rel in markdown_files(root) {
        let Ok(text) = std::fs::read_to_string(root.join(&rel)) else {
            continue;
        };
        let required = REQUIRED.contains(&rel.as_str());
        let mut statements = 0;
        for (i, line) in text.lines().enumerate() {
            let at = format!("{rel}:{}", i + 1);
            for tok in current_tokens(line) {
                match classify(&tok) {
                    Token::Skip => {}
                    Token::Malformed => {
                        statements += 1;
                        problems.push(format!(
                            "{at}: states current schemaVersion '{tok}', which is not MAJOR.MINOR"
                        ));
                    }
                    Token::Version(a, b) => {
                        statements += 1;
                        if (a, b) != current {
                            problems.push(format!(
                                "{at}: states current schemaVersion {a}.{b}, expected {version}"
                            ));
                        }
                    }
                }
            }
            let historical = line.contains(HISTORICAL_MARK);
            for tok in mention_tokens(line) {
                match classify(&tok) {
                    Token::Skip => {}
                    Token::Malformed => problems.push(format!(
                        "{at}: names schemaVersion '{tok}', which is not MAJOR.MINOR"
                    )),
                    Token::Version(a, b) if (a, b) > current => problems.push(format!(
                        "{at}: names schemaVersion {a}.{b}, newer than {version}"
                    )),
                    Token::Version(a, b) if required && !historical && (a, b) != current => {
                        problems.push(format!(
                            "{at}: names schemaVersion {a}.{b}, expected {version}"
                        ))
                    }
                    Token::Version(..) => {}
                }
            }
        }
        if required && statements == 0 {
            problems.push(format!(
                "{rel}: does not state the current schemaVersion, e.g. currently `\"{version}\"`"
            ));
        }
    }
    problems
}

fn assert_doc_is_current(rel: &str) {
    let problems: Vec<_> = check_tree(Path::new(ROOT), &schema_version())
        .into_iter()
        .filter(|p| p.starts_with(&format!("{rel}:")))
        .collect();
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn docs_agree_with_schema_version() {
    let problems = check_tree(Path::new(ROOT), &schema_version());
    assert!(problems.is_empty(), "{}", problems.join("\n"));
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

#[test]
fn tokens_are_found_and_classified() {
    assert_eq!(current_tokens("(currently `\"1.32\"`)"), ["1.32"]);
    assert_eq!(
        current_tokens("The current schema version is `\"1.32\"`."),
        ["1.32"]
    );
    assert_eq!(
        mention_tokens("`schemaVersion` 1.9, Schema Version \"1.10\", schema_version: 2.0"),
        ["1.9", "1.10", "2.0"]
    );
    assert!(mention_tokens("`schemaVersion`.\nSee §2.4").is_empty());
    assert_eq!(classify("1.10"), Token::Version(1, 10));
    assert_eq!(classify("1.49."), Token::Version(1, 49));
    assert_eq!(classify("1.99999999999999999999"), Token::Malformed);
    assert_eq!(classify("1.2.3"), Token::Malformed);
    assert_eq!(classify("240"), Token::Skip);
    assert_eq!(classify("1."), Token::Skip);
}

// --- Regression fixtures: a minimal tree that passes, then one change per case. ---

/// Minimal repository tree whose docs agree with `version`.
fn fixture(version: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let w = |rel: &str, text: &str| {
        let p = tmp.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    w(
        "src/export/json.rs",
        &format!("pub const SCHEMA_VERSION: &str = \"{version}\";\n"),
    );
    for rel in REQUIRED {
        w(
            rel,
            &format!("The `schemaVersion` is currently `\"{version}\"`.\n"),
        );
    }
    w(
        "docs/specs/history.md",
        "Field `x` was added in schemaVersion 1.2.\n",
    );
    tmp
}

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn append(root: &Path, rel: &str, text: &str) {
    let p: PathBuf = root.join(rel);
    let mut s = std::fs::read_to_string(&p).unwrap();
    s.push_str(text);
    std::fs::write(p, s).unwrap();
}

fn problems_of(root: &Path) -> String {
    check_tree(root, &schema_version_in(root)).join("\n")
}

#[test]
fn fixture_passes() {
    let t = fixture("1.49");
    assert_eq!(problems_of(t.path()), "");
}

#[test]
fn lower_stale_value_in_a_required_doc_fails() {
    let t = fixture("1.49");
    append(
        t.path(),
        "docs/MIGRATION.md",
        "Readers expect schemaVersion 1.40.\n",
    );
    assert!(problems_of(t.path())
        .contains("docs/MIGRATION.md:2: names schemaVersion 1.40, expected 1.49"));
}

#[test]
fn historical_marker_allows_an_older_value_in_a_required_doc() {
    let t = fixture("1.49");
    append(
        t.path(),
        "README.md",
        "Added in schemaVersion 1.40. <!-- schema-version: historical -->\n",
    );
    assert_eq!(problems_of(t.path()), "");
}

#[test]
fn stale_current_statement_fails_anywhere() {
    let t = fixture("1.49");
    write(
        t.path(),
        "docs/specs/deep/x.md",
        "It is currently `\"1.11\"`.\n",
    );
    assert!(problems_of(t.path())
        .contains("docs/specs/deep/x.md:1: states current schemaVersion 1.11, expected 1.49"));
}

#[test]
fn future_value_in_a_nested_doc_fails() {
    let t = fixture("1.49");
    write(
        t.path(),
        "docs/a/b/deep.md",
        "Emits `schemaVersion` \"1.60\".\n",
    );
    assert!(problems_of(t.path())
        .contains("docs/a/b/deep.md:1: names schemaVersion 1.60, newer than 1.49"));
}

#[test]
fn file_name_with_spaces_is_checked() {
    let t = fixture("1.49");
    write(
        t.path(),
        "docs/with space.md",
        "The schema version 1.70 here.\n",
    );
    assert!(problems_of(t.path())
        .contains("docs/with space.md:1: names schemaVersion 1.70, newer than 1.49"));
}

#[test]
fn oversized_and_malformed_values_fail() {
    let t = fixture("1.49");
    write(
        t.path(),
        "docs/huge.md",
        "schemaVersion 1.999999999999999999999\nschema_version 1.2.3\n",
    );
    let p = problems_of(t.path());
    assert!(
        p.contains("docs/huge.md:1: names schemaVersion '1.999999999999999999999'"),
        "{p}"
    );
    assert!(
        p.contains("docs/huge.md:2: names schemaVersion '1.2.3'"),
        "{p}"
    );
}

#[test]
fn required_doc_without_a_version_fails() {
    let t = fixture("1.49");
    write(
        t.path(),
        "doc/understanding-output.md",
        "No version here.\n",
    );
    assert!(problems_of(t.path())
        .contains("doc/understanding-output.md: does not state the current schemaVersion"));
}

#[test]
fn issue_numbers_and_wildcards_are_not_versions() {
    let t = fixture("1.49");
    append(
        t.path(),
        "README.md",
        "See the schemaVersion issue #240; accept any schemaVersion 1.x.\n",
    );
    assert_eq!(problems_of(t.path()), "");
}

/// The CI script applies the same rules: run it on the fixture and on each failing case.
#[cfg(unix)]
#[test]
fn ci_script_agrees_on_every_case() {
    use std::process::Command;
    let script = Path::new(ROOT).join("scripts/check-schema-version.sh");
    // Only section 2 (Markdown) is exercised: give the script the other files it reads.
    let prepare = |t: &tempfile::TempDir| {
        let root = t.path();
        let live = std::fs::read_to_string(
            Path::new(ROOT).join("docs/schema/perfratio-export.schema.json"),
        )
        .unwrap()
        .replace(&format!("\"{}\"", schema_version()), "\"1.49\"")
        .replace(
            &format!("schemaVersion {}", schema_version()),
            "schemaVersion 1.49",
        );
        write(root, "docs/schema/perfratio-export.schema.json", &live);
        write(root, "docs/schema/1.49/perfratio-export.schema.json", &live);
        write(
            root,
            "docs/specs/output-schema-contract.md",
            "Status: schemaVersion 1.49; current `schemaVersion` is `\"1.49\"`.\n",
        );
        write(root, "tests/doc_versions_tests.rs", "");
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::copy(&script, root.join("scripts/check-schema-version.sh")).unwrap();
    };
    let run = |t: &tempfile::TempDir| {
        let out = Command::new("bash")
            .arg(t.path().join("scripts/check-schema-version.sh"))
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };

    let ok = fixture("1.49");
    prepare(&ok);
    let (code, err) = run(&ok);
    assert_eq!(code, Some(0), "{err}");

    let cases: [(&str, &str, &str); 5] = [
        ("docs/MIGRATION.md", "Readers expect schemaVersion 1.40.\n", "docs/MIGRATION.md:2: names schemaVersion 1.40, expected 1.49"),
        ("docs/a/b/deep.md", "Emits `schemaVersion` \"1.60\".\n", "docs/a/b/deep.md:1: names schemaVersion 1.60, newer than 1.49"),
        ("docs/with space.md", "The schema version 1.70 here.\n", "docs/with space.md:1: names schemaVersion 1.70, newer than 1.49"),
        ("docs/huge.md", "schemaVersion 1.999999999999999999999\n", "docs/huge.md:1: names schemaVersion '1.999999999999999999999', which is not MAJOR.MINOR"),
        ("docs/mal.md", "schema_version 1.2.3\n", "docs/mal.md:1: names schemaVersion '1.2.3', which is not MAJOR.MINOR"),
    ];
    for (rel, text, expected) in cases {
        let t = fixture("1.49");
        prepare(&t);
        if t.path().join(rel).exists() {
            append(t.path(), rel, text);
        } else {
            write(t.path(), rel, text);
        }
        let (code, err) = run(&t);
        assert_eq!(code, Some(1), "{rel}: {err}");
        assert!(
            err.contains(expected),
            "{rel}: expected '{expected}' in:\n{err}"
        );
        assert!(
            !err.contains("syntax error") && !err.contains("value too great"),
            "{err}"
        );
    }

    let t = fixture("1.49");
    prepare(&t);
    write(
        t.path(),
        "doc/understanding-output.md",
        "No version here.\n",
    );
    let (code, err) = run(&t);
    assert_eq!(code, Some(1), "{err}");
    assert!(
        err.contains("doc/understanding-output.md: does not state the current schemaVersion"),
        "{err}"
    );
}
