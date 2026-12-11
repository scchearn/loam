# Changelog

All notable changes to loam are documented here. This file follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [1.6.0]

Plugin 1.6.0 adds OpenCode 2.x; the runtime stays 1.5.6. Existing OpenCode
users must re-run `npx @scchearn/loam setup` after updating, so the new plugin
file is written and loam's old `opencode.json` entry is removed.

### Added

- **OpenCode 2.x support (from v2.5.0).** The installed plugin is one file
  with a dual-shape default export (`id`, `server`, `setup`): 1.x reads
  `server`, 2.x reads `setup`, so the same `loam.js` loads on both.

### Changed

- **Setup removes loam's `plugin` entry from `opencode.json`** (the plugin is
  auto-discovered; a file entry breaks 2.x). It warns with a reason when the
  config cannot be parsed or is policy-owned. Uninstall removes it too and
  keeps user backup files.

### Fixed

- **OpenCode plugin breadcrumbs are no longer lost when the host has no
  `app.log`** (as on 2.x): they fall back to one stderr line each.
- **Setup and uninstall no longer leave a `.backup-*` file behind** when an
  OpenCode config write fails, and report an unwritable config directory as a
  warning instead of aborting.

## [1.5.6]

Plugin 1.5.6 and runtime 1.5.6 ship together. `hub list` shows every repo
the forge lists, marked hub or not, and one org-wide source can carry hubs
of every tier.

### Added

- **`loam hub list [--local] [--json] [--verbose]`** lists every repo the
  configured sources can read and marks each `hub <collection>`, `hub, not
  synced`, `not a hub` or `empty (no default branch)`. Forge reads only;
  nothing is written. `--local` lists the hubs synced here from the registry,
  with no network. Repo URLs and paths are restricted tags unless `--verbose`.
- **`"tier": "marker"` on a hub source.** Each hub's own `.loam-hub.json`
  declares its tier (owner-reviewed; a widening is still held for
  `--accept`), and a marker without a tier makes the hub `restricted`. One
  org-wide source can then carry org, engagement and restricted hubs.

### Fixed

- **Azure DevOps sources accept a bare `<org>` scope**, as documented: sync
  lists every project the account can read, and each hub's clone URL names
  its own project. It used to stop with `bad_scope`.

### Changed

- **Azure DevOps marker checks run in parallel** (up to 8 at once), so an
  org-wide marker source lists in seconds instead of minutes.

## [1.5.5]

Plugin 1.5.5 and runtime 1.5.5 ship together. A repo with its own loam can
be bound to an engagement hub and keeps its own memory.

### Fixed

- **`hub code add` binds a repo that has its own wiki.** It used to refuse
  with `code_clone_is_loam`, so a company repo with its own loam could never
  be linked to its engagement hub.

### Changed

- **A bound repo with its own wiki keeps its memory.** Its wiki stays the
  memory for every skill; background harvest and memory commits keep running
  in it; codegraph resolves its wiki as usual. State adds
  `linked_hub: {path, wiki_root, collection, tier}` and SessionStart shows a
  `Linked engagement hub:` line: the hub is extra context and the target for
  `/loam::promoting-to-hub`. A matching unbound repo with its own wiki is
  offered as a `Possible engagement repo` without hiding its own state.
- Repos without a wiki behave as before: their memory routes to the hub.

## [1.5.4]

Plugin 1.5.4 and runtime 1.5.4 ship together. `hub check` on Azure DevOps
resolves collection groups and says exactly what a project admin's run
cannot see.

### Fixed

- **Collection groups resolve.** Project ACLs name collection groups by a
  short SID and the identities API answers with the canonical long one, so
  they were left unresolved and the reader checks stayed `unknown`.
- **Build Service identities read by name** (`customDisplayName`, not a
  GUID) and are judged once, under `build-service-denied`, instead of also
  appearing as an unintended reader in `reader-set`.

### Changed

- **Unknowns name their cause.** `readers/unresolved-groups` lists each
  principal it could not expand, with the reason. `reader-set` names the
  rows that left it open and, in `--verbose`, the computed reader set.
  `inheritance` names its one unchecked part: a collection-level grant to
  project Readers or Contributors.
- **`--verbose` prints an `ok` row's detail** before its names.

## [1.5.3]

Plugin 1.5.3 and runtime 1.5.3 ship together. `hub check` resolves group
membership on live Azure DevOps organizations.

### Fixed

- **Reader and inheritance checks on Azure DevOps** came back `unknown`:
  Azure DevOps answers a batched identities read with full membership
  (`queryMembership=ExpandedDown`) with HTTP 500 (TF400898), even when each
  descriptor alone succeeds. `hub check` now expands one descriptor per
  request, so `inheritance`, `readers/repo-acl`, `readers/pca` and the
  reader set resolve, including for a project admin.

## [1.5.2]

Plugin 1.5.2 and runtime 1.5.2 ship together. `hub check` and hub
promotion work on cloud Azure DevOps again.

### Fixed

- **`hub check` on Azure DevOps** stopped at `unknown` on every cloud
  organization: `az devops invoke` resolves areas from the organization's
  area list, which omits `Location` (the identity call) and `Security` (the
  ACL reads). Every read now goes through `az rest`, identity comes from
  `connectionData`, and the fake `az` in the tests answers URLs, so an
  unknown area can no longer pass them.
- **A project admin's `hub check`** no longer collapses to `unknown`. When
  the collection-level ACL is refused, the check reads the project subtree
  and judges everything below it; only ACL settings the collection could
  still reach report `unknown`, with the reason, and a restricted hub adds
  `readers/collection-acl`. A Project Collection Administrator run closes
  them.
- **Promotion to an Azure DevOps hub** refused every identity check for the
  same reason. `promote.sh`/`promote.ps1` read the PAT's identity from
  `connectionData` with `az rest`, passing the header by file, never on the
  command line.

### Changed

- **`hub check` on Azure DevOps reads as the `az login` account**, the same
  as `hub sync`; `AZURE_DEVOPS_EXT_PAT` is no longer used by it. Sign in as
  the hub's `admin_account` before running it.

## [1.5.1]

Plugin 1.5.1 and runtime 1.5.1 ship together. Two `hub checkout add`
refusals now say what to do next (#258).

### Changed

- **`checkout_no_match`** says that a `hub sync --dry-run` records no hubs:
  run `hub sync` without it, then add again.
- **`checkout_indexed_elsewhere`** says that once the old qmd collection is
  removed, the next sync indexes the checkout under its hub collection, so
  searches using `-c <old name>` stop finding it, and an engagement or
  restricted hub leaves everyday search.
- **Docs:** `docs/hub-setup.md` documents `hub.sources` entries and the
  first-time order for adopting a hub checkout (#257).

## [1.5.0]

Plugin 1.5.0 and runtime 1.5.0 ship together. Hub sync can now adopt a hub
checkout you already have, in place: it is never re-cloned, moved or
deleted, and it gets its tier and SessionStart context like a managed clone.

### Added

- **`loam hub checkout add|remove|list`.** `add <path>` binds your own
  working copy of a listed hub, matching its remotes (pick the hub with
  `--hub <collection>` when several match). It runs under the sync lock and
  writes nothing on refusal: `checkout_no_match` and `checkout_ambiguous`
  (exit 3), `checkout_not_git`, `checkout_path_refused` (inside or containing
  the clone root, the config dir, another hub or a `hub.synced_roots`
  folder), `checkout_already_bound`, `checkout_hub_already_adopted`,
  `checkout_hub_revoked`, `checkout_indexed_elsewhere` (another qmd
  collection covers it; the message names the `qmd collection remove` to
  run) and `checkout_qmd_failed`; a busy lock exits 6. `remove` releases the
  binding and never touches the checkout; `list` redacts paths and repos
  unless `--verbose`. Adoption state lives in the machine-local
  `<configRoot>/hubs/hub-checkouts.json`; `registry.json` keeps its 1.4.0
  shape.
- **Sync detects a checkout before it clones.** When a workspace this machine
  has used is a working copy of a newly listed hub, sync records it as a
  candidate, reports `candidate` (awaiting you, exit 3) and does not clone.
- **SessionStart proposes a checkout.** An unbound workspace whose remote
  matches one listed hub gets a `Possible hub checkout` line and
  `hub_candidate` in state, with the `hub checkout add` command to confirm it
  (`hub_candidate_ambiguous` names `--hub`). No git subprocess runs and
  nothing is written for this.

### Changed

- **An adopted checkout is updated only by a guarded fast-forward:** on its
  default branch, tracking the hub, clean and strictly behind. Otherwise sync
  reports `not_on_default_branch`, `not_tracking_hub`, `dirty`, `ahead` or
  `diverged` and changes nothing. Protected paths are `held` as for managed
  clones; symlinks and LFS-filtered paths in the range are reported
  (`symlink_in_update`, `lfs_in_update`, awaiting you) and never landed. Hooks,
  LFS and credential helpers stay off; your repo's own filter drivers and
  signature checks still run during the merge.
- **Revoke and prune never delete an adopted checkout.** A revoked adopted hub
  is unindexed; `--prune` forgets it and reports `adopted_checkout_kept`.
- **Background writers skip adopted checkouts.** Harvest, ingest and memory
  commits never write into them; an unreadable `hub-checkouts.json` counts as
  adopted.
- **The synced-folder refusal is yours to configure.** The built-in list of
  sync-client folder names (Nextcloud, Dropbox and the like) is gone; only
  folders you list in `hub.synced_roots` are refused. List any folder synced
  between machines there, and never adopt one checkout on two machines.
- **An unreadable `hub-checkouts.json` fails sync closed** when any hub entry
  sits outside its managed clone directory.

### Known limits

- **Mixed runtimes:** a 1.4.0 binary leaves an adopted entry alone
  (`path_outside_clone_root`, prune refused) and still binds its tier at
  SessionStart, but never revokes it. That holds only while the checkout is
  outside the clone root: 1.5.0 refuses to sync with a clone root that
  contains an adopted checkout, but 1.4.0 does not check, so never point
  `hub.clone_root` above one. Re-point scheduled syncs at 1.5.0.
- Only the adopted path is bound; other worktrees of the same repo are not.

## [1.4.0]

Plugin 1.4.0 and runtime 1.4.0 ship together. Hub sync no longer clones
client code: engagement repos live wherever you keep your own clone, and a
machine-local clone map ties each clone to its engagement hub. This release
also adds the HUB009 local-path gate rule.

### Breaking

- **`hub sync` no longer clones, fetches or deletes client code.** It only
  reports on the repos engagement hubs list. Bind your own clone with
  `loam hub code add <path>` instead.
- **`hub sync --accept <hub>` and `--accept <hub>:<url>` are removed.**
  `--accept` now takes only `<collection>@<oid>`. A bare form exits 1: one
  that names a held hub prints `accept_needs_oid` with the exact
  `--accept <hub>@<oid>` to run; any other names `hub code add`.
- **`hub sync --json` changes shape.** The `accepting` and `pending_links`
  keys are removed. `code` no longer carries pending or cloned link rows: a
  `code_repos` array reports each listed repo as `bound`, `bound_missing`,
  `candidate`, `not_on_this_machine`, `released`, `ambiguous` or
  `refused <code>`, and code links lose `forge` and `source_id`. Code-repo
  status never changes the exit code.
- **New gate rule HUB009 can fail hub pull requests** (see Added). Hub owners
  should run one unscoped `lint --only hub` on their hub clone and clean every
  hit, above all in `wiki/index.md` and `wiki/log.md` (every promotion changes
  them, so a hit there blocks all promotions under `--changed-from`), before
  re-pinning their gate to runtime 1.4.0.
- **Do not mix runtimes after upgrading.** Never `--accept` links or run
  `--prune` with a 1.3.x binary on migrated state: it re-pends links and can
  still prune clean `code/*` clones. Re-point any scheduled `hub sync` at the
  1.4.0 runtime (the one-time `runtime_repoint` note says so).

### Added

- **`loam hub code add|remove|list`.** `add <path>` binds your own clone of
  a repo a live engagement hub lists, matching its remotes (or a validated
  `--link`) and picking the hub with `--hub` when several list it. It runs
  under the sync lock and refuses non-git paths, loam workspaces and
  unmatched or ambiguous repos. `remove` forgets the binding and never
  touches the clone; `list` redacts links and paths unless `--verbose`.
- **Engagement context at SessionStart.** A session in a bound clone gets
  `Engagement hub:` and `Hub tier:` lines and `engagement_hub` in state. An
  unbound clone whose remote one engagement hub lists gets a
  `Possible engagement repo` line and `engagement_candidate`, with the
  `hub code add` command to confirm it; nothing is bound without you. A hub
  session lists up to ten `Code repo:` lines (`code_repos` in state). No git
  subprocess runs and nothing is written for this.
- **HUB009 `hub-local-path`.** `lint --only hub` reports home-directory paths
  (`/home/<user>`, `/Users/<user>`, `C:\Users\<user>`, `~/`) in any
  non-checkpoint hub wiki page on any tier, code blocks and front matter
  included. Placeholders, shared system folders and CI/service account homes
  are exempt; the finding names the line and kind only, never the path.
  `loam hub scan-paths <file>...` runs the same check over any text file
  (exit 0 clean, 1 finding, 2 usage or unreadable file). Promotions through a
  1.4.0 runtime enforce it at once; hub CI enforces it only after the gate is
  re-pinned to 1.4.0.

### Changed

- **1.3.x client code state migrates on the first 1.4.0 sync**, under the
  sync lock. Nothing is bound and no clone is deleted: each loam-made
  `<hub>/code/<dir>` clone is reported once as `legacy_clone` (plus
  `legacy_clone_limited` for single-branch clones, with the commands to widen
  it); work in your own clone or bind that one with `hub code add`. Only
  `code/.tmp-*` partial clones are removed. Revoked code records become
  released records, and the registry stays loadable by 1.3.1.
- **Unlisting or revocation releases a binding.** When no active engagement
  lists a bound repo, sync prints a one-time `code_repo_released` note,
  injects nothing more for it and leaves the clone untouched.
- **`role: client-code` sources are inert.** They still load and print
  `client_code_source_unused`. `code` and `client_shared` links are checked
  by shape alone (https, no userinfo, forge-specific path rules) and are
  never followed from non-engagement hubs.
- **Remote matching is canonical.** Ports, userinfo, Azure DevOps aliases and
  scp forms unify to one repo key; SSH host aliases match by path only.
- **A held marker change lists the links it adds and removes.**
- **Hub prune refuses while any nested clone sits under the hub.**
- **Background writers skip bound and candidate clones.** Harvest, opt-in
  ingest and memory commits never write loam artifacts into a client repo.
- **Codegraph** refuses wiki auto-resolution for a bound clone anywhere on
  disk and names its pages from the bound repo key.

## [1.3.1]

Plugin 1.3.1 and runtime 1.3.1 ship together. This release fixes HUB003 on
working hub clones.

### Fixed

- **HUB003 no longer flags git-ignored checkpoints.** `lint --only hub` on a
  working hub clone reported every local checkpoint under `wiki/checkpoints/`,
  even though the skeleton ignores them. It now flags only checkpoints git
  would commit (tracked or not ignored); outside a repository, or if git
  fails, it still flags all of them.

## [1.3.0]

Plugin 1.3.0 and runtime 1.3.0 ship together. This release adds hub sync.

### Added

- **`hub sync`** keeps local clones of every hub you can read, listed from
  GitHub and Azure DevOps sources (`hub.sources` in `config.json`). It clones
  and fast-forwards hubs with a hardened git setup and holds any change to
  protected paths until you accept it by full commit id
  (`--accept <hub>@<oid>`). It indexes each hub into its own opaque qmd
  collection, keeping engagement and restricted hubs out of default searches,
  and runs `qmd cleanup` after a hub deletes pages so removed content leaves
  the index. Client code linked from an engagement hub is cloned only after
  you accept it. Output, `--json` and `last-run.json` redact restricted and
  engagement names unless `--verbose`; exit codes are documented in
  `docs/hub-setup.md` and `loam-using/references/runtime.md`.
- **Revocation.** When a forge stops listing a hub you could read, sync stops
  indexing it after a confirmation gap, deletes clean client code clones, and
  keeps the hub clone until `hub sync --prune`. A clone with uncommitted or
  unpushed work is never deleted; sync reports its path every run.
- **`hub_tier` in state.** SessionStart reports the tier of the hub a session
  is bound to, and the hub rules read it instead of asking.

## [1.2.0]

Plugin 1.2.0 and runtime 1.2.0 ship together. This release adds the org hub:
a shared loam that teams promote reviewed pages into.

### Added

- **Hub promotion.** New skill `loam::promoting-to-hub` promotes or graduates
  wiki pages into a hub through an owner-reviewed pull request. It runs
  pre-push scans, stamps provenance (opaque origin for non-org sources) and
  refuses content that looks restricted. The hub rules live once, in
  `loam-using/references/hubs.md`.
- **`hub` lint domain** (`lint --only hub`): dedup, provenance, checkpoint,
  seal-record and erasure checks for hub repositories, with `--changed-from`
  for pull-request gates. Ordinary loams see no new findings.
- **`seal tier`** reports the effective trust tier of sealed spans.
- **`hub check`** verifies a hub's forge configuration on GitHub and Azure
  DevOps (branch protection or rulesets, reviewers, CI permissions, readers)
  and reports drift or `unknown` instead of guessing.
- **Hub gate templates** for GitHub Actions and Azure Pipelines
  (`docs/hub/templates/`), with a pinned runtime checksum, and a setup guide in
  `docs/hub-setup.md`.
- **Hub-aware writers:** checkpointing, ingestion and guidance skills follow the
  hub flow rules; `codegraph diff` refuses to resolve a wiki inside a hub on
  its own.

### Fixed

- Code-graph and seal snapshots ignore git lock files, files that vanish
  mid-walk and directory mtimes, which made Windows runs flaky.

## [1.1.1]

Plugin 1.1.1 ships alone; the runtime stays at 1.1.0.

### Changed

- **Background code ingest is now opt-in (behaviour change for existing
  installs).** It no longer starts unless the workspace is listed or ingest is
  enabled globally, and delegated hcom lanes (`HCOM_LAUNCHED_BY` set and not
  `user`) are always skipped. Opt in with
  `npx @scchearn/loam ingest enable [path]`; the list lives in
  `background_ingest.workspaces` in the config-dir `config.json` and survives
  uninstall and update. `ingest status` explains why it is or is not running,
  and setup prints a one-time notice for earlier installs. To restore the old
  behaviour set `"background_ingest": { "enabled": true }`. Harvest stays on by
  default.

## [1.1.0]

Plugin 1.1.0 and runtime 1.1.0 ship together.

### Added

- **Background memory writers commit their own writes.** ([#227])
- **Marker system with a block-id registry and marker lint** in the native
  runtime. ([#228])
- **Seals: hash-bound, signed, citable memory sections** in the native
  runtime. ([#229])
- **`loam::sealing-memory` skill and router entries** for seals, with a seals
  reference. ([#232])

### Changed

- **Release 1.1.0 of the plugin and runtime.** ([#231])

## [1.0.6]

Plugin 1.0.6 ships alone; the runtime stays at 1.0.4.

### Fixed

- **Windows install no longer dead-ends on an old runtime ledger.** `install`
  aborted with "ledger store_path is outside the config dir" when an existing
  `runtime/ledger.json` pointed at a case-variant spelling of the config dir,
  or at a config root that has since moved. Path containment now ignores case
  on Windows, and the install/update transaction ignores an invalid prior
  ledger with a notice and writes a fresh one; its path is never reused or
  deleted. The same-store checks now ignore case too, so a reinstall at the
  same version can no longer remove the live runtime directory. Readiness and
  hooks still reject an invalid ledger. ([#220], [#221])

## [1.0.5]

Plugin 1.0.5 and runtime 1.0.4 ship together.

### Added

- **A machine-wide list of every loam: `loam workspaces`.** Each SessionStart
  in a hooked harness (Claude Code, Codex, Cursor, OpenCode) records the
  workspace in the config dir (`<configRoot>/workspaces/`, one small JSON
  file per loam, keyed by its wiki). Registration runs after the session
  context is printed, under a 250 ms deadline, and never changes startup
  output. `loam workspaces list --checkpoints` shows every loam with its
  status and newest checkpoints in one command (`--json`, `--limit N`).
  `import` backfills from the hook ledger, `add` records a path by hand, and
  `prune` is a dry run unless given `--yes`; it removes only entries whose
  workspace or wiki is gone, and treats an unmounted drive as unreachable,
  not missing. Nothing is ever written inside a workspace, and federation
  never reads the store. `LOAM_WORKSPACES=off` disables registration. ([#217])

## [1.0.4]

Plugin 1.0.4 and runtime 1.0.3 ship together.

### Fixed

- **The injected router now fits the harness hook cap.** `loam::using` is
  injected whole at session start; it had grown to ~5,000 tokens, and with
  the runtime line and state blocks the injection reached 21 KB. Claude Code
  caps hook context near 10 KB, so the model saw a 2 KB preview and the
  workspace state at the tail (wiki root, qmd, `hcom:`) never arrived. The
  router now carries only what a session needs before any skill is invoked
  (1,609 tokens); every other sentence moved verbatim into
  `references/memory-lifecycle.md`, `references/discovery.md`, and
  `references/runtime.md`, each named at its trigger point. The native
  session-start assembly emits the runtime command and state blocks before
  the skill body, and rewrites the body's `references/` pointers to absolute
  paths so progressive disclosure resolves from a system prompt. Skills that
  cited protocol sections in the router now name the reference file. ([#213])

### Added

- **hcom transcripts as a secondary memory source.** `querying-memory` may
  search agent transcripts through the hcom MCP tool or CLI when the injected
  `hcom:` line says `ready`, ranked below the wiki for curation but not for
  recency; on disagreement it reports both and routes to `amending-memory`.
  The router gains a discovery order (wiki via qmd, then transcripts, then raw
  source) and a memory-first red flag. Skips silently when hcom is not
  installed. ([#213])

## [1.0.3]

Plugin 1.0.3 and runtime 1.0.2 ship together.

> **Existing workspaces: run the guidance lint once** if you skipped it on
> 1.0.2. Session start now tells you when the map is missing (see below).

### Fixed

- **OpenCode agents keep their loam context past the first turn.** The
  OpenCode adapter injected everything through a transform hook that OpenCode
  applies per model call and never stores, so the router block and workspace
  state existed for exactly one call and every later turn saw only the
  federation line; items drained from the federation mailbox were shown once
  and then lost; and a second session in the same OpenCode server never got a
  session start at all. Each kind of context now rides the hook whose lifetime
  matches it: the session-start block lives in the system prompt (cached per
  session, so provider prompt caching pays for it once), the per-turn
  federation delta is written into the stored user message as a hidden part,
  and the block is re-supplied after compaction. Claude Code, Codex, and
  Cursor were never affected. ([#209], [#210])
- **Quiet turns inject nothing.** The per-prompt federation refresh used to
  re-inject the status line on every prompt even when nothing had changed,
  including the permanent `unenrolled` line in workspaces that never joined a
  project. A turn with no new items now injects an empty envelope on every
  harness; the status line renders at session start only. A session whose
  mailbox registration was lost to a connector restart re-registers and
  retries once instead of re-rendering the whole backlog each turn. ([#204],
  [#210])

### Added

- **Session start says when the memory map is missing.** A workspace whose
  `AGENTS.md` has no `loam:memory-map` region, or whose map has drifted from
  the wiki, now gets a `guidance_map_missing` / `guidance_map_stale` signal in
  the injected workspace state pointing at `/loam::linting-memory`, instead of
  only surfacing when someone runs the guidance lint by hand. ([#211])

## [1.0.2]

> **Existing workspaces: run the guidance lint once.** The `AGENTS.md` memory
> map below is seeded by scaffolding for new workspaces only. A workspace that
> already has a wiki gets it by running
> `loam lint --only guidance --fix <workspace>` (or `/loam::linting-memory`)
> once after updating. Until then `loam lint` reports the map as missing.

### Added

- **Specs for judged work now name their oracle.** When a request's quality bar
  is judged rather than test-proven (visual/UI/design, generated content, prose,
  media), `loam::writing-spec` elicits four oracle questions — the reference
  that defines "good", the evidence contract an agent must produce before
  claiming done, the stop condition (including blind comparison where
  available), and the retry budget — and records them in two new spec sections,
  `## Quality anchor` and `## Verification oracle`. The completeness gate
  enforces both, and the evidence contract must appear in Scope so planning
  schedules the verification harness as early work instead of an afterthought.
  Hard-oracle work (done provable by tests or commands) is unaffected.
  (`loam-writing-spec` 3.3.0) ([#207])
- **The memory announces itself in `AGENTS.md`.** A workspace with a wiki now
  carries a small Loam-owned memory map inside its guidance file, listing the
  durable page slugs by type so an agent learns the memory exists at session
  start instead of having to go looking. It is plain markdown that every
  harness already reads — no import syntax, no session-start injection — and it
  stays bounded as the wiki grows. `loam lint` gains a `guidance` domain that
  reports the map missing or out of date and a drifted `CLAUDE.md` shim, and
  `loam lint --fix` regenerates the map in place without touching anything
  outside its markers. Scaffolding seeds the block, the guidance audit can
  refresh it with or without the native runtime, and normalization leaves it
  alone. ([#206])

### Fixed

- **Federation connector stays online.** The production broker's access rules
  now grant the live-session subscriptions and retained member-card publication
  the connector needs, so an enrolled machine no longer connects and then loops
  offline. A real-broker contract test guards the rules, the deployment gate
  runs it, and the broker acceptance checklist reflects the settled trust model:
  the organization is the trust boundary, project membership is routing, and
  member cards make project sharing visible across the organization. ([#173])

## [1.0.1]

### Added

- **Optional integrations are offered during install.** The setup wizard now
  surfaces the opt-in integrations (research and coordination tools) while
  installing, so a new install can enable them interactively instead of having
  to edit configuration afterward. ([#197])

## [1.0.0]

### Added

- **Shared work state between computers.** Federation connects workspaces to a
  self-hosted MQTT broker with mutual TLS, so collaborators can see current
  updates in their own coding tools without copying state by hand.
- **One-command project enrollment.** `loam federation connect` checks the
  workspace, Git identity, project, broker, and credentials before saving an
  enrollment; a new machine can obtain its client certificate with an
  enrollment token. Failures identify the part that needs attention instead of
  leaving a half-configured project. ([#163])
- **Enrollment inventory and local status.** `loam federation list` shows every
  project joined by the computer, and `loam federation status` shows local
  enrollment and service-manager state. Both commands are read-only and support
  JSON output, making it easier to inspect or script setup. ([#146])
- **Automatic session delivery.** Claude Code, Codex CLI, and OpenCode can show
  federation updates at session start and during a session. Cursor keeps the
  skills and CLI access, but does not claim automatic collaboration support
  until it has been evaluated. ([#114])
- **Optional research and coordination tools.** grep.app code search, local
  qmd Markdown search, and detection-only hcom support are opt-in, so the core
  skills remain useful without extra tools or network access.
- **Background memory maintenance.** Session learning and code indexing can run
  in the background, remember what each session has already harvested, and
  leave source files unchanged.

### Changed

- **Clear installation commands.** `install` handles first-time installation and
  same-version repair, `update` moves an existing installation to a new package
  version, and `setup` changes federation, integrations, or selected coding
  tools without moving versions. The commands now explain which one to use.
- **Reliable connector lifecycle.** The connector retries failed broker sessions,
  can be restarted by the platform service manager after a sustained failure,
  and reports degraded collaboration instead of calling stale state live. ([PR #123])
- **Runtime channel ledger.** The runtime target is recorded in a config-dir
  ledger and checked against the native binary's own version. The retired skills
  tree `CLI_VERSION` no longer controls runtime selection, so a stale skills
  copy cannot route installation to the wrong binary.
- **Independent release tracks.** Plugin packages use `v<version>` tags and
  npm channels; native runtimes use `cli-v<version>` tags and per-platform
  GitHub release artifacts. Either can change without forcing a release of the
  other.
- **Safe removal and reinstallation.** A normal uninstall removes the global
  installation but keeps the durable federation identity and enrollment. The
  explicit `--purge` option is required to destroy that config directory, so a
  reinstall can normally resume with the same machine identity.

### Fixed

- **Actionable enrollment refusals.** Invalid organization scope, bad tokens,
  missing Git identity, unreachable or slow signers, trust problems, and local
  certificate-store failures now have separate messages and next steps. ([#163])
- **Service updates on macOS.** Updating an installation now refreshes the
  LaunchAgent definition and applies the new runtime instead of leaving the
  connector on an older binary. ([PR #123])
- **Cross-platform setup reliability.** Full-matrix checks and platform-specific
  fixes cover Linux, macOS, and Windows setup, service lifecycle, hooks, and
  runtime downloads before a release is promoted.

Release entries are maintained as part of release work; see
[RELEASING.md](./docs/RELEASING.md).

[Unreleased]: https://github.com/scchearn/loam/compare/v1.1.1...HEAD
[1.1.1]: https://github.com/scchearn/loam/releases/tag/v1.1.1
[1.1.0]: https://github.com/scchearn/loam/releases/tag/v1.1.0
[1.0.6]: https://github.com/scchearn/loam/releases/tag/v1.0.6
[1.0.3]: https://github.com/scchearn/loam/releases/tag/v1.0.3
[1.0.2]: https://github.com/scchearn/loam/releases/tag/v1.0.2
[1.0.1]: https://github.com/scchearn/loam/releases/tag/v1.0.1
[1.0.0]: https://github.com/scchearn/loam/releases/tag/v1.0.0
[#114]: https://github.com/scchearn/loam/pull/114
[#197]: https://github.com/scchearn/loam/pull/197
[#146]: https://github.com/scchearn/loam/issues/146
[#163]: https://github.com/scchearn/loam/issues/163
[#173]: https://github.com/scchearn/loam/issues/173
[#217]: https://github.com/scchearn/loam/pull/217
[#206]: https://github.com/scchearn/loam/pull/206
[#207]: https://github.com/scchearn/loam/pull/207
[#204]: https://github.com/scchearn/loam/issues/204
[#209]: https://github.com/scchearn/loam/issues/209
[#210]: https://github.com/scchearn/loam/pull/210
[#211]: https://github.com/scchearn/loam/pull/211
[#213]: https://github.com/scchearn/loam/pull/213
[#220]: https://github.com/scchearn/loam/issues/220
[#221]: https://github.com/scchearn/loam/pull/221
[#227]: https://github.com/scchearn/loam/pull/227
[#228]: https://github.com/scchearn/loam/pull/228
[#229]: https://github.com/scchearn/loam/pull/229
[#231]: https://github.com/scchearn/loam/pull/231
[#232]: https://github.com/scchearn/loam/pull/232
