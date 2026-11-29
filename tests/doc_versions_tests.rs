//! Keeps the docs in step with the JSON export `SCHEMA_VERSION` (#366).
//!
//! The rules and the supported wording are in `docs/specs/doc-schema-version-check.md`.
//! `scripts/check-schema-version.sh` (run by CI without a build) applies the same rules, and
//! `script_agrees_on_every_case` runs it on every fixture of `CASES` below.

use regex::bytes::Regex as BytesRegex;
use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

/// Docs that must state the current version, and in which every mention must be current.
const REQUIRED: &[&str] = &[
    "README.md",
    "docs/CROSS_LANGUAGE.md",
    "docs/MIGRATION.md",
    "doc/understanding-output.md",
];

const HISTORICAL_MARK: &str = "<!-- schema-version: historical -->";

static SCHEMA_CONST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"pub const SCHEMA_VERSION: &str = "(\d+\.\d+)";"#).unwrap());
/// `schemaVersion` | `schema_version` | `schema version`, up to 40 non-digits, the value.
///
/// Both patterns are byte regexes without Unicode mode, like `grep` under `LC_ALL=C`: case
/// folding is ASCII only (#463) and the 40-unit window counts bytes (#464).
static MENTION: LazyLock<BytesRegex> = LazyLock::new(|| {
    BytesRegex::new(r"(?i-u)schema[ _]?version[^0-9\n]{0,40}([0-9][0-9.]*)").unwrap()
});
/// currently / current [schemaVersion|schema version|version] [is] `"X.Y"`, words separated by
/// blanks (spaces or tabs).
static CURRENT: LazyLock<BytesRegex> = LazyLock::new(|| {
    BytesRegex::new(
        r#"(?i-u)(?:^|[^a-z])current(?:ly)?(?:[ \t]+(?:`?schema(?:version|_version|[ \t]+version)`?|version))?(?:[ \t]+is)?[ \t]*`"?([0-9][0-9.]*)"?`"#,
    )
    .unwrap()
});

/// Problems found in the repository itself, computed once for all tests that need them.
static REPO_PROBLEMS: LazyLock<Vec<String>> =
    LazyLock::new(|| check_tree(Path::new(ROOT), &schema_version_in(Path::new(ROOT))));

fn schema_version_in(root: &Path) -> String {
    let src = std::fs::read_to_string(root.join("src/export/json.rs")).unwrap();
    SCHEMA_CONST
        .captures(&src)
        .expect("SCHEMA_VERSION constant")[1]
        .to_string()
}

#[derive(Debug, PartialEq)]
enum Token {
    Version(u32, u32),
    Malformed,
    Skip,
}

/// Same classification as `classify` in the script; never overflows on huge numbers.
fn classify(token: &str) -> Token {
    let t = token.strip_suffix('.').unwrap_or(token);
    let parts: Vec<&str> = t.split('.').collect();
    match parts.as_slice() {
        [_] => Token::Skip,
        [a, b] if (1..=4).contains(&a.len()) && (1..=4).contains(&b.len()) => {
            Token::Version(a.parse().unwrap(), b.parse().unwrap())
        }
        _ => Token::Malformed,
    }
}

/// Paths relative to `root`: `README.md`, then every `*.md` under `doc/` and `docs/`
/// (recursively, sorted), and every symbolic link found on the way.
fn markdown_files(root: &Path) -> (Vec<String>, Vec<String>) {
    fn rel(root: &Path, p: &Path) -> String {
        p.strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/")
    }
    fn walk(root: &Path, dir: &Path, files: &mut Vec<String>, links: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if meta.file_type().is_symlink() {
                links.push(rel(root, &path));
            } else if meta.is_dir() {
                walk(root, &path, files, links);
            } else if path.extension().is_some_and(|e| e == "md") {
                files.push(rel(root, &path));
            }
        }
    }
    let (mut files, mut links) = (Vec::new(), Vec::new());
    for dir in ["doc", "docs"] {
        // A symlinked documentation root is reported, never followed (#461).
        match std::fs::symlink_metadata(root.join(dir)) {
            Ok(m) if m.file_type().is_symlink() => links.push(dir.to_string()),
            Ok(_) => walk(root, &root.join(dir), &mut files, &mut links),
            Err(_) => {}
        }
    }
    files.sort();
    links.sort();
    match std::fs::symlink_metadata(root.join("README.md")) {
        Ok(m) if m.file_type().is_symlink() => links.insert(0, "README.md".into()),
        Ok(_) => files.insert(0, "README.md".into()),
        Err(_) => {}
    }
    (files, links)
}

/// Every rule violation under `root`, with the same messages as the script.
fn check_tree(root: &Path, version: &str) -> Vec<String> {
    let current = match classify(version) {
        Token::Version(a, b) => (a, b),
        _ => panic!("SCHEMA_VERSION {version} is not MAJOR.MINOR"),
    };
    let cur = format!("{}.{}", current.0, current.1);
    let mut problems = Vec::new();
    for rel in REQUIRED {
        if std::fs::symlink_metadata(root.join(rel)).is_err() {
            problems.push(format!("{rel}: missing"));
        }
    }
    let (files, links) = markdown_files(root);
    for link in links {
        problems.push(format!("{link}: is a symbolic link (not followed)"));
    }
    for rel in files {
        // Read errors and encoding errors are reported separately (#465).
        let bytes = match std::fs::read(root.join(&rel)) {
            Ok(b) => b,
            Err(e) => {
                problems.push(format!("{rel}: cannot read: {e}"));
                continue;
            }
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            problems.push(format!("{rel}: is not valid UTF-8"));
            continue;
        };
        let required = REQUIRED.contains(&rel.as_str());
        let mut statements = 0;
        let mut mentions = Vec::new();
        for (i, line) in text.lines().enumerate() {
            let at = format!("{rel}:{}", i + 1);
            for c in CURRENT.captures_iter(line.as_bytes()) {
                let tok = std::str::from_utf8(&c[1]).unwrap();
                match classify(tok) {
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
            for c in MENTION.captures_iter(line.as_bytes()) {
                let tok = std::str::from_utf8(&c[1]).unwrap().to_string();
                mentions.push(match classify(&tok) {
                    Token::Skip => None,
                    Token::Malformed => Some(format!(
                        "{at}: names schemaVersion '{tok}', which is not MAJOR.MINOR"
                    )),
                    Token::Version(a, b) if (a, b) > current => Some(format!(
                        "{at}: names schemaVersion {a}.{b}, newer than {version}"
                    )),
                    Token::Version(a, b)
                        if required && !historical && format!("{a}.{b}") != cur =>
                    {
                        Some(format!(
                            "{at}: names schemaVersion {a}.{b}, expected {version}"
                        ))
                    }
                    Token::Version(..) => None,
                });
            }
        }
        // The script reports current statements of a file before its mentions.
        problems.extend(mentions.into_iter().flatten());
        if required && statements == 0 {
            problems.push(format!(
                "{rel}: does not state the current schemaVersion, e.g. currently `\"{version}\"`"
            ));
        }
    }
    problems
}

fn assert_doc_is_current(rel: &str) {
    let mine: Vec<_> = REPO_PROBLEMS
        .iter()
        .filter(|p| p.starts_with(&format!("{rel}:")))
        .collect();
    assert!(mine.is_empty(), "{mine:#?}");
}

#[test]
fn docs_agree_with_schema_version() {
    assert!(REPO_PROBLEMS.is_empty(), "{:#?}", *REPO_PROBLEMS);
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
    let version = schema_version_in(Path::new(ROOT));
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
fn tokens_are_classified() {
    assert_eq!(classify("1.10"), Token::Version(1, 10));
    assert_eq!(classify("1.49."), Token::Version(1, 49));
    assert_eq!(classify("1.99999999999999999999"), Token::Malformed);
    assert_eq!(classify("1.2.3"), Token::Malformed);
    assert_eq!(classify("240"), Token::Skip);
    assert_eq!(classify("1."), Token::Skip);
}

// --- Fixtures shared by the Rust checker and the script. ---

/// How a case changes the baseline fixture.
enum Edit {
    /// Write (or overwrite) a file with these bytes.
    Write(&'static str, &'static [u8]),
    /// Append text to an existing file.
    Append(&'static str, &'static str),
    /// Replace a file by a symbolic link to a file outside the tree that names a future
    /// version (Unix only).
    ExternalLink(&'static str),
    /// Move a documentation root outside the tree and leave a symbolic link to it (Unix only).
    ExternalRoot(&'static str),
    /// Make a file unreadable (Unix only, and only when not running as root).
    Unreadable(&'static str),
}

struct Case {
    name: &'static str,
    edits: &'static [Edit],
    /// `None`: the tree must pass. `Some(m)`: the problems must contain `m`.
    expect: Option<&'static str>,
}

const CASES: &[Case] = &[
    Case { name: "baseline", edits: &[], expect: None },
    Case {
        name: "lower stale value in a required doc",
        edits: &[Edit::Append("docs/MIGRATION.md", "Readers expect schemaVersion 1.40.\n")],
        expect: Some("docs/MIGRATION.md:2: names schemaVersion 1.40, expected 1.49"),
    },
    Case {
        name: "historical marker allows an older value",
        edits: &[Edit::Append(
            "README.md",
            "Added in schemaVersion 1.40. <!-- schema-version: historical -->\n",
        )],
        expect: None,
    },
    Case {
        name: "historical marker does not allow a newer value",
        edits: &[Edit::Append(
            "README.md",
            "Added in schemaVersion 1.50. <!-- schema-version: historical -->\n",
        )],
        expect: Some("README.md:2: names schemaVersion 1.50, newer than 1.49"),
    },
    Case {
        name: "stale current statement in a nested spec",
        edits: &[Edit::Write("docs/specs/deep/x.md", b"It is currently `\"1.11\"`.\n")],
        expect: Some("docs/specs/deep/x.md:1: states current schemaVersion 1.11, expected 1.49"),
    },
    Case {
        name: "older mention in a nested spec is history",
        edits: &[Edit::Write("docs/specs/deep/y.md", b"Added in schemaVersion 1.12.\n")],
        expect: None,
    },
    Case {
        name: "future value in a nested doc",
        edits: &[Edit::Write("docs/a/b/deep.md", b"Emits `schemaVersion` \"1.60\".\n")],
        expect: Some("docs/a/b/deep.md:1: names schemaVersion 1.60, newer than 1.49"),
    },
    Case {
        name: "file name with spaces",
        edits: &[Edit::Write("docs/with space.md", b"The schema version 1.70 here.\n")],
        expect: Some("docs/with space.md:1: names schemaVersion 1.70, newer than 1.49"),
    },
    Case {
        name: "oversized value",
        edits: &[Edit::Write("docs/huge.md", b"schemaVersion 1.999999999999999999999\n")],
        expect: Some(
            "docs/huge.md:1: names schemaVersion '1.999999999999999999999', which is not MAJOR.MINOR",
        ),
    },
    Case {
        name: "three-part value",
        edits: &[Edit::Write("docs/mal.md", b"schema_version 1.2.3\n")],
        expect: Some("docs/mal.md:1: names schemaVersion '1.2.3', which is not MAJOR.MINOR"),
    },
    Case {
        name: "required doc without a current statement",
        edits: &[Edit::Write("doc/understanding-output.md", b"No version here.\n")],
        expect: Some("doc/understanding-output.md: does not state the current schemaVersion"),
    },
    Case {
        name: "issue numbers and 1.x are not versions",
        edits: &[Edit::Append(
            "README.md",
            "See the schemaVersion issue #240; accept any schemaVersion 1.x.\n",
        )],
        expect: None,
    },
    Case {
        name: "free wording within 40 characters",
        edits: &[Edit::Append(
            "README.md",
            "The schemaVersion is going to be bumped to 1.99.\n",
        )],
        expect: Some("README.md:2: names schemaVersion 1.99, newer than 1.49"),
    },
    Case {
        name: "blanks in a current statement",
        edits: &[Edit::Write(
            "docs/CROSS_LANGUAGE.md",
            b"The current\tschema version  is `\"1.49\"`.\n",
        )],
        expect: None,
    },
    Case {
        name: "stale current statement with blanks",
        edits: &[Edit::Write("docs/z.md", b"The current   schemaVersion  is  `\"1.11\"`.\n")],
        expect: Some("docs/z.md:1: states current schemaVersion 1.11, expected 1.49"),
    },
    Case {
        name: "invalid UTF-8 in a required doc",
        edits: &[Edit::Write("README.md", b"currently `\"1.49\"` \xff\n")],
        expect: Some("README.md: is not valid UTF-8"),
    },
    Case {
        name: "invalid UTF-8 elsewhere",
        edits: &[Edit::Write("docs/bad.md", b"schemaVersion 1.60 \xc3\x28\n")],
        expect: Some("docs/bad.md: is not valid UTF-8"),
    },
    Case {
        name: "symbolic link as README.md (#461)",
        edits: &[Edit::ExternalLink("README.md")],
        expect: Some("README.md: is a symbolic link (not followed)"),
    },
    Case {
        name: "symlinked docs root outside the tree (#461)",
        edits: &[Edit::ExternalRoot("docs")],
        expect: Some("docs: is a symbolic link (not followed)"),
    },
    Case {
        name: "symlinked doc root outside the tree (#461)",
        edits: &[Edit::ExternalRoot("doc")],
        expect: Some("doc: is a symbolic link (not followed)"),
    },
    Case {
        name: "code point above U+10FFFF (#462)",
        edits: &[Edit::Write("docs/big.md", b"x \xf4\x90\x80\x80 y\n")],
        expect: Some("docs/big.md: is not valid UTF-8"),
    },
    Case {
        name: "overlong encoding (#462)",
        edits: &[Edit::Write("docs/overlong.md", b"x \xc0\x80 y\n")],
        expect: Some("docs/overlong.md: is not valid UTF-8"),
    },
    Case {
        name: "UTF-16 surrogate (#462)",
        edits: &[Edit::Write("docs/surrogate.md", b"x \xed\xa0\x80 y\n")],
        expect: Some("docs/surrogate.md: is not valid UTF-8"),
    },
    Case {
        name: "truncated sequence at the end of a line (#462)",
        edits: &[Edit::Write("docs/truncated.md", b"x \xe2\x82\ny\n")],
        expect: Some("docs/truncated.md: is not valid UTF-8"),
    },
    Case {
        name: "valid four-byte UTF-8 passes (#462)",
        edits: &[Edit::Write("docs/emoji.md", "max \u{10FFFF} and \u{1F600}\n".as_bytes())],
        expect: None,
    },
    Case {
        name: "unreadable file is a read error, not an encoding error (#465)",
        edits: &[Edit::Write("docs/locked.md", b"text\n"), Edit::Unreadable("docs/locked.md")],
        expect: Some("docs/locked.md: cannot read"),
    },
    Case {
        name: "ASCII case variants are keywords (#463)",
        edits: &[Edit::Write("docs/case.md", b"SCHEMA_VERSION 1.99 and Schema Version 1.98\n")],
        expect: Some("docs/case.md:1: names schemaVersion 1.99, newer than 1.49"),
    },
    Case {
        name: "Unicode lookalike is not a keyword (#463)",
        edits: &[Edit::Write("docs/long-s.md", "\u{17F}chemaVersion 1.99\n".as_bytes())],
        expect: None,
    },
    Case {
        name: "window of 40 bytes reaches the value (#464)",
        edits: &[Edit::Write(
            "docs/window40.md",
            "schemaVersion \u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9} 1.99\n".as_bytes(),
        )],
        expect: Some("docs/window40.md:1: names schemaVersion 1.99, newer than 1.49"),
    },
    Case {
        name: "41 bytes are outside the window even as 21 characters (#464)",
        edits: &[Edit::Write(
            "docs/window41.md",
            "schemaVersion \u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}1.99\n".as_bytes(),
        )],
        expect: None,
    },
    Case {
        name: "supported prose: keyword, colon, value (#466)",
        edits: &[Edit::Write("docs/prose1.md", b"The schema version: 1.99.\n")],
        expect: Some("docs/prose1.md:1: names schemaVersion 1.99, newer than 1.49"),
    },
    Case {
        name: "unsupported prose: value before the keyword (#466)",
        edits: &[Edit::Write("docs/prose2.md", b"Version 1.99 of the schema is planned.\n")],
        expect: None,
    },
    Case {
        name: "unsupported prose: value on the next line (#466)",
        edits: &[Edit::Write("docs/prose3.md", b"The next schemaVersion will be\n1.99.\n")],
        expect: None,
    },
    Case {
        name: "symbolic link to a file outside the tree",
        edits: &[Edit::ExternalLink("docs/link.md")],
        expect: Some("docs/link.md: is a symbolic link (not followed)"),
    },
];

/// Minimal repository tree that passes both checkers, plus `outside` for external links.
struct Fixture {
    tree: tempfile::TempDir,
    outside: tempfile::TempDir,
}

fn put(root: &Path, rel: &str, bytes: &[u8]) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, bytes).unwrap();
}

fn fixture(case: &Case) -> Option<Fixture> {
    let f = Fixture {
        tree: tempfile::tempdir().unwrap(),
        outside: tempfile::tempdir().unwrap(),
    };
    let root = f.tree.path();
    put(
        root,
        "src/export/json.rs",
        b"pub const SCHEMA_VERSION: &str = \"1.49\";\n",
    );
    let schema = b"{\"description\": \"perfratio JSON export, schemaVersion 1.49\",\n\"schemaVersion\": {\n\"const\": \"1.49\"}}\n";
    put(root, "docs/schema/perfratio-export.schema.json", schema);
    put(
        root,
        "docs/schema/1.49/perfratio-export.schema.json",
        schema,
    );
    put(
        root,
        "docs/specs/output-schema-contract.md",
        b"Status: shipped, schemaVersion 1.49; see below.\n",
    );
    put(root, "tests/doc_versions_tests.rs", b"");
    for rel in REQUIRED {
        put(root, rel, b"The `schemaVersion` is currently `\"1.49\"`.\n");
    }
    for edit in case.edits {
        match edit {
            Edit::Write(rel, bytes) => put(root, rel, bytes),
            Edit::Append(rel, text) => {
                let mut s = std::fs::read(root.join(rel)).unwrap();
                s.extend_from_slice(text.as_bytes());
                put(root, rel, &s);
            }
            Edit::ExternalRoot(dir) => {
                #[cfg(unix)]
                {
                    let moved = f.outside.path().join(dir);
                    std::fs::rename(root.join(dir), &moved).unwrap();
                    std::os::unix::fs::symlink(&moved, root.join(dir)).unwrap();
                }
                #[cfg(not(unix))]
                {
                    let _ = dir;
                    return None;
                }
            }
            Edit::Unreadable(rel) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let p = root.join(rel);
                    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
                    if std::fs::read(&p).is_ok() {
                        // Running as root: the file stays readable, so the case cannot be built.
                        return None;
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = rel;
                    return None;
                }
            }
            Edit::ExternalLink(rel) => {
                #[cfg(unix)]
                {
                    let target = f.outside.path().join("secret.md");
                    std::fs::write(&target, "schemaVersion 9.99\n").unwrap();
                    let _ = std::fs::remove_file(root.join(rel));
                    std::os::unix::fs::symlink(&target, root.join(rel)).unwrap();
                }
                #[cfg(not(unix))]
                {
                    let _ = rel;
                    return None;
                }
            }
        }
    }
    Some(f)
}

fn check_case(case: &Case, problems: &[String], who: &str) {
    match case.expect {
        None => assert!(problems.is_empty(), "{who}, {}: {problems:#?}", case.name),
        Some(m) => assert!(
            problems.iter().any(|p| p.contains(m)),
            "{who}, {}: expected '{m}' in {problems:#?}",
            case.name
        ),
    }
}

#[test]
fn checker_handles_every_case() {
    for case in CASES {
        let Some(f) = fixture(case) else { continue };
        check_case(case, &check_tree(f.tree.path(), "1.49"), "rust");
    }
}

/// The CI script gives the same verdict on every fixture, without shell arithmetic errors.
#[cfg(unix)]
#[test]
fn script_agrees_on_every_case() {
    use std::process::Command;
    let script = Path::new(ROOT).join("scripts/check-schema-version.sh");
    // Each case has its own temporary tree, so the script runs on all of them in parallel.
    std::thread::scope(|scope| {
        let handles: Vec<_> = CASES
            .iter()
            .map(|case| {
                let script = &script;
                scope.spawn(move || {
                    let Some(f) = fixture(case) else { return };
                    let dir = f.tree.path().join("scripts");
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::copy(script, dir.join("check-schema-version.sh")).unwrap();
                    let out = Command::new("bash")
                        .arg(dir.join("check-schema-version.sh"))
                        .output()
                        .unwrap();
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let mut problems: Vec<String> = stderr
                        .lines()
                        .filter_map(|l| l.strip_prefix("schema-version: "))
                        .filter(|l| !l.starts_with("FAILED"))
                        .map(str::to_string)
                        .collect();
                    let expected_code = if case.expect.is_some() { 1 } else { 0 };
                    assert_eq!(
                        out.status.code(),
                        Some(expected_code),
                        "script, {}: {stderr}",
                        case.name
                    );
                    assert!(
                        !stderr.contains("syntax error") && !stderr.contains("value too great"),
                        "script, {}: {stderr}",
                        case.name
                    );
                    check_case(case, &problems, "script");
                    // Same set of problems as the Rust checker. Rust adds the OS error after
                    // "cannot read"; the script reports only the fact.
                    let mut rust: Vec<String> = check_tree(f.tree.path(), "1.49")
                        .into_iter()
                        .map(|p| match p.find(": cannot read: ") {
                            Some(i) => format!("{}: cannot read", &p[..i]),
                            None => p,
                        })
                        .collect();
                    rust.sort();
                    problems.sort();
                    assert_eq!(problems, rust, "rust and script disagree on {}", case.name);
                })
            })
            .collect();
        let failed = handles
            .into_iter()
            .map(|h| h.join())
            .filter(Result::is_err)
            .count();
        assert_eq!(failed, 0, "{failed} case(s) failed; see the panics above");
    });
}
