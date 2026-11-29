#!/usr/bin/env bash
# Checks that every place that carries the JSON export schemaVersion agrees with
# SCHEMA_VERSION in src/export/json.rs (#366). Run from anywhere. Needs bash (3.2 or
# later) and the POSIX tools cat, cmp, cut, find, grep, sed, sort (with -z), tr, plus
# printf; BSD and GNU versions both work. Prints one line per divergent file and exits 1
# if any; exits 2 when a tool is missing.
#
# To bump the version, change SCHEMA_VERSION first, then fix what this reports.
set -u
# Byte-wise matching: the same results with BSD and GNU grep, no "binary file" mode, and
# ASCII-only case folding for -i (#463).
export LC_ALL=C
cd "$(dirname "$0")/.." || exit 2

for tool in cat cmp cut find grep sed sort tr; do
  command -v "$tool" >/dev/null 2>&1 || { echo "schema-version: required tool '$tool' not found" >&2; exit 2; }
done
printf 'a\0' | sort -z >/dev/null 2>&1 || { echo "schema-version: 'sort -z' is not supported" >&2; exit 2; }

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

# 2. schemaVersion values named in Markdown. The rules and the supported wording are in
#    docs/specs/doc-schema-version-check.md; tests/doc_versions_tests.rs applies the same rules
#    and runs this script on the same fixtures.
#    Files: README.md and every *.md under doc/ and docs/, recursively. Symbolic links are not
#    followed and fail. Files that are not valid UTF-8 fail.
REQUIRED_DOCS="README.md docs/CROSS_LANGUAGE.md docs/MIGRATION.md doc/understanding-output.md"
HIST_MARK='<!-- schema-version: historical -->'
# A line of strict UTF-8 (RFC 3629: no overlongs, no surrogates, nothing above U+10FFFF),
# built from octal escapes so the pattern is the same raw bytes under BSD and GNU grep (#462).
# A line that does not match it as a whole is invalid. NUL bytes are not allowed in Markdown.
# One printf turns the octal escapes into raw bytes.
UTF8_LINE=$(printf '^([\001-\177]|[\302-\337][\200-\277]|\340[\240-\277][\200-\277]|[\341-\354][\200-\277][\200-\277]|\355[\200-\237][\200-\277]|[\356-\357][\200-\277][\200-\277]|\360[\220-\277][\200-\277][\200-\277]|[\361-\363][\200-\277][\200-\277][\200-\277]|\364[\200-\217][\200-\277][\200-\277])*$')
# Version mention: schemaVersion | schema_version | schema version, then up to 40 non-digits on
# the same line, then the value.
mention_re='schema[ _]?version[^0-9]{0,40}[0-9][0-9.]*'
# Current statement: currently / current [schemaVersion|schema version|version] [is] `"X.Y"`,
# words separated by blanks, optional blanks before the opening backtick.
current_re='(^|[^a-z])current(ly)?([[:blank:]]+(`?schema(version|_version|[[:blank:]]+version)`?|version))?([[:blank:]]+is)?[[:blank:]]*`"?[0-9][0-9.]*"?`'

cur_major=${version%%.*}
cur_minor=${version#*.}
cur="$((10#$cur_major)).$((10#$cur_minor))"

# Prints "ok MAJOR MINOR" for a valid MAJOR.MINOR token, "bad" for a malformed one and
# "skip" for a token that is not a version at all (a bare number such as an issue id, or
# "1." from "1.x"). No arithmetic on unvalidated input, so huge numbers cannot break the shell.
classify() {
  t=${1%.}
  case $t in
    *.*.*) echo bad ;;
    *.*)
      a=${t%%.*} b=${t#*.}
      if [ ${#a} -ge 1 ] && [ ${#a} -le 4 ] && [ ${#b} -ge 1 ] && [ ${#b} -le 4 ]; then
        echo "ok $((10#$a)) $((10#$b))"
      else
        echo bad
      fi ;;
    *) echo skip ;;
  esac
}
# 0 when MAJOR.MINOR ($1 $2) is newer than SCHEMA_VERSION.
is_newer() {
  [ "$1" -gt "$((10#$cur_major))" ] || { [ "$1" -eq "$((10#$cur_major))" ] && [ "$2" -gt "$((10#$cur_minor))" ]; }
}
is_required() {
  for r in $REQUIRED_DOCS; do [ "$r" = "$1" ] && return 0; done
  return 1
}
# "LINE TOKEN" for each match of $1 in file $2: the token is the last number of the match.
matches() {
  grep -aniE "$1" "$2" | while IFS= read -r l; do
    n=${l%%:*}
    printf '%s\n' "${l#*:}" | grep -aoiE "$1" | sed -E 's/.*[^0-9.]([0-9][0-9.]*)[^0-9.]*$/\1/' |
      while IFS= read -r t; do echo "$n $t"; done
  done
}

check_markdown() { # file
  f=$1
  if ! cat "$f" >/dev/null 2>&1; then
    bad "$f" "cannot read"
    return
  fi
  if grep -aqvE "$UTF8_LINE" "$f"; then
    bad "$f" "is not valid UTF-8"
    return
  fi
  required=1
  is_required "$f" && required=0
  hist=" $(grep -anF "$HIST_MARK" "$f" | cut -d: -f1 | tr '\n' ' ') "
  n_current=0
  while read -r n tok; do
    [ -n "$tok" ] || continue
    # shellcheck disable=SC2046 # classify prints space-separated fields on purpose
    set -- $(classify "$tok")
    case $1 in
      skip) ;;
      bad)
        n_current=$((n_current + 1))
        bad "$f:$n" "states current schemaVersion '$tok', which is not MAJOR.MINOR" ;;
      *)
        n_current=$((n_current + 1))
        [ "$2.$3" = "$cur" ] || bad "$f:$n" "states current schemaVersion $2.$3, expected $version" ;;
    esac
  done <<EOF
$(matches "$current_re" "$f")
EOF
  while read -r n tok; do
    [ -n "$tok" ] || continue
    # shellcheck disable=SC2046 # classify prints space-separated fields on purpose
    set -- $(classify "$tok")
    case $1 in
      skip) ;;
      bad) bad "$f:$n" "names schemaVersion '$tok', which is not MAJOR.MINOR" ;;
      *)
        if is_newer "$2" "$3"; then
          bad "$f:$n" "names schemaVersion $2.$3, newer than $version"
        elif [ "$required" = 0 ] && [ "$2.$3" != "$cur" ]; then
          case $hist in *" $n "*) ;; *) bad "$f:$n" "names schemaVersion $2.$3, expected $version" ;; esac
        fi ;;
    esac
  done <<EOF
$(matches "$mention_re" "$f")
EOF
  if [ "$required" = 0 ] && [ "$n_current" = 0 ]; then
    bad "$f" "does not state the current schemaVersion, e.g. currently \`\"$version\"\`"
  fi
}

for f in $REQUIRED_DOCS; do
  [ -e "$f" ] || [ -L "$f" ] || bad "$f" "missing"
done
if [ -L README.md ]; then
  bad README.md "is a symbolic link (not followed)"
elif [ -f README.md ]; then
  check_markdown README.md
fi
# -print0 keeps file names with spaces or newlines intact.
while IFS= read -r -d '' f; do
  bad "${f#./}" "is a symbolic link (not followed)"
done < <(find doc docs -type l -print0 2>/dev/null | sort -z)
while IFS= read -r -d '' f; do
  check_markdown "${f#./}"
done < <(find doc docs -type f -name '*.md' -print0 2>/dev/null | sort -z)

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
