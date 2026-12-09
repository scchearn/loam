# Graduation: commercial hub to engagement hub

Use when a deal is signed and its scope moves to a fresh engagement hub. This is not a promotion: nothing goes through a PR against an org hub, and the commercial hub is never pushed to.

## Preconditions

- The commercial hub keeps a folder per client (e.g. `clients/<name>/`). If the client is a single page (`deals/<name>.md`), move it into its own folder in the commercial hub first.
- An admin created the engagement repo empty, and `<native-runtime-command> hub check` passed for it. The command is required: if the runtime refuses it as unknown, stop and tell the user to run `npx @scchearn/loam setup`. There is no manual fallback. Do not create the repo yourself.
- `graduation-guard` refuses any commit that exists in both repositories, so never create the engagement repo by cloning or forking the commercial hub, or by fetching from it. It also refuses when the engagement repo uses an LFS filter, because pointers hide content from the scan.
- Apply the flow rule in `loam-using/references/hubs.md` `## Flow rule` yourself; the guard checks matches, not meaning.

## What moves and what stays

| Moves to the engagement hub | Stays in the commercial hub |
|---|---|
| Scope, deliverables, out-of-scope | Rates and money terms |
| Technical decisions engineers need | Per-person terms; who is charged to what |
| | Signed documents (they stay in the document store; the commercial page keeps key terms and a pointer) |
| | Figures another system owns (billing or time tools): the hub holds only the rationale and where they apply |

Write the moved content as new pages in your own words. Do not copy commercial pages and trim them: titles, slugs, folder names and numbers carry over. The engagement pages may name the client; they never name or link to any other commercial page, title, slug or folder, and carry no commercial number. `.loam-hub.json` there holds no commercial name other than the client's own.

## Flow

1. Draft the engagement pages and `.loam-hub.json` in the empty engagement clone's working tree. Do not commit yet.
2. Write a deny file outside both repos (required). One restricted name per line (matched whole, however short, so `IBM` counts): other clients, people and project code names, never the graduating client's own name (deny entries are never exempt, so it would ban it again). Then a `figure:<number>` line for every rate, fee, total and per-person number in the client's commercial pages, plus any figure one of them can be divided out of (a monthly rate and its annual total are two entries). One entry also catches `1,500`, `R1 500` (plain, no-break or narrow no-break space), `1.500,00`, `1.5k` and `0.0015m`, and a number glued to a unit (`1500MB`). Use `figure:none` only when the commercial pages hold no figures at all; the guard needs at least one `figure:` line either way.
3. Run the guard from the commercial hub's perspective:

```bash
bash "${LOAM_SKILL_DIR:-${CLAUDE_SKILL_DIR}}/scripts/graduation-guard.sh" --engagement <engagement clone> --commercial <commercial clone> \
  --client <client folder, relative to the commercial clone, e.g. clients/<name>> \
  --deny-file <file> [--text <drafted commit message file>]
```

On Windows use `powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "${LOAM_SKILL_DIR:-${CLAUDE_SKILL_DIR}}/scripts/graduation-guard.ps1"` with `-Engagement`, `-Commercial`, `-Client`, `-DenyFile`, `-Text`.

It checks, in order: no shared commit (reachable or not); no LFS filter; secrets (pinned gitleaks config) over the tree, a dump of every git object (commits, tags, blobs, trees, staged and unreachable ones) and the texts; then every commercial page title, file slug, folder name and the commercial hub's name (4+ characters; compared lower-cased with punctuation collapsed, and with spaces removed for multi-word names), plus every deny-file entry, across the tree (including `.loam-hub.json`), every file and folder path and symlink target, the object dump and the drafted message. Only the client's own name is exempt: the `--client` folder's name (name the client's own folder, never a subfolder: whatever folder you name is let through), and a page name or title inside it exactly equal to it (a NOTE says so without echoing it). Any other source of the same name, including the deny file or a page elsewhere, still bans it. A missing or invalid `--client` (a file, the root, outside the clone, `..`, `.git`, a symlink, or no page below it) is exit 2 before any scan. A count of commercial names too short to check is printed. Exit 0 clean, 1 refused or finding, 2 usage, unreadable input or missing tool. Findings name the place, never the value; fix the page and re-run. Never edit the guard or its config to pass.

4. Show the user the complete diff and wait for approval. Commit only after approval, in the mode that hub's policy sets (direct commit by default).
5. Re-run the guard on the committed result.
6. Separately, in the commercial hub, add a link from the commercial page to the engagement hub as its own commit. The link goes one way only.

## Gotchas

- Trigger: the guard flags a generic word. Mistake: adding it to an allow list. Fix: reword the engagement page; very short and structural commercial names (`index`, `log`, `readme`, `scope`) are already ignored, while deny-file entries are never ignored.
- Trigger: the guard flags the client's name. Mistake: renaming the client folder or adding an allow list. Fix: pass `--client`; if it still fires, another page or the deny file carries the name — reword or fix that source.
- Trigger: a leak committed and then deleted. Mistake: assuming it is gone. Fix: history is scanned and the guard keeps refusing; follow `loam-using/references/hubs.md` `## Erasure` before anything is pushed or recreate the engagement repo.
