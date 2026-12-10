#!/usr/bin/env bash
# Promote one page from a project loam into an org hub as an owner-reviewable PR.
# Usage: promote.sh --runtime <loam> --clone <hub clone> --page <source page> --session-id <id>
#   --forge github --repo <owner/name> | --forge ado --org <url> --project <p> --repository <r>
#   --origin <stamp origin> --actor <login> --attest-flow
#   [--origin-tier org|engagement|restricted|client-shared|local] [--hub-source hub.org|registry|confirmed]
#   [--hub-tier org] [--org-hub <slug-or-url>]... [--deny-host <host>]... [--expect-identity <login>]
#   [--source-repo <dir>] [--revision <rev>] [--dest <kind/slug.md>] [--summary <text>]
#   [--deny-file <file>] [--default-branch <name>] [--qmd-collection <name>]
# The hub clone's HEAD, index and working tree are never touched: work happens in a temporary
# `git worktree add` tree. Nothing is pushed unless the pre-push scan is clean.
# Exit: 0 ok, 2 usage/tool/runtime problem, 3 target refused, 4 page refused, 5 scan finding,
#       11 a closed, unmerged PR already rejected this page.
set -u

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
die() { echo "promote: $1" >&2; exit "${2:-2}"; }
g() { env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE -u GIT_OBJECT_DIRECTORY -u GIT_ALTERNATE_OBJECT_DIRECTORIES -u GIT_COMMON_DIR -u GIT_NAMESPACE GIT_TERMINAL_PROMPT=0 git "$@"; }

runtime=""; clone=""; page=""; session=""; forge=""; repo=""; org=""; project=""; repository=""
origin=""; actor=""; attest=0; origin_tier=""; hub_source="confirmed"; hub_tier="org"
expect=""; source_repo=""; revision=""; dest=""; summary=""; deny_user=""; default_branch=""; qmd_coll=""
org_hubs=(); deny_hosts=()
while [ "$#" -gt 0 ]; do
  case "$1" in
    --runtime) runtime="${2:-}"; shift 2 ;;
    --clone) clone="${2:-}"; shift 2 ;;
    --page) page="${2:-}"; shift 2 ;;
    --session-id) session="${2:-}"; shift 2 ;;
    --forge) forge="${2:-}"; shift 2 ;;
    --repo) repo="${2:-}"; shift 2 ;;
    --org) org="${2:-}"; shift 2 ;;
    --project) project="${2:-}"; shift 2 ;;
    --repository) repository="${2:-}"; shift 2 ;;
    --origin) origin="${2:-}"; shift 2 ;;
    --actor) actor="${2:-}"; shift 2 ;;
    --attest-flow) attest=1; shift ;;
    --origin-tier) origin_tier="${2:-}"; shift 2 ;;
    --hub-source) hub_source="${2:-}"; shift 2 ;;
    --hub-tier) hub_tier="${2:-}"; shift 2 ;;
    --org-hub) org_hubs+=("${2:-}"); shift 2 ;;
    --deny-host) deny_hosts+=("${2:-}"); shift 2 ;;
    --expect-identity) expect="${2:-}"; shift 2 ;;
    --source-repo) source_repo="${2:-}"; shift 2 ;;
    --revision) revision="${2:-}"; shift 2 ;;
    --dest) dest="${2:-}"; shift 2 ;;
    --summary) summary="${2:-}"; shift 2 ;;
    --deny-file) deny_user="${2:-}"; shift 2 ;;
    --default-branch) default_branch="${2:-}"; shift 2 ;;
    --qmd-collection) qmd_coll="${2:-}"; shift 2 ;;
    *) die "unknown argument: $1" ;;
  esac
done
for v in runtime clone page session forge origin_tier actor; do [ -n "${!v}" ] || die "missing --${v//_/-}"; done
[ "$attest" -eq 1 ] || die "pass --attest-flow only after applying the hub flow rule and stripping what only the source's readers may know" 4
[ -f "$page" ] || die "no such page" 4
[ -d "$clone/.git" ] || [ -f "$clone/.git" ] || die "not a git clone: --clone"
case "$origin_tier" in
  org) [ -n "$origin" ] || die "missing --origin" ;;
  engagement|restricted|client-shared|local)
    # A non-org source is stamped with the salted, opaque identity of its repository; a given
    # --origin must equal it. A `local` source is stamped as `restricted`.
    [ -n "$source_repo" ] || source_repo="$(g -C "$(dirname "$page")" rev-parse --show-toplevel 2>/dev/null)" \
      || die "cannot identify the source repository for a $origin_tier source" 4
    # A passed --source-repo must contain the page.
    src_top="$(g -C "$source_repo" rev-parse --show-toplevel 2>/dev/null)" || die "--source-repo is not a git repository" 4
    page_abs="$(cd "$(dirname "$page")" && pwd -P)/$(basename "$page")"
    case "$page_abs" in "$(cd "$src_top" && pwd -P)"/*) ;; *) die "--source-repo does not contain the page" 4 ;; esac
    expected_origin="$(bash "$here/origin-id.sh" --tier "$origin_tier" --source-repo "$source_repo")" || die "cannot compute the opaque origin" 4
    [ -n "$origin" ] || origin="$expected_origin"
    [ "$origin" = "$expected_origin" ] || die "origin must be the opaque salted identity of the source repository (scripts/origin-id.sh)" 4 ;;
  *) die "unknown --origin-tier" ;;
esac
case "$actor" in *@*|*[[:space:]]*) die "actor must be a login, never an email" ;; esac
session="$(printf '%s' "$session" | tr -c 'A-Za-z0-9._-' '-' | cut -c1-40)"

# ---- Target binding -------------------------------------------------------------------------
[ "$hub_tier" = "org" ] || die "refused: only an org-tier hub accepts promotions (got a $hub_tier target)" 3
case "$hub_source" in hub.org|registry|confirmed) ;; *) die "refused: --hub-source must be hub.org, registry or confirmed" 3 ;; esac
remote_url="$(g -C "$clone" remote get-url origin 2>/dev/null)" || die "clone has no origin remote" 3
url_path="${remote_url%.git}"
case "$forge" in
  github)
    [ -n "$repo" ] || die "github needs --repo <owner>/<name>"
    slug_ref="$repo"; tail_match="$repo" ;;
  ado)
    [ -n "$org" ] && [ -n "$project" ] && [ -n "$repository" ] || die "ado needs --org --project --repository"
    slug_ref="$project/$repository"; tail_match="$repository" ;;
  *) die "--forge must be github or ado" ;;
esac
case "$url_path" in *"/$tail_match"|*":$tail_match") ;; *) die "refused: the clone's remote is not the named hub repository" 3 ;; esac
[ "$forge" = "github" ] || case "$url_path" in *"$project/_git/$repository") ;; *) die "refused: the clone's remote is not the named hub repository" 3 ;; esac
if [ "$hub_source" = "confirmed" ]; then
  ok=0
  for h in "${org_hubs[@]+"${org_hubs[@]}"}"; do
    case "$h" in *"$slug_ref"|*"$slug_ref.git"|*"$tail_match") ok=1 ;; esac
  done
  [ "$ok" -eq 1 ] || die "refused: a user-confirmed remote must match a configured org hub (--org-hub)" 3
fi
for h in "${deny_hosts[@]+"${deny_hosts[@]}"}"; do
  case "$remote_url$org" in *"$h"*) die "refused: target is on a client host" 3 ;; esac
done
if [ "$forge" = "github" ]; then
  command -v gh >/dev/null 2>&1 || die "gh is not installed" 2
  [ -n "${GH_TOKEN:-${GITHUB_TOKEN:-}}" ] || die "refused: set a per-source GH_TOKEN; promote never switches accounts" 3
  export GH_TOKEN="${GH_TOKEN:-$GITHUB_TOKEN}"
  who="$(gh api user --jq .login 2>/dev/null)" || die "refused: cannot determine the authenticated identity" 3
  [ "$who" = "${expect:-$actor}" ] || die "refused: the authenticated account is not the expected identity" 3
  vis="$(gh repo view "$repo" --json visibility --jq .visibility 2>/dev/null)" || die "refused: cannot read repository visibility" 3
  case "$vis" in PRIVATE|private|INTERNAL|internal) ;; *) die "refused: the hub repository is not private" 3 ;; esac
else
  command -v az >/dev/null 2>&1 || die "az is not installed" 2
  az extension show --name azure-devops >/dev/null 2>&1 || die "the az devops extension is not installed" 2
  [ -n "${AZURE_DEVOPS_EXT_PAT:-}" ] || die "refused: set a per-source AZURE_DEVOPS_EXT_PAT; promote never switches accounts" 3
  [ -n "$expect" ] || die "ado needs --expect-identity" 3
  # The PAT's own identity (connectionData), not the az login account. Not `az devops invoke`:
  # cloud organizations omit the Location area. The header goes by 0600 file, never argv.
  hdr="$(mktemp "${TMPDIR:-/tmp}/loam-promote-auth-XXXXXX")" || die "mktemp failed"
  printf '{"Authorization":"Basic %s"}' "$(printf ':%s' "$AZURE_DEVOPS_EXT_PAT" | base64 | tr -d '\n')" > "$hdr"
  # shellcheck disable=SC2016 # the JMESPath key "$value" is literal; the shell must not expand it
  who="$(az rest --method get --url "${org%/}/_apis/connectionData" --skip-authorization-header --headers "@$hdr" --query 'authenticatedUser.properties.Account."$value"' -o tsv 2>/dev/null)"; rc=$?
  rm -f "$hdr"
  [ "$rc" -eq 0 ] || die "refused: cannot determine the authenticated identity" 3
  [ "$who" = "$expect" ] || die "refused: the authenticated account is not the expected identity" 3
  vis="$(az devops project show --project "$project" --organization "$org" --query visibility -o tsv 2>/dev/null)" || die "refused: cannot read project visibility" 3
  case "$vis" in private|Private) ;; *) die "refused: the hub project is not private" 3 ;; esac
fi

# ---- Source facts (never printed) -----------------------------------------------------------
if [ -z "$revision" ]; then
  src_dir="${source_repo:-$(dirname "$page")}"
  rev=""
  if g -C "$src_dir" rev-parse --git-dir >/dev/null 2>&1 \
     && [ -z "$(g -C "$src_dir" status --porcelain -- "$page" 2>/dev/null)" ] \
     && g -C "$src_dir" ls-files --error-unmatch -- "$page" >/dev/null 2>&1; then
    rev="$(g -C "$src_dir" rev-parse HEAD)"
  else
    if command -v sha256sum >/dev/null 2>&1; then sum="$(sha256sum "$page" | cut -d' ' -f1)"; else sum="$(shasum -a 256 "$page" | cut -d' ' -f1)"; fi
    rev="uncommitted:$sum"
  fi
  revision="$rev"
fi

slug="$(basename "$page" .md | tr '[:upper:]' '[:lower:]' | tr -c 'a-z0-9\n' '-' | sed -E 's/-+/-/g; s/^-//; s/-$//')"
[ -n "$slug" ] || die "cannot derive a slug" 4
title="$(awk 'NR==1 && /^---[ \t]*$/ {fm=1; next} fm && /^---[ \t]*$/ {fm=0; next} fm && /^title:/ {sub(/^title:[ \t]*/,""); gsub(/^"|"$/,""); print; exit} !fm && /^# / {sub(/^# */,""); print; exit}' "$page")"
[ -n "$title" ] || title="$slug"
case "$title" in *\"*) die "refused: a double quote in the page title would break the PR title; reword the title" 4 ;; esac

work="$(mktemp -d "${TMPDIR:-/tmp}/loam-promote-XXXXXX")" || die "mktemp failed"
wt="$work/wt"
created_branch=""; pushed=0; wt_made=0
# shellcheck disable=SC2329
cleanup() {
  if [ "$wt_made" -eq 1 ]; then g -C "$clone" worktree remove --force "$wt" >/dev/null 2>&1; fi
  g -C "$clone" worktree prune >/dev/null 2>&1
  if [ -n "$created_branch" ] && [ "$pushed" -eq 0 ]; then g -C "$clone" branch -D "$created_branch" >/dev/null 2>&1; fi
  rm -rf "$work"
}
trap cleanup EXIT

# ---- Fetch, default branch ------------------------------------------------------------------
g -C "$clone" fetch --quiet origin >/dev/null 2>&1 || die "fetch failed; nothing promoted"
if [ -z "$default_branch" ]; then
  default_branch="$(g -C "$clone" symbolic-ref --quiet --short refs/remotes/origin/HEAD 2>/dev/null | sed 's|^origin/||')"
fi
if [ -z "$default_branch" ]; then
  for b in main master; do g -C "$clone" rev-parse --verify --quiet "refs/remotes/origin/$b" >/dev/null && { default_branch="$b"; break; }; done
fi
[ -n "$default_branch" ] || die "cannot determine the hub default branch (pass --default-branch)"
base_ref="refs/remotes/origin/$default_branch"
base_sha="$(g -C "$clone" rev-parse --verify --quiet "$base_ref^{commit}")" || die "no origin/$default_branch"

# ---- Search before create -------------------------------------------------------------------
mode="new"; amend_branch=""; amend_pr=""
for k in topics entities concepts analyses; do
  if g -C "$clone" cat-file -e "$base_sha:wiki/$k/$slug.md" 2>/dev/null; then mode="amend"; [ -n "$dest" ] || dest="$k/$slug.md"; fi
done
if [ "$mode" = "new" ]; then
  printf 'title: "%s"\ntitle: %s\n' "$title" "$title" > "$work/title-patterns"
  hit="$(g -C "$clone" grep -l -i -F -f "$work/title-patterns" "$base_sha" -- wiki 2>/dev/null | head -n1 | sed -E "s|^[0-9a-f]+:wiki/||")"
  if [ -n "$hit" ]; then mode="amend"; dest="${dest:-$hit}"; fi
fi
if [ -n "$qmd_coll" ] && command -v qmd >/dev/null 2>&1; then
  qmd search "$slug" --files -n 5 -c "$qmd_coll" 2>/dev/null | sed 's/^/SEARCH qmd: /'
fi
[ -n "$dest" ] || dest="topics/$slug.md"
case "$dest" in topics/*|entities/*|concepts/*|analyses/*) ;; *) die "--dest must be under topics, entities, concepts or analyses" 4 ;; esac
dest_slug="$(basename "$dest" .md)"

prs="$work/prs.tsv"; : > "$prs"
if [ "$forge" = "github" ]; then
  gh pr list --repo "$repo" --state all --search "$slug" --limit 50 --json number,state,headRefName,title,mergedAt --jq '.[] | [.number, .state, .headRefName, .title] | @tsv' > "$prs" 2>/dev/null || die "cannot list pull requests; nothing promoted"
else
  az repos pr list --organization "$org" --project "$project" --repository "$repository" --status all --query "[].[pullRequestId,status,sourceRefName,title]" -o tsv > "$prs" 2>/dev/null || die "cannot list pull requests; nothing promoted"
fi
needle="$(printf '%s' "$dest_slug" | tr '[:upper:]' '[:lower:]')"
while IFS=$'\t' read -r num state head ptitle; do
  [ -n "$num" ] || continue
  # Exact token match on the slug (word boundary), never a substring of a longer name.
  lc="$(printf ' %s %s ' "$head" "$ptitle" | tr '[:upper:]' '[:lower:]' | tr -c 'a-z0-9\n-' ' ')"
  case "$lc" in *" $needle "*) ;; *) continue ;; esac
  head="${head#refs/heads/}"
  case "$state" in
    OPEN|open|active) [ -n "$amend_pr" ] || { amend_pr="$num"; amend_branch="$head"; } ;;
    CLOSED|closed|abandoned) closed_pr="$num" ;;
  esac
done < "$prs"
# A remote promote/* branch that already carries this page counts as an open promotion.
if [ -z "$amend_branch" ]; then
  while read -r _ ref; do
    [ -n "$ref" ] || continue
    b="${ref#refs/heads/}"
    if g -C "$clone" diff --name-only "$base_sha...refs/remotes/origin/$b" 2>/dev/null | grep -q "/$dest_slug\.md$"; then amend_branch="$b"; break; fi
  done < <(g -C "$clone" ls-remote --heads origin 'promote/*' 2>/dev/null)
fi
if [ -z "$amend_branch" ] && [ -n "${closed_pr:-}" ]; then
  note="> Hub promotion rejected: PR #$closed_pr was closed without merge ($(date +%Y-%m-%d))."
  grep -Fq "$note" "$page" || printf '\n%s\n' "$note" >> "$page"
  die "a closed, unmerged pull request already rejected this page; the rejection is recorded on the source page" 11
fi
echo "MODE $mode${amend_pr:+ (amends open PR #$amend_pr)}"

# ---- Temporary worktree ---------------------------------------------------------------------
branch="${amend_branch:-promote/$(date +%Y%m%d)-$session}"
case "$branch" in promote/*) ;; *) die "refusing to push to a non-promote branch: $branch" 3 ;; esac
local_exists=0; remote_exists=0
g -C "$clone" rev-parse --verify --quiet "refs/heads/$branch" >/dev/null && local_exists=1
g -C "$clone" rev-parse --verify --quiet "refs/remotes/origin/$branch" >/dev/null && remote_exists=1
if [ "$local_exists" -eq 1 ]; then
  g -C "$clone" worktree add --quiet "$wt" "$branch" >/dev/null 2>&1 || die "worktree add failed"
elif [ "$remote_exists" -eq 1 ]; then
  g -C "$clone" worktree add --quiet --no-track -b "$branch" "$wt" "refs/remotes/origin/$branch" >/dev/null 2>&1 || die "worktree add failed"
  created_branch="$branch"
else
  g -C "$clone" worktree add --quiet --no-track -b "$branch" "$wt" "$base_ref" >/dev/null 2>&1 || die "worktree add failed"
  created_branch="$branch"
fi
wt_made=1
wt_head="$(g -C "$wt" log -1 --format=%H 2>/dev/null)"
if [ "$remote_exists" -eq 1 ]; then expect_head="$(g -C "$clone" rev-parse "refs/remotes/origin/$branch")"; else expect_head="$base_sha"; fi
[ "$local_exists" -eq 1 ] || [ "$wt_head" = "$expect_head" ] || die "worktree did not start from the expected commit"
[ "$local_exists" -eq 0 ] || { [ "$remote_exists" -eq 0 ] || g -C "$wt" merge --quiet --ff-only "refs/remotes/origin/$branch" >/dev/null 2>&1 || die "local promote branch diverged from the remote"; }

# ---- Prepare --------------------------------------------------------------------------------
links="$work/links.txt"
bash "$here/prepare-page.sh" --runtime "$runtime" --tree "$wt" --page "$page" --dest "$dest" \
  --origin "$origin" --actor "$actor" --revision "$revision" ${summary:+--summary "$summary"} \
  --changed-from "$base_sha" --links-out "$links" || exit $?

# Only the promoted page, index.md and log.md may change.
changed="$(g -C "$wt" status --porcelain --untracked-files=all | sed -E 's/^.{3}//')"
while IFS= read -r f; do
  [ -n "$f" ] || continue
  case "$f" in "wiki/$dest"|wiki/index.md|wiki/log.md) ;; *) die "refused: unexpected change outside the promoted page, index and log: $f" 4 ;; esac
done <<< "$changed"
g -C "$wt" add -A wiki >/dev/null 2>&1 || die "git add failed"
g -C "$wt" -c commit.gpgsign=false commit --quiet -m "promote: $dest_slug" -m "${summary:-$title}" >/dev/null 2>&1 \
  || die "commit failed (is a git identity configured?)"

# ---- PR text --------------------------------------------------------------------------------
tier="$(grep 'trust_tier_at_promotion:' "$wt/wiki/$dest" | tail -n1 | sed 's/.*: *//')"
rev12="${revision#uncommitted:}"; rev12="${rev12:0:12}"
printf 'Promote: %s (%s)\n' "$title" "$dest_slug" > "$work/pr-title.txt"
nflat=0
[ ! -s "$links" ] || nflat="$(sort -u "$links" | wc -l | tr -d ' ')"
# The targets can be local paths or restricted names: they go to stdout for the agent, never into the PR.
if [ "$nflat" -gt 0 ]; then echo "FLATTENED_LINKS $nflat (review; reword the page if a target name is itself restricted)"; sort -u "$links" | sed 's/^/  - /'; fi
if [ "$mode" = "amend" ]; then
  removed="$(g -C "$wt" diff --numstat "$base_sha..HEAD" -- "wiki/$dest" | awk '{print $2}')"
  echo "REMOVED ${removed:-0} line(s) from the existing hub page"
fi
files="$(g -C "$wt" diff --name-only "$base_sha..HEAD" | sed 's/^/- /')"
tmpl=""
for t in .github/pull_request_template.md .github/PULL_REQUEST_TEMPLATE.md pull_request_template.md docs/pull_request_template.md; do
  [ -f "$wt/$t" ] && { tmpl="$wt/$t"; break; }
done
if [ -z "$tmpl" ]; then
  tmpl="$work/default-template.md"
  cat > "$tmpl" <<'T'
## Summary

## Provenance

## Flow rule

## Client detail

## Links

## Protected paths

## Secrets

- [ ] Reviewed
T
fi
fill() {
  case "$1" in
    *ummary*|*hat*|*hange*) printf '%s (%s).' "${summary:-$title}" "$mode" ;;
    *rovenance*|*ource*|*rigin*|*tamp*) printf 'Origin %s, revision %s, actor %s, trust tier at promotion %s (claimed, not verified here).' "$origin" "$rev12" "$actor" "$tier" ;;
    *low*) printf 'Flow rule applied for %s to org; the promoting agent attests it generalized the content. Enforcement is judgment.' "${origin_tier/local/restricted}" ;;
    *lient*|*dentif*|*eneraliz*) printf 'Client names kept; money, deal terms, credentials, personal details and restricted titles stripped; the restricted-name and figure scan found nothing.' ;;
    *ink*) printf '%s link(s) with no target in the hub were flattened to plain text.' "$nflat" ;;
    *rotected*|*onfig*) printf 'No protected paths touched. Changed files:\n%s' "$files" ;;
    *ecret*|*can*|*itleaks*) printf 'gitleaks (pinned config) is clean over the branch commits and this text.' ;;
    *) printf 'See Summary.' ;;
  esac
}
: > "$work/pr-body.md"
while IFS= read -r line || [ -n "$line" ]; do
  case "$line" in
    "<!--"*"-->") ;;
    "- [ ]"*) printf '%s\n' "- [x]${line#- \[ \]}" >> "$work/pr-body.md" ;;
    "#"*) printf '%s\n\n%s\n' "$line" "$(fill "$line")" >> "$work/pr-body.md" ;;
    *) printf '%s\n' "$line" >> "$work/pr-body.md" ;;
  esac
done < "$tmpl"

# ---- Pre-push scan (fail closed) ------------------------------------------------------------
deny="$work/deny.txt"; : > "$deny"
[ -z "$deny_user" ] || cat "$deny_user" >> "$deny" || die "cannot read --deny-file"
srcarg=()
[ "$origin_tier" = "org" ] || srcarg=(--source-repo "$source_repo")
bash "$here/scan-promotion.sh" --runtime "$runtime" --repo "$wt" --base "$base_sha" --text "$work/pr-title.txt" --text "$work/pr-body.md" \
  --branch "$branch" --deny-file "$deny" "${srcarg[@]+"${srcarg[@]}"}"
case "$?" in 0) ;; 1) die "scan finding; nothing was pushed" 5 ;; *) die "scan could not run; nothing was pushed" 2 ;; esac

# ---- Push and PR ----------------------------------------------------------------------------
pushcfg=()
[ "$forge" != "github" ] || pushcfg=(-c credential.helper= -c 'credential.helper=!gh auth git-credential')
g -C "$wt" "${pushcfg[@]+"${pushcfg[@]}"}" push --quiet origin "HEAD:refs/heads/$branch" >/dev/null 2>&1 || die "push failed"
pushed=1
echo "BRANCH $branch"
existing=""
if [ -n "$amend_pr" ]; then existing="$amend_pr"
elif [ "$forge" = "github" ]; then existing="$(gh pr list --repo "$repo" --head "$branch" --state open --json number --jq '.[0].number // empty' 2>/dev/null | head -n1)"
else existing="$(az repos pr list --organization "$org" --project "$project" --repository "$repository" --status active --source-branch "$branch" --query '[0].pullRequestId' -o tsv 2>/dev/null | head -n1)"; fi
if [ -n "$existing" ]; then
  echo "PR #$existing (updated)"
elif [ "$forge" = "github" ]; then
  url="$(gh pr create --repo "$repo" --base "$default_branch" --head "$branch" --title "$(cat "$work/pr-title.txt")" --body-file "$work/pr-body.md" 2>/dev/null)" || die "branch pushed but gh pr create failed"
  echo "PR $url"
else
  id="$(az repos pr create --organization "$org" --project "$project" --repository "$repository" --source-branch "$branch" --target-branch "$default_branch" --title "$(cat "$work/pr-title.txt")" --description "@$work/pr-body.md" --query pullRequestId -o tsv 2>/dev/null)" || die "branch pushed but az repos pr create failed"
  echo "PR $id"
fi
exit 0
