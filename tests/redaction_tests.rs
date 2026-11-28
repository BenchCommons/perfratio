//! `--redact-command-line` (#445): the commands of a shared output, `--compare` with a redacted
//! baseline, the evidence bundle and the verdict. `docs/specs/command-line-redaction.md`.

mod common;
use common::perfratio;

use serde_json::Value;
use std::fs;
use std::path::Path;

/// A benchmarked command (debug mode simulates `sleep <seconds>`; the rest are ignored
/// arguments) whose last word is a secret.
const SECRET_COMMAND: &str = "sleep 0.1 0 0 1000 hunter2";

fn read(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn export(dir: &Path, name: &str, args: &[&str]) -> Value {
    let path = dir.join(name);
    perfratio()
        .args(["--debug-mode", "--runs=5"])
        .args(args)
        .arg("--export-json")
        .arg(&path)
        .assert()
        .success();
    read(&path)
}

#[test]
fn results_are_redacted_with_the_option_and_readable_without() {
    let dir = tempfile::tempdir().unwrap();
    let plain = export(dir.path(), "plain.json", &[SECRET_COMMAND]);
    assert_eq!(plain["results"][0]["command"], SECRET_COMMAND);
    assert!(plain["results"][0].get("command_hash").is_none());

    let json = export(
        dir.path(),
        "redacted.json",
        &["--redact-command-line", SECRET_COMMAND],
    );
    assert!(!json.to_string().contains("hunter2"), "{json}");
    assert_eq!(json["results"][0]["command"], "sleep [redacted]");
    assert_eq!(
        json["results"][0]["command_hash"],
        perfratio::redaction::command_hash(SECRET_COMMAND)
    );
    assert_eq!(json["schemaVersion"], "1.49");
}

#[test]
fn ordinary_arguments_stay_readable_next_to_redacted_ones() {
    let dir = tempfile::tempdir().unwrap();
    let json = export(
        dir.path(),
        "out.json",
        &[
            "--redact-command-line",
            "--warmup",
            "1",
            "--label",
            "env=ci",
            "--label",
            "api_token=hunter2",
            "--meta",
            "compiler=gcc",
            "-n",
            "load api_key=hunter2 fast",
            "-L",
            "token",
            "hunter2,other",
            "-L",
            "size",
            "10,20",
            "sleep 0.01 0 0 1000 {token} {size}",
        ],
    );
    let text = json.to_string();
    assert!(!text.contains("hunter2"), "{text}");
    assert!(!text.contains("other"), "{text}");
    let line: Vec<&str> = json["perfratio"]["command_line"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    for kept in [
        "--runs=5",
        "--warmup",
        "1",
        "env=ci",
        "compiler=gcc",
        "size",
        "10,20",
        "load api_key=[redacted] fast",
        "api_token=[redacted]",
    ] {
        assert!(line.contains(&kept), "{kept} missing from {line:?}");
    }
    assert_eq!(json["perfratio"]["labels"]["env"], "ci");
    assert_eq!(json["perfratio"]["labels"]["api_token"], "[redacted]");
    let first = &json["results"][0];
    assert_eq!(first["command"], "load api_key=[redacted] fast");
    assert_eq!(first["parameters"]["token"], "[redacted]");
    assert_eq!(first["parameters"]["size"], "10");
}

#[test]
fn compare_works_with_a_redacted_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let baseline = dir.path().join("baseline.json");
    let verdict = dir.path().join("verdict.json");
    let args = ["--redact-command-line", "-n", "app", SECRET_COMMAND];
    let base = export(dir.path(), "baseline.json", &args);
    assert!(!base.to_string().contains("hunter2"));

    // Same commands: matched through the hash, not reported as new or removed
    perfratio()
        .args([
            "--debug-mode",
            "--runs=5",
            "--fail-if-regressed=5%",
            "--compare",
        ])
        .arg(&baseline)
        .arg("--verdict-json")
        .arg(&verdict)
        .args(["--redact-command-line", "-n", "app", SECRET_COMMAND])
        .assert()
        .success();
    let doc = read(&verdict);
    assert_eq!(doc["commands"].as_array().unwrap().len(), 1);
    assert_eq!(doc["new"], serde_json::json!([]));
    assert_eq!(doc["removed"], serde_json::json!([]));
    assert!(!doc.to_string().contains("hunter2"), "{doc}");

    // A slowdown of the same command is found
    perfratio()
        .args([
            "--debug-mode",
            "--runs=5",
            "--fail-if-regressed=5%",
            "--compare",
        ])
        .arg(&baseline)
        .args(["-n", "app", "sleep 0.2 0 0 1000 hunter2"])
        .assert()
        .code(3);
}

#[test]
fn compare_matches_unnamed_commands_through_the_hash() {
    let dir = tempfile::tempdir().unwrap();
    let baseline = dir.path().join("baseline.json");
    // Two commands that read the same once redacted stay two results
    let second = "sleep 0.05 0 0 1000 hunter2";
    let base = export(
        dir.path(),
        "baseline.json",
        &["--redact-command-line", SECRET_COMMAND, second],
    );
    assert_eq!(base["results"][0]["command"], "sleep [redacted]");
    assert_eq!(base["results"][1]["command"], "sleep [redacted]");
    assert_ne!(
        base["results"][0]["command_hash"],
        base["results"][1]["command_hash"]
    );
    let verdict = dir.path().join("verdict.json");
    perfratio()
        .args(["--debug-mode", "--runs=5", "--compare"])
        .arg(&baseline)
        .arg("--verdict-json")
        .arg(&verdict)
        .args([SECRET_COMMAND, second])
        .assert()
        .success();
    let doc = read(&verdict);
    assert_eq!(doc["commands"].as_array().unwrap().len(), 2);
    assert_eq!(doc["new"], serde_json::json!([]));
    assert_eq!(doc["removed"], serde_json::json!([]));
}

#[test]
fn an_old_baseline_without_the_hash_still_matches() {
    let dir = tempfile::tempdir().unwrap();
    let baseline = dir.path().join("baseline.json");
    let base = export(dir.path(), "baseline.json", &[SECRET_COMMAND]);
    assert!(base["results"][0].get("command_hash").is_none());
    perfratio()
        .args([
            "--debug-mode",
            "--runs=5",
            "--fail-if-regressed=5%",
            "--compare",
        ])
        .arg(&baseline)
        .arg(SECRET_COMMAND)
        .assert()
        .success();
}

#[test]
fn the_bundle_has_no_secret_and_keeps_ordinary_arguments() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("bundle");
    perfratio()
        .args(["--debug-mode", "--runs", "3", "--redact-command-line"])
        .args([
            "--label",
            "password=hunter2",
            "--label",
            "env=ci",
            "--meta",
            "api_key=hunter2",
            "--prepare",
            "sleep 0.01 0 0 1000 hunter2",
            "-n",
            "named secret_token=hunter2",
            "-L",
            "token",
            "hunter2",
        ])
        .arg("--evidence")
        .arg(&dir)
        .args([SECRET_COMMAND, "sleep 0.05 0 0 1000 {token}"])
        .assert()
        .success();
    for entry in fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("hunter2"), "{}", path.display());
    }
    let command = read(&dir.join("command.json"));
    let argv = command["argv"].to_string();
    assert!(argv.contains("\"--runs\""), "{argv}");
    assert!(argv.contains("\"env=ci\""), "{argv}");
    assert_eq!(command["labels"]["env"], "ci");
    assert_eq!(command["labels"]["password"], "[redacted]");
    let results = read(&dir.join("results.json"));
    assert_eq!(
        results["results"][0]["command"],
        "named secret_token=[redacted]"
    );
    assert!(results["results"][0]["command_hash"].is_string());
    // the manifest hashes the redacted files
    perfratio()
        .arg("--verify-evidence")
        .arg(&dir)
        .assert()
        .success();
}

#[test]
fn csv_and_markdown_exports_are_redacted_too() {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("out.csv");
    let md = dir.path().join("out.md");
    perfratio()
        .args([
            "--debug-mode",
            "--runs=3",
            "--redact-command-line",
            "--label",
            "token=hunter2",
        ])
        .arg("--export-csv")
        .arg(&csv)
        .arg("--export-markdown")
        .arg(&md)
        .arg(SECRET_COMMAND)
        .assert()
        .success();
    for path in [csv, md] {
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("hunter2"), "{}: {text}", path.display());
        assert!(text.contains("sleep"), "{}", path.display());
    }
}
