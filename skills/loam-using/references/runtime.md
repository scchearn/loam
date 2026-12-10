# Runtime, workspace state, and federation

Read when a skill needs a native command, must satisfy or surface a hint, or handles federation. Referenced from `loam::using`.

## Global installation boundary

Skills are installed once globally under `<home>/.agents/skills/` and are
authoritative; the current workspace owns only its memory, goals, specs,
plans, and checkpoint data. The native runtime binary lives in the config-dir
runtime store — `<config-root>/runtime/<version>/<target>/loam[.exe]`,
selected by `<config-root>/runtime/ledger.json` — never on `PATH` and never
inside a project. Do not install, update, or execute a project-local Loam
runtime or skill copy.

The injected `Native runtime command:` line is the only runtime command for
skills. Use its quoted absolute native executable prefix directly; on Windows
the value includes the PowerShell call operator and `.exe` path. The shared
Node integration entry is reserved for status; adapters own hook spawning.
`npx @scchearn/loam install` owns first install, repair, downloads, updates,
and migration; `setup` only configures an existing install. Startup and the
integration are read-only, network-free, and must not poll for updates.

## Runtime and workspace state

The shared integration invokes native `state --fast` and may emit advisory
`hints[]` with `maintenance` or `workflow` signals. Hints point at the
relevant loam skill; they never authorize bypassing that skill or auto-running
commands. Missing hints mean "no cheap signal," not "nothing to do."

When a fresh state block is needed, run the native state operation through the
injected native runtime command. `<native-runtime-command>` means the exact
quoted command shown in the `Native runtime command:` context line:

```text
<native-runtime-command> state --fast "$(pwd)"
```

The harness hook operation is reserved for adapters and session startup; skills
must not use it to resolve workspace state.

## Background code ingestion

Background code ingestion is opt-in (off by default from plugin 1.1.1, after
re-running setup) and boundary-triggered only. Opt a workspace in with
`npx @scchearn/loam ingest enable [path]`; `disable` removes it and
`ingest status [path]` explains why ingest is or is not running
(`enabled_by`, `config_path`, `config_error`, `ignored_entries`). The setting
lives in `background_ingest` in the config-dir `config.json`
(`~/.config/loam/config.json`, macOS
`~/Library/Application Support/loam/config.json`, Windows
`%APPDATA%\loam\config.json`, or `$LOAM_CONFIG_DIR`), so it survives
uninstall and update; only `--purge` removes it. Precedence, highest first:
`LOAM_INGEST_BACKGROUND=0`, `LOAM_INGEST_BACKGROUND=1`, a delegated hcom lane
(`HCOM_LAUNCHED_BY` set and not `user`, always skipped), `enabled: false`
(also read from legacy `<globalRoot>/config.json`), a listed workspace in
`workspaces`, `enabled: true` (every workspace), then off. `enabled` is
therefore true (everywhere), false (kill switch beating the list), or absent
(the list decides). Entries must be absolute (`~` expands); relative ones are
ignored and reported. A listed path covers itself and everything below it, so
worktrees inside a listed repo are covered and worktrees elsewhere are not; the
gate uses the session's starting directory. Claude Stop, Codex
Stop, and OpenCode `session.idle` may start a same-harness worker; Cursor has no
idle worker. The worker acquires a workspace lease before probing, requires
full state and `code_ingest_pending.evidence.pending_count > 0`, resolves the
installed ingestion exclusions, and needs a complete actionable fingerprint.
Missing or unreadable exclusions, uncertain process identity, live workers,
and stat/read/deadline races fail closed. It never changes source files.
It commits only the memory paths it wrote, as `loam(ingest): ...` on the
current branch, before releasing the lease. It never commits source files and
never pushes, and it commits in full any memory path you had already edited
(no held-path or partial-commit handling). Commits are skipped, never forced,
when hooks or commit signing are configured, HEAD is detached, no git identity
is set, the repo is mid-merge or locked, or the memory is untracked. Skips are
recorded as `commit_skipped:<reason>` (for example `hooks_present`,
`signing_required`, `detached_head`, `no_identity`, `mid_operation`, `locked`,
`untracked`, `not_a_repo`, `writer_unconfirmed`, `commit_failed`) in the
`ingest-status` `last_run`. Harvest does the same as `loam(harvest): ...`. Opt
out with `memory_commits.enabled: false` in `<globalRoot>/config.json` or
`LOAM_MEMORY_COMMITS=0`. Inspect it with the installed integration's
`ingest-status --workspace <path> --json` command.

For native operations, invoke the same native command directly:

```text
<native-runtime-command> <native-loam-args>
```

## Native command surface

Skill-relevant subcommands (all run through `<native-runtime-command>`):

- `state [--fast] <workspace-root>` — workspace state JSON: `wiki_root`,
  qmd readiness, checkpoints, drift, signals. `--fast` skips expensive
  aggregation; prefer the injected block before re-running it.
- `lint [--only guidance|markdown|memory|seals|work] [--fix] <workspace-root>` —
  five-domain lint; default runs all five, `--only` runs exactly one. `--fix`
  regenerates the `AGENTS.md` `loam:memory-map` region and writes nothing
  outside its markers.
- `datecheck <check|fix> <wiki-root> [--offset +HH:MM]` — timestamp lint and
  repair; canonical offsets are `±HH:MM`.
- `codegraph index <wiki-root> [--codebase-root <dir>]`, `walk
  <codebase-root>`, `diff <codebase-root> [<wiki-root>]` — build, list, and
  drift-check the code graph.
- `checkpoint state [--window <minutes>] [<workspace-root>]` — digest of
  recently touched files; `checkpoint verify <note.md>` validates a checkpoint
  note and always exits 0.

- `workspaces list [--checkpoints] [--limit <N>] [--json]` — every loam on
  this machine (recorded at each SessionStart) with its status and newest
  checkpoints; use it for a cross-workspace view. `workspaces add <path>`
  records one by hand; `workspaces prune` is a dry run unless given `--yes`,
  and only the user decides to prune. The output lists local client paths:
  never paste it into public text. Available from runtime 1.0.4.

- `hub check [--hub <id>] [--json] [--verbose] [--allow-unknown] [--config <file>]` — admin-run,
  read-only audit of each hub's forge configuration (gate settings, and the
  reader set of restricted hubs) against `<config dir>/hubs/check.json`. Needs
  the admin account: a token in `GH_TOKEN`, or `az login` for Azure DevOps.
  Exits 0 ok, 2 drift, 3 unknown (`--allow-unknown` downgrades unknown only),
  1 usage. Restricted names print as `<restricted:N>` unless `--verbose`; never
  paste verbose output into public text.

- `hub list [--local] [--json] [--verbose]` — every repo the configured sources can read, marked `hub <collection>`, `hub, not synced`, `not a hub` or `empty` (forge reads, no write); `--local` lists only the hubs synced here (registry, no network).
- `hub sync [--dry-run] [--accept <collection-or-repo-id>@<full-oid>]... [--accept-revocations <source>]... [--prune] [--verbose] [--json]`
  — gives this machine the hubs its forge accounts can read: lists each
  `hub.sources` entry, clones or fast-forwards the hubs, indexes them in qmd
  under opaque `hub-xxxxxxxx` names, and revokes when access ends. Never runs
  at session start; `state` reports `hub_tier` (and a `hub_not_indexed` hint)
  for a workspace inside a synced hub. `--dry-run` only reads listings. A held
  update is taken only by naming its full oid
  (`<collection-or-repo-id>@<full-oid>`); a bare `--accept` exits 1, printing
  `accept_needs_oid` with the exact flag for a held hub, else pointing at
  `hub code add`. Client code repos are never cloned, fetched, written or
  deleted: sync reports each repo an engagement hub lists as `bound`,
  `bound_missing`, `candidate`, `not_on_this_machine`, `released`,
  `ambiguous` or `refused <code>`, records candidates from earlier sessions
  without binding them, and releases a binding when no live engagement hub
  lists the repo any more (one-time `code_repo_released` note; the clone is
  untouched). Code-repo status never moves the exit code. Exit codes, first
  match of 2>5>3>4: 0 ok (a missing qmd also exits 0), 1 usage/config (bare
  `--accept` included), 2 unreachable, 5 revocation cap
  (`--accept-revocations`), 3 awaiting you (held, pending, diverged,
  or a hub checkout `candidate` waiting for `hub checkout add`), 4 qmd
  step failed, 6 another sync running. Non-org hubs, client links, local
  clone paths, accounts and hosts print as `<restricted:N>` unless
  `--verbose`, as does `--json`; `<config dir>/hubs/last-run.json` is always
  redacted. Never paste verbose output into public text. Revocation marks the
  registry entry revoked and drops the qmd index; hub clones stay until
  `--prune`, which deletes only hubs an earlier run revoked, refuses a hub
  clone with uncommitted or unpushed work (`prune_refused`), and refuses a hub
  while any git clone sits under it (`code_clone_inside`): move or remove that
  clone by hand. Revoked content already cloned cannot be clawed back. The
  first 1.4.0 sync migrates 1.3.x client code state: it binds nothing,
  deletes only loam-made `code/.tmp-*` partial clones, and reports each old
  `<hub>/code/<dir>` clone once as `legacy_clone`.

- `hub checkout add <path> [--hub <collection>] | remove <path> | list
  [--json] [--verbose]` — binds the user's own checkout of a listed hub in
  place (`<config dir>/hubs/hub-checkouts.json`, machine-local); run `add`
  only after the user agrees. `add` matches the checkout's remotes against the
  listed hubs (`--hub` when several match), points the hub's registry entry at
  the checkout and leaves any managed clone untouched (`superseded_clone`
  note). It refuses a checkout inside or containing the clone root, the
  config dir, a `hub.synced_roots` folder or another hub's tree
  (`checkout_path_refused`), and `checkout_no_match`, `checkout_ambiguous`,
  `checkout_already_bound`, `checkout_hub_already_adopted`,
  `checkout_hub_revoked`, `checkout_indexed_elsewhere`, `checkout_qmd_failed`,
  `checkout_not_git`. `remove` releases it (`checkout_not_adopted` if
  unbound) and never touches the checkout. Exits 0 ok, 1 usage or refused, 3
  no match or ambiguous, 6 lock busy. It never runs git in, moves or deletes a
  checkout. Sync fetches an adopted checkout and fast-forwards it only when
  clean, on its default branch tracking the hub, and unheld; otherwise it
  reports `not_on_default_branch`, `not_tracking_hub`, `dirty`, `ahead`,
  `diverged`, `held`, `symlink_in_update`, `lfs_in_update`, `merge_failed` or `checkout_missing` and changes
  nothing. Prune reports `adopted_checkout_kept`. State: `hub_candidate:
  {path, collection, tier, match}` or `hub_candidate_ambiguous: {path,
  collections}`, rendered as a `Possible hub checkout` line with the `add`
  command. Rules: `references/hubs.md` `## Existing hub checkouts`.

- `hub code add <path> [--link <url>] [--hub <collection>] | remove <path> |
  list [--json] [--verbose]` — the clone map
  (`<config dir>/hubs/code-clones.json`, machine-local, never shared). `add`
  binds the user's own clone of a repo a live engagement hub lists; run it
  only after the user agrees. It matches the clone's remotes (or a validated
  `--link`), needs `--hub` when several hubs list the repo, and refuses a
  non-git path, a loam workspace, the hub's tracked tree and anything nested
  deeper than `<hub>/code/<dir>`. `remove` forgets a binding and never
  touches the clone. `list` redacts links and paths unless `--verbose`. Exits
  0 ok, 1 usage or refused path, 3 no match, ambiguous or `migration_pending`
  (run `hub sync` first), 6 lock busy. It never clones, fetches or runs git in
  the clone.

  State fields from the clone map (one file read, no subprocess, no write):
  in an engagement hub, `code_repos: [{url, status, paths}]` (`bound`,
  `missing`, `candidate`, `not_cloned`), rendered as at most ten `Code repo:`
  lines plus `+N more: <native-runtime-command> hub code list`; in a bound
  clone, `engagement_hub: {path, wiki_root, collection, tier}`, rendered as
  `Engagement hub: <path> · <collection> · memory goes to the hub, never into
  this repo` and a `Hub tier:` line; in an unbound clone that matches a
  listed repo, `engagement_candidate: {url, collections, toplevel}` or
  `engagement_ambiguous: {urls, collections, toplevel}`, rendered as a
  `Possible engagement repo` line with the confirm command. These replace the
  `memory_missing` hint there. A bound or matching repo with its own wiki
  keeps its full state and adds `linked_hub: {path, wiki_root, collection,
  tier}` (a `Linked engagement hub:` line) or the candidate field. Routing rules: `references/hubs.md`
  `## Engagement repos`.

  Unattended runs: schedule `<native-runtime-command> hub sync --json`. The
  runtime is never on PATH, and its path is version-specific
  (`<configRoot>/runtime/<version>/<target>/loam`): use the absolute path, and
  after `setup` or an update re-point the unit, plist or task at the new one.
  Sync reads tokens through `gh auth token --user` and `az` and strips env
  tokens from the processes it spawns, so a timer that runs while the user is
  logged out cannot reach `gh`'s or `az`'s credential store: run the timer only
  while logged in (no linger) or accept exit 2. Never put tokens in unit
  files, plists or an EnvironmentFile. Linux: a systemd user timer
  (`Type=oneshot` service, `OnCalendar`, `Persistent=true`); its minimal PATH
  needs `git`, `gh`, `az`, `qmd` and `node`. macOS: a launchd agent with
  `StartInterval`; launchd's PATH is short, so set `EnvironmentVariables`
  `PATH` for the same tools. Windows: Task Scheduler as the user, "run only
  when user is logged on". Check `last-run.json` and the exit code for
  failures. After upgrading from 1.3.x, re-point any scheduled sync at the
  1.4.0 runtime before it runs again (the one-time `runtime_repoint` note
  says so): a 1.3.x binary on migrated state re-pends client links and can
  still prune clean `code/*` clones.

`hooks`, `hook`, and `check versions` are adapter, setup, and release
surfaces — not skill-callable state sources.

## Page trust tier

`<native-runtime-command> seal tier <page> [--json]` reports a page's trust
tier for this reader: `asserted`, `derived` or `verified`. Default output is
one line starting with the tier; `--json` adds `unsealed_text` and per-span
detail (`anchor`, `tier`, `seal`, `verdict`, `effective_level`, `lifecycle`,
`signer`). Superseded seals are `asserted`; disputed seals keep their tier and
are flagged. Body text outside seal spans makes the page `asserted`; headings,
thematic breaks, blank lines, front matter and loam marker lines are not body
text, while any other content (including other HTML comments) is. It exits 0
whenever it can answer and 2 on usage errors, a missing page, or an unreadable
trust store or seal record. Skills that promote or read pages call it rather
than guessing the tier; if the command is refused as unknown, stop with
`npx @scchearn/loam setup`. Mapping and edge rules: `references/seals.md`
(Page tier).

## Federation

The injected `## Federation` line is authoritative: `unenrolled`, `degraded
(reason)`, or `live · project · items`. Degraded means collaboration state is
unavailable this turn — the local context above it stays complete and current.
Do not probe the broker, and never fabricate federation state; teammate items
arrive as wake tips and are informational unless they request you.

To join a project on this machine (agent-initiated, user-approved):
`<native-runtime-command> federation connect <workspace>
mqtts://<broker-host>:<port> --project <org/project> --token-file <path>`.
The enrollment token comes from the broker operator — prefer `--token-file`;
never place tokens in shell history or committed files. Git `user.email` must
be set first. Read-only inventory: `federation list` and `federation status`
(add `--json` for machine-readable output). Refusals map to fixes:
`bad-token` → obtain a fresh token from the operator;
`git-identity-required` → set `git config --global user.email`;
`signer-unreachable` / `signer-timeout` → broker-side network problem,
report to the operator. `federation emit` and `inject` are connector/adapter
surfaces, not skill operations.

If the integration reports `Loam is unavailable` or does not provide real
state, you may run `npx @scchearn/loam install` to install or repair Loam.
Install is agent-initiated — if the recovery command is in your context, use
it. If install succeeds, continue the task. If install fails, retry once. If
it fails again, report the failure output to the user and stop — do not loop.
Never fabricate workspace state or hints and never fall back to a
project-local launcher.

## Reuse before probing

The injected `## Workspace state` block is a compact native-state result from
startup. Reuse it when its `Workspace` matches the current
workspace, it contains the fields the active skill needs, and no later
operation changed the relevant wiki, qmd, checkpoint, or metadata state. Do
not rerun the integration merely to rediscover the same state.

The `hcom:` line is the availability answer for the optional hcom integration
(agent messaging and delegation). Read it instead of probing for the binary —
no `which hcom`, no `hcom --version`, no equivalent. It is workspace-independent,
so it is present whether or not a wiki is. `not installed` means every
hcom-dependent branch takes its documented fallback; it is never an error and
never a reason to stop.

Run a fresh native command when the block is absent, belongs to another
workspace, lacks required fields, or relevant state changed after injection.
Run the native command directly when omitted checks such as date drift or
`code_ingest_pending` are required. When a skill performs a newer authoritative
check itself, use that result instead of rerunning the startup context.

The injected block uses these stable line forms; checkpoint and signal lines are optional:

```text
Workspace: <absolute workspace> · Probe: state --fast
Wiki: <absolute wiki root> · qmd: <ready|not installed> [· collection: <name>]
Wiki: none
hcom: <ready|not installed>
Checkpoints: <count> (latest: "<title>" — <captured_at>)
Signals:
- [loam:hint] <kind> — <message> [(<evidence key>: <value>, ...)] [→ <command>]
```

The native runtime command is resolved once and quoted for the host operating
system. Do not add a shell or PowerShell twin, a Node command proxy, or a
project-local runtime for runtime access.

## Consuming hints

After completing the primary task of any loam skill that consumed injected or freshly probed native state, scan its hints and surface unsatisfied hints to the user as suggested next actions. This is mandatory — hints that go unread are signals wasted.

For each hint, emit one Markdown list item in this form:

```text
- [loam:hint] <kind> — <message> [(<evidence summary>)] [→ <command>]
```

Rules:

- **`plan_reconcilable`** — aggregate workflow hint for completed plans with open acceptance criteria; route listed plans to `/loam::amending-plan`.
- **`seals_attention`** — aggregate maintenance hint raised only when non-citable seals exist; command `loam lint --only seals`, where the leading `loam` means the injected native runtime command (never a PATH binary): run `<native-runtime-command> lint --only seals`. Satisfied by `/loam::linting-memory`; definitions in `references/seals.md`.
- **Suppress satisfied hints.** Skip any hint whose `kind` your skill body names as one it satisfies. A skill may satisfy more than one (e.g. `linting-memory` satisfies `memory_lint_stale`, `date_drift_pending`, `log_rotation_due`, `legacy_structure_pending`, and `seals_attention`); suppress all of them.
- **Only surface hints with a non-null `command`.** Hints without a command (e.g. `retrieval_not_ready`) are informational; mention them only if the user asks for state.
- **Do not auto-run the suggested skill.** Hints are advisory; the user decides whether to act. End your turn or hand back to the user after surfacing.
- **Empty `hints[]` → say nothing.** Do not invent suggestions or pad the report.
- **`evidence` summary.** When the hint's `evidence` object carries a count (e.g. `pending_count`, `drift_count`, `log_lines`, `age_minutes`), include it parenthetically: `- [loam:hint] code_ingest_pending — 3 source file(s) new or changed (pending_count: 3)`. Omit the parenthetical when `evidence` is empty.

This makes the integration state a closed loop: native state signals, the skill
acts, and the next-most-pressing signal surfaces to the user instead of dying
in JSON.

## Hub lint domain (HUB001-HUB009)

`<native-runtime-command> lint --only hub [--changed-from <ref>] "$WORKSPACE_ROOT"` is the promotion gate for a shared hub wiki. It runs only when asked for: a bare `lint` never emits `HUB*` findings. Findings report domain `hub`. Every rule is an error except HUB005(c), which is a warning; a warning still exits 2, so it blocks CI like an error does.

`--changed-from <ref>` keeps findings on files changed since `<ref>` (`git diff --name-only <ref>...HEAD`), so a page that was already red does not block an unrelated change. A finding is also kept when the file its consequence rests on changed: a HUB005/HUB006 finding survives if the record's page, the record or its capture changed (deleting or editing a sealed page is caught), and HUB008 survives if `index.md` changed. HUB004 still compares a changed page against the whole hub. The command needs git history down to the merge base; in CI use a full checkout (`fetch-depth: 0`) or the gate exits 1 with the git error.

| Rule | Fires when |
|---|---|
| HUB001 | A page under `wiki/{topics,entities,concepts,analyses}/` has no `provenance:` stamp. `index.md`, `log.md`, `SCHEMA.md`, `_index.md`, `wiki/code/**` and `wiki/.seals/**` are exempt. |
| HUB002 | A stamp entry is malformed (grammar below), or a page is unreadable or not valid UTF-8. |
| HUB003 | Any file exists under `wiki/checkpoints/`. |
| HUB004 | Two pages share a normalized slug or `title`. Stop words come from `.loam-hub.json` (`{"stop_words": [...]}`; an invalid file is itself an error); reviewed pairs go in `.loam-hub-dedup-allow` (one normalized slug or wiki-relative page path per line). |
| HUB005 | (a) a non-superseded seal record whose page is gone; (b) a capture referenced only by records whose page is gone (shared captures are counted by reference), or any file under `evidence/sha256` that no record references (an erasure leftover that still holds the sealed text); (c) a live record citing an (a) record (warning). A record or store that cannot be read is also reported here, fail closed. |
| HUB006 | A seal or update record, or a capture, still carries text its page no longer holds: the sealed text or the locator prefix/suffix is missing from the page, superseded chain members included. A record whose page is gone and that HUB005(a) did not report (retracted or superseded) is reported here, so retracting never hides a deleted page's text. |
| HUB007 | Bidirectional controls, zero-width space or non-joiner, an HTML comment that is not a valid loam marker or the exact memory-map pair (outside code), `data:<mime>;base64,` URIs, base64 runs of 128+ characters, or any symlink under the wiki. U+200D and U+200E/U+200F are not flagged. |
| HUB008 | A wiki page is missing from `index.md` (hidden directories such as `.obsidian` are skipped). |
| HUB009 | A wiki page carries a home-directory path: `/home/<user>`, `/Users/<user>`, `C:\Users\<user>` (any mix of `/`, `\` or JSON-doubled `\\`) or `~/<dir>`, in prose, front matter, code blocks or comments, on every hub tier; `wiki/code/` is not exempt, `wiki/checkpoints/` and `wiki/.seals/` are not scanned. Exempt: placeholders (`<user>`, `$USER`, `%USERNAME%`, `{user}`), the words `user`, `username` and `example`, shared system folders (`Shared`, `Public`, `Default`, `Default User`, `All Users`), CI and service account homes (`runner`, `runneradmin`, `node`, `ubuntu`, `vscode`, `codespace`, `gitpod`, `ec2-user`, `linuxbrew`), `~/.<dir>` and `~/Library`, and URLs other than `file://`. The finding names the line and kind only, never the path. Fix it by writing `<user>` or `<path>`. |

`<native-runtime-command> hub scan-paths <file>...` runs the HUB009 check over any text file (the promote scan uses it for PR text, branch names and commit messages). It prints `HUB009 <file>:<line> <kind>` per hit, never the path, and exits 0 clean, 1 finding, 2 usage or unreadable file. Only exit 2 prints `Usage:`; a runtime older than 1.4.0 answers `Usage:` with exit 1, so treat `Usage:` as a refused command (`npx @scchearn/loam setup`), not a finding.

Stamp grammar: front matter `provenance:` is a list of flat entries with exactly `origin`, `revision`, `actor`, `promoted_at`, `trust_tier_at_promotion`; one entry is appended per promotion or amend. A trailing ` # comment` is allowed; quotes must pair.

- `origin`: `<host>[:port]/<group>[/<subgroup>...]/<repo>` (org-tier), `<tier>:<12 hex>` for `engagement`, `restricted` or `client-shared`, `legacy` (adopted pages), or `hub` (written in the hub). `..` segments are rejected.
- `revision`: 40 or 64 lowercase hex, or `uncommitted:<sha256>`.
- `actor`: forge login or instance id, never an email.
- `promoted_at`: `YYYY-MM-DD HH:MM ±HH:MM`; `±HHMM` is accepted and normalized.
- `trust_tier_at_promotion`: `asserted`, `verified` or `derived`.

### HUB005/HUB006 versus SEL002/SEL004

The families look at the same store from two sides. SEL002, SEL004 and SEL007 are warnings in the `seals` domain and ask "is this seal still sound for the page it is on?" HUB005 and HUB006 are gate errors in the `hub` domain and ask "does the store still carry something the page no longer does?" Seal records copy the sealed text and captures can be shared, so a store that outlives its page keeps content the page dropped.

Which fires first depends on the domain you run: under `--only seals` a deleted page shows as SEL002 and an edited-out span as SEL004; under `--only hub` the same states show as HUB005(a) and HUB006. A clean `seals` run does not imply a clean hub.

Which to fix depends on where you are:

- **In a hub**, the fix for HUB005 and HUB006 is to remove the record file and any capture that only it kept going forward (erasure). Re-sealing, retracting or superseding does not clear them: a retracted or superseded record still carries its text, and HUB006 covers superseded chain members. Clear HUB005(c) by removing the citing record or re-pointing it; it is a warning but still exits 2.
- **In a local wiki** (not a hub), use the seal workflow: SEL004 is cleared by a re-seal that supersedes the old record; SEL002 by re-homing the span or retracting the record. Never edit or delete a record by hand there.
