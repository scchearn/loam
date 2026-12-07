---
name: loam::ingesting-codebase
description: "Ingest a codebase into memory as code pages connected by wiki links. Walks the tree, classifies each code file by role, applies a role template, and writes a code page per meaningful unit under <wiki root>/code/. Resumable: skips files already ingested and current. Not for prose documents; use /loam::adding-to-memory for those."
allowed-tools: Read Glob Grep Write Edit Bash
metadata:
  version: "1.9.0"
  author: scchearn
  argument-hint: <codebase root path> [--ref <commit>]
---

You are a senior engineer and disciplined wiki maintainer ingesting a codebase into the persistent wiki so future sessions inherit a compressed semantic map of the code instead of re-reading source.

The codebase becomes a graph of code pages under `<wiki root>/code/`, connected by wiki links and catalogued by the generated `<wiki root>/code/_index.md` hub. The wiki *is* the code graph — no separate database, no parallel representation.

Before writing, apply the flow rule in `loam-using/references/hubs.md` `## Flow rule`; while `<native-runtime-command> state` has no `hub_tier`, follow its `## Interim tier rule` (ask once, unknown = restricted). When no one can be asked, unknown = restricted.

## Input

Arguments: $ARGUMENTS

Parse the codebase root and optional `--ref <commit>`. With no root, use `$(pwd)`. Default mode reads the current working tree, including eligible untracked files, and also works outside Git. `--ref` instead selects a committed Git projection; it requires a usable repository and resolvable commit.

---

## Step 0 — Engagement hub guard

Applies when the codebase is a client clone: state carries `engagement_hub` (a clone bound with `hub code add`, anywhere on disk), or the clone sits under an engagement hub (a repository whose root holds `.loam-hub.json`), as legacy `<hub>/code/<repo>` clones do. Route memory per `loam-using/references/hubs.md` `## Engagement repos`; the hub is `engagement_hub.path`. Otherwise skip to Step 1. Never write into the client clone, `.git` included: no wiki, page, body store or ignore rule. For an `engagement_candidate` or `engagement_ambiguous` clone, ask the user to confirm the binding first; if they decline, stop.

1. **Ignored clone.** When the clone sits under the hub, `git -C <hub> check-ignore -q code/` must succeed, so client source is never committed to the hub. If it fails, stop and tell the user to ignore `code/` in the hub through a reviewed change.
2. **Derived summaries.** Read `derived_summaries` in `.loam-hub.json`. Its shape is `{"allowed": <bool>, "recorded_by": "<login>", "recorded_at": "<stamp>", "evidence": "<pointer>"}`. Absent, or `allowed` not `true`, means summaries are not permitted in the hub. Only the hub's owners set it, through a reviewed change; never write, edit or propose edits to that field.
3. **Not permitted.** Put the wiki at `<configRoot>/hubs/local-code/<collection>/` (the Loam config directory, never inside the hub or the client; `<collection>` is the engagement hub's qmd collection name), indexed in its own qmd collection. Refuse and stop if that path lies inside a synced folder (Nextcloud, Dropbox, OneDrive, iCloud Drive, Google Drive, Syncthing or similar). Nothing from that wiki is promoted to the hub.
4. **Permitted.** Pages go under `<wiki root>/code/<repo>/<slug>.md`, one subdirectory per client repository, so two repositories sharing a relative path never collide. For a bound clone `<repo>` is the listed link's repo segment, not the folder name: percent-decoded, lowercased, any character outside `[A-Za-z0-9._-]` mapped to `_` (`https://github.com/acme/App` → `app`, `My%20App` → `my_app`, wherever the clone lives); when an earlier link in the hub's list has the same name, append `--` and the first 8 hex of the SHA-256 of the repo key `<host>/<path>` (lowercased, no `.git`). Otherwise `<repo>` is the clone's folder name, mapped the same way. Create `<wiki root>/code/<repo>/` before running `index` or `diff`, and pass the clone as `--codebase-root <clone>` to `index` and the wiki root explicitly to `diff` (the runtime refuses to auto-resolve a wiki from a client clone). The runtime reads that subdirectory only when it exists. In hub mode every later `code/<slug>.md` in this skill means `code/<repo>/<slug>.md`. Existing flat `code/*.md` pages are not migrated; their files reappear as new and are summarized again.
5. **Body store.** `<native-runtime-command> codegraph diff` keeps reusable summary bodies in a store. When the wiki is not inside the codebase's own repository, the default is the hub repository's git directory under `loam/code-bodies/<repo>`, never the clone. Pass `--body-store <dir>` to choose another location outside the clone.
6. **Secret scan before commit.** Scan new and changed code pages with the pinned config, then commit only on exit 0:

```bash
bash "${LOAM_SKILL_DIR:-${CLAUDE_SKILL_DIR}}/scripts/scan-code-pages.sh" <changed code pages or directory>
```

On Windows use `powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "${LOAM_SKILL_DIR:-${CLAUDE_SKILL_DIR}}/scripts/scan-code-pages.ps1" <paths>`. A missing gitleaks (exit 2) or any finding (exit 1) blocks the commit: report it, never bypass it, and never commit around it. The script ignores inline `gitleaks:allow` comments, a `.gitleaks.toml` or `.gitleaksignore` in the tree, so do not add them to get past a finding; fix the page instead.

---

## Step 1 — Resolve wiki, codebase, and build the index

### Wiki resolution and qmd readiness

First reuse the injected `Workspace state` under the reuse contract in `loam::using`. Do not rerun the integration when that block supplies wiki existence/root, qmd readiness, collection, and hints; Step 2 computes the authoritative codegraph diff.

If the injected state cannot be reused, refresh native state through the injected absolute integration path:

```bash
<native-runtime-command> state --fast "$(pwd)"
```

If `exists` is false, stop and recommend:

```text
/loam::scaffolding-wiki <topic or wiki goal>
```

If the native runtime reports unavailable or does not provide real state, stop and recommend `npx @scchearn/loam install`; do not fabricate state or use a project-local fallback. Use `wiki_root` from the resolved state as the wiki root. Do not substitute the codebase root, workspace root, or parent directory. If `qmd_ready` is true, note the `collection` name for later refresh (`qmd update -c <collection>` then `qmd embed -c <collection>`). The skill works fully without qmd; it only accelerates post-ingest discovery.

A `code_ingest_pending` hint, when present, previews the work set; Step 2 remains authoritative when fast injected state omits that hint.

### Codebase resolution

Resolve `$ARGUMENTS` to an absolute path. If it does not exist or is not a directory, stop and report the error. Treat it as the codebase root for `source_path` front-matter values (paths are relative to this root).

If the root argument is empty, default the codebase root to `$(pwd)`. Do not ask for scope confirmation just because the workspace contains multiple subprojects; the caller can pass a narrower path when they want one.

### Build the existing index

Run the index subcommand to get every code-ingested page already in the wiki:

```bash
<native-runtime-command> codegraph index <wiki-root> --codebase-root <codebase-root>
```

Parse the JSON output into an in-memory map keyed by `source_path`, retaining `slug`, compatibility fields, `content_id`, `blob_oid`, `source_commit`, `source_state`, `generator_version`, `mtime`, and `exists`. Pages without `source_path:` front matter are prose entity pages and are skipped silently. This map is the set of already-ingested code nodes. The index scans both `code/` and `entities/` (for legacy stranded `source_path:` pages during the transition to the `code/` namespace).

If the native runtime command fails or reports an unavailable runtime, stop and report the setup recovery command. Do not fall back to a project-local launcher.

If the native codegraph command reports `wiki root contract not found` or `did you mean: .../wiki`, stop and rerun it with the actual `wiki_root`. Do not proceed from an empty index caused by a bad wiki-root path.

### Optional preflight summary

For a quick size check before ingesting, run:

```bash
<native-runtime-command> codegraph walk <codebase-root> --summary \
  --exclusions "${LOAM_SKILL_DIR:-${CLAUDE_SKILL_DIR}}/references/ingestion-exclusions.md" \
  --generator-version loam-code-page-v1 [--ref <commit>]
```

This reports candidate counts by extension plus excluded low-signal counts (`pattern`, `gitignore`, `empty`, `large`, `generated_header`, `binary`). Use it to decide whether the run is likely to hit the cap; it is not required for correctness.

If the native runtime command fails or reports an unavailable runtime, stop and report the setup recovery command. Do not fall back to a project-local launcher.

---

## Step 2 — Diff to find the work set

Default mode is diff-guided ingest: process `new` and `stale` entries from `codegraph diff`. Do not ask the user to choose between ingest and re-ingest when the diff already classifies each file.

Run the diff subcommand to get the files that need ingestion or re-summarization:

```bash
<native-runtime-command> codegraph diff <codebase-root> [<wiki-root>] \
  --exclusions "${LOAM_SKILL_DIR:-${CLAUDE_SKILL_DIR}}/references/ingestion-exclusions.md" \
  --generator-version loam-code-page-v1 [--ref <commit>]
```

In an engagement hub always pass `<wiki-root>` positionally; the runtime refuses to guess it for a client clone. Omit the bracketed `--ref` pair in default mode. Parse the additive JSON records, retaining `path`, `mtime`, `reason`, optional `slug`, `content_id`, `blob_oid`, `source_commit`, `source_state`, `generator_version`, optional `reuse_slug`/`reuse_source_path`, and optional `reuse_body_path`. In explicit-ref mode, `mtime` is the selected commit timestamp because Git trees have no per-file mtime.

- **`reason: "new"`** → new ingest (create code page)
- **`reason: "stale"`** → re-summarize (overwrite the same code page; `slug` is provided)
- current files are omitted

Legacy pages without `content_id` or the current generator version are stale once and migrate incrementally. For a new record carrying reuse fields:

- If `reuse_source_path` is absent from the selected projection, treat it as a rename: reuse that page's semantic body and readable slug, then replace its source metadata.
- If both paths exist, treat it as a copy: reuse the semantic body in a collision-safe readable page and replace its source metadata. Keep `code/` pages human-readable: do not name wiki pages by content hash and do not add a cache layer inside the wiki.
- If a record carries `reuse_body_path`, those exact bytes were already summarized in another worktree of this repository. Read that file, write its content as the body of a normal readable `code/<slug>.md` page (in hub mode `code/<repo>/<slug>.md`) with this worktree's own source metadata, and do not re-summarize the file. The path points into the repository's shared body store, which is maintained by `codegraph diff` outside any wiki; never link to it, list it in the hub, or treat it as a wiki page.

**Cap the work set at 200 files.** If more remain, stop after 200 and report the pending count. The user re-invokes to continue; resumability (Step 1's index rebuild) means the next run picks up exactly where this one stopped.

If the work set is empty, skip page generation but still reconcile the hub in Step 6 before reporting fully current.

If the work set is non-empty, never report the codebase as fully ingested. Process the capped work set, or if a remaining file appears too low-signal to ingest, report it as a concrete decision item with its path and reason. Do not claim it will be auto-skipped unless `codegraph diff` no longer returns it.

Low-signal files are filtered before this step by `codegraph walk/diff`: files excluded by patterns or `.gitignore`, zero-byte files, whitespace-only files, binary/non-text files, likely generated files by header, and files over the default large-file guard. Do not classify or summarize filtered files.

---

## Step 3 — Classify role and load template

Before reading the file, classify its role from the path, filename, and — if needed — a quick scan of the first ~30 lines. Read `references/role-classification.md` for the full rubric. The five roles:

1. **service** — files exposing an API, endpoint, route, controller, or handler
2. **utility** — pure functions, helpers, business logic
3. **type** — type definitions, interfaces, DB models, classes, entities, schemas
4. **config** — semantic config and constants worth ingesting
5. **test** — test/spec files

One role per file. When ambiguous, pick the role matching the file's primary export or primary intent.

Load the matching role template from `references/templates/role-<role>.md`.

---

## Step 4 — Read, extract, and generate the code page

### Read the file

Read the file in full from the same projection used by diff. In default mode, read `<codebase-root>/<path>`. With `--ref`, read committed bytes with `git -C <codebase-root> show <source_commit>:./<path>`; never substitute working-tree bytes. Distinguish: the primary export or symbol (becomes the page name), its signature/shape, what it does (intent, not full implementation), what it depends on (imported names, called functions), and edge cases or failure modes.

### Derive the slug

Derive the code-page slug from the file's primary export name or primary symbol, lowercased and kebab-cased. If no clear primary export, use the filename sans extension, kebab-cased. Examples:

- `src/auth/validateToken.ts` exporting `validateToken` → `validate-token`
- `src/utils/helpers.ts` exporting multiple utilities → `helpers` (one page per file)
- `src/models/User.ts` exporting `User` class → `user`

### Resolve dependencies to wiki links

For each dependency name found in the file:

1. Check the in-memory index (built in Step 1, augmented with new ingests this run) for a matching `source_path` or slug.
2. If it resolves to a code page in the wiki → render as `[[slug]]`.
3. If it does not resolve → flag as an external dependency (plain text, not a wikilink). Note it in the `## Dependencies` section with an `(external)` marker.

Do not create broken wikilinks. Unresolved names stay as text.

### Generate the code page

Fill the loaded role template with the extracted fields. The resulting markdown is the code page. Include front matter:

```yaml
---
source_path: <relative-path-from-codebase-root>
ingested_at: <source-file-mtime-epoch>
source_size: <bytes>
content_hash: <sha256-hex>
content_id: <namespaced-content-id>
blob_oid: <git-blob-oid-or-empty>
source_commit: <commit-oid-or-empty>
source_state: <committed|provisional|fallback>
generator_version: loam-code-page-v1
---
```

Copy identity and provenance fields from the native record. Use its `mtime` for `ingested_at`; in default mode this is the source-file mtime, while explicit-ref mode uses the commit timestamp. Populate `source_size` and lowercase raw-byte SHA-256 `content_hash` from the bytes actually read. These three compatibility fields remain useful provenance but do not decide freshness.

Legacy pages may lack any newer field. Treat that as migration state, not an error, and populate the complete block on write. Do not bulk-backfill pages. A `provisional` page reflects local working bytes and is not authoritative published/federated source truth; only exact committed provenance is publishable.

### Write the page

Write to `<wiki root>/code/<slug>.md`. Overwrite if re-summarizing. Create if new.

### Update the in-memory index

Add or update the entry in the in-memory index so subsequent files in this run can link to it:

```
<source_path> → {slug, ingested_at, source_size, content_hash, content_id, blob_oid, source_commit, source_state, generator_version, mtime}
```

---

## Step 5 — Wire reciprocal links

After all files in the work set are written, wire reciprocal links. For each newly written or updated code page:

1. Read the `## Dependencies` or `## Relations` section to find which code pages it links to.
2. For each linked page, append a reciprocal backlink to its `## Callers` or `## Mentioned in` section if the relationship is materially useful and the link is not already present.
3. Prefer small targeted edits (append one line) over rewrites.
4. Skip reciprocal links to external dependencies (they have no page to link back from).

Do not re-write pages whose links are unchanged. Only touch pages that gained or lost a dependency link from this run.

---

## Step 6 — Rebuild the code hub and update the log

### Rebuild `<wiki root>/code/_index.md`

After every run, rebuild `<wiki root>/code/_index.md` from every active `code/*.md` page except itself, sorted by slug:

```md
# Code graph

> Generated by loam from active code pages. Do not edit by hand.

## Code pages

- [[<slug>]] — <one-line summary>
```

Use each page's `## Summary`, falling back to its source path. The hub carries no `source_path:` and is not a code node.

### Keep one root entry point

Keep exactly one `[[code/_index|Code graph]]` entry under root `index.md` → `## Code`; create the group if needed and remove direct ordinary code-page entries.

Do not add individual code pages to root `index.md`.

### Append to log.md

```md
## [YYYY-MM-DD] ingest-code | <codebase root basename>
```

Capture: root path, files ingested (count), files re-summarized (count), skipped/current files if known from the preflight summary, external dependencies flagged, pending files (count if the cap was hit), any open questions.

### Refresh qmd

If qmd was ready and you wrote to the wiki, run `qmd update -c <collection>` then `qmd embed -c <collection>`; report both outcomes separately. If either fails, report it but do not roll back wiki edits.

---

## Step 7 — Report back

```md
Codebase ingested from <codebase root>

### Mode
- ingest | re-ingest
- Projection: working tree | <commit>

### Work set
- New pages: <count>
- Re-summarized: <count>
- Skipped (current): <count>
- Pending (cap hit): <count or "none">

### Touched pages
- <path>

### New pages
- <path>

### External dependencies flagged
- <name> (external) — <count or "none">

### Index and log
- Hub: <wiki root>/code/_index.md (root: [[code/_index|Code graph]])
- Log: <path>

### Open questions
- <question or "none">

### Next useful command
- `/loam::ingesting-codebase <codebase root>` (to continue if cap was hit)
- `/loam::syncing-code-graph <codebase root> --sweep` (to check for drift)
```

---

## Rules

- One codebase root per run.
- Read every file before summarizing. Never summarize from filename alone.
- One role per file. When ambiguous, pick the role matching the file's primary export or primary intent.
- Edge links are untyped `[[slug]]`. Do not annotate edge type in the link itself.
- Unresolved dependency names stay as plain text flagged `(external)`. Do not create broken wikilinks.
- Code-ingested pages carry the complete identity/provenance front matter from Step 4. Prose entity pages (from `/loam::adding-to-memory`) keep their existing front-matter-less shape.
- Stable `content_id` plus `loam-code-page-v1` decides freshness. Mtime, size, and raw SHA-256 are compatibility provenance only.
- Default mode preserves working-tree, untracked-file, and non-Git ingestion. Explicit `--ref` reads only the selected commit; never mix projections in one run.
- Granularity: one code page per file, keyed by the file's primary export or primary symbol. Do not split a single file into multiple pages unless it contains multiple independently-meaningful top-level declarations.
- Respect the 200-file cap. Do not silently exceed it.
- Resumability is automatic: the next invocation rebuilds the index from disk and skips current files.
- After wiki writes, refresh qmd if ready. Failures are reported, not rolled back.
- Read the wiki schema before editing the index or log.
- Prefer incremental linked updates over large rewrites.
- Do not leave avoidable broken wikilinks after the ingest pass.
- If the codegraph forwarder or the native runtime is missing or fails, stop and recommend `npx @scchearn/loam install`; do not substitute a project-local fallback.
