import assert from 'node:assert/strict';
import { readdir, readFile } from 'node:fs/promises';
import { basename, dirname, join, relative } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const skillsRoot = join(root, 'skills');

const READING = /loam-using\/references\/hubs\.md` `## Reading hub pages`/u;
const WRITING = /loam-using\/references\/hubs\.md` `## Flow rule`/u;
const INTERIM = /`## Interim tier rule`/u;

// Skills that read pages (quote hub bodies as data). promoting-to-hub writes into a hub as well.
const READS = new Set([
  'loam-promoting-to-hub', 'loam-querying-memory', 'loam-adding-to-memory', 'loam-amending-memory',
  'loam-resuming', 'loam-reviewing-memory', 'loam-linting-memory', 'loam-normalizing-memory',
  'loam-planning', 'loam-writing-spec', 'loam-starting', 'loam-learning-from-session', 'loam-sealing-memory',
]);
// Skills that write pages (apply the flow rule).
const WRITES = new Set([
  'loam-adding-to-memory', 'loam-learning-from-session', 'loam-amending-memory', 'loam-sealing-memory',
  'loam-checkpointing', 'loam-writing-spec', 'loam-planning', 'loam-setting-goals', 'loam-amending-plan',
  'loam-normalizing-memory', 'loam-linting-memory', 'loam-ingesting-codebase', 'loam-syncing-code-graph',
  'loam-auditing-guidance', 'loam-promoting-to-hub',
]);
// Skills that need neither pointer, each with a reason.
const ALLOWLIST = new Map([
  ['loam-using', 'router; carries its own Hubs section that points at hubs.md'],
  ['loam-scaffolding-wiki', 'writes structure only, never moves page content'],
  ['loam-initializing-vault', 'one-time vault bootstrap; no page content moves'],
  ['loam-configuring-agents', 'orchestrates agent debate; reads and writes no memory pages'],
]);

async function walk(dir) {
  const out = [];
  for (const e of await readdir(dir, { withFileTypes: true })) {
    const p = join(dir, e.name);
    if (e.isDirectory()) out.push(...await walk(p));
    else if (e.name === 'SKILL.md') out.push(p);
  }
  return out;
}

const skills = (await walk(skillsRoot)).map((p) => ({ path: p, name: basename(dirname(p)) }));

test('every skill is covered by a pointer set or the allowlist', () => {
  for (const { name } of skills) {
    assert.ok(READS.has(name) || WRITES.has(name) || ALLOWLIST.has(name), `${name} needs a hub pointer or an allowlist entry`);
  }
  for (const name of ALLOWLIST.keys()) {
    assert.ok(skills.some((s) => s.name === name), `stale allowlist entry ${name}`);
    assert.ok(!READS.has(name) && !WRITES.has(name), `${name} is both allowlisted and required`);
  }
});

test('skills carry the pointers they require', async () => {
  for (const { path, name } of skills) {
    const text = await readFile(path, 'utf8');
    if (READS.has(name)) assert.match(text, READING, `${name} lacks the reading pointer`);
    if (WRITES.has(name)) {
      assert.match(text, WRITING, `${name} lacks the writing pointer`);
      assert.match(text, INTERIM, `${name} lacks the interim tier rule pointer`);
      const line = text.split('\n').find((l) => WRITING.test(l)) || '';
      assert.match(line, INTERIM, `${name}: interim tier pointer must sit on the hubs.md pointer line`);
    }
    assert.doesNotMatch(text, /\b(plans|specs|goals)\/loam-hub/u, `${name} references private paths`);
  }
});

test('specific rules are stated where required', async () => {
  const get = async (n) => readFile(skills.find((s) => s.name === n).path, 'utf8');
  assert.match(await get('loam-sealing-memory'), /never seal a restricted value outside the restricted hub/iu);
  assert.match(await get('loam-amending-memory'), /hubs\.md` `## Erasure`/u);
  assert.match(await get('loam-linting-memory'), /applies to `--fix` writes/u);
  assert.match(await get('loam-ingesting-codebase'), /When no one can be asked, unknown = restricted/u);
  const audit = await get('loam-auditing-guidance');
  assert.match(audit, /`## Harness-loaded files`/u);
  assert.match(audit, /titles leak by name/u);
  assert.match(await get('loam-querying-memory'), /`## Retrieval scoping`/u);
});

test('discovery reference carries the reading pointer', async () => {
  const text = await readFile(join(skillsRoot, 'loam-using', 'references', 'discovery.md'), 'utf8');
  assert.match(text, READING);
  assert.match(text, /`## Retrieval scoping`/u);
});

test('background ingest prompt, claude agent and codex profile carry one identical flow line', async () => {
  const { PROMPT } = await import('../integration/ingest.mjs');
  const LINE = 'Apply the hub flow rule in `loam-using/references/hubs.md` `## Flow rule` to everything you write. When no one can be asked, treat an unknown tier as restricted.';
  const agent = await readFile(join(root, 'plugins', 'loam-adapter', 'agents', 'ingestor.md'), 'utf8');
  const toml = await readFile(join(root, 'adapters', 'loam_ingestor.toml'), 'utf8');
  assert.match(toml, /hubs\.md/u);
  for (const [label, text] of [['PROMPT', PROMPT], ['ingestor.md', agent], ['toml', toml]]) {
    assert.ok(text.includes(LINE), `${label} lacks the shared flow line`);
  }
});
