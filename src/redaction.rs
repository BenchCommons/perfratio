//! `--redact-command-line`: what a shared output may reveal about the benchmarked commands
//! (`docs/specs/command-line-redaction.md`, #445, #22 M3).
//!
//! The functions here work on strings and results, without the CLI definition, so the exports
//! and the verdict can use them. The redaction of the command line itself is
//! `export::metadata::redact_command_line`.

use std::collections::{BTreeMap, HashMap};

use crate::benchmark::benchmark_result::BenchmarkResult;
use crate::environment::{is_secret_key, REDACTED};
use crate::validation::sha256_hex;

/// Whether `name` can be the name of a shell variable assignment (`NAME=value`)
pub(crate) fn is_assignment_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A benchmarked command: leading `NAME=value` words (environment assignments) have their value
/// redacted, the first word without `=` (the program) is kept, every later word becomes one
/// `[redacted]`. A command that is only its program word is unchanged, and so is a redacted one.
pub fn command_text(value: &str) -> String {
    let mut words = value.split_whitespace();
    let mut kept = Vec::new();
    let mut redacted = false;
    for word in words.by_ref() {
        match word.split_once('=') {
            Some((name, _)) if is_assignment_name(name) => {
                kept.push(format!("{name}={REDACTED}"));
                redacted = true;
            }
            _ => {
                kept.push(word.to_string());
                break;
            }
        }
    }
    if words.next().is_some() {
        kept.push(REDACTED.to_string());
        redacted = true;
    }
    if redacted {
        kept.join(" ")
    } else {
        value.to_string()
    }
}

/// Free text that the user chose (`--command-name`): a word `KEY=VALUE` whose key names a secret
/// ([`is_secret_key`]) keeps the key and loses the value. Everything else stays readable.
pub fn name_text(value: &str) -> String {
    value
        .split(' ')
        .map(|word| match word.split_once('=') {
            Some((key, _)) if is_secret_key(key) => format!("{key}={REDACTED}"),
            _ => word.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The file name of a path (`/home/me/bin/plugin` becomes `plugin`); the text itself if it has none.
pub(crate) fn file_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map_or_else(|| path.to_string(), |n| n.to_string_lossy().into_owned())
}

/// `--shell`: the file name of the executable stays (`/usr/bin/bash --norc` becomes
/// `bash [redacted]`; `none` and `default` are unchanged).
pub fn shell_text(value: &str) -> String {
    let mut words = value.split_whitespace();
    let Some(program) = words.next() else {
        return value.to_string();
    };
    let program = file_name(program);
    if words.next().is_some() {
        format!("{program} {REDACTED}")
    } else {
        program
    }
}

/// `sha256:<hex>` of a command as `results[].command` has it without redaction. It is what
/// `--compare` matches on, so that a redacted export can still be a baseline.
pub fn command_hash(command: &str) -> String {
    format!("sha256:{}", sha256_hex(command.as_bytes()))
}

fn replace_values(text: String, secrets: &[&str]) -> String {
    secrets
        .iter()
        .filter(|s| !s.is_empty())
        .fold(text, |text, s| text.replace(s, REDACTED))
}

/// A copy of `result` for a shared output: `command` and `command_with_unused_parameters`
/// redacted ([`command_text`], or [`name_text`] for a `--command-name`), the value of a
/// parameter whose name is secret replaced everywhere, and `command_hash` set (an existing one,
/// of an imported redacted export, is kept).
pub fn result(result: &BenchmarkResult) -> BenchmarkResult {
    let mut out = result.clone();
    if out.command_hash.is_none() {
        out.command_hash = Some(command_hash(&result.command));
    }
    let secrets: Vec<&str> = result
        .parameters
        .iter()
        .filter(|(name, _)| is_secret_key(name))
        .map(|(_, value)| value.as_str())
        .collect();
    let text = |value: &str| {
        let redacted = if result.command_is_name {
            name_text(value)
        } else {
            command_text(value)
        };
        replace_values(redacted, &secrets)
    };
    out.command = text(&result.command);
    out.command_with_unused_parameters = text(&result.command_with_unused_parameters);
    out.shell = out.shell.as_deref().map(shell_text);
    for (name, value) in out.parameters.iter_mut() {
        if is_secret_key(name) {
            *value = REDACTED.to_string();
        }
    }
    if let Some(per_run) = out.per_run_parameters.as_mut() {
        for (name, values) in per_run.values.iter_mut() {
            if is_secret_key(name) {
                values.iter_mut().for_each(|v| *v = REDACTED.to_string());
            }
        }
        per_run.stats.retain(|name, _| !is_secret_key(name));
    }
    out
}

/// [`result`] for a list
pub fn results(results: &[BenchmarkResult]) -> Vec<BenchmarkResult> {
    results.iter().map(result).collect()
}

/// Original command to redacted command, for the sections that name commands
/// (`perfratio.compare`, the verdict).
pub struct CommandMap(HashMap<String, String>);

impl CommandMap {
    pub fn new<'a>(results: impl IntoIterator<Item = &'a BenchmarkResult>) -> Self {
        CommandMap(
            results
                .into_iter()
                .map(|r| (r.command.clone(), result(r).command))
                .collect(),
        )
    }

    /// The redacted command; a command that no result has is treated as a command, not a name.
    pub fn apply(&self, command: &str) -> String {
        self.0
            .get(command)
            .cloned()
            .unwrap_or_else(|| command_text(command))
    }

    /// Redact every string under a `command` key of a JSON document, at any depth.
    pub fn redact_json(&self, value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, value) in map.iter_mut() {
                    match value {
                        serde_json::Value::String(s) if key == "command" => {
                            *s = self.apply(s);
                        }
                        _ => self.redact_json(value),
                    }
                }
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(|v| self.redact_json(v)),
            _ => {}
        }
    }
}

/// `perfratio.labels` of a shared output
pub fn labels(labels: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    labels
        .iter()
        .map(|(k, v)| {
            let v = if is_secret_key(k) { REDACTED } else { v };
            (k.clone(), v.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_text_keeps_the_program_only() {
        assert_eq!(command_text("sleep"), "sleep");
        assert_eq!(
            command_text("curl -H 'Authorization: x' url"),
            "curl [redacted]"
        );
        assert_eq!(
            command_text("TOKEN=a curl u"),
            "TOKEN=[redacted] curl [redacted]"
        );
        assert_eq!(command_text("curl [redacted]"), "curl [redacted]");
    }

    #[test]
    fn name_text_hides_secret_assignments_only() {
        assert_eq!(name_text("parse large file"), "parse large file");
        assert_eq!(name_text("api_key=abc run"), "api_key=[redacted] run");
        assert_eq!(name_text("cache_key=abc run"), "cache_key=abc run");
    }

    #[test]
    fn shell_text_keeps_the_executable_name() {
        assert_eq!(shell_text("/home/me/bin/zsh"), "zsh");
        assert_eq!(
            shell_text("/usr/bin/bash --rcfile /home/me/x"),
            "bash [redacted]"
        );
        assert_eq!(shell_text("none"), "none");
    }

    #[test]
    fn result_gets_a_stable_hash_and_hides_secret_parameters() {
        let r = BenchmarkResult {
            command: "curl -H token abc".into(),
            command_with_unused_parameters: "curl -H token abc".into(),
            parameters: [("token".to_string(), "abc".to_string())].into(),
            shell: Some("/usr/bin/bash --rcfile /home/me/rc".into()),
            ..Default::default()
        };
        let red = result(&r);
        assert_eq!(red.command, "curl [redacted]");
        assert_eq!(red.command_hash, Some(command_hash("curl -H token abc")));
        assert_eq!(red.parameters["token"], "[redacted]");
        assert_eq!(red.shell.as_deref(), Some("bash [redacted]"));
        // idempotent: a redacted export imported and redacted again keeps its hash
        assert_eq!(result(&red).command_hash, red.command_hash);
    }
}
