#!/usr/bin/env bash
# Graduation guard: proves nothing commercial crossed into a fresh engagement hub. Fail closed.
# Usage: graduation-guard.sh --engagement <repo> --commercial <repo> --client <dir> --deny-file <file> [--text <file>]...
#   --engagement  the engagement hub working tree (a git repo; may be empty, may hold uncommitted files)
#   --commercial  the commercial hub clone (read only)
#   --client      required. The graduating client's folder, relative to the commercial clone (e.g.
#                 `clients/<name>`) or absolute inside it: a real directory strictly below the root,
#                 with no symlink, `.` , `..` or `.git` on its path and at least one page below it.
#                 Only that folder's own name is exempt: its basename, and a page basename or title
#                 inside it exactly equal to that basename. The same name from any other source,
#                 including the deny file, is still banned.
#   --deny-file   required. One entry per line: a restricted name (every entry is matched, however
#                 short), or `figure:<number>` (separators, spaces between 3-digit groups, currency
#                 symbols, decimal comma and k/m suffixes are ignored when matching). At least one
#                 `figure:` entry is required; `figure:none` states there is none.
#   --text        drafted commit message or other text to check (also scanned for secrets)
# Checks, in order: no commit shared with the commercial hub; no LFS filter; gitleaks over the
# tree, a dump of every git object (commits, tags, blobs, trees, staged and unreachable ones) and
# the texts; then over the tree, every path and symlink target, the object dump and the texts:
# every commercial page title, file slug and folder name, the commercial hub's own name, and the
# deny file (lower-cased, punctuation collapsed; multi-word names also match with spaces removed).
# A hit is reported by place, never by value.
# Exit: 0 clean, 1 refused or finding, 2 tool missing, unreadable input or bad usage.
set -u -o pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
config="$here/gitleaks-pinned.toml"
block() { echo "BLOCKED: $1" >&2; exit 2; }

# No inherited git environment, and replace refs never hide objects.
while IFS= read -r v; do unset "$v"; done < <(compgen -e | grep '^GIT_' || true)
gitenv() { git --no-replace-objects "$@"; }

eng=""; com=""; deny=""; client=""; texts=()
needval() { # <argc> <flag> <value>: a missing value or another flag in its place stops the run
  [ "$1" -ge 2 ] || block "$2 needs a value"
  case "$3" in --*) block "$2 needs a value" ;; esac
}
while [ "$#" -gt 0 ]; do
  case "$1" in
    --engagement) needval "$#" "$1" "${2:-}"; eng="$2"; shift 2 ;;
    --commercial) needval "$#" "$1" "${2:-}"; com="$2"; shift 2 ;;
    --client) needval "$#" "$1" "${2:-}"; client="$2"; shift 2 ;;
    --deny-file) needval "$#" "$1" "${2:-}"; deny="$2"; shift 2 ;;
    --text) needval "$#" "$1" "${2:-}"; texts+=("$2"); shift 2 ;;
    --*) block "unknown argument: $1" ;;
    *) block "unexpected argument" ;;
  esac
done
[ -n "$eng" ] && [ -n "$com" ] && [ -n "$client" ] && [ -n "$deny" ] || block "usage: graduation-guard.sh --engagement <repo> --commercial <repo> --client <dir> --deny-file <file> [--text <file>]..."
while [ "${#eng}" -gt 1 ] && [ "${eng%/}" != "$eng" ]; do eng="${eng%/}"; done
while [ "${#com}" -gt 1 ] && [ "${com%/}" != "$com" ]; do com="${com%/}"; done
command -v gitleaks >/dev/null 2>&1 || block "gitleaks is not installed; nothing can graduate unscanned."
[ -f "$config" ] || block "pinned gitleaks config missing: $config"
[ -f "$deny" ] || block "no such deny file: $deny"
for t in "${texts[@]+"${texts[@]}"}"; do [ -f "$t" ] || block "no such text file: $t"; done
gitenv -C "$eng" rev-parse --git-dir >/dev/null 2>&1 || block "not a git repo: $eng"
gitenv -C "$com" rev-parse --git-dir >/dev/null 2>&1 || block "not a git repo: $com"

# The graduating client's folder. Every problem stops here, before any scan; the path is never echoed.
bad_client="--client must name a folder strictly inside the commercial clone, with no symlink, .. or .git on its path"
com_real="$(cd "$com" && pwd -P)" || block "cannot resolve the commercial clone"
case "$client" in *$'\n'*|*$'\r'*) block "$bad_client" ;; esac
case "$client" in
  /*) if [[ "$client" == "$com_real"/* ]]; then client_rel="${client#"$com_real"/}"
      elif [[ "$com" == /* && "$client" == "$com"/* ]]; then client_rel="${client#"$com"/}"
      else block "$bad_client"; fi ;;
  *) client_rel="$client" ;;
esac
client_rel="$(printf '%s' "$client_rel" | sed -e 's#//*#/#g' -e 's#^/*##' -e 's#/*$##')" || block "$bad_client"
while [ "${client_rel#./}" != "$client_rel" ]; do client_rel="${client_rel#./}"; done
[ -n "$client_rel" ] || block "$bad_client"
case "/$client_rel/" in */./*|*/../*|*/.git/*) block "$bad_client" ;; esac
# Each segment must exist exactly as spelled on disk (a case-insensitive or normalizing file
# system would otherwise accept another spelling that matches no commercial page path).
prefix=""
IFS=/ read -r -a segs <<< "$client_rel"
for s in "${segs[@]}"; do
  found=0
  for e in "$com/${prefix:+$prefix/}"* "$com/${prefix:+$prefix/}".*; do
    [ "${e##*/}" = "$s" ] && { found=1; break; }
  done
  [ "$found" -eq 1 ] || block "$bad_client"
  prefix="${prefix:+$prefix/}$s"
  [ ! -L "$com/$prefix" ] || block "$bad_client"
done
[ -d "$com/$client_rel" ] || block "$bad_client"
first_md="$(find "$com/$client_rel" -name .git -prune -o -type f -name '*.md' -print -quit 2>/dev/null)" || block "listing the client folder failed"
[ -n "$first_md" ] || block "--client names a folder with no commercial page below it"

work="$(mktemp -d "${TMPDIR:-/tmp}/loam-grad-XXXXXX")" || block "mktemp failed"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/empty" "$work/tree" "$work/stage" "$work/dumpdir"
: > "$work/none"
status=0

# 1. Shared history: any commit object present in both repositories, reachable or not.
commits() { gitenv -C "$1" cat-file --batch-all-objects --batch-check='%(objecttype) %(objectname)' | awk '$1 == "commit" { print $2 }' | sort -u; }
commits "$eng" > "$work/eng-oids" || block "listing the engagement objects failed"
commits "$com" > "$work/com-oids" || block "listing the commercial objects failed"
comm -12 "$work/eng-oids" "$work/com-oids" > "$work/shared" || block "comparing histories failed"
if [ -s "$work/shared" ]; then
  echo "REFUSED: the engagement repo shares history with the commercial hub; create it empty." >&2
  exit 1
fi

# Materialize what will be scanned. An unreadable file stops the run.
tar -C "$eng" --exclude=.git -cf - . | tar -C "$work/tree" -xf - || block "copy of the engagement tree failed (unreadable file?)"
gitenv -C "$eng" cat-file --batch-all-objects --batch > "$work/dump.raw" || block "object dump failed"
# NUL becomes a newline first so tree entry names are text (BSD grep stops a line at NUL and would
# swallow what follows); then header lines are dropped (they are hex ids).
LC_ALL=C tr '\000' '\n' < "$work/dump.raw" | LC_ALL=C grep -a -v -E '^[0-9a-f]{40,64} (commit|tree|blob|tag) [0-9]+$' > "$work/dumpdir/objects.txt"
ps=("${PIPESTATUS[@]}")
{ [ "${ps[0]}" -eq 0 ] && [ "${ps[1]}" -le 1 ]; } || block "object dump failed"
rm -f "$work/dump.raw"

# Figure view: no git-internal numbers (modes, timestamps, zones, ids). Blob contents, commit and
# tag messages, identities without time, and tree entry names only.
gitenv -C "$eng" cat-file --batch-all-objects --batch-check='%(objecttype) %(objectname)' > "$work/types" || block "listing objects failed"
awk '$1 == "blob" { print $2 }' "$work/types" > "$work/blob-ids" || block "listing blobs failed"
awk '$1 == "commit" || $1 == "tag" { print $2 }' "$work/types" > "$work/msg-ids" || block "listing commits failed"
gitenv -C "$eng" cat-file --batch < "$work/blob-ids" > "$work/blobs.raw" || block "blob dump failed"
gitenv -C "$eng" cat-file --batch < "$work/msg-ids" > "$work/msgs.raw" || block "commit dump failed"
(
  LC_ALL=C tr '\000' '\n' < "$work/blobs.raw" | LC_ALL=C grep -a -v -E '^[0-9a-f]{40,64} blob [0-9]+$'
  ps=("${PIPESTATUS[@]}"); { [ "${ps[0]}" -eq 0 ] && [ "${ps[1]}" -le 1 ]; } || exit 9
  LC_ALL=C grep -a -v -E -e '^[0-9a-f]{40,64} (commit|tag) [0-9]+$' -e '^(tree|parent|object|type) [0-9a-f]+$' "$work/msgs.raw" \
    | LC_ALL=C sed -E '/^(author|committer|tagger) /s/ [0-9]+ [+-][0-9]{4}$//'
  ps=("${PIPESTATUS[@]}"); { [ "${ps[0]}" -le 1 ] && [ "${ps[1]}" -eq 0 ]; } || exit 9
  gitenv -C "$eng" rev-list --objects --all | sed 's/^[0-9a-f]* *//' || exit 9
  gitenv -C "$eng" ls-files -z | tr '\000' '\n' || exit 9
) > "$work/figview.txt" 2>/dev/null || block "building the figure view failed"
rm -f "$work/blobs.raw" "$work/msgs.raw"
{ (cd "$work/tree" && find . -mindepth 1 -print) || exit 1
  (cd "$work/tree" && find . -type l -exec readlink {} \;) || exit 1
  gitenv -C "$eng" ls-files --stage || exit 1
} > "$work/paths.txt" 2>/dev/null || block "listing paths failed"
{ (cd "$work/tree" && find . -mindepth 1 -print) || exit 1
  (cd "$work/tree" && find . -type l -exec readlink {} \;) || exit 1
  gitenv -C "$eng" ls-files -z | tr '\000' '\n' || exit 1
} > "$work/pathsfig.txt" 2>/dev/null || block "listing paths failed"

# LFS pointers hide content from every scan: refuse.
find "$work/tree" -name .gitattributes -type f -exec grep -l 'filter=lfs' {} + > "$work/lfs" 2>/dev/null
if [ -s "$work/lfs" ]; then
  echo "REFUSED: .gitattributes uses filter=lfs; pointers hide content from the scan." >&2; exit 1
fi
rc=0; LC_ALL=C grep -a -q 'filter=lfs' "$work/dumpdir/objects.txt" || rc=$?
case "$rc" in 0) echo "REFUSED: history references filter=lfs; pointers hide content from the scan." >&2; exit 1 ;; 1) ;; *) block "scan of the object dump failed" ;; esac

n=0
for t in "${texts[@]+"${texts[@]}"}"; do n=$((n + 1)); cp "$t" "$work/stage/text-$n.txt" || block "copy failed"; done

# 2. Secrets: tree, object dump, texts.
leaks() { # <dir> <place>
  (cd "$work/empty" && gitleaks dir "$1" --config "$config" --ignore-gitleaks-allow \
    --gitleaks-ignore-path "$work/none" --no-banner --redact --exit-code 1 >&2)
  case "$?" in 0) ;; 1) echo "FINDING: gitleaks reported a secret in the $2" >&2; status=1 ;; *) block "gitleaks failed on the $2" ;; esac
}
leaks "$work/tree" "tree"
leaks "$work/dumpdir" "git objects"
[ "$n" -eq 0 ] || leaks "$work/stage" "texts"

# 3. Terms. Commercial names need 4+ characters and are not structural words; deny-file entries
#    are always taken whole.
norm() { LC_ALL=C tr '[:upper:]' '[:lower:]' | LC_ALL=C tr -cs 'a-z0-9\200-\377' ' '; }
: > "$work/terms"; : > "$work/sterms"; : > "$work/figures"
skipped=0
strict_ok() { # <normalized value>: true when add_term would keep it as a commercial name
  case "$1" in ''|index|log|readme|wiki|clients|client|pages|docs|notes|overview|proposal|scope) return 1 ;; esac
  [ "${#1}" -ge 4 ]
}
cname="$(printf '%s' "$(basename "$client_rel")" | norm | sed 's/^ *//;s/ *$//')" || block "normalization failed"
# A short or structural client name is never a term, so there is nothing to exempt.
cname_strict=0; strict_ok "$cname" && cname_strict=1
exempted=0
is_cname() { # <value>: true when it normalizes to the client folder's own name
  local t
  t="$(printf '%s' "$1" | norm | sed 's/^ *//;s/ *$//')" || block "normalization failed"
  [ "$cname_strict" -eq 1 ] && [ "$t" = "$cname" ]
}
add_term() { # <value> <strict: 1 for commercial names>
  local t sq
  t="$(printf '%s' "$1" | norm | sed 's/^ *//;s/ *$//')" || block "normalization failed"
  if [ -z "$t" ]; then
    [ "$2" = 1 ] && return 0
    block "a deny-file entry has no letters or digits"
  fi
  if [ "$2" = 1 ] && ! strict_ok "$t"; then skipped=$((skipped + 1)); return 0; fi
  printf ' %s \n' "$t" >> "$work/terms"
  case "$t" in *' '*) sq="${t// /}"; [ "${#sq}" -lt 6 ] || printf '%s\n' "$sq" >> "$work/sterms" ;; esac
}
# shellcheck disable=SC2016 # awk program, not shell expansion
title_awk='NR == 1 && $0 == "---" { fm = 1; next }
fm && $0 == "---" { fm = 0; next }
fm && /^title:/ { sub(/^title:[ \t]*/, ""); q = sprintf("%c", 39); gsub("^[\"" q "]|[\"" q "]$", ""); print; next }
!fm && /^# / { sub(/^# /, ""); print; exit }'
find "$com" -name .git -prune -o -type f -name '*.md' -print0 > "$work/com-pages" || block "listing commercial pages failed"
[ -s "$work/com-pages" ] || block "no commercial pages found in $com; check --commercial"
while IFS= read -r -d '' f; do
  rel="${f#"$com"/}"
  own=0; case "$rel" in "$client_rel"/*) own=1 ;; esac
  b="$(basename "$rel" .md)"
  if [ "$own" -eq 1 ] && is_cname "$b"; then exempted=1; else add_term "$b" 1; fi
  d="$(dirname "$rel")"
  while [ "$d" != "." ] && [ "$d" != "/" ]; do
    if [ "$d" = "$client_rel" ] && [ "$cname_strict" -eq 1 ]; then exempted=1; else add_term "$(basename "$d")" 1; fi
    d="$(dirname "$d")"
  done
  awk "$title_awk" "$f" > "$work/titles" || block "reading a commercial page failed"
  while IFS= read -r line; do
    if [ "$own" -eq 1 ] && is_cname "$line"; then exempted=1; else add_term "$line" 1; fi
  done < "$work/titles"
done < "$work/com-pages"
# Backstop: the path checks above should make this unreachable.
[ "$cname_strict" -eq 0 ] || [ "$exempted" -eq 1 ] || block "the client folder matched no commercial page path; pass it as spelled on disk"
[ "$exempted" -eq 0 ] || echo "NOTE: the graduating client's own name was exempt." >&2
add_term "$(basename "$com")" 1
cr="$(gitenv -C "$com" remote get-url origin 2>/dev/null || true)"
[ -z "$cr" ] || { cr="${cr%.git}"; add_term "$(basename "$cr")" 1; add_term "${cr#*://}" 1; }
have_fig=0
while IFS= read -r line || [ -n "$line" ]; do
  line="${line%$'\r'}"
  case "$line" in
    ''|'#'*) ;;
    figure:*) v="$(printf '%s' "${line#figure:}" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
              have_fig=1
              case "$(printf '%s' "$v" | tr '[:upper:]' '[:lower:]')" in none) ;; *) printf '%s\n' "$v" >> "$work/figures" ;; esac ;;
    *) add_term "$line" 0 ;;
  esac
done < "$deny"
[ "$have_fig" -eq 1 ] || block "the deny file needs at least one figure: entry (or figure:none)"
[ -s "$work/terms" ] || block "no terms to check; refusing to report clean"
[ "$skipped" -eq 0 ] || echo "NOTE: $skipped short or structural commercial names were not checked." >&2

check() { # <label> <file> [<figure view file>]
  local rc hit figfile
  figfile="${3:-$2}"
  norm < "$2" > "$work/n1" || block "normalizing $1 failed"
  { printf ' '; cat "$work/n1"; printf ' '; } > "$work/n2" || block "normalizing $1 failed"
  rc=0; LC_ALL=C grep -a -q -F -f "$work/terms" "$work/n2" || rc=$?
  case "$rc" in 0) echo "FINDING: commercial title, slug or restricted name present in $1" >&2; status=1 ;; 1) ;; *) block "term scan failed on $1" ;; esac
  if [ -s "$work/sterms" ]; then
    LC_ALL=C tr -d ' ' < "$work/n1" > "$work/n3" || block "normalizing $1 failed"
    rc=0; LC_ALL=C grep -a -q -F -f "$work/sterms" "$work/n3" || rc=$?
    case "$rc" in 0) echo "FINDING: commercial title, slug or restricted name present in $1 (spaces removed)" >&2; status=1 ;; 1) ;; *) block "term scan failed on $1" ;; esac
  fi
  if [ -s "$work/figures" ]; then
    hit="$(LC_ALL=C awk -f "$here/figure-match.awk" "$work/figures" "$figfile")" || block "figure scan failed on $1"
    [ -z "$hit" ] || { echo "FINDING: restricted figure present in $1" >&2; status=1; }
  fi
}
# A file's own path may hold a term: label it by number then (the path check reports the name).
label_hits() { # <label>
  local rc
  printf ' %s ' "$(printf '%s' "$1" | norm)" > "$work/l1" || block "normalizing a label failed"
  rc=0; LC_ALL=C grep -a -q -F -f "$work/terms" "$work/l1" || rc=$?
  case "$rc" in 0) return 0 ;; 1) ;; *) block "term scan failed on a label" ;; esac
  if [ -s "$work/sterms" ]; then
    LC_ALL=C tr -d ' ' < "$work/l1" > "$work/l2" || block "normalizing a label failed"
    rc=0; LC_ALL=C grep -a -q -F -f "$work/sterms" "$work/l2" || rc=$?
    case "$rc" in 0) return 0 ;; 1) ;; *) block "term scan failed on a label" ;; esac
  fi
  if [ -s "$work/figures" ]; then
    printf '%s\n' "$1" > "$work/l3" || block "writing a label failed"
    hit="$(LC_ALL=C awk -f "$here/figure-match.awk" "$work/figures" "$work/l3")" || block "figure scan failed on a label"
    [ -z "$hit" ] || return 0
  fi
  return 1
}
find "$work/tree" -type f -print0 > "$work/tree-files" || block "listing the tree failed"
fileno=0
while IFS= read -r -d '' f; do
  fileno=$((fileno + 1)); label="${f#"$work"/tree/}"
  if label_hits "$label"; then label="tree file #$fileno"; fi
  check "$label" "$f"
done < "$work/tree-files"
check "paths and symlink targets" "$work/paths.txt" "$work/pathsfig.txt"
check "git objects" "$work/dumpdir/objects.txt" "$work/figview.txt"
for f in "$work"/stage/text-*.txt; do [ -f "$f" ] && check "$(basename "$f")" "$f"; done

[ "$status" -eq 0 ] && echo "GRADUATION CLEAN"
exit "$status"
