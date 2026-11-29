# Documented `schemaVersion` check

Status: implemented. Refs #366, #240, #93.

## Problem / Motivation

The README once documented `schemaVersion` 1.13 while master emitted 1.31, and v1.0.0 emitted
1.15. Consumers such as tools-benchmark read the docs to learn which contract version to
expect, so a stale number in the docs is a contract bug even when the code is right.

## Contract

`SCHEMA_VERSION` in `src/export/json.rs` is the only source of the current version. Two checks
compare the docs with it and fail CI when they disagree:

- `scripts/check-schema-version.sh`, run by the `Schema version` workflow on every pull request
  and on `master`. It needs no build.
- `tests/doc_versions_tests.rs`, run by `cargo test` in the CICD workflow.

Both apply the same rules:

1. `README.md`, `docs/CROSS_LANGUAGE.md`, `docs/MIGRATION.md` and `doc/understanding-output.md`
   each state the current version at least once with an explicit phrase: currently `"X.Y"`,
   the current version is `"X.Y"`, or the current `schemaVersion` is `"X.Y"`.
2. Every such phrase, in those files and in any other Markdown file under `doc/` and `docs/`,
   names `SCHEMA_VERSION`.
3. No Markdown file names a `schemaVersion` newer than `SCHEMA_VERSION` (for example a
   version two minors ahead of what the code emits). Older versions are allowed, because the
   docs record when each field was added.
4. The schema snapshot `docs/schema/<SCHEMA_VERSION>/` matches the live schema (unchanged from
   #319).

Historical mentions such as "added in 1.12" are free text and are not checked against the
current version, only against rule 3.

The check changes no output, so the JSON export contract is unchanged.

## Tests

`tests/doc_versions_tests.rs` has one test per required file, a test for the "newer than
current" rule, and, on Unix, a test that runs `scripts/check-schema-version.sh` on a copy of the
repository with a stale `README.md` and expects it to fail and name the file.

## Not in scope

Publishing a release (tag, crates.io, GitHub release) is a maintainer step tracked in #366 and
`docs/RELEASING.md`; this check only guards the documented version.
