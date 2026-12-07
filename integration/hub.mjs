// Hub detection shared by every background writer (harvest, memory-commit, opt-in ingest).
// A hub is a shared, reviewed repository: automation must never commit into it.
// A client code clone bound to (or proposed for) an engagement hub is skipped the same way:
// its memory lives in the hub, and loam artifacts never land in a client repo.
import { readFile, realpath, stat } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { configRoot } from './config-store.mjs';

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

// `<configRoot>/hubs/code-clones.json`, written only by the native runtime under the sync lock.
export function cloneMapPath(env = process.env) {
  const root = configRoot({ env });
  return root ? join(root, 'hubs', 'code-clones.json') : null;
}

const CASE_FOLDED = new Set(['win32', 'darwin']);

// Component-wise comparison key: separators unified, empty components dropped,
// case-folded where the platform's file system usually is.
function pathKey(path, platform) {
  const parts = String(path).split(/[\\/]+/).filter(Boolean);
  const key = parts.join('/');
  return CASE_FOLDED.has(platform) ? key.toLowerCase() : key;
}

// True when `top` is a bound or candidate clone in the clone map. A missing map (or no
// config root) means no clones. A map that cannot be read or parsed, or carries an
// unknown schema, fails closed: every workspace counts as a clone and is skipped.
export async function isEngagementClone(top, { env = process.env, platform = process.platform } = {}) {
  const path = cloneMapPath(env);
  if (!path) return false;
  let map;
  try {
    map = JSON.parse(await readFile(path, 'utf8'));
  } catch (error) {
    return error?.code !== 'ENOENT';
  }
  if (!map || typeof map !== 'object' || map.schema !== '1' || !Array.isArray(map.records)) return true;
  let real = top;
  try { real = await realpath(top); } catch {}
  const want = new Set([pathKey(top, platform), pathKey(real, platform)]);
  return map.records.some((record) => record && typeof record === 'object'
    && (record.state === 'bound' || record.state === 'candidate')
    && typeof record.path === 'string'
    && want.has(pathKey(record.path, platform)));
}

// A workspace is a hub when `.loam-hub.json` exists at its git repo root, or when that
// root is a bound or candidate engagement clone in the clone map.
// TODO(hub): also treat the workspace as a hub when the `hub.org` slot matches or a
// sync-registry entry matches; those checks are not implemented yet and belong here only.
export async function isHubWorkspace(root, { env = process.env, platform = process.platform } = {}) {
  let top;
  try {
    top = await gitRoot(root);
    if (top === null) return false;
    if (await exists(join(top, HUB_MARKER))) return true;
  } catch { return false; }
  return isEngagementClone(top, { env, platform });
}
