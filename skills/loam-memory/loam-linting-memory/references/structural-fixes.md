# Structural fixes

Step-by-step procedures for the structural safe fixes in `loam::linting-memory` Step 2. Apply each only when its trigger holds.

When a legacy `<wiki root>/overview.md` exists:

1. extract durable orientation content (scope, corpus boundaries, major topic links, evidenced open questions)
2. fold or compress into a concise `## Overview` section near the top of `index.md`
3. treat `index.md` as authoritative when the two files differ
4. delete `overview.md` before finishing the pass

When `<wiki root>/.obsidian/` exists and `<wiki root>` is a subdirectory:

1. resolve `<parent directory root>` as the parent directory that contains `<wiki root>`
2. if `<parent directory root>/.obsidian/` does not exist, move only `<wiki root>/.obsidian/` to `<parent directory root>/.obsidian/`
3. if `<parent directory root>/.obsidian/` already exists, do not overwrite or merge it; report the nested `.obsidian/` as unresolved and explain that manual reconciliation is needed
4. if Obsidian's global vault registry is available at `$HOME/.config/obsidian/obsidian.json` or `$HOME/Library/Application Support/obsidian/obsidian.json`, update entries that point exactly at `<wiki root>` to point at `<parent directory root>` after a successful move
5. record the vault-placement fix in `<wiki root>/log.md` because the wiki path remains unchanged

When `<wiki root>/.wiki-metadata.json` has a stale `retrieval.collection_path`:

1. update `retrieval.collection_path` to the actual resolved absolute `<wiki root>`
2. preserve `retrieval.collection_name` when it validates against the actual `<wiki root>`
3. if a different qmd collection is already registered for the actual `<wiki root>`, update `retrieval.collection_name` to that collection
4. if the recorded or corrected qmd collection validates against the actual `<wiki root>`, keep or set `retrieval.status` to `"ready"` and update `retrieval.last_verified` to `YYYY-MM-DD`
5. if no qmd collection points at the actual `<wiki root>`, or validation cannot be completed, set `retrieval.status` to `"degraded"`, keep the corrected `retrieval.collection_path`, and report the qmd collection repair needed
6. record the metadata reconciliation in `<wiki root>/log.md`

When `<wiki root>/checkpoints/` contains legacy slugged checkpoint filenames:

1. identify files matching `checkpoint-YYYY-MM-DD-HHMM-<slug>.md`
2. rename to `checkpoint-YYYY-MM-DD-HHMM.md`, using the smallest suffix only when a collision exists
3. update checkpoint wikilinks that reference renamed notes, except inside `<!-- loam:seal ... -->` spans: leave those bytes untouched and report the stale link (see `loam-using/references/seals.md`)
4. apply the migration directly — it is mechanical and git-reversible, so it needs no approval; the `log.md` entry below is what makes it non-silent
5. record the checkpoint filename migration in `<wiki root>/log.md`

When `<wiki root>/entities/` contains stranded code pages (pages with `source_path:` front matter):

1. identify all `entities/*.md` files that have `source_path:` front matter (these are code-graph pages, not prose entity pages)
2. create `<wiki root>/code/` if it does not exist
3. for each stranded page, check if `<wiki root>/code/<slug>.md` already exists:
   - **No collision** → move `entities/<slug>.md` to `code/<slug>.md`
   - **Collision** → do NOT overwrite; report the collision as an unresolved finding and leave `entities/<slug>.md` in place for manual resolution
4. wikilinks stay `[[slug]]` — Obsidian resolves by filename, not path, so no link rewrites are needed
5. rebuild the generated code hub; remove affected direct root-index entries
6. append a migration entry to `<wiki root>/log.md`:
   ```md
   ## [YYYY-MM-DD] migrate | code entities → code/
   ```
   Capture: count of pages moved, count of collisions reported as unresolved.
7. refresh qmd if ready (the page paths changed)
