# Hub setup guide

How to create or adopt a loam hub and configure its forge so the promotion gate cannot be bypassed. Skills and the runtime enforce nothing about who may merge; the forge does. A hub is only as safe as the settings below, and `loam hub check` asserts them (see its section in this guide).

The rules the skills follow are in `skills/loam-using/references/hubs.md`. Templates live in `docs/hub/templates/`: `loam-hub-gate.yml` (GitHub Actions), `azure-pipelines.yml` (Azure DevOps), `gitleaks.toml`, `gitattributes`, `CODEOWNERS` and the `skeleton/` tree.

## Hub kinds

- **Org hub**: one repository every member of the organization may read. Owners review every pull request. Full gate, full settings below.
- **Engagement hub**: one repository per engagement or client. Pages are direct-commit; only agent config and automation files need review (a protected-path rule, nothing more).
- **Restricted hub**: a repository whose readers are a named subset. It needs the read-boundary settings in [Restricted hubs](#restricted-hubs).

## Create a hub from the skeleton

1. Create an empty private repository on the forge. Do not initialize it with a README.
2. Copy `docs/hub/templates/skeleton/` into a clean clone (it holds `wiki/index.md`, `wiki/log.md`, `AGENTS.md`, `.gitignore`, `.loam-hub.json` and `.github/pull_request_template.md`). On Azure DevOps, copy the pull request template to `.azuredevops/pull_request_template.md` as well.
3. Copy `docs/hub/templates/gitattributes` to `.gitattributes`.
4. Copy `docs/hub/templates/CODEOWNERS` to `CODEOWNERS` (GitHub) and replace every `@<owners>` with the owners team. The file ends in the protected paths; the leading `*` rule makes the owners review every change on the org hub. On an engagement hub, delete the leading `*` line so only the protected paths need review.
5. Bootstrap order matters. First commit `docs/hub/templates/gitleaks.toml` as `.gitleaks.toml` to the authoritative branch. Only then install the gate: `docs/hub/templates/loam-hub-gate.yml` as `.github/workflows/loam-hub-gate.yml`, or `docs/hub/templates/azure-pipelines.yml` as `azure-pipelines.yml`. The gate reads `.gitleaks.toml` and `.gitleaksignore` from the pull request's base commit and fails closed if the config is missing.
6. Pin the runtime in the gate: `LOAM_RUNTIME_VERSION`, `LOAM_RUNTIME_TARGET` and `LOAM_RUNTIME_SHA256`. The templates ship pinned to the matching release asset's SHA-256 (from that release's `loam-runtime-manifest.json`); the gate refuses to run if it is not 64 hex characters or disagrees with the manifest. Bump all three together through a reviewed pull request. Upgrading an existing hub's gate to runtime 1.4.0 or later turns on HUB009 (`hub-local-path`, home-directory paths in wiki pages): first run one unscoped `<native-runtime-command> lint --only hub <clone>` and clean every HUB009 hit by writing `<user>` or `<path>`, above all in `wiki/index.md` and `wiki/log.md` (every promotion changes them, so a hit there blocks all promotions under `--changed-from`), then re-pin. Until a hub re-pins, its CI does not run HUB009; promotions through a 1.4.0 runtime still enforce it.
7. Push the initial commit directly (the only direct push the hub will ever take), then configure the forge as below before anyone else gets access.
8. Check locally: `<native-runtime-command> lint --only hub <clone>` must report no findings.

The skeleton's `.gitignore` anchors `/wiki/checkpoints/` and `/code/` at the repository root so they stay out of the hub. Checkpoints are per-clone and the gate rejects any file under `wiki/checkpoints/` (HUB003). Loam no longer clones client code into `code/`; the rule stays so a 1.3.x loam-made clone, or a clone a teammate chooses to keep at `<hub>/code/<dir>`, never reaches the hub. Generated code pages under `wiki/code/` are exempt from the stamp rule and are not ignored by the skeleton; a hub that wants them out of the repository adds `/wiki/code/` to `.gitignore` through a reviewed change.

## Required checks

The two job names are fixed; do not rename them. A renamed job silently stops being a required check.

- `loam-hub-gate`: runs on every pull request (lint `--only hub --changed-from`, secret scan over commits and text, protected-path report).
- `loam-hub-full-history-scan`: scheduled weekly, scans all history with an empty ignore list. It is not a pull request check; read its result as an alarm. It exists in the GitHub template only. On Azure DevOps, add a scheduled pipeline (a second YAML file, schedule only, no `pr` trigger) that runs the same scan. Steps: check out with full depth (`fetchDepth: 0`) and no persisted credentials; download the pinned gitleaks release and verify `GITLEAKS_SHA256`; make a bare clone (`git clone -q --bare . "$AGENT_TEMPDIRECTORY/scan.git"`); create an empty file `"$AGENT_TEMPDIRECTORY/empty"`; run `gitleaks git --config .gitleaks.toml --gitleaks-ignore-path "$AGENT_TEMPDIRECTORY/empty" --log-opts "-m --all" "$AGENT_TEMPDIRECTORY/scan.git"`. Give it a `schedules:` block with `cron: "17 3 * * 1"` and `always: true`, and name the pipeline `loam-hub-full-history-scan`.

## GitHub

Private repositories with rulesets need GitHub Team or Enterprise. Sources: [rulesets](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/about-rulesets), [code owners](https://docs.github.com/en/repositories/managing-your-repository-settings-and-features/customizing-your-repository/about-code-owners), [protected branches](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-protected-branches/about-protected-branches).

Org hub, on the authoritative branch (use both a ruleset and classic branch protection so `loam hub check` can read either):

- Ruleset enforcement status Active, targeting the default branch.
- Require a pull request before merging, with at least one approval.
- Require review from code owners.
- Dismiss stale approvals when new commits are pushed.
- Require approval of the most recent reviewable push (last-push approval): the pusher cannot approve.
- Require status checks `loam-hub-gate`, pinned to the GitHub Actions app as the check's source (an unpinned name can be satisfied by any app).
- Require branches to be up to date before merging (strict).
- Block force pushes and block deletions.
- No bypass actors in any ruleset: the bypass list is empty, including the Repository admin role, deploy keys and apps. No bypass identities at all: not the owners, not an admin account, not an app.
- Classic protection (kept alongside the ruleset): `enforce_admins` on ("Do not allow bypassing the above settings"), and "Allow specified actors to bypass required pull requests" empty.
- Actions: workflow permissions read-only for contents, and "Allow GitHub Actions to create and approve pull requests" OFF at both organization and repository level.
- `CODEOWNERS` must be valid (the `codeowners/errors` API reports none) and carry a `*` rule naming the owners team.

Repository settings:

- Owners are a team of at least two people, so a single owner never reviews alone and an owner's own pull request still gets a second approval.
- Forks disabled.
- Delete head branches on merge.
- Members get Write (GitHub) with permission to create branches; nobody gets Maintain or Admin except the owners team. Members open pull requests from branches in the hub; they never push to the authoritative branch.
- Engagement hubs (GitHub Team or Enterprise): a push ruleset with "Restrict file paths" listing the protected paths (`skills/loam-using/references/protected-paths.txt`), with the engagement owners team as the only bypass actor, so only owners can push those paths. Everything else is direct-commit. The no-bypass-identities rule applies to the org hub only; on an engagement hub the owners team bypass is the mechanism.

## Azure DevOps

Sources: [branch policies](https://learn.microsoft.com/en-us/azure/devops/repos/git/branch-policies), [secure access to repositories](https://learn.microsoft.com/en-us/azure/devops/pipelines/security/secure-access-to-repos), [repository permissions](https://learn.microsoft.com/en-us/azure/devops/repos/git/set-git-repository-permissions).

Org hub, branch policies on the authoritative branch:

- "Require a minimum number of reviewers": at least 1, with "Allow requestors to approve their own changes" UNCHECKED, "Prohibit the most recent pusher from approving their own changes" CHECKED, "Allow completion even if some reviewers vote to wait or reject" UNCHECKED, and "When new changes are pushed" set to "Reset all code reviewer votes".
- "Automatically included reviewers": the owners team on every path (`/*`), required, with "Allow requestors to approve their own changes" UNCHECKED.
- Build validation: create the pipeline definition with the name `loam-hub-gate` (the YAML `name:` is only the build-number format, not the definition name) and select that definition in the policy. Trigger automatic, policy requirement Required, build expiration "Immediately when <branch> is updated".
- Path policy: required reviewers on the protected paths (`azure-pipelines*.yml`, `.gitleaks.toml`, `.gitleaksignore`, agent config; see `skills/loam-using/references/protected-paths.txt`).
- "Bypass policies when completing pull requests" and "Bypass policies when pushing" denied to every group and identity, including Project Administrators and the owners.
- Deny "Force push (rewrite history, delete branches and tags)" to everyone.
- Build Service identities must not hold "Contribute to pull requests" on the repository.
- Pipeline hardening: "Limit job authorization scope to current project", "Protect access to repositories in YAML pipelines", classic pipelines disabled, and no variable groups, secure files or secrets on the gate pipeline.
- Members get Contribute plus Create branch; nobody else gets Edit policies.
- Engagement hubs: Azure Repos cannot restrict direct pushes by path. State the limitation and pick one of two options: require pull requests for everything (the org hub settings above, with owners reviewing only protected paths), or accept post-hoc detection with a scheduled gate run that fails when a protected path changed since the last green run.

## Restricted hubs

A restricted hub's confidentiality is its reader list. Define R (restricted) as the people who may read it; the check requires R to equal the intended readers plus break-glass identities. Record them in the machine-local `<configRoot>/hubs/check.json` (`readers`, `break_glass`, `admin_account` per hub); the file never goes in a repository.

GitHub:

- Base permission "No permission" for the organization, and the repository private (not internal).
- Enumerate every principal that can read: organization and enterprise owners, security managers, custom roles, teams (including nested teams), outside collaborators, pending invitations, deploy keys, and app installations (all-repository installs, or selected installs that include this repository).
- Actions secrets visible to team hubs are listed by name only. Values cannot be read, so `loam hub check` reports unknown and prints an attestation line for an admin to confirm.

Azure DevOps:

- A dedicated project for restricted hubs; no pipelines in that project.
- Readers and Contributors groups without Read, or inheritance turned off.
- Project Collection Administrators are in R: account for them.
- Build Service identities (project-scoped and collection-scoped) are in R: account for them, and apply the CI-pivot settings (job authorization scope limited to the project, repository access protected in YAML pipelines).
- Read the repository's ACL (`repoV2`) with group expansion, honouring Deny and inheritance. Entra groups that cannot be resolved are reported unknown, never ok.

Any pipeline or app able to read a restricted hub is a path for its contents out; the check treats an unresolvable principal as unknown, not as safe.

## No bypass identities

No account may bypass the gate on the org hub, including the person who set it up. Emergency access is a break-glass procedure recorded in `check.json` (`break_glass`), is a reader of the hub, and does not hold policy bypass. If the gate is broken, fix it through a reviewed pull request or temporarily change the forge setting with a second owner present, then run `loam hub check`; it must be clean afterwards. Record the episode in the log.

## Forge configuration check

`loam hub check` is an admin-run, read-only audit of a hub's forge settings. It proves the gate (branch protection, rulesets, code owners, policies) and, for a restricted hub, that the set of principals who can read it equals the intended readers. Run it after setup, after any permission change, and on a schedule.

### Run it

```
<native-runtime-command> hub check [--hub <id>] [--json] [--verbose] [--allow-unknown] [--config <check.json>]
```

- **Credentials.** GitHub: a token from the environment only, `GH_TOKEN` (`GH_ENTERPRISE_TOKEN` for a GitHub Enterprise Server host; `*.ghe.com` hosts use `GH_TOKEN`), belonging to the hub's `admin_account`. Azure DevOps: the account signed in with `az login`, read through `az rest`; `AZURE_DEVOPS_EXT_PAT` is not used. The check verifies that identity before any other read and never runs `gh auth switch` or `az login`. Needs the `gh` or `az` CLI on `PATH`. Admin rights are required: loam cannot see ACLs it is not granted, and a non-admin token that gets a 404 reports `unknown`, not drift.
- **Project admins on Azure DevOps.** A project admin cannot read the collection-level ACL. The check then reads the project subtree and judges everything below the collection; each ACL setting the collection could still reach (no inheritance break on the way) reports `unknown` with that reason, and a restricted hub adds `readers/collection-acl`. A Project Collection Administrator run closes those rows.
- **Read-only.** Every call is a read (the one POST is a GraphQL query), bounded in time (30 s; `LOAM_HUB_CHECK_TIMEOUT_MS` overrides), with no stdin, a scrubbed git environment and no `GH_HOST`. On timeout the whole process tree is killed. Paginated replies are merged; a failure on any page makes the setting `unknown`, never partial.
- **Config file.** `--config` points at another `check.json`; by default it is `<config dir>/hubs/check.json`, machine-local and never committed. Unknown keys, a malformed `branch` (`..`, `?`, `#`, spaces) and unknown values are refused.

```json
{
  "schema": "1",
  "updated_at": "2026-12-04T10:00:00+00:00",
  "hubs": [
    {
      "id": "org",
      "tier": "org",
      "forge": "github",
      "repo": "owner/hub",
      "owners": "@owner/hub-owners",
      "admin_account": "admin-login"
    },
    {
      "id": "restricted-1",
      "tier": "restricted",
      "forge": "azure-devops",
      "repo": "organization/project/repo",
      "readers": ["reader@example.invalid"],
      "break_glass": ["admin@example.invalid"],
      "admin_account": "admin@example.invalid"
    }
  ]
}
```

`tier` is `org`, `engagement` or `restricted`; `forge` is `github` or `azure-devops`. Optional fields:

- `host` and `branch`. Without `branch` the check audits the repository's own default branch (GitHub `default_branch`, Azure DevOps `defaultBranch`), read from the forge; if that cannot be read, every branch-scoped check is `unknown`. A branch with `/` is percent-encoded in URLs.
- `owners`: on GitHub the owners handle CODEOWNERS must name (`@org/team`; for an engagement hub, the team allowed to bypass the push ruleset); on Azure DevOps the owners group that must be the required reviewer and the only group holding "Edit policies" (a bare name matches the group name; `[project]\\name` must match in full). An org hub without `owners` reports `unknown` for these.
- `mode` (`full-review`, the default, or `stakes-line`) and `high_stakes_paths` (with `stakes-line`).
- `engagement_requires_pr` (Azure DevOps engagement hubs).
- `actions_app_id`: the app id the required check must be pinned to. The default, 15368, is GitHub Actions on github.com; GitHub Enterprise Server needs its own id.

For a restricted hub the computed reader set must equal `readers` plus `break_glass`. Reader names are logins (case-insensitive), plus `key:<title>` for a deploy key and `app:<slug>` for an app installation that can read the repo; use those forms in `readers` or `break_glass` if such a principal is intended. On Azure DevOps use the account name (UPN).

### Results and exit codes

On GitHub, branch protection and rulesets on a private repository need a paid plan (GitHub Team or Enterprise). A 403 whose message says to upgrade is reported as `drift` on every protection and ruleset check, with the fix to upgrade the plan; any other 401 or 403 is `unknown`.

Each check is `ok`, `drift` (with the setting and its fix) or `unknown` (not readable with this token; never treated as ok). Exit codes: `0` all ok, `2` any drift, `3` unknown with no drift, `1` usage or configuration error. `--allow-unknown` downgrades unknown only; drift still fails.

Restricted and engagement hubs, and every principal name, print as `<restricted:N>` (a count) unless `--verbose`. `--json` carries the same redaction and a `restricted_count` per check; use it for scheduled jobs.

### What it checks

- **Org hub, GitHub.**
  - Classic protection: `enforce_admins` on, no PR bypass allowances, a PR with code-owner review, dismissal of stale approvals, last-push approval and at least one approval, strict up-to-date, no force push or deletion, and `loam-hub-gate` as the only required check, pinned to the GitHub Actions app. The full-history scan is scheduled, not a pull-request check, so it is never required.
  - Rulesets: at least one active ruleset applies to the branch, targets it, and has no bypass actors of any type (admin role, deploy key, integration, team). A ruleset whose `bypass_actors` is not visible to the token is `unknown`.
  - CODEOWNERS is read at the hub branch from `.github/`, the root, then `docs/`, stopping on the first location that exists or fails with anything other than a 404. `codeowners/errors` is empty. Full review: a `*` rule names the owners and no later rule drops them. Stakes line: for every protected and `high_stakes_paths` entry, the last rule that matches it names the owners, and (as in full review) every rule in the file names the owners, so a narrower rule under an owned directory cannot drop them.
  - Forks disabled, head branches deleted on merge, and at repo and org level Actions default to read-only workflow permissions and cannot approve pull requests.
- **Org hub, Azure DevOps.**
  - Minimum-reviewers policy: at least one reviewer, requestors cannot approve, the last pusher is prohibited, approval is required on the last iteration, completion is blocked on wait or reject votes, votes reset on push.
  - Automatically included reviewers: every such policy keeps `creatorVoteCounts` off. In full-review mode an owners policy covers all paths; in both modes the protected paths (and in stakes-line mode the high-stakes paths) are covered by policies whose required reviewer is the owners group. A `/*` pattern with `!` exclusions that drop a protected path does not cover it.
  - Build validation: the selected pipeline is named `loam-hub-gate` and builds the hub repo, runs immediately (`validDuration` 0 and `queueOnSourceUpdateOnly` off; both are assumed to be how the portal's "Immediately when main is updated" is stored).
  - Permissions, resolved over the ACL chain of the hub branch only (collection, project, repo, `refs`, `refs/heads` and the branch token, each name segment hex-encoded as UTF-16LE; other branches and repos never count). For each principal, walking from the most specific token up: a Deny wins at a token, else an Allow wins, else the parent decides unless inheritance is off, so an explicit Allow on a child beats an inherited Deny: no principal can bypass policies (push or PR completion) or force push, only the owners group (and Project Collection Administrators, who cannot be denied) can edit policies, and Build Service identities lack "Contribute to pull requests".
  - The CI-pivot project settings: job authorization scope for build and release, protected YAML repository access, classic pipeline creation disabled.
- **Restricted hub, GitHub.** Private (not internal) repo, org base permission `No permission`, and the reader set enumerated across org owners, enterprise owners (a GraphQL query; a failed or truncated query is `unknown`, and an org outside any enterprise returns an empty list), security managers, organization roles, direct and outside collaborators, teams (nested teams and pending team invitations expanded), pending repo invitations, deploy keys, and app installations that hold any repository permission other than `metadata` (all-repo, or selected including this repo).
- **Restricted hub, Azure DevOps.** Private dedicated project, repository ACL (Read is repo-level, so the chain stops at the repo token) expanded through groups and judged per user over the user and every group they are in, project Readers and Contributors without Read (or inheritance Off), Project Collection Administrators (matched exactly as `[<org>]\Project Collection Administrators`), Build Service identities denied Read, any Entra-backed group as `unknown` (its members cannot be expanded), the CI-pivot settings, and no pipelines in the project.
- **Engagement hub, GitHub.** An active push ruleset with a file-path restriction covering every path in `protected-paths.txt`, whose only bypass actor is the engagement owners team (`owners`); pages stay direct-commit. This bypass is allowed for engagement hubs only.
- **Engagement hub, Azure DevOps.** Direct pushes cannot be restricted by path, so the check reports `unknown`. Set `engagement_requires_pr: true` if the hub requires pull requests; the check then asserts a minimum-reviewers policy and the protected-path policy.
- **Actions secrets (GitHub).** Names only. Secret values are unreadable, so any visible secret is `unknown` with an attestation line: attest by hand that none is a cross-repo or manager token.

## Scheduled check

Run `loam hub check` on a schedule (for example daily) from a machine or pipeline with an admin token in its environment, and alert on non-zero exit. Use `--json` for scheduled jobs. It is read-only and never prints restricted names unless `--verbose`. Exit status distinguishes clean, drift and unknown; `--allow-unknown` downgrades only unknown. Treat unknown as work to do, not as a pass.

## Sync

`loam hub sync` gives a person exactly the hubs their forge accounts can read: it lists each configured source (`hub.sources` in `config.json`; see [Configuring sources](#configuring-sources)), clones or fast-forwards the hubs, registers and indexes them under opaque names, and revokes honestly when access ends. It never runs at session start and never writes into a clone's working tree. It never clones, fetches, writes or deletes client code repos (see [Client code repos](#client-code-repos)).

`hub list` asks each configured source's forge for every repo its account can read and marks each one `hub <collection>` (synced here), `hub, not synced`, `not a hub` or `empty (no default branch)`. It writes nothing. `--local` lists only the hubs this machine syncs, from the registry, with no network. Repo URLs and paths show as `<restricted:N>` unless `--verbose`. A repo outside every configured source is never seen; the repo itself decides whether it is a hub (its marker, property or name), never a local command.

```
<native-runtime-command> hub sync [--dry-run] [--accept <collection-or-repo-id>@<full-oid>]... [--accept-revocations <source>]... [--prune] [--verbose] [--json]
<native-runtime-command> hub list [--local] [--json] [--verbose]
```

- `--dry-run` lists what would happen and touches nothing: no lock, no clone or fetch, no qmd call, no registry or last-run write. It still reads the forges' listings.
- `--accept <collection-or-repo-id>@<full-oid>` confirms a held update, and only that way: a hold is taken by naming its full `held_oid`. Every hold prints its `held_oid` and the exact flag (`<collection>` is the opaque `hub-xxxxxxxx` name shown beside every hub). A prefix of the oid takes no hold. A bare `--accept <hub>` exits `1` before anything runs: `accept_needs_oid` with the exact flag when the hub is held, otherwise a pointer to `hub code add` (the 1.3.x client-link accept forms are gone). A hold with a partial path list (`diff_too_large`) says so. A `code_dir_change` hold cannot be accepted: fix it upstream. A held change to the hub marker lists the code links it adds and removes. The "accepting" line for a hold prints only when that exact commit landed. A hold's protected paths for a non-org hub print only under `--verbose`.
- `--accept-revocations <source>` lets a run revoke past the blast-radius cap (more than 3 repos, or 20% of a source) for that source.
- `--prune` deletes revoked hub clones, listing each deletion. A clone with uncommitted or unpushed work is `prune_refused` with its reasons and path, and is reported on every run until you remove it by hand. A hub with any git clone inside it (for example a client repo kept at `<hub>/code/<dir>`) is refused with `code_clone_inside`; move or remove that clone first.
- `--json` prints the same summary machine-readably. Every non-dry run also writes it, redacted, to `<config dir>/hubs/last-run.json`, so a failed timer run is visible later.

Run order under one lock (`<config dir>/hubs/sync.lock`): the one-time 1.3.x migration, list sources, sync hubs, engagement code repo lists, revocation, the clone map refresh, qmd indexing (`update`, then `cleanup` once when a fetch deleted files, then `embed` per hub; `cleanup` is reported as its own step and a failure exits `4`). A missing qmd leaves hubs synced but unindexed and still exits `0`, with a notice. When anything was revoked the output states that already-cloned content and backups cannot be clawed back.

Exit codes. When several reasons apply the exit is the first of `2`, `5`, `3`, `4` in that order (`--json` `exit_reasons` lists every reason that applied): `0` ok; `1` usage (a bare `--accept` included), config or registry error; `2` a source or hub was unreachable (listing, clone or fetch); `3` something awaits you (held, pending, diverged, or a hub checkout `candidate`); `4` index partial (a qmd step failed); `5` revocation cap tripped; `6` another sync holds the lock.

Redaction: hubs that are not org-tier, client code links, local code clone paths, client repo names in kept-clone paths, restricted source ids, and every account and host print as `<restricted:N>` unless `--verbose`; `--json` and `last-run.json` carry the same redaction. Tokens never appear. A kept-clone path keeps the clone root (it is your own path) and hides only the client repo's directory name. A failure after the lock is taken writes a minimal `last-run.json` (exit `1` and an error code).

### Configuring sources

A source tells sync where to list hubs: one forge org or project, read with one account. Sources live in `hub.sources` in the loam `config.json` (`~/.config/loam/config.json` on Linux), alongside the optional `hub.clone_root` and `hub.synced_roots`. Check a change with `hub sync --dry-run`; it reports the first invalid field and changes nothing.

```json
{
  "hub": {
    "sources": [
      { "id": "acme-gh", "forge": "github", "scope": "acme", "account": "<gh login>",
        "role": "ours", "match": "property:loam-hub=org", "tier": "org" },
      { "id": "acme-ado", "forge": "azure-devops", "scope": "acme/Engagements", "account": "<az login>",
        "role": "ours", "match": "marker", "tier": "engagement" }
    ]
  }
}
```

| Field | Required | Value |
|---|---|---|
| `id` | yes | Your name for the source: letters, digits, `.`, `_` or `-`. |
| `forge` | yes | `github` or `azure-devops`. (`gitlab` and `gitea` parse but cannot be listed yet.) |
| `host` | no | Defaults to `github.com` or `dev.azure.com`. Set it for GitHub Enterprise. The `<org>.visualstudio.com` form is refused; use `dev.azure.com`. |
| `scope` | yes | GitHub: `<org>`. Azure DevOps: `<org>` or `<org>/<project>`. |
| `account` | yes | The login the forge CLI (`gh`, `az`) already holds. Never a token: a value that looks like one is refused. |
| `role` | yes | `ours` for hubs. (`client-code` is a 1.3.x leftover: it still parses but sync ignores it.) |
| `match` | yes | Which repos in the scope are hubs; see below. |
| `tier` | yes | `org`, `engagement` or `restricted`: the tier every hub from this source gets (a hub's marker may narrow it, never widen it). Or `marker`: each hub's own `.loam-hub.json` `tier` decides, and a marker without one makes the hub `restricted`. |
| `engagement` | no | `<ours-source-id>/<repo-name>`; only for a 1.3.x `client-code` source. |

One source per organization is enough when the hubs declare their own tier. On Azure DevOps, scope the source to the organization and match on the marker:

```json
{ "id": "acme-all", "forge": "azure-devops", "scope": "acme", "account": "<az login>",
  "role": "ours", "match": "marker", "tier": "marker" }
```

Every repo in any project the account can read that carries `.loam-hub.json` on its default branch is then a hub, at the tier its marker names (`{"tier": "engagement"}`). `.loam-hub.json` is a protected path, so a hub's tier is an owner-reviewed declaration; a change that widens it is held until accepted with `hub sync --accept`. With `tier: "marker"` the people who configure the source trust each hub's owners to declare its readership. Keep explicit tiers (one source per tier) when they should not.

`match` values:

- `marker` (Azure DevOps only): repos with `.loam-hub.json` on their default branch.
- `property:<name>=<value>` (GitHub only): repos whose custom property `<name>` has `<value>`.
- `prefix:<text>`: repos whose name starts with `<text>`.
- `property:<name>=<value>` is the GitHub choice because only org admins can set custom properties; `topic:<name>` is refused on GitHub, where members can set topics, and unsupported on Azure DevOps.

### Client code repos

An engagement hub's `.loam-hub.json` `code` array lists the engagement's code repos by https URL. Each teammate keeps their own clone of each repo wherever they like; loam never makes, updates or deletes a copy. A machine-local clone map (`<config dir>/hubs/code-clones.json`, never shared) ties each clone to its hub once the user confirms it:

```
<native-runtime-command> hub code add <path> [--link <url>] [--hub <collection>]
<native-runtime-command> hub code remove <path>
<native-runtime-command> hub code list [--json] [--verbose]
```

- `add` binds the clone at `<path>` to the live engagement hub that lists one of its remotes. `--link` names the listed URL when the remote does not match (for example an SSH host alias), and `--hub` picks the hub when several list the repo. It refuses a non-git path, a loam workspace, the hub's own tree and anything deeper than `<hub>/code/<dir>`. Agents run it only after the user agrees.
- `remove` forgets a binding and never touches the clone. `list` shows every record, with links and paths redacted unless `--verbose`.
- Exit codes: `0` ok, `1` usage or refused path, `3` no match, ambiguous, or `migration_pending` (run `hub sync` first), `6` another sync or `hub code` holds the lock.
- Sessions: in a bound clone the SessionStart block shows `Engagement hub:` and the hub's tier, and every memory skill writes to the hub, never into the clone. An unbound clone that matches a listed repo shows a `Possible engagement repo` line with the `hub code add` command; nothing is bound until the user confirms. A repo with its own wiki binds too: its wiki stays its memory, and the session shows a `Linked engagement hub:` line instead, with the hub as extra context and the promotion target. A hub session lists up to ten `Code repo:` lines saying where each repo lives on this machine.
- `hub sync` reports each listed repo as `bound`, `bound_missing`, `candidate`, `not_on_this_machine`, `released`, `ambiguous` or `refused <code>`, proposes clones seen in earlier sessions as candidates, and releases a binding (one-time `code_repo_released` note, clone untouched) when no live engagement hub lists the repo any more. Code-repo status never changes the exit code.
- Upgrading from 1.3.x: the first 1.4.0 sync binds nothing, deletes only loam-made `code/.tmp-*` partial clones, and reports each old `<hub>/code/<dir>` clone once as `legacy_clone`. Work in your own clone, or bind that one with `hub code add`. Re-point any scheduled sync at the 1.4.0 runtime, and never run `--prune` or link accepts with a 1.3.x binary afterwards.
- Never paste `Code repo:` or `Engagement hub:` paths, or `hub code list --verbose` output, into hub pages, commits or pull requests. HUB009 refuses home-directory paths in hub pages.

### Existing hub checkouts

`hub sync` clones each hub under its clone root (`hub.clone_root`). If you already keep a working copy of a hub repo where you work, bind that checkout in place instead of getting a second clone. The binding lives in `<config dir>/hubs/hub-checkouts.json` (machine-local, never shared); the registry entry simply points at your checkout.

```
<native-runtime-command> hub checkout add <path> [--hub <collection>]
<native-runtime-command> hub checkout remove <path>
<native-runtime-command> hub checkout list [--json] [--verbose]
```

- First time on a machine: run `hub sync` (it records the listed hubs and waits on the checkout it found, exit `3`), then `hub checkout add <path>`, then `hub sync` again to index it. A `--dry-run` records nothing, so `add` after only a dry run refuses with `checkout_no_match`.
- Detection only proposes. A session opened in an unbound checkout whose remote matches a listed hub shows `Possible hub checkout: <path> is a working copy of <collection> (<tier> hub); ask the user, then run <native-runtime-command> hub checkout add <path>` (an ambiguous match names the hubs and asks for `--hub <collection>`). While such a candidate waits, `hub sync` reports `candidate` (exit `3`) and does not clone that hub. Agents run `add` only after you agree.
- `add` matches the checkout's remotes against the listed hubs, sets the hub live at that path with the source's tier (a `.loam-hub.json` tier in the checkout can only narrow it), and leaves any earlier managed clone untouched (a one-time `superseded_clone` note; delete it yourself when done). The next sync indexes it. Refusals, all before anything is written:
  - `checkout_path_refused`: the checkout is inside or contains the clone root, the loam config dir, a folder listed in `hub.synced_roots`, or another hub's tree; or its `wiki` is a symlink.
  - `checkout_not_git`: not inside a readable git work tree.
  - `checkout_no_match` (exit `3`): no remote matches a listed hub (run `hub sync` first if the hub is new), or none matches the `--hub` given.
  - `checkout_ambiguous` (exit `3`): several hubs match; pick one with `--hub`.
  - `checkout_already_bound`: the checkout is bound to another hub; `remove` it first.
  - `checkout_hub_already_adopted`: the hub is adopted at another checkout; remove that one first.
  - `checkout_hub_revoked`: the hub is revoked on this machine; run `hub sync` first.
  - `checkout_indexed_elsewhere`: another qmd collection already indexes the checkout; `qmd collection remove <name>` and add again. The next sync indexes it under its hub collection, so anything searching with `-c <name>` (workspace guidance, scheduled jobs) stops finding it, and an engagement or restricted hub leaves everyday search.
  - `checkout_qmd_failed`: qmd could not list its collections; retry.
- `remove` releases the binding (`checkout_not_adopted` when the path is not adopted). The checkout is untouched; the next sync restores a managed clone. `list` shows candidates and adopted checkouts, with repos and paths redacted unless `--verbose`. Exit codes: `0` ok, `1` usage or refused, `3` no match or ambiguous, `6` the sync lock is held.
- Sync treats an adopted checkout as yours. It fetches, then fast-forwards only when the working tree is clean, `HEAD` is the default branch, that branch tracks the hub remote (the same repo on the same host; an SSH host alias counts, a same-path mirror does not), `HEAD` is behind the fetched commit, and no hold fires. Otherwise it reports one of `not_on_default_branch`, `not_tracking_hub`, `dirty`, `ahead`, `diverged`, `held` (accept with `--accept` as for any hold), `symlink_in_update`, `lfs_in_update`, `merge_failed` (the checkout changed while sync checked it; sync again) or `checkout_missing` (the path is gone or no longer a git checkout), and leaves the checkout, its refs and its config as they were. It never resets, re-clones, moves or deletes it.
- Revocation unindexes an adopted hub as usual. `--prune` drops the registry entry and the binding and reports `adopted_checkout_kept`; the directory stays.
- Only the adopted path is bound. Other worktrees or clones of the same repo are ordinary repos, and loam's background memory writers skip the adopted checkout.
- Synced folders: loam no longer guesses from folder names. A folder synced between machines (e.g. Nextcloud) must be listed in `hub.synced_roots` in `config.json`; the clone root may not sit inside one (`hub_clone_root_inside_synced_folder`) and no checkout inside one can be adopted. Never adopt one checkout on two machines: two syncs would fast-forward the same files.
- Never set `hub.clone_root` to a folder that contains an adopted checkout: sync refuses to run (`hub_clone_root_contains_adopted`) until you move the clone root or `hub checkout remove` the checkout.
- Mixed versions: a 1.4.0 runtime refuses to touch an adopted checkout (`path_outside_clone_root`) and never revokes it, but only while the checkout is outside the clone root; 1.4.0 does not check that. Re-point any scheduled sync at the 1.5.0 runtime.

## Rollback

A bad promotion is undone by a pull request, never a force push: `git revert <merge-commit>`, open the pull request, review, merge. Reverting leaves the content in history; for a leak, follow the Erasure steps in `skills/loam-using/references/hubs.md` and treat history, clones and forge caches as exposed.

## Offboarding checklist

1. Remove the leaver from every team, the owners team, outside-collaborator lists and `check.json` readers.
2. Revoke their tokens, SSH keys, deploy keys and app installations.
3. Review the leaver's recent commits on protected paths and any commit carrying a loam marker or stamp, and revert what is not justified.
4. Run `loam hub check` and confirm the owners team still has at least two members.
5. Remember existing clones stay readable; for a restricted hub treat the contents as disclosed to the leaver.

## Duplicate-merge sweep

Two promotion pull requests can both pass the gate and land the same page under different names (the gate compares against the base at review time). Periodically run `<native-runtime-command> lint --only hub <clone>` on the authoritative branch, resolve HUB004 findings by merging the pages in a reviewed pull request, and record reviewed pairs in `.loam-hub-dedup-allow`. `.loam-hub-dedup-allow` and `.loam-hub.json` are protected paths, so those edits get owner review.

## Volume fallbacks

If review volume outgrows the owners, step down in this order, never by adding a bypass identity:

1. One pull request per session: batch a session's promotions into a single pull request.
2. A stakes line, path-based. High-stakes paths (the protected paths plus any the owners list) keep the CODEOWNERS owners rule. Low-risk paths merge automatically on a green `loam-hub-gate` check; a pull request is still required and no bypass identity exists. Mechanically, replace the catch-all `*` CODEOWNERS rule with rules for the high-stakes paths only, and enable auto-merge for the rest. Tell `loam hub check` the hub runs in this mode: set `"mode": "stakes-line"` for the hub in `<configRoot>/hubs/check.json`, together with the high-stakes path list. Under that mode the check's assertion that a `*` rule names the owners becomes an assertion that every listed high-stakes path has an owners rule.

## Adopt an existing shared-context repo

To bring an existing repository of shared pages under the gate:

1. Run the secret scan over full history first; rotate anything found before continuing.
2. Work in a clone of the existing repository; keep it private.
3. Open one pull request that adds the skeleton files it lacks (`.loam-hub.json`, `AGENTS.md` review note, `.gitignore` entries, pull request template, `.gitattributes`, `CODEOWNERS`, `.gitleaks.toml`). Merge it directly before the forge settings are enabled.
4. Open a backfill pull request that moves every page under `wiki/topics`, `wiki/entities`, `wiki/concepts` or `wiki/analyses`, lists every page in `wiki/index.md`, removes any `wiki/checkpoints/` content, and resolves HUB004 duplicates. Add a stamp to each page. This is the sanctioned exception to "do not hand-write stamps": the revision is `git log -1 --format=%H -- <page>`, the actor is the admin's forge login (never an email), and `promoted_at` is `YYYY-MM-DD HH:MM ±HH:MM`.

   ```yaml
   provenance:
     - origin: legacy
       revision: 0123456789abcdef0123456789abcdef01234567
       actor: admin-login
       promoted_at: 2026-01-15 09:30 +00:00
       trust_tier_at_promotion: asserted
   ```

   Iterate until `lint --only hub` is clean.
5. Install the gate workflow with its pinned runtime, then enable the forge settings in this guide.
6. Switch publishing to pull requests: tell members to use `/loam::promoting-to-hub` and stop direct pushes. Run `loam hub check`.
7. Treat everything pushed before the gate as unreviewed; pages are promoted to a reviewed state only by later amend pull requests.
