//! `--verdict-json` (#386): the verdict document of a `--compare` run. The mock executor
//! (`--debug-mode`) simulates `sleep <seconds> [user] [system] [memory]`, so a baseline and a
//! current run can differ in wall time and memory independently.

mod common;
use common::perfratio;

use jsonschema::error::ValidationErrorKind;
use predicates::prelude::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn baseline(dir: &Path) -> PathBuf {
    let path = dir.join("baseline.json");
    perfratio()
        .args(["--debug-mode", "--runs=5", "--style=none", "--export-json"])
        .arg(&path)
        .args([
            "-n",
            "app",
            "sleep 0.1 0 0 1000",
            "-n",
            "other",
            "sleep 0.05 0 0 1000",
        ])
        .assert()
        .success();
    path
}

/// Verdict of a run of `app` and `other` against the baseline, with extra options.
fn verdict(app: &str, other: &str, extra: &[&str]) -> (Value, assert_cmd::assert::Assert) {
    let dir = tempfile::tempdir().unwrap();
    let base = baseline(dir.path());
    let out = dir.path().join("verdict.json");
    let assert = perfratio()
        .args(["--debug-mode", "--runs=5", "--style=none", "--compare"])
        .arg(&base)
        .arg("--verdict-json")
        .arg(&out)
        .args(extra)
        .args(["-n", "app", app, "-n", "other", other])
        .assert();
    let document = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    (document, assert)
}

fn metric<'a>(doc: &'a Value, command: &str, name: &str) -> &'a Value {
    doc["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["command"] == command)
        .unwrap_or_else(|| panic!("no command {command}"))["metrics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["metric"] == name)
        .unwrap_or_else(|| panic!("no metric {name}"))
}

fn command<'a>(doc: &'a Value, name: &str) -> &'a Value {
    doc["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["command"] == name)
        .unwrap()
}

const SAME_APP: &str = "sleep 0.1 0 0 1000";
const SAME_OTHER: &str = "sleep 0.05 0 0 1000";

#[test]
fn an_unchanged_run_is_unchanged() {
    let (doc, assert) = verdict(SAME_APP, SAME_OTHER, &[]);
    assert.success();
    assert_eq!(doc["verdictVersion"], "1.1");
    assert_eq!(doc["verdict"], "unchanged");
    assert_eq!(doc["summary"]["unchanged"], 2);
    let wall = metric(&doc, "app", "wall");
    assert_eq!(wall["assessment"], "unchanged");
    assert_eq!(wall["change"], 0.0);
    assert_eq!(wall["direction"], "lower_is_better");
    assert_eq!(wall["runs"], json!({"baseline": 5, "current": 5}));
    assert!(doc.get("gate").is_none());
}

#[test]
fn the_first_key_is_the_version() {
    let dir = tempfile::tempdir().unwrap();
    let base = baseline(dir.path());
    let out = dir.path().join("v.json");
    perfratio()
        .args(["--debug-mode", "--runs=5", "--style=none", "--compare"])
        .arg(&base)
        .arg("--verdict-json")
        .arg(&out)
        .arg("sleep 0.1")
        .assert()
        .success();
    let text = std::fs::read_to_string(&out).unwrap();
    assert!(
        text.starts_with("{\n  \"verdictVersion\": \"1.1\","),
        "{text}"
    );
}

#[test]
fn a_faster_command_is_improved_with_its_uncertainty() {
    let (doc, assert) = verdict("sleep 0.05 0 0 1000", SAME_OTHER, &[]);
    assert.success();
    assert_eq!(doc["verdict"], "improved");
    let wall = metric(&doc, "app", "wall");
    assert_eq!(wall["assessment"], "improved");
    assert!((wall["change"].as_f64().unwrap() + 0.5).abs() < 1e-9);
    assert!(wall["ci_low"].as_f64().unwrap() <= wall["change"].as_f64().unwrap());
    assert!(wall["ci_high"].as_f64().unwrap() >= wall["change"].as_f64().unwrap());
    assert!(wall["p_value"].as_f64().unwrap() < 0.05);
    assert_eq!(command(&doc, "app")["verdict"], "improved");
    assert_eq!(command(&doc, "other")["verdict"], "unchanged");
    assert_eq!(doc["summary"]["improved"], 1);
}

#[test]
fn a_slower_command_is_regressed() {
    let (doc, assert) = verdict("sleep 0.2 0 0 1000", SAME_OTHER, &[]);
    assert.success();
    assert_eq!(doc["verdict"], "regressed");
    assert_eq!(metric(&doc, "app", "wall")["assessment"], "regressed");
}

#[test]
fn faster_but_hungrier_is_a_trade_off() {
    let (doc, assert) = verdict("sleep 0.05 0 0 2000", SAME_OTHER, &[]);
    assert.success();
    assert_eq!(metric(&doc, "app", "wall")["assessment"], "improved");
    assert_eq!(metric(&doc, "app", "memory")["assessment"], "regressed");
    assert_eq!(command(&doc, "app")["verdict"], "trade_off");
    assert_eq!(doc["verdict"], "trade_off");
    assert_eq!(doc["summary"]["trade_off"], 1);
}

#[test]
fn a_budget_that_fails_is_in_the_gate_and_the_file_is_still_written() {
    let (doc, assert) = verdict(
        "sleep 0.2 0 0 1000",
        SAME_OTHER,
        &["--budget", "wall=+5%", "--budget", "memory<=2000"],
    );
    assert
        .code(3)
        .stderr(predicate::str::contains("budget(s) failed"));
    assert_eq!(doc["gate"]["verdict"], "fail");
    assert_eq!(doc["gate"]["failures"], 1);
    let budgets = command(&doc, "app")["budgets"].as_array().unwrap();
    assert_eq!(budgets.len(), 2);
    let wall = budgets.iter().find(|b| b["metric"] == "wall").unwrap();
    assert_eq!(wall["verdict"], "fail");
    let memory = budgets.iter().find(|b| b["metric"] == "memory").unwrap();
    assert_eq!(memory["verdict"], "pass");
}

#[test]
fn a_passing_gate_and_budgets_of_unmatched_commands() {
    let (doc, assert) = verdict(SAME_APP, SAME_OTHER, &["--budget", "memory<=2000"]);
    assert.success();
    assert_eq!(doc["gate"]["verdict"], "pass");
    assert_eq!(doc["gate"]["failures"], 0);
    assert!(doc["gate"].get("other_budgets").is_none());

    let dir = tempfile::tempdir().unwrap();
    let base = baseline(dir.path());
    let out = dir.path().join("v.json");
    perfratio()
        .args(["--debug-mode", "--runs=5", "--style=none", "--compare"])
        .arg(&base)
        .arg("--verdict-json")
        .arg(&out)
        .args([
            "--budget",
            "memory<=2000",
            "-n",
            "added",
            "sleep 0.05 0 0 10",
        ])
        .assert()
        .success();
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(doc["new"], json!(["added"]));
    assert_eq!(doc["removed"], json!(["app", "other"]));
    assert_eq!(doc["commands"], json!([]));
    assert_eq!(doc["verdict"], "not_evaluated");
    assert_eq!(doc["gate"]["other_budgets"][0]["command"], "added");
}

#[test]
fn too_few_runs_are_inconclusive_not_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let base = baseline(dir.path());
    let out = dir.path().join("v.json");
    perfratio()
        .args(["--debug-mode", "--runs=2", "--style=none", "--compare"])
        .arg(&base)
        .arg("--verdict-json")
        .arg(&out)
        .args(["-n", "app", "sleep 0.2 0 0 1000"])
        .assert()
        .success();
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    let wall = metric(&doc, "app", "wall");
    assert_eq!(wall["assessment"], "inconclusive");
    assert_eq!(wall["reason"], "too_few_runs");
    assert_eq!(doc["verdict"], "inconclusive");
}

#[test]
fn a_metric_missing_on_one_side_is_not_evaluated() {
    // the baseline was measured without --energy
    let (doc, assert) = verdict(SAME_APP, SAME_OTHER, &["--energy"]);
    assert.success();
    let energy = metric(&doc, "app", "energy");
    assert_eq!(energy["assessment"], "not_evaluated");
    assert_eq!(energy["reason"], "unavailable_in_baseline");
    assert!(energy.get("change").is_none());
    assert!(energy["current"].as_f64().is_some());
    // it does not hide the other metrics
    assert_eq!(metric(&doc, "app", "wall")["assessment"], "unchanged");
    assert_eq!(doc["verdict"], "unchanged");
}

#[test]
fn the_noise_threshold_decides_what_counts_as_a_change() {
    let (doc, assert) = verdict(
        "sleep 0.05 0 0 1000",
        SAME_OTHER,
        &["--noise-threshold", "60%"],
    );
    assert.success();
    assert_eq!(metric(&doc, "app", "wall")["assessment"], "unchanged");
    assert_eq!(doc["settings"]["noise_threshold"], 0.6);
}

#[test]
fn verdict_json_needs_compare() {
    perfratio()
        .args([
            "--debug-mode",
            "--verdict-json",
            "/tmp/never.json",
            "sleep 0.1",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--compare"));
}

#[test]
fn the_document_matches_its_schema() {
    let schema: Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/docs/schema/verdict.schema.json"
        ))
        .unwrap(),
    )
    .unwrap();
    // strict copy: a field the schema does not describe fails
    fn strict(v: &mut Value) {
        match v {
            Value::Object(map) => {
                if map.contains_key("properties") && !map.contains_key("additionalProperties") {
                    map.insert("additionalProperties".into(), json!(false));
                }
                map.values_mut().for_each(strict);
            }
            Value::Array(items) => items.iter_mut().for_each(strict),
            _ => {}
        }
    }
    let mut strict_schema = schema.clone();
    strict(&mut strict_schema);
    let validator = jsonschema::validator_for(&strict_schema).unwrap();
    for (app, extra) in [
        ("sleep 0.05 0 0 2000", vec!["--budget", "wall=+5%"]),
        (SAME_APP, vec!["--equivalence-margin", "5%"]),
        (
            "sleep 0.2 0 0 1000",
            vec!["--budget", "memory<=2000", "--on-unavailable", "skip"],
        ),
    ] {
        let (doc, _) = verdict(app, SAME_OTHER, &extra);
        let errors: Vec<String> = validator.iter_errors(&doc).map(|e| e.to_string()).collect();
        assert!(errors.is_empty(), "{errors:?}\n{doc:#}");
    }
}

/// The 1.1 schema with the additions of 1.1 taken out: what a 1.0 reader was promised.
fn schema_without_1_1_additions() -> Value {
    let mut schema: Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/docs/schema/verdict.schema.json"
        ))
        .unwrap(),
    )
    .unwrap();
    schema["properties"]["verdictVersion"] = json!({ "enum": ["1.0", "1.1"] });
    let new_keys = ["run_id", "started_at", "baseline_file"];
    for key in new_keys {
        schema["properties"].as_object_mut().unwrap().remove(key);
    }
    schema["required"]
        .as_array_mut()
        .unwrap()
        .retain(|k| !new_keys.contains(&k.as_str().unwrap()));
    schema
}

#[test]
fn a_1_0_file_is_valid_against_the_schema_minus_the_1_1_additions() {
    // Additive compatibility: every key and type of 1.0 is unchanged in the 1.1 schema.
    let fixture: Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/verdict-1.0.json"
        ))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(fixture["verdictVersion"], "1.0");
    // the fixture is valid against the real 1.0 schema (ce8f6d1)
    let real_1_0: Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/verdict-1.0.schema.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let validator = jsonschema::validator_for(&real_1_0).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(&fixture)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    // and against the 1.1 schema minus its additions
    let schema = schema_without_1_1_additions();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(&fixture)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    // the 1.1 schema as published rejects it only for the version and the new required keys
    let published: Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/docs/schema/verdict.schema.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let strict = jsonschema::validator_for(&published).unwrap();
    let new_keys = ["run_id", "started_at", "baseline_file"];
    let unexpected: Vec<String> = strict
        .iter_errors(&fixture)
        .filter(|e| {
            let path = e.instance_path().to_string();
            let version_pin = path == "/verdictVersion"
                && matches!(e.kind(), ValidationErrorKind::Constant { .. });
            let new_key_missing = path.is_empty()
                && matches!(e.kind(), ValidationErrorKind::Required { property }
                    if property.as_str().is_some_and(|p| new_keys.contains(&p)));
            !(version_pin || new_key_missing)
        })
        .map(|e| format!("{}: {e}", e.instance_path()))
        .collect();
    assert!(unexpected.is_empty(), "{unexpected:?}");
}

#[test]
fn a_1_1_document_is_valid_for_a_1_0_reader() {
    // Dropping the keys added in 1.1 leaves a document a 1.0 reader understands.
    let (mut doc, assert) = verdict(SAME_APP, SAME_OTHER, &[]);
    assert.success();
    let object = doc.as_object_mut().unwrap();
    for key in ["run_id", "started_at", "baseline_file"] {
        assert!(object.remove(key).is_some(), "{key}");
    }
    let validator = jsonschema::validator_for(&schema_without_1_1_additions()).unwrap();
    let errors: Vec<String> = validator.iter_errors(&doc).map(|e| e.to_string()).collect();
    assert!(errors.is_empty(), "{errors:?}");
}

/// Keys of a pretty-printed document in file order, as `path -> keys` (arrays do not add a level).
/// Keys of several array elements are concatenated, not deduplicated.
fn keys_by_parent(text: &str) -> Vec<(String, Vec<String>)> {
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix('"') else {
            continue;
        };
        let Some((key, after)) = rest.split_once("\": ") else {
            continue;
        };
        let indent = line.len() - trimmed.len();
        while stack.last().is_some_and(|(i, _)| *i >= indent) {
            stack.pop();
        }
        let parent: Vec<&str> = stack.iter().map(|(_, k)| k.as_str()).collect();
        let parent = parent.join("/");
        match groups.iter_mut().find(|(p, _)| *p == parent) {
            Some((_, keys)) => keys.push(key.to_string()),
            None => groups.push((parent, vec![key.to_string()])),
        }
        if after == "{" || after == "[" {
            stack.push((indent, key.to_string()));
        }
    }
    groups
}

/// True when `expected` appears in `actual` in this relative order (other keys may sit between).
fn is_subsequence(expected: &[&str], actual: &[&str]) -> bool {
    let mut rest = actual.iter();
    expected.iter().all(|e| rest.any(|a| a == e))
}

fn written_text(extra: &[&str]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let base = baseline(dir.path());
    let out = dir.path().join("v.json");
    perfratio()
        .args(["--debug-mode", "--runs=5", "--style=none", "--compare"])
        .arg(&base)
        .arg("--verdict-json")
        .arg(&out)
        .args(extra)
        .args(["-n", "app", SAME_APP, "-n", "other", SAME_OTHER])
        .assert()
        .success();
    std::fs::read_to_string(&out).unwrap()
}

#[test]
fn serialization_is_deterministic_for_every_key() {
    let extra = ["--budget", "wall=+5%", "--equivalence-margin", "5%"];
    let first = keys_by_parent(&written_text(&extra));
    let second = keys_by_parent(&written_text(&extra));
    assert_eq!(first, second);
    let order = |path: &str| -> Vec<&str> {
        first
            .iter()
            .find(|(p, _)| p == path)
            .unwrap_or_else(|| panic!("no keys under {path:?}: {first:?}"))
            .1
            .iter()
            .map(String::as_str)
            .collect()
    };
    let known = |path: &str, keys: &[&str]| {
        let actual = order(path);
        assert!(
            is_subsequence(keys, &actual),
            "{path:?}: {keys:?} is not in order within {actual:?}"
        );
    };
    known(
        "",
        &[
            "verdictVersion",
            "tool",
            "run_id",
            "started_at",
            "baseline",
            "baseline_file",
            "settings",
            "verdict",
            "summary",
            "gate",
            "commands",
            "new",
            "removed",
        ],
    );
    known("tool", &["name", "version"]);
    known(
        "settings",
        &[
            "estimator",
            "confidence_level",
            "significance_level",
            "noise_threshold",
            "equivalence_margin",
        ],
    );
    known(
        "summary",
        &[
            "improved",
            "regressed",
            "trade_off",
            "unchanged",
            "inconclusive",
            "not_evaluated",
        ],
    );
    known("gate", &["verdict", "failures", "on_unavailable"]);
    known("commands", &["command", "verdict", "metrics", "budgets"]);
    known("commands/metrics", &["metric", "direction", "assessment"]);
    known("commands/metrics/runs", &["baseline", "current"]);
    known("commands/budgets", &["command", "metric", "kind", "op"]);
}

#[test]
fn equivalence_is_reported_with_a_margin() {
    let (doc, assert) = verdict(SAME_APP, SAME_OTHER, &["--equivalence-margin", "5%"]);
    assert.success();
    let wall = metric(&doc, "app", "wall");
    assert_eq!(wall["assessment"], "equivalent");
    assert!(wall["equivalence_p_value"].as_f64().unwrap() < 0.05);
    assert_eq!(doc["verdict"], "unchanged");
}

#[test]
fn the_verdict_has_a_run_identity_and_the_baseline_file_name() {
    let (first, assert) = verdict(SAME_APP, SAME_OTHER, &[]);
    assert.success();
    let (second, _) = verdict(SAME_APP, SAME_OTHER, &[]);
    let id = first["run_id"].as_str().unwrap();
    assert!(!id.is_empty());
    assert_ne!(first["run_id"], second["run_id"]);
    let started = first["started_at"].as_str().unwrap();
    assert!(started.ends_with('Z') && started.len() == 20, "{started}");
    // 1.0 meaning kept: `baseline` is the path as given; `baseline_file` is the name only
    assert_eq!(first["baseline_file"], "baseline.json");
    let path = first["baseline"].as_str().unwrap();
    assert!(path.ends_with("baseline.json") && path.len() > "baseline.json".len());
}

#[test]
fn redact_command_line_reduces_baseline_to_the_file_name() {
    let (doc, assert) = verdict(SAME_APP, SAME_OTHER, &["--redact-command-line"]);
    assert.success();
    assert_eq!(doc["baseline"], "baseline.json");
    assert_eq!(doc["baseline_file"], "baseline.json");
}

#[test]
fn a_run_that_fails_early_does_not_leave_the_old_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let base = baseline(dir.path());
    let out = dir.path().join("verdict.json");
    std::fs::write(&out, r#"{"verdict":"old"}"#).unwrap();
    // The command fails: perfratio stops before it writes a verdict
    perfratio()
        .args(["--debug-mode", "--runs=5", "--style=none", "--compare"])
        .arg(&base)
        .arg("--verdict-json")
        .arg(&out)
        .args(["--", "false-command-that-does-not-exist"])
        .assert()
        .failure();
    assert!(!out.exists(), "the old verdict file is still there");
}

#[test]
fn a_bad_baseline_keeps_the_old_verdict_because_nothing_ran() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("verdict.json");
    std::fs::write(&out, "old").unwrap();
    perfratio()
        .args(["--debug-mode", "--compare"])
        .arg(dir.path().join("missing.json"))
        .arg("--verdict-json")
        .arg(&out)
        .arg("sleep 0.1")
        .assert()
        .failure();
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "old");
}

#[cfg(unix)]
#[test]
fn a_symlink_is_unlinked_and_its_target_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let base = baseline(dir.path());
    let target = dir.path().join("target.json");
    std::fs::write(&target, "precious").unwrap();
    let out = dir.path().join("verdict.json");
    std::os::unix::fs::symlink(&target, &out).unwrap();
    perfratio()
        .args(["--debug-mode", "--runs=5", "--style=none", "--compare"])
        .arg(&base)
        .arg("--verdict-json")
        .arg(&out)
        .args(["-n", "app", "sleep 0.1 0 0 1000"])
        .assert()
        .success();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "precious");
    assert!(!out.symlink_metadata().unwrap().file_type().is_symlink());
}

// A verdict path that is also an input or an export is refused before anything is removed or
// measured, so a failing run can't delete the baseline.
fn refuses_overlap(flag: &str, same: impl Fn(&Path) -> PathBuf, setup_input: bool) {
    let dir = tempfile::tempdir().unwrap();
    let base = baseline(dir.path());
    let (compare, shared) = if setup_input {
        (base.clone(), base.clone())
    } else {
        (base.clone(), dir.path().join("shared.json"))
    };
    let mut cmd = perfratio();
    cmd.args(["--debug-mode", "--runs=2", "--style=none", "--compare"])
        .arg(&compare);
    if flag != "compare" {
        cmd.arg(format!("--{flag}")).arg(&shared);
    }
    cmd.arg("--verdict-json")
        .arg(same(&shared))
        .args(["-n", "app", "sleep 0.1 0 0 1000"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("same file"));
    if setup_input {
        assert!(base.exists(), "the baseline was deleted");
    }
    assert!(!dir.path().join("shared.json").exists());
}

#[test]
fn verdict_path_equal_to_compare_is_refused() {
    refuses_overlap("compare", |p| p.to_path_buf(), true);
}

#[test]
fn verdict_path_equal_to_compare_with_failing_command_keeps_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let base = baseline(dir.path());
    let before = std::fs::read(&base).unwrap();
    perfratio()
        .args(["--runs=2", "--style=none", "--compare"])
        .arg(&base)
        .arg("--verdict-json")
        .arg(dir.path().join(".").join("baseline.json"))
        .args(["--", "false"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("same file"));
    assert_eq!(std::fs::read(&base).unwrap(), before);
}

#[test]
fn verdict_path_equal_to_import_json_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let base = baseline(dir.path());
    perfratio()
        .args(["--debug-mode", "--runs=2", "--style=none", "--compare"])
        .arg(&base)
        .arg("--import-json")
        .arg(&base)
        .arg("--verdict-json")
        .arg(&base)
        .args(["-n", "app", "sleep 0.1 0 0 1000"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("same file"));
    assert!(base.exists());
}

#[test]
fn verdict_path_equal_to_export_json_is_refused() {
    refuses_overlap("export-json", |p| p.to_path_buf(), false);
}

#[test]
fn verdict_path_equal_to_export_markdown_is_refused() {
    refuses_overlap("export-markdown", |p| p.to_path_buf(), false);
}

#[cfg(unix)]
#[test]
fn verdict_path_through_a_symlink_is_refused() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let base = baseline(dir.path());
    let link = dir.path().join("link.json");
    symlink(&base, &link).unwrap();
    // verdict is a symlink to the baseline
    perfratio()
        .args(["--debug-mode", "--runs=2", "--style=none", "--compare"])
        .arg(&base)
        .arg("--verdict-json")
        .arg(&link)
        .args(["-n", "app", "sleep 0.1 0 0 1000"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("same file"));
    assert!(base.exists());
    // the baseline is given through the symlink and the verdict directly
    perfratio()
        .args(["--debug-mode", "--runs=2", "--style=none", "--compare"])
        .arg(&link)
        .arg("--verdict-json")
        .arg(&base)
        .args(["-n", "app", "sleep 0.1 0 0 1000"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("same file"));
    // an export to a not yet existing file reached through a symlinked directory
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let dirlink = dir.path().join("dirlink");
    symlink(&real, &dirlink).unwrap();
    perfratio()
        .args(["--debug-mode", "--runs=2", "--style=none", "--compare"])
        .arg(&base)
        .arg("--export-json")
        .arg(real.join("out.json"))
        .arg("--verdict-json")
        .arg(dirlink.join("out.json"))
        .args(["-n", "app", "sleep 0.1 0 0 1000"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("same file"));
}

#[test]
fn distinct_verdict_path_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let base = baseline(dir.path());
    perfratio()
        .args(["--debug-mode", "--runs=2", "--style=none", "--compare"])
        .arg(&base)
        .arg("--export-json")
        .arg(dir.path().join("run.json"))
        .arg("--verdict-json")
        .arg(dir.path().join("verdict.json"))
        .args(["-n", "app", "sleep 0.1 0 0 1000"])
        .assert()
        .success();
}
