# Documented `schemaVersion` check

Status: implemented. Refs #366, #240, #93.

## Problem / Motivation

The README once documented `schemaVersion` 1.13 while master emitted 1.31, and v1.0.0 emitted
1.15. Consumers such as tools-benchmark read the docs to learn which contract version to
expect, so a stale number in the docs is a contract bug even when the code is right.

## Contract

`SCHEMA_VERSION` in `src/export/json.rs` is the only source of the current version. Two checks
apply the same rules and fail CI when a doc disagrees:

- `scripts/check-schema-version.sh`, run by the `Schema version` workflow on every pull request
  and on `master`. It needs no build and runs on Bash 3.2 with BSD or GNU tools.
- `tests/doc_versions_tests.rs`, run by `cargo test` in the CICD workflow.

Files checked: `README.md` and every `*.md` under `doc/` and `docs/`, recursively, including
names with spaces.

Definitions:

- A *version mention* is `schemaVersion`, `schema_version` or "schema version" (any case,
  optional backticks or quotes) followed on the same line, within 16 non-digit characters, by a
  number such as `1.49`.
- A *current statement* is "currently", or "current" optionally followed by `schemaVersion`,
  "schema version" or "version" and "is", then `` `"X.Y"` ``, for example currently `"1.49"`
  or the current `schemaVersion` is `"1.49"`.
- A value is valid when it is `MAJOR.MINOR` with 1 to 4 digits in each part. A value with a
  third part (`1.2.3`) or with longer parts is malformed. A bare number (an issue id such as
  `#240`) or a wildcard such as `1.x` is not a version and is ignored.

Rules:

1. A malformed value fails, in any file.
2. Every current statement, in any file, names `SCHEMA_VERSION`.
3. In the four required docs, `README.md`, `docs/CROSS_LANGUAGE.md`, `docs/MIGRATION.md` and
   `doc/understanding-output.md`, every version mention names `SCHEMA_VERSION`, lower or
   higher values both fail. A mention that records history (for example "added in
   schemaVersion 1.40") must carry the marker `<!-- schema-version: historical -->` on the
   same line, which allows an older value. Each required doc has at least one current
   statement.
4. In every other Markdown file a version mention may name an older value, because specs record
   when each field was added, but never a newer one.
5. The schema snapshot `docs/schema/<SCHEMA_VERSION>/` matches the live schema (unchanged from
   #319).

The check changes no output, so the JSON export contract is unchanged.

## Tests

`tests/doc_versions_tests.rs` checks the repository (one test per required doc and one for all
files) and builds small fixture trees for each regression case: a lower stale value in a
required doc, the historical marker, a stale current statement in a nested spec, a future value
in a nested path, a file name with spaces, an oversized and a malformed value, a required doc
without any version, and issue numbers or `1.x` that must be ignored. On Unix it also runs
`scripts/check-schema-version.sh` on the same fixtures and expects the same failures, with no
shell arithmetic error.

## Not in scope

Publishing a release (tag, crates.io, GitHub release) is a maintainer step tracked in #366 and
`docs/RELEASING.md`; this check only guards the documented version.
