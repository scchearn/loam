// Hub detection shared by every background writer (harvest, memory-commit, opt-in ingest).
// A hub is a shared, reviewed repository: automation must never commit into it.
// A client code clone bound to (or proposed for) an engagement hub is skipped the same way:
// its memory lives in the hub, and loam artifacts never land in a client repo. A bound repo
// with its own loam is not skipped: it keeps its own memory and only links the hub.
// An adopted hub checkout (the user's own working copy bound by `hub checkout add`) is a hub too.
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

// Component list for comparison: a Windows verbatim prefix (`\\?\`, `\\?\UNC\`) folded
// away, separators unified, empty components dropped, case-folded where the platform's
// file system usually is.
function pathParts(path, platform) {
  let text = String(path);
  if (/^[\\/]{2}\?[\\/]UNC[\\/]/i.test(text)) text = `//${text.slice(8)}`;
  else if (/^[\\/]{2}\?[\\/]/.test(text)) text = text.slice(4);
  const parts = text.split(/[\\/]+/).filter(Boolean);
  return CASE_FOLDED.has(platform) ? parts.map((part) => part.toLowerCase()) : parts;
}

// `path` equals or sits below `root`, component-wise.
function within(path, root) {
  return root.length > 0 && path.length >= root.length && root.every((part, i) => part === path[i]);
}

// True when `top` is (or sits inside) a clone the clone map does not mark `released`:
// bound, candidate, or any state this reader does not know. A nested repo inside a
// client clone is still inside the client's working tree, so it is skipped too.
// A missing map (or no config root) means no clones. A map that cannot be read or
// parsed, carries an unknown schema, or holds a malformed record fails closed: every
// workspace counts as a clone and is skipped.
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
  const want = [pathParts(top, platform), pathParts(real, platform)];
  return map.records.some((record) => {
    if (!record || typeof record !== 'object' || typeof record.state !== 'string' || typeof record.path !== 'string' || !record.path) return true;
    if (record.state === 'released') return false;
    const root = pathParts(record.path, platform);
    return want.some((parts) => within(parts, root));
  });
}

// `<configRoot>/hubs/hub-checkouts.json`, written only by the native runtime under the sync lock.
export function checkoutMapPath(env = process.env) {
  const root = configRoot({ env });
  return root ? join(root, 'hubs', 'hub-checkouts.json') : null;
}

const CHECKOUT_STATES = new Set(['candidate', 'adopted']);

// True when `top` is (or sits inside) a user checkout `hub checkout add` adopted as a
// hub's checkout. A candidate is not bound yet. A missing map (or no config root) means
// none adopted. A map that cannot be read or parsed, carries an unknown schema, or holds
// a malformed record or unknown state fails closed: every workspace counts as adopted.
export async function isAdoptedCheckout(top, { env = process.env, platform = process.platform } = {}) {
  const path = checkoutMapPath(env);
  if (!path) return false;
  let map;
  try {
    map = JSON.parse(await readFile(path, 'utf8'));
  } catch (error) {
    return error?.code !== 'ENOENT';
  }
  if (!map || typeof map !== 'object' || Array.isArray(map) || map.schema !== '1') return true;
  if (map.records === undefined) return false;
  if (!Array.isArray(map.records)) return true;
  let real = top;
  try { real = await realpath(top); } catch {}
  const want = [pathParts(top, platform), pathParts(real, platform)];
  return map.records.some((record) => {
    if (!record || typeof record !== 'object' || !CHECKOUT_STATES.has(record.state) || typeof record.path !== 'string' || !record.path) return true;
    if (record.state !== 'adopted') return false;
    const root = pathParts(record.path, platform);
    return want.some((parts) => within(parts, root));
  });
}

// A repo has its own loam when its wiki root (`wiki/`, else the root) holds SCHEMA.md,
// index.md or log.md: the runtime's `resolve_wiki_root` rule.
export async function hasOwnWiki(top) {
  for (const dir of [join(top, 'wiki'), top]) {
    for (const name of ['SCHEMA.md', 'index.md', 'log.md']) {
      if (await exists(join(dir, name))) return true;
    }
  }
  return false;
}

// A workspace is a hub when `.loam-hub.json` exists at its git repo root, when that root
// is a bound or candidate engagement clone without its own loam in the clone map, or when
// it is an adopted hub checkout in the checkout map.
export async function isHubWorkspace(root, { env = process.env, platform = process.platform } = {}) {
  let top;
  try {
    top = await gitRoot(root);
    if (top === null) return false;
    if (await exists(join(top, HUB_MARKER))) return true;
  } catch { return false; }
  if (await isAdoptedCheckout(top, { env, platform })) return true;
  return await isEngagementClone(top, { env, platform }) && !(await hasOwnWiki(top));
}
