// Hub detection shared by every background writer (harvest, memory-commit, opt-in ingest).
// A hub is a shared, reviewed repository: automation must never commit into it.
import { stat } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';

export const HUB_MARKER = '.loam-hub.json';
export const HUB_SKIP_REASON = 'hub_workspace';

async function exists(path) {
  try { await stat(path); return true; } catch { return false; }
}

// Nearest ancestor holding `.git` (directory, or file for worktrees), else null.
async function gitRoot(start) {
  let dir = resolve(start);
  for (;;) {
    if (await exists(join(dir, '.git'))) return dir;
    const parent = dirname(dir);
    if (parent === dir) return null;
    dir = parent;
  }
}

// A workspace is a hub when `.loam-hub.json` exists at its git repo root.
// TODO(hub): also treat the workspace as a hub when the `hub.org` slot matches or a
// sync-registry entry matches; those checks are not implemented yet and belong here only.
export async function isHubWorkspace(root) {
  try {
    const top = await gitRoot(root);
    return top !== null && await exists(join(top, HUB_MARKER));
  } catch { return false; }
}
