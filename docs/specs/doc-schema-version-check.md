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
  and on `master`. It needs no build and runs on Bash 3.2 or later with BSD or GNU versions of
  `cat`, `cmp`, `cut`, `find`, `grep`, `sed`, `sort` (with `-z`) and `tr`. A missing tool is a
  tool error (exit 2), never reported as a problem in a file (#462).
- `tests/doc_versions_tests.rs`, run by `cargo test` in the CICD workflow.

Files checked: `README.md` and every `*.md` under `doc/` and `docs/`, recursively, including
names with spaces. Symbolic links are never followed (#461): `README.md`, `doc/` or `docs/`
being a link, or any link under `doc/` or `docs/` (file or directory), fails, so a link cannot
point the check at, or hide, a file outside the tree. A checked file that cannot be read fails
with "cannot read" (the Rust test adds the OS error); a file that is read but is not strict
UTF-8 (RFC 3629: no overlong forms, no surrogates, nothing above U+10FFFF, no truncated
sequence) fails with "is not valid UTF-8" (#462, #465), required or not.

Supported syntax. Matching is line by line on bytes: keywords are matched ASCII
case-insensitively (`SCHEMA_VERSION` matches; the lookalike `ſchemaVersion` does not, #463),
and the window counts bytes, so 20 `é` (40 bytes) fill it (#464).

- A *version mention* is `schemaVersion`, `schema_version` or `schema version` followed on the
  same line, within 40 bytes that are not digits, by a value. "The `schemaVersion` is
  going to be bumped to 1.99" is a mention of 1.99. A value further away, or on the next line,
  is not seen.
- Not supported, and therefore not checked (#466): the value before the keyword ("Version 1.13
  of the schema"), the value on another line, a value more than 40 bytes after the keyword, or
  the version written in words. Write the keyword before the value on one line, as in
  "`schemaVersion` 1.49" or "the schema version is 1.49", for the check to see it.
- A *current statement* is `currently` or `current`, optionally followed by `schemaVersion`,
  `schema_version`, `schema version` or `version` and optionally by `is`, the words separated
  by spaces or tabs, then optional blanks and a backtick-quoted value: currently `"1.49"`,
  the current `schemaVersion` is `"1.49"`, The current schema version is `"1.49"`. The word
  must not be part of a longer word (`concurrently` is not a statement).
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
   same line, which allows an older value but never a newer one. Each required doc has at
   least one current statement.
4. In every other Markdown file a version mention may name an older value, because specs record
   when each field was added, but never a newer one.
5. The schema snapshot `docs/schema/<SCHEMA_VERSION>/` matches the live schema (unchanged from
   #319).

The check changes no output, so the JSON export contract is unchanged.

## Tests

`tests/doc_versions_tests.rs` checks the repository once (shared by one test for all files and
one per required doc) and has a table of fixture cases: a lower stale value in a required doc,
the historical marker (older allowed, newer refused), a stale current statement and an older
mention in a nested spec, a future value in a nested path, a file name with spaces, an
oversized and a three-part value, a required doc without a current statement, `#240` and `1.x`
ignored, free wording within 40 characters, blanks in current statements, invalid UTF-8 in a
required doc and elsewhere, out-of-range, overlong, surrogate and truncated UTF-8 (and a
valid four-byte character that must pass), an unreadable file, symbolic links as `README.md`,
as `doc/` and `docs/` and to a file outside the tree, ASCII case variants and a Unicode
lookalike, the 40/41-byte window with multibyte text, and the supported and unsupported prose
forms. The Rust checker
runs on every case; on Unix the script runs on the same fixtures and must report the same set
of problems, with no shell arithmetic error.

## Not in scope

Publishing a release (tag, crates.io, GitHub release) is a maintainer step tracked in #366 and
`docs/RELEASING.md`; this check only guards the documented version.
