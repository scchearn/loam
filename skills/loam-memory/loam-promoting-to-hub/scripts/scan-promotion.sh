#!/usr/bin/env bash
# Pre-push scan for a promotion branch. Fail closed: any finding or any tool problem blocks the push.
# Usage: scan-promotion.sh --repo <worktree> --base <ref> [--text <file>]... [--branch <name>] [--deny-file <file>] [--source-repo <dir>]
#   --source-repo the non-org source repository: its directory name, remote name and remote path are denied
#   --text      drafted PR title/body files (scanned as text; also checked against the deny list)
#   --deny-file one entry per line: a restricted name (case-insensitive, fixed string) or
#               `figure:<number>` (matched after dropping separators, currency symbols and k/m suffixes)
# Checks: gitleaks (pinned config) over base..HEAD and the PR text and branch name; restricted
# names and figures over the diff, commit messages, PR text and branch name.
# Exit: 0 clean, 1 finding, 2 tool missing or bad usage.
set -u

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
config="$here/gitleaks-pinned.toml"
block() { echo "BLOCKED: $1" >&2; exit 2; }

repo=""; base=""; branch=""; deny=""; srcrepo=""; texts=()
while [ "$#" -gt 0 ]; do
  case "$1" in
    --repo) repo="${2:-}"; shift 2 ;;
    --base) base="${2:-}"; shift 2 ;;
    --branch) branch="${2:-}"; shift 2 ;;
    --deny-file) deny="${2:-}"; shift 2 ;;
    --text) texts+=("${2:-}"); shift 2 ;;
    --source-repo) srcrepo="${2:-}"; shift 2 ;;
    *) block "unknown argument: $1" ;;
  esac
done
[ -n "$repo" ] && [ -n "$base" ] || block "usage: scan-promotion.sh --repo <dir> --base <ref> [--text <file>]... [--branch <name>] [--deny-file <file>]"
command -v gitleaks >/dev/null 2>&1 || block "gitleaks is not installed; nothing can be pushed unscanned."
[ -f "$config" ] || block "pinned gitleaks config missing: $config"
[ -z "$deny" ] || [ -f "$deny" ] || block "no such deny file: $deny"
for t in "${texts[@]+"${texts[@]}"}"; do [ -f "$t" ] || block "no such text file: $t"; done

gitenv() { env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE -u GIT_OBJECT_DIRECTORY -u GIT_ALTERNATE_OBJECT_DIRECTORIES -u GIT_COMMON_DIR -u GIT_NAMESPACE git "$@"; }
head_sha="$(gitenv -C "$repo" rev-parse HEAD 2>/dev/null)" || block "not a git repo: $repo"
base_sha="$(gitenv -C "$repo" rev-parse "$base^{commit}" 2>/dev/null)" || block "cannot resolve base: $base"

work="$(mktemp -d "${TMPDIR:-/tmp}/loam-pscan-XXXXXX")" || block "mktemp failed"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/empty" "$work/stage"
: > "$work/none"
status=0

# 1. gitleaks over the commits, from an empty cwd, ignoring inline allows and any ignore file in the tree.
(cd "$work/empty" && gitleaks git "$repo" --log-opts "$base_sha..$head_sha" --config "$config" \
  --ignore-gitleaks-allow --gitleaks-ignore-path "$work/none" --no-banner --redact --exit-code 1 >&2)
case "$?" in 0) ;; 1) echo "FINDING: gitleaks reported a secret in the commits" >&2; status=1 ;; *) block "gitleaks failed on the commits" ;; esac

# 2. gitleaks over the PR text and branch name.
n=0
for t in "${texts[@]+"${texts[@]}"}"; do n=$((n + 1)); cp "$t" "$work/stage/text-$n.txt" || block "copy failed"; done
[ -z "$branch" ] || printf '%s\n' "$branch" > "$work/stage/branch.txt"
(cd "$work/empty" && gitleaks dir "$work/stage" --config "$config" --ignore-gitleaks-allow \
  --gitleaks-ignore-path "$work/none" --no-banner --redact --exit-code 1 >&2)
case "$?" in 0) ;; 1) echo "FINDING: gitleaks reported a secret in the PR text or branch name" >&2; status=1 ;; *) block "gitleaks failed on the PR text" ;; esac

# 3. Restricted names and figures over diff, commit messages, PR text and branch name.
if [ -n "$srcrepo" ]; then
  : >> "$work/deny-auto"
  basename "$srcrepo" >> "$work/deny-auto"
  sr="$(gitenv -C "$srcrepo" remote get-url origin 2>/dev/null || true)"
  [ -z "$sr" ] || { sr="${sr%.git}"; basename "$sr" >> "$work/deny-auto"; printf '%s\n' "${sr#*://}" >> "$work/deny-auto"; }
  if [ -n "$deny" ]; then cat "$deny" "$work/deny-auto" > "$work/deny-all"; else cp "$work/deny-auto" "$work/deny-all"; fi
  deny="$work/deny-all"
fi
if [ -n "$deny" ]; then
  grep -v -e '^[[:space:]]*#' -e '^[[:space:]]*$' -e '^figure:' "$deny" > "$work/terms" || true
  sed -n 's/^figure:[[:space:]]*//p' "$deny" > "$work/figures"
  gitenv -C "$repo" diff "$base_sha..$head_sha" > "$work/s-diff" 2>/dev/null || block "git diff failed"
  gitenv -C "$repo" log --format=%B "$base_sha..$head_sha" > "$work/s-commits" 2>/dev/null || block "git log failed"
  cp "$work/stage"/* "$work/" 2>/dev/null
  for src in "$work"/s-diff "$work"/s-commits "$work"/text-*.txt "$work"/branch.txt; do
    [ -f "$src" ] || continue
    label="$(basename "$src")"
    if [ -s "$work/terms" ] && grep -q -i -F -f "$work/terms" "$src"; then
      echo "FINDING: restricted name present in $label" >&2; status=1
    fi
    if [ -s "$work/figures" ]; then
      hit="$(LC_ALL=C awk -f "$here/figure-match.awk" "$work/figures" "$src")"
      [ -z "$hit" ] || { echo "FINDING: restricted figure present in $label" >&2; status=1; }
    fi
  done
fi
[ "$status" -eq 0 ] && echo "SCAN CLEAN"
exit "$status"
