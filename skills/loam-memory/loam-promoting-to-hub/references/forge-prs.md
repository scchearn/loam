# Forge details for promotion

Read before the first `promote` run. Runtime commands are written `<native-runtime-command>`; scripts take the executable path with `--runtime`.

## Scripts

| Script (each has a Windows twin) | Purpose |
|---|---|
| `promote` | Whole flow: bind target, fetch, search, worktree, prepare, scan, push, PR |
| `prepare-page` | Prepare one page inside a hub worktree and lint it |
| `scan-promotion` | Pre-push scan; run alone to re-check a branch |
| `reapply` | Rebase a promotion branch after a sibling landed; no `--push` is a dry run |
| `origin-id` | Print the opaque `<tier>:<12 hex>` origin for a non-org source (salt under the config directory) |
| `graduation-guard` | Commercial-to-engagement graduation check; see `graduation.md`, not part of promotion |

On Windows run the twin as `powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "${LOAM_SKILL_DIR:-${CLAUDE_SKILL_DIR}}/scripts/<name>.ps1"`. Windows parameters are PascalCase singles (`-Runtime`, `-Clone`, `-AttestFlow`, `-OrgHub a,b`).

## Exit codes

| Code | Meaning | Do |
|---|---|---|
| 0 | Done | Report the PR |
| 2 | Usage, missing tool, push or fetch failure, or a runtime that refuses `hub scan-paths` during the scan | Fix the cause (for the runtime, `npx @scchearn/loam setup`); nothing was pushed unless a `BRANCH` line printed |
| 3 | Target refused, or runtime refused `seal tier`, `lint --only hub` or `hub scan-paths` while preparing the page | Refusals are final; for the runtime, `npx @scchearn/loam setup` |
| 4 | Page refused (local-only span, unopaque origin, missing attestation, change outside page/index/log) | Fix the page |
| 5 | Scan finding (secret, restricted name or figure, or a HUB009 home-directory path in the PR title, body, branch name or commit messages via `hub scan-paths`) or lint findings on the prepared tree (HUB009 included) | Fix the page or text (write `<path>`); never bypass |
| 6 | `reapply` hit a conflict it will not resolve | Amend by hand |
| 7 | Duplicate index line or log entry after `reapply` | Report; do not push |
| 11 | A closed, unmerged PR rejected this page | Stop; tell the user |

## Target binding

- Tier: only `--hub-tier org` (the default) is accepted.
- `--hub-source`: `hub.org`, `registry`, or `confirmed`. `confirmed` needs `--org-hub <slug-or-url>` matching the repository.
- The clone's `origin` URL must end in the named repository (`<owner>/<name>`; `<project>/_git/<repository>` for Azure DevOps).
- `--deny-host <fragment>` refuses client hosts.
- `local` sources are stamped `restricted:` (conservative; never identifies a personal loam).
- The origin salt lives at `<config dir>/promotion-origin-salt`, the same directory the runtime uses: `LOAM_CONFIG_DIR`, else the platform config directory plus `loam` (Linux `$XDG_CONFIG_HOME` or `~/.config`, macOS `~/Library/Application Support`, Windows `%APPDATA%`). the shell and Windows `origin-id` twins agree on it; either refuses if the file cannot be restricted to the current user.
- The ADO `connectionData` api-version (7.1) is confirmed in the scratch-forge dogfood.
- `--origin-tier` has no default; non-org tiers need the opaque origin (see `origin-id`).
- On an amend the script prints how many lines the new body removed from the hub page; read it before pushing.
- GitHub: `GH_TOKEN` (or `GITHUB_TOKEN`) must be set; `gh api user` must return the actor (or `--expect-identity`); `gh repo view --json visibility` must be `PRIVATE` or `INTERNAL`.
- Azure DevOps: the clone's remote must end in `<project>/_git/<repository>`; `AZURE_DEVOPS_EXT_PAT` set; `--expect-identity` required and compared with the PAT-authenticated user from `connectionData`, read with `az rest` and the PAT as a Basic header passed by file (not the `az login` account, and not `az devops invoke`, whose area lookup lacks `Location` on cloud organizations); `az devops project show --query visibility` must be `private`. `--org`, `--project` and `--repository` are always passed explicitly.
- Nothing runs `gh auth switch`, `az login` or changes a default.

## Search

1. Hub tree at `origin/<default>`: slug match in `wiki/{topics,entities,concepts,analyses}/`, then a `title:` match (both mean amend, same path). With `--qmd-collection <name>` and `qmd` on PATH the script also prints `qmd search` hits for you to read as data.
2. PRs: `gh pr list --state all --search <slug>` or `az repos pr list --status all`, filtered locally on the slug in the title or head branch. The slug must be an exact token in the title or head branch (never a substring of a longer name). OPEN/active amends that branch and PR; CLOSED/abandoned and unmerged stops (exit 11) and appends `> Hub promotion rejected: PR #<n> was closed without merge (<date>).` to the source page once.
3. Remote `promote/*` branches (listed from the remote after the fetch) whose diff against the default branch touches `<slug>.md` count as an open promotion.

## Branch, worktree and PR

- Branch `promote/<YYYYMMDD>-<session-id>`, from `origin/<default>` after a successful fetch, one per session. An existing branch for the session is reused and fast-forwarded (batching).
- `git worktree add --no-track <absolute temp path> -b <branch> <start>`; `git log -1` must equal the expected start commit. The worktree is removed afterwards; a branch created in a run that did not push is deleted.
- Only `wiki/<dest>`, `wiki/index.md` and `wiki/log.md` may change.
- PR titles are `Promote: <title> (<slug>)`; a double quote in the title is refused, and so are `& | % ^ < >` on Azure DevOps (Windows runs `az` through cmd). Descriptions go to `az` as `@<file>`. GitHub pushes use `gh auth git-credential` as the only credential helper.
- Commit message: `promote: <slug>` plus the summary. Push is `HEAD:refs/heads/<branch>`; the default branch is never a target.
- PR template: the script looks for `.github/pull_request_template.md`, `.github/PULL_REQUEST_TEMPLATE.md`, `pull_request_template.md`, then `docs/pull_request_template.md` in the worktree. Flattened link targets never go into the PR (only their count; the list prints to stdout). Every `##` heading gets a filled field (summary, provenance, flow rule, client detail, links, protected paths, secrets, or `See Summary.`) and every checkbox is ticked. Without a template a default body with those headings is used. The flow-rule and client-detail fields record your attestation; they are not proof.
- Existing open PR for the branch: the branch is updated and no second PR is opened.

## Stamp

One entry per promotion or amend, appended to `provenance:` in front matter: `origin`, `revision`, `actor`, `promoted_at` (`YYYY-MM-DD HH:MM ±HH:MM`), `trust_tier_at_promotion`. Grammar and gate rules: `loam-using/references/runtime.md` (Hub lint domain).

## Scan details

- gitleaks runs from an empty directory with the pinned config (`scripts/gitleaks-pinned.toml`), `--ignore-gitleaks-allow` and an empty ignore file, so an ignore file or inline allow in the tree changes nothing.
- Figures in `--deny-file` (`figure:12500`) are matched after dropping `, _ '` separators, currency symbols and k/m suffixes; a dot counts as decimal and as a thousands separator. This catches reformatting, not arithmetic: a figure someone can divide out of a total is your judgment call.
- Findings print the source label (diff, commits, PR text, branch), never the matched text.
