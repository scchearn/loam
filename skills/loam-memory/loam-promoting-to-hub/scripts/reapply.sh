#!/usr/bin/env bash
# Rebase a promotion branch onto the hub's current default branch after another promotion
# landed (for example squash-merged), re-applying index lines and log entries exactly once.
# Usage: reapply.sh --clone <hub clone> --branch promote/<name> --runtime <loam> [--default-branch main]
#   [--deny-file <file>] [--source-repo <dir>] [--push]
# Without --push this is a dry run: it rebases, lints (hub, markdown, seals) and rescans
# in the temporary worktree, then discards everything; only --push updates the remote branch.
# Works in a temporary worktree; the clone's HEAD, index and working tree are never touched.
# index.md and log.md conflicts are resolved by keeping upstream and appending only the
# branch's lines (index) or entries (log) that upstream lacks. Any other conflict aborts the
# rebase and exits 6 with nothing changed, so knowledge is never silently dropped.
# Exit: 0 ok, 2 usage/tool, 5 scan or lint finding, 6 unresolved conflict, 7 duplicate after reapply.
set -u

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
die() { echo "reapply: $1" >&2; exit "${2:-2}"; }
g() { env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE -u GIT_OBJECT_DIRECTORY -u GIT_ALTERNATE_OBJECT_DIRECTORIES -u GIT_COMMON_DIR -u GIT_NAMESPACE GIT_TERMINAL_PROMPT=0 git "$@"; }

clone=""; branch=""; default_branch=""; runtime=""; push=0; deny=""; srcrepo=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --clone) clone="${2:-}"; shift 2 ;;
    --branch) branch="${2:-}"; shift 2 ;;
    --default-branch) default_branch="${2:-}"; shift 2 ;;
    --runtime) runtime="${2:-}"; shift 2 ;;
    --push) push=1; shift ;;
    --deny-file) deny="${2:-}"; shift 2 ;;
    --source-repo) srcrepo="${2:-}"; shift 2 ;;
    *) die "unknown argument: $1" ;;
  esac
done
[ -n "$clone" ] && [ -n "$branch" ] && [ -n "$runtime" ] || die "usage: reapply.sh --clone <dir> --branch promote/<name> --runtime <loam>"
case "$branch" in promote/*) ;; *) die "only promote/* branches are reapplied" ;; esac

g -C "$clone" fetch --quiet origin >/dev/null 2>&1 || die "fetch failed"
if [ -z "$default_branch" ]; then
  default_branch="$(g -C "$clone" symbolic-ref --quiet --short refs/remotes/origin/HEAD 2>/dev/null | sed 's|^origin/||')"
  [ -n "$default_branch" ] || default_branch=main
fi
base_ref="refs/remotes/origin/$default_branch"
old="$(g -C "$clone" rev-parse --verify --quiet "refs/remotes/origin/$branch^{commit}")" || die "no remote branch $branch"
g -C "$clone" rev-parse --verify --quiet "$base_ref^{commit}" >/dev/null || die "no origin/$default_branch"

work="$(mktemp -d "${TMPDIR:-/tmp}/loam-reapply-XXXXXX")" || die "mktemp failed"
wt="$work/wt"; tmpbranch="reapply-tmp-$$"; wt_made=0
# shellcheck disable=SC2329
cleanup() {
  [ "$wt_made" -eq 0 ] || g -C "$clone" worktree remove --force "$wt" >/dev/null 2>&1
  g -C "$clone" worktree prune >/dev/null 2>&1
  g -C "$clone" branch -D "$tmpbranch" >/dev/null 2>&1
  rm -rf "$work"
}
trap cleanup EXIT
g -C "$clone" worktree add --quiet --no-track -b "$tmpbranch" "$wt" "refs/remotes/origin/$branch" >/dev/null 2>&1 || die "worktree add failed"
wt_made=1

# Keep upstream, then append only what the branch adds: index lines (line mode) or log entries (block mode).
union() { # union <mode> <ours> <theirs> <out>
  awk -v mode="$1" -v out="$4" '
    FILENAME == ARGV[1] { print > out; ours[$0] = 1; if ($0 ~ /^## /) heads[$0] = 1; next }
    mode == "log" {
      if ($0 ~ /^## /) { keep = !($0 in heads); if (keep) { print "" > out; print > out } ; next }
      if (keep && $0 != "") print > out
      next
    }
    { if ($0 != "" && !($0 in ours)) print > out }
  ' "$2" "$3"
}
in_rebase() { [ -d "$(g -C "$wt" rev-parse --git-path rebase-merge)" ] || [ -d "$(g -C "$wt" rev-parse --git-path rebase-apply)" ]; }

g -C "$wt" -c core.editor=true rebase "$base_ref" >/dev/null 2>&1
guard=0
while in_rebase; do
  guard=$((guard + 1)); [ "$guard" -le 200 ] || { g -C "$wt" rebase --abort >/dev/null 2>&1; die "too many rebase steps" 6; }
  conflicted="$(g -C "$wt" diff --name-only --diff-filter=U)"
  [ -n "$conflicted" ] || { GIT_EDITOR=true g -C "$wt" -c core.editor=true rebase --continue >/dev/null 2>&1 || true; continue; }
  while IFS= read -r f; do
    case "$f" in
      wiki/index.md|wiki/log.md)
        g -C "$wt" show ":2:$f" > "$work/ours" 2>/dev/null || { g -C "$wt" rebase --abort >/dev/null 2>&1; die "unresolved conflict in $f" 6; }
        g -C "$wt" show ":3:$f" > "$work/theirs" 2>/dev/null || { g -C "$wt" rebase --abort >/dev/null 2>&1; die "unresolved conflict in $f" 6; }
        [ "$f" = "wiki/log.md" ] && m=log || m=index
        union "$m" "$work/ours" "$work/theirs" "$wt/$f"
        g -C "$wt" add "$f" >/dev/null 2>&1 ;;
      *) g -C "$wt" rebase --abort >/dev/null 2>&1; die "unresolved conflict in $f; resolve it by amending the page by hand" 6 ;;
    esac
  done <<< "$conflicted"
  GIT_EDITOR=true g -C "$wt" -c core.editor=true rebase --continue >/dev/null 2>&1 || true
done
g -C "$wt" merge-base --is-ancestor "$base_ref" HEAD || die "rebase did not land on origin/$default_branch" 6

# Each index line and log entry exactly once.
dup="$( { grep '^- \[\[' "$wt/wiki/index.md" 2>/dev/null | sort | uniq -d; grep '^## \[' "$wt/wiki/log.md" 2>/dev/null | sort | uniq -d; } )"
[ -z "$dup" ] || die "duplicate index lines or log entries after reapply" 7

for domain in hub markdown seals; do
  if [ "$domain" = hub ]; then extra=(--changed-from "$base_ref"); else extra=(); fi
  out="$("$runtime" lint --only "$domain" "${extra[@]+"${extra[@]}"}" "$wt" 2>&1)" || { printf '%s\n' "$out" >&2; die "$domain lint findings after reapply" 5; }
done
# The scan and the source-repo deny run on every reapply, dry run included.
bash "$here/scan-promotion.sh" --runtime "$runtime" --repo "$wt" --base "$base_ref" --branch "$branch" ${deny:+--deny-file "$deny"} ${srcrepo:+--source-repo "$srcrepo"}
case "$?" in 0) ;; 1) die "scan finding; nothing was pushed" 5 ;; *) die "scan could not run; nothing was pushed" 2 ;; esac
if [ "$push" -eq 1 ]; then
  g -C "$wt" push --quiet --force-with-lease="refs/heads/$branch:$old" origin "HEAD:refs/heads/$branch" >/dev/null 2>&1 || die "push failed"
fi
echo "REAPPLIED $branch $(g -C "$wt" rev-parse --short=12 HEAD)"
exit 0
