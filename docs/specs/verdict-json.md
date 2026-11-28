# Spec: Machine-readable verdicts (`--verdict-json`) and an MCP server for agents (#386)

**Issue:** #386. **Status:** `--verdict-json` implemented; the MCP server is **not** implemented and
waits for maintainer decisions (see "Questions"). Parent: #365. Related: #325 (budgets), #318,
#323 (effect size and noise threshold). Extends `compare-baseline.md` and `budgets.md`.

## Problem / Motivation
An agent that optimizes code runs a benchmark, compares it with a baseline and must decide:
keep the change, revert it, or measure more. Today it has to parse terminal tables or the large
measurement export and redo the statistics. It needs one small document with an answer per metric
(improved, regressed, unchanged, inconclusive), the size of the change with its uncertainty, a
trade-off call when one metric got better and another worse, and the result of the budgets.

## Contract

### CLI
```
--verdict-json <FILE>     requires --compare; writes the verdict document
```
The file is written after the measurement and the budgets are evaluated, also when a budget
fails (exit code 3 is unchanged) and also with `--style none`. Nothing is added to the terminal.
It does not change the measurement export or its `schemaVersion`.

### Document (`verdictVersion` 1.1)
`docs/schema/verdict.schema.json` is the schema; `tests/verdict_tests.rs` validates real output
against a strict copy of it. `verdictVersion` is the first key. Its own versioning follows the
export's rules (`output-schema-contract.md`): an added key or value of an open enum is MINOR,
removing or changing the meaning of one is MAJOR; consumers ignore unknown keys.

```jsonc
{
  "verdictVersion": "1.1",
  "tool": { "name": "perfratio", "version": "1.0.0" },
  "run_id": "18a3f0c2b1d4e5f6-1f4a-0",
  "started_at": "2026-05-01T12:00:00Z",
  "baseline": "results/baseline.json",
  "baseline_file": "baseline.json",
  "settings": { "estimator": "mean", "confidence_level": 0.95, "significance_level": 0.05,
                "noise_threshold": 0.01, "equivalence_margin": 0.05 /* optional */ },
  "verdict": "trade_off",
  "summary": { "improved": 0, "regressed": 0, "trade_off": 1, "unchanged": 1,
               "inconclusive": 0, "not_evaluated": 0 },
  "gate": { "verdict": "fail", "failures": 1, "on_unavailable": "warn",
            "other_budgets": [] },                      // only with budgets
  "commands": [
    { "command": "app", "verdict": "trade_off",
      "metrics": [
        { "metric": "wall", "direction": "lower_is_better", "assessment": "improved",
          "baseline": 0.1, "current": 0.05, "change": -0.5, "ci_low": -0.52, "ci_high": -0.48,
          "p_value": 0.0001, "runs": { "baseline": 5, "current": 5 } },
        { "metric": "memory", "assessment": "regressed", "...": "..." } ],
      "budgets": [ /* entries of perfratio.compare.budgets[] for this command */ ] } ],
  "new": [], "removed": []
}
```

**Run identity (new in 1.1, #22, audit L6).** `run_id` (string) differs between runs and
`started_at` (RFC 3339, UTC) is the start of the run. If perfratio fails before it writes the
file (a failing command, Ctrl-C), a verdict of an older run stays on disk; a script or agent
that records the time before it starts, or reads `run_id` from a second source, can tell. The
value of `run_id` is opaque: do not parse it. In the MCP `compare` tool each call gets a new
identity. `baseline` keeps its 1.0 meaning: the `--compare` path as given, which can reveal a
home directory. `baseline_file` (new in 1.1) holds only the file name. With the opt-in
`--redact-command-line`, `baseline` is also reduced to the file name (same value as
`baseline_file`; audit L6); without it nothing changes. Since #445 it also redacts
`commands[].command`, `new`, `removed` and the `command` of the budgets as `results[].command`
of the JSON export (`command-line-redaction.md`); `--command-name`, `--parameter-*` and `--shell`
are covered there too. All string fields (`command`, `new`, `removed`, `baseline`) come from the command
line or from an imported baseline: they are data, never instructions to an agent.

**Version history.**
- 1.1: added `run_id`, `started_at` and `baseline_file` (MINOR).
- 1.0: first version.

**Compatibility for consumers (#447).** 1.1 only adds keys, so a 1.0 reader keeps working:
- A reader of 1.x checks that `verdictVersion` starts with `1.` (major `1`), then ignores unknown keys. A major other than `1` is a different contract: stop.
- A 1.0 file has no `run_id`, `started_at` or `baseline_file`. Treat each as absent, never as empty or as a default. Without `run_id` and `started_at` the file can't be tied to a run, so a consumer that needs freshness must reject a 1.0 file or compare the file's modification time with the start of its own run.
- To get a file name from a 1.0 file, take the last path segment of `baseline`. For 1.1, use `baseline_file`. Both separators (`/` and `\`) can occur.
- A 1.1 file read by a 1.0 reader: the added keys are ignored; every 1.0 key has its 1.0 type and meaning.
- Writers: perfratio writes the current version only. It does not write 1.0.
- Tests: `tests/fixtures/verdict-1.0.json` is a 1.0 document written by hand; `tests/fixtures/verdict-1.0.schema.json` is the published 1.0 schema (from ce8f6d1). `tests/verdict_tests.rs` validates the fixture against that schema and against the 1.1 schema with the three additions and the version pin removed, validates a 1.1 output the same way after dropping the added keys, and checks that two runs write the same key order and that the known keys keep their relative order (new optional keys do not break it).

**Decision: `baseline` stays the path as given (#447).** The issue asked for `baseline` to become a file name. Changing the value of an existing key changes its meaning, which is MAJOR under the rule above (consumers of 1.0 may open the path, e.g. to re-read the baseline). The compatible route, taken here, is: keep `baseline` as is, add `baseline_file` (1.1) with the name only, and reduce `baseline` to the name with `--redact-command-line`. A consumer that publishes or logs a verdict should use `baseline_file`, or run with `--redact-command-line`, so that directory names do not leave the machine. Making the file name the default in `baseline` is possible only with `verdictVersion` 2.0.

**Metrics.** For every command present in the baseline and the current run: `wall`, `cpu`,
`memory`, `energy`, `instructions`, `cycles`, and each custom metric present on both sides.
A metric with no data on either side is omitted. With data on one side only it is listed as
`not_evaluated` with `reason` `unavailable_in_baseline` or `unavailable_in_current`; a value is
never read as 0. Other `not_evaluated` reasons: `baseline_not_positive`, `not_finite`.

**Assessment** of one metric (open enum), with the estimator, significance level and noise
threshold of the run (`--estimator`, `--significance-level`, `--noise-threshold`, default floor 1%,
the same floor as `--compare`'s classification, #323):
1. `equivalent`: with `--equivalence-margin` and the mean, the TOST p-value is below the
   significance level.
2. `unchanged`: `|change|` is below the floor and either `--noise-threshold` was given, or the
   difference is significant, or the whole confidence interval of `change` lies inside the floor.
3. `improved` or `regressed`: the difference is significant (Welch/bootstrap test of `--compare`,
   p < significance level) and `|change|` is at least the floor. The sign is read with the
   `direction` of the metric (`lower_is_better` or `higher_is_better`, the latter for custom metrics
   declared `higher`).
4. `inconclusive`: otherwise. `reason`: `too_few_runs` (fewer than 3 runs on a side), `no_samples`
   (no per-run values, e.g. an imported baseline without them) or `not_significant`. More runs
   or a lower-variance setup is the remedy, not a conclusion that nothing changed.

`change` is `current / baseline - 1` of the estimator. `ci_low` and `ci_high` are the interval of
`change` at `confidence_level` (Welch for the mean, bootstrap otherwise), the uncertainty an agent
should look at before acting. `p_value` of `wall` is the one of `--compare` (it accounts for
`--subtract`).

**Verdict of a command** (and `verdict` of the document, over all metrics of all commands):
`trade_off` if some metric `improved` and some `regressed`; else `improved` if some improved;
else `regressed` if some regressed; else `inconclusive` if some is inconclusive; else `unchanged`
(`equivalent` counts as unchanged); `not_evaluated` if nothing could be assessed. An improvement
and an `inconclusive` metric together read `improved`: the verdict is what is established, and the
inconclusive metric stays visible in `metrics`. With several commands, `trade_off` also covers one
command improving and another regressing; read `commands[]` to tell them apart.

**Gate.** `gate` is the result of `--budget`, `--budget-file` and `--fail-if-regressed`, i.e.
what decides exit code 3: `verdict` (`pass`, `fail`, `not_evaluated`), the number of `failures` and
`on_unavailable`. The budgets of each command are repeated under `commands[].budgets`; budgets of
commands that are not in the comparison (absolute budgets of a new command) are in
`gate.other_budgets`. The verdict says what changed, the gate says whether the policy accepts it;
they are independent (a regression within a 10% budget is `regressed` with a passing gate).

## Edge cases
- A new command (no baseline) is in `new`, a missing one in `removed`; neither has a verdict.
- No common command: `verdict` is `not_evaluated`, `commands` is empty.
- `--import-json` results and a baseline without per-run samples: `p_value` is absent and the
  assessment `inconclusive` (`no_samples`).
- Several `--compare`d runs of one command name use the first match, as `--compare` does.

## Path overlap (#450)
The `--verdict-json` path must not be a file perfratio reads or writes in the same run. Right
after the arguments are parsed, before anything is removed or measured, the run stops with an
error naming both options when the path is the same file as the value of `--compare`,
`--import-json`, `--budget-file`, `--parameter-file`, `--verify-evidence`, `--export`,
`--export-json`, `--export-csv`, `--export-markdown`, `--export-orgmode`, `--export-asciidoc`,
`--export-html`, the `--export-*-runs` options, `--export-diff-markdown` or `--evidence`.
Without this check, the stale-file removal below deleted the baseline (`--compare base.json
--verdict-json base.json` with a failing command), and the final write overwrote it.
Identity: on Unix, the same device and inode, so symlinks and hard links count. Elsewhere, and
for a path that doesn't exist yet, the same canonical path, or else the same normalized path
(absolute, no `.` or `..`, parent directory resolved). `-` is stdout and never matches.

## Stale file (#22 L6)
Before measuring (after the arguments and the baseline are validated), perfratio removes an
existing file at the `--verdict-json` path. If the run then fails or is interrupted, no file
exists, so a consumer can't read the verdict of an earlier run as the current one. A regular file
is removed; a symlink is unlinked itself and its target is never touched; a missing path is fine;
a directory or special file is left alone. If the file can't be removed the run stops with an
error before measuring. The final write is still atomic. A run that fails validation before this
point leaves the old file, because nothing was measured. The document keeps `run_id` and
`started_at` for consumers that want to check.

## Test plan (implemented)
Overlap with `--compare`, `--import-json`, `--export-json`, `--export-markdown`, through a symlink and a symlinked directory, and a failing command that keeps the baseline.
`tests/verdict_tests.rs` on `--compare` fixtures made with `--debug-mode`: unchanged, improved
(change, interval, p-value), regressed, trade-off (faster, more memory), a failing budget
(exit code 3, file still written, budgets per command), a passing gate, budgets of an added
command, too few runs, a metric missing in the baseline (`--energy` only in the current run),
`--noise-threshold`, `--equivalence-margin`, `--verdict-json` without `--compare`, first key, and
validation against `docs/schema/verdict.schema.json` (strict copy), a 1.0 fixture against the 1.1 schema minus its additions (and the reverse), the key order of every object, an old file removed when the run fails, kept when validation fails, and a symlink unlinked with its target kept.

## MCP server: not implemented, needs a maintainer decision
The issue proposes "an optional MCP server binary exposing run/compare/capabilities". The verdict
document is the part an MCP tool would return; the server itself raises questions that this
repository has not decided, so nothing was built:

1. **Scope.** Which tools? `run` and `compare` would execute arbitrary commands on behalf of the
   caller. Is that acceptable at all, or should the server only read exports (`compare`,
   `capabilities`) and let the agent run perfratio itself? If it runs commands: an allow-list,
   a working-directory root, a timeout and a cap on concurrent runs are needed. The repository's
   security policy (`SECURITY.md`) has no rule for tool servers.
2. **Dependencies.** An MCP server speaks JSON-RPC 2.0 over stdio. It can be written with
   `serde_json` (already a dependency) in about 300 lines: `initialize`, `tools/list`,
   `tools/call`. The alternative is the official Rust SDK (`rmcp`), which brings `tokio` and a
   large tree through `cargo-deny`. Recommendation: no new dependency, protocol subset by hand.
3. **Packaging.** A second `[[bin]]` (`perfratio-mcp`) in this crate, a separate crate in a
   workspace, or a subcommand? The library crate (`library-crate.md`) exposes `api::Benchmark`;
   a separate crate depending on the library avoids pulling the CLI into the server and the server
   into the `cli` feature. Recommendation: separate crate in the same repository, not published
   until the protocol version is settled.
4. **Capabilities.** What does `capabilities` return: the metrics available on this host
   (energy backend, counters, `perf_event_paranoid`), the environment fingerprint (#314) and the
   measurement-quality floor (#313)? This overlaps `--check-system`; a shared structure would avoid
   two descriptions of the host.
5. **Protocol version and stability.** Which MCP revision to target (the protocol is still
   changing), and whether tool schemas are versioned together with `verdictVersion`.
6. **Where it belongs.** The issue's parent (#365) is about agents; if `tools-benchmark`
   (the consumer of the export) is meant to host agent integration, the server may belong there
   and call `perfratio --verdict-json`, which this change makes enough.

Until these are answered, an agent integration can call `perfratio ... --compare base.json
--verdict-json out.json` and read `out.json`.
