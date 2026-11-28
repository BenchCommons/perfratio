# Specification: Command-line redaction for shared outputs (`--redact-command-line`)

**Issues:** [#445](https://github.com/BenchCommons/perfratio/issues/445), [#22](https://github.com/BenchCommons/perfratio/issues/22) (security review, M3)
**Status:** Shipped. JSON `schemaVersion` 1.49 (adds `results[].command_hash`).
**Related:** #444 (first version of the option), #450 (option table), `environment-fingerprint.md` 2.1 (`--meta` key rule), `evidence-bundle.md`, `verdict-json.md`, `output-schema-contract.md`.

## 1. Problem / Motivation

An export is meant to be shared: attached to a pull request, uploaded as a CI artifact, put in an
evidence bundle or handed to an agent. The command line and the benchmarked commands are recorded
as typed, so a token in a URL (`curl https://x/?token=...`), a password in `--prepare`, a home
directory in `--shell` or a name such as `--label api_key=...` ends up in the file.

## 2. Contract

### 2.1 Policy

- **Opt-in.** Without `--redact-command-line` nothing changes, except that the value of
  `--power-meter` is always hidden (it was before). The default stays readable because most
  exports stay local and `--compare` needs the commands.
- **The original stays local.** perfratio never writes the redacted value over the original: the
  terminal output, the shell history and the files the benchmarked commands read are untouched.
  Only the exported documents are redacted. To keep the original for local use, run once with
  `--export-json` without the option into a private place, or keep the command in a script.
- **Same rule everywhere.** The JSON export, the evidence bundle (which copies it), the other
  exporters (CSV, Markdown, AsciiDoc, Org-mode, HTML) and `--verdict-json` apply the rules below
  to the same values. The marker is the string `"[redacted]"` (`perfratio.meta` uses the same).
  Consumers must not treat it as a real value.
- **Secret key rule.** A key is secret by the segment rule of `--meta`
  (`environment-fingerprint.md` 2.1): the key is split at `_`, `-`, `.` and camelCase, and a segment
  `token`, `secret`, `password`, `passwd`, `passphrase`, `credential`, `credentials` or `apikey`, or
  `key` right after `api`, `access`, `secret`, `private`, `ssh`, `auth` or `priv`, makes it secret.
  `cache_key`, `sort_key`, `monkey` are not.

### 2.2 Rules per option (`perfratio.command_line`)

The number of elements of `command_line` does not change; only the text of an element does.

| Option | What is kept | What is redacted |
|---|---|---|
| program (first element) | file name | directory (always, with or without the option) |
| benchmarked command, `--` command, `--reference` | the program word | every later word, as one `[redacted]` (`curl [redacted]`); a leading `NAME=value` becomes `NAME=[redacted]` |
| `--setup`, `--prepare`, `--conclude`, `--cleanup` | the option | the whole value |
| `--meta KEY=VALUE`, `--label KEY=VALUE` | key and value of a non-secret key | the value of a secret key (`api_key=[redacted]`) |
| `--command-name`, `-n` | the text | the value of a word `KEY=VALUE` whose key is secret |
| `--parameter-list`, `--parameter-sample` | the parameter name | the values, when the name is secret |
| `--parameter-file` | the parameter name and the file name | the directory of the file |
| `--parameter-scan` | name, min, max | nothing |
| `--shell`, `-S` | the file name of the executable (`/usr/bin/bash` becomes `bash`); `none` and `default` | its arguments (`bash [redacted]`) and its directory |
| `--collector-plugin` | the file name of the plugin | its directory |
| `--power-meter` | the option | the value, always (`<redacted>`) |
| flags and options with a plain value (`--runs 5`, `--warmup 2`, `--export-json out.json`) | everything | nothing |

### 2.3 Rules per output field

| Field | With `--redact-command-line` |
|---|---|
| `perfratio.command_line`, `command.json` `argv` | 2.2 |
| `perfratio.labels`, `command.json` `labels` | the value of a secret key |
| `results[].command` | `--command-name`: as for `--command-name` above. Otherwise as a benchmarked command: program word and a `[redacted]` marker |
| `results[].parameters`, `results[].per_run_parameters` | the value of a parameter whose name is secret; a value of such a parameter is also replaced inside `command` |
| `results[].shell` | as `--shell`: the file name of the executable, its arguments redacted |
| `results[].command_hash` | new, see 2.4 |
| `perfratio.compare`, `optimize`, `complexity`, `roofline` | every `command` string as `results[].command` |
| `--verdict-json` | `baseline` is the file name (since 1.1); `commands[].command`, `new`, `removed` and the `command` of the budgets as `results[].command` |
| CSV, Markdown, AsciiDoc, Org-mode, HTML | the command column or heading as `results[].command`; CSV `label_KEY` columns as `perfratio.labels` |
| `validation.json`, `quality.json` (bundle) | `command` as `results[].command` |

### 2.4 `results[].command_hash` and `--compare`

`--compare` matches a current result with a baseline result by the **hash of the original
command**: `command_hash` when the baseline has one, else `sha256:<hex>` of `command` (computed
on read). So a redacted export is a valid baseline:

- redacted baseline and plain current run: match by the hash in the baseline;
- plain baseline and plain current run: unchanged result (the hash of the same text);
- two commands that differ only in redacted words keep different hashes, so they stay different
  results even though both read `curl [redacted]`.

The field is a string `sha256:<64 lowercase hex>`, present only with `--redact-command-line`
(and when such an export is imported again, where it is kept). Adding it is a MINOR change:
`schemaVersion` 1.49, snapshot `docs/schema/1.49/`. The names shown to the user
(`compare` tables, `removed`, `new`) are the `command` of the result, redacted in the shared
outputs and as typed on the terminal.

The hash does not hide a command from someone who can guess it: a short command with a weak
secret can be tested offline. Treat it as an identifier, not as encryption.

## 3. What is not redacted

- The terminal output and the progress text (not shared output).
- The value of options with a plain value, including paths such as `--export-json`, `--evidence`,
  `--compare`, `--budget-file` (`--verdict-json` reduces `baseline` to a file name).
- A secret in a free-text `--command-name` that is not written `KEY=VALUE` with a secret key
  (`-n "login hunter2"`). Choose names without secrets.
- A secret in an environment variable that the benchmarked command reads (not recorded at all).
- The values of `--parameter-scan` (numbers), and the **values** of `--parameter-list` for a
  parameter with a non-secret name.
- The program word of a command: `./deploy-prod-secret-host` stays. A secret in the program
  name needs a rename.
- Other `--meta`/`--label` values with non-secret keys (`--label note=hello`).
- `--no-redact-meta` turns off the redaction of `perfratio.meta` only; with
  `--redact-command-line` the `--meta` arguments of `command_line` are still redacted.
- A `--command-name` that comes only from an imported file (`--import-json`) is redacted as a
  command (the export has no mark for it), which can hide more words than needed.
- In `perfratio.compare`, `optimize`, `complexity` and `roofline`, a string under `command` that
  is not the command of a result is treated as a command.

## 4. Tests

- `src/redaction.rs`, `src/export/metadata.rs`: rule per option, ordinary arguments kept.
- `tests/redaction_tests.rs`: JSON export redacted and readable, `--compare` with a redacted
  baseline and with a redacted current run's file, evidence bundle without the secret and with
  the ordinary arguments, `--verdict-json`.
- `tests/export_metadata_tests.rs`, `tests/evidence_tests.rs`: opt-in behavior, bundle.

## 5. Refs

#445 (this spec), #22 (security review M3), #444, #450, #240 (output contract).
