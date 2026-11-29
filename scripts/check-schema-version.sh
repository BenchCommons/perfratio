#!/usr/bin/env bash
# Checks that every place that carries the JSON export schemaVersion agrees with
# SCHEMA_VERSION in src/export/json.rs (#366). Run from anywhere; needs only bash,
# grep, sed and cmp. Prints one line per divergent file and exits 1 if any.
#
# To bump the version, change SCHEMA_VERSION first, then fix what this reports.
set -u
cd "$(dirname "$0")/.." || exit 2

fail=0
bad() { # file, message
  echo "schema-version: $1: $2" >&2
  fail=1
}

SRC=src/export/json.rs
version=$(sed -nE 's/^pub const SCHEMA_VERSION: &str = "([0-9]+\.[0-9]+)";.*/\1/p' "$SRC")
if [ -z "$version" ]; then
  echo "schema-version: $SRC: cannot find 'pub const SCHEMA_VERSION: &str = \"X.Y\";'" >&2
  exit 2
fi
echo "SCHEMA_VERSION is $version ($SRC)"

# 1. Schema file and its frozen snapshot.
live=docs/schema/perfratio-export.schema.json
snap=docs/schema/$version/perfratio-export.schema.json
if [ ! -f "$snap" ]; then
  bad "$snap" "missing; copy $live to it (cp $live $snap)"
elif ! cmp -s "$live" "$snap"; then
  bad "$snap" "differs from $live; the snapshot of the current version must be identical"
fi
const=$(grep -m1 -A1 '"schemaVersion": {' "$live" | grep -oE '"const": *"[0-9.]+"' | grep -oE '[0-9]+\.[0-9]+')
[ "$const" = "$version" ] || bad "$live" "properties.schemaVersion.const is '${const:-?}', expected $version"
desc=$(grep -m1 -oE 'schemaVersion [0-9]+\.[0-9]+' "$live" | grep -oE '[0-9]+\.[0-9]+')
[ "$desc" = "$version" ] || bad "$live" "description says schemaVersion '${desc:-?}', expected $version"

# 2. schemaVersion values named in Markdown (README.md and every *.md under doc/ and docs/,
#    recursively). Rules (docs/specs/doc-schema-version-check.md):
#    a. A "version mention" is schemaVersion, schema_version or "schema version" (any case,
#       optional backticks or quotes) followed on the same line, within 16 non-digit
#       characters, by MAJOR.MINOR. A "current statement" is currently/current [schemaVersion|
#       schema version|version] [is] `"X.Y"`.
#    b. A value with more than 4 digits in a part, or a third part (1.2.3), is malformed.
#    c. Every current statement, in any file, names SCHEMA_VERSION.
#    d. In the four required docs every version mention names SCHEMA_VERSION, unless its line
#       carries the marker <!-- schema-version: historical -->. Each of them has a current
#       statement.
#    e. Elsewhere a version mention may be older (it records history) but not newer.
REQUIRED_DOCS="README.md docs/CROSS_LANGUAGE.md docs/MIGRATION.md doc/understanding-output.md"
HIST_MARK='<!-- schema-version: historical -->'
mention_re='(schema[ _]?version)`?"?[^0-9]{0,16}[0-9][0-9.]*'
current_re='current(ly)?( (`?schema(version|_version| version)`?|version))?( is)? `"?[0-9][0-9.]*"?`'

cur_major=${version%%.*}
cur_minor=${version#*.}
cur="$((10#$cur_major)).$((10#$cur_minor))"

# Prints "ok MAJOR MINOR" for a valid MAJOR.MINOR token, "bad" for a malformed one and
# "skip" for a token that is not a version at all (a bare number such as an issue id, or
# "1." from "1.x"). No arithmetic on unvalidated input, so huge numbers cannot break the shell.
classify() {
  t=${1%.}
  if printf '%s\n' "$t" | grep -qE '^[0-9]{1,4}\.[0-9]{1,4}$'; then
    echo "ok $((10#${t%%.*})) $((10#${t#*.}))"
  elif printf '%s\n' "$t" | grep -qE '\.[0-9]'; then
    echo bad
  else
    echo skip
  fi
}
# 0 when MAJOR.MINOR ($1 $2) is newer than SCHEMA_VERSION.
is_newer() {
  [ "$1" -gt "$((10#$cur_major))" ] || { [ "$1" -eq "$((10#$cur_major))" ] && [ "$2" -gt "$((10#$cur_minor))" ]; }
}
is_required() {
  for r in $REQUIRED_DOCS; do [ "$r" = "$1" ] && return 0; done
  return 1
}

check_markdown() { # file
  f=$1
  required=1
  is_required "$f" && required=0
  n_current=0
  lineno=0
  while IFS= read -r line || [ -n "$line" ]; do
    lineno=$((lineno + 1))
    case $line in *[Ss][Cc][Hh][Ee][Mm][Aa]* | *[Cc][Uu][Rr][Rr][Ee][Nn][Tt]*) ;; *) continue ;; esac
    # c. current statements
    while IFS= read -r tok; do
      [ -n "$tok" ] || continue
      # shellcheck disable=SC2046 # classify prints space-separated fields on purpose
      set -- $(classify "$tok")
      case $1 in
        skip) ;;
        bad)
          n_current=$((n_current + 1))
          bad "$f:$lineno" "states current schemaVersion '$tok', which is not MAJOR.MINOR" ;;
        *)
          n_current=$((n_current + 1))
          [ "$2.$3" = "$cur" ] || bad "$f:$lineno" "states current schemaVersion $2.$3, expected $version" ;;
      esac
    done <<EOF
$(printf '%s\n' "$line" | grep -oiE "$current_re" | grep -oE '[0-9][0-9.]*')
EOF
    # a/b/d/e. version mentions
    historical=1
    case $line in *"$HIST_MARK"*) historical=0 ;; esac
    while IFS= read -r tok; do
      [ -n "$tok" ] || continue
      # shellcheck disable=SC2046 # classify prints space-separated fields on purpose
      set -- $(classify "$tok")
      case $1 in
        skip) ;;
        bad) bad "$f:$lineno" "names schemaVersion '$tok', which is not MAJOR.MINOR" ;;
        *)
          if is_newer "$2" "$3"; then
            bad "$f:$lineno" "names schemaVersion $2.$3, newer than $version"
          elif [ "$required" = 0 ] && [ "$historical" = 1 ] && [ "$2.$3" != "$cur" ]; then
            bad "$f:$lineno" "names schemaVersion $2.$3, expected $version (mark a historical mention with $HIST_MARK)"
          fi ;;
      esac
    done <<EOF
$(printf '%s\n' "$line" | grep -oiE "$mention_re" | grep -oE '[0-9][0-9.]*$')
EOF
  done < "$f"
  if [ "$required" = 0 ] && [ "$n_current" = 0 ]; then
    bad "$f" "does not state the current schemaVersion, e.g. currently \`\"$version\"\`"
  fi
}

for f in $REQUIRED_DOCS; do
  [ -f "$f" ] || bad "$f" "missing"
done
[ -f README.md ] && check_markdown README.md
# -print0 keeps file names with spaces or newlines intact.
while IFS= read -r -d '' f; do
  check_markdown "${f#./}"
done < <(find doc docs -type f -name '*.md' -print0 | sort -z)

# 3. Contract spec header ("schemaVersion X.Y;" on the status line).
spec=docs/specs/output-schema-contract.md
v=$(grep -m1 -oE 'schemaVersion [0-9]+\.[0-9]+;' "$spec" | grep -oE '[0-9]+\.[0-9]+')
[ "$v" = "$version" ] || bad "$spec" "status line says schemaVersion '${v:-?}', expected $version"

# 4. Tests that hard-code the current version next to "schemaVersion".
for f in tests/*.rs; do
  [ "$f" = tests/doc_versions_tests.rs ] && continue
  grep -nE 'schemaVersion.{0,16}[0-9]+\.[0-9]+' "$f" | while IFS= read -r line; do
    for v in $(printf '%s\n' "$line" | sed -E 's/^[0-9]+://' | grep -oE 'schemaVersion.{0,16}' | grep -oE '[0-9]+\.[0-9]+'); do
      [ "$v" = "$version" ] || echo "schema-version: $f:${line%%:*}: expects schemaVersion $v, expected $version" >&2
    done
  done
done > /tmp/schema-version-tests.$$ 2>&1
if [ -s /tmp/schema-version-tests.$$ ]; then
  cat /tmp/schema-version-tests.$$ >&2
  fail=1
fi
rm -f /tmp/schema-version-tests.$$

if [ "$fail" -ne 0 ]; then
  echo "schema-version: FAILED. See CONTRIBUTING.md, 'Schema version'." >&2
  exit 1
fi
echo "schema-version: OK"
