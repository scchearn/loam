import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { test } from 'node:test';

const read = (p) => readFile(new URL(`../${p}`, import.meta.url), 'utf8');
const HUBS = 'skills/loam-using/references/hubs.md';
const PATHS = 'skills/loam-using/references/protected-paths.txt';

const EXPECTED = [
  '.claude/', '.mcp.json', '.codex/', '.cursor/', '.opencode/', '.agents/', '.vscode/', '.github/',
  'azure-pipelines*.yml', 'CODEOWNERS', '.gitattributes', '.gitignore', '.gitmodules', '.lfsconfig',
  '.envrc', '.gitleaks.toml', '.gitleaksignore', '.loam-hub.json', '.loam-hub-dedup-allow',
  'AGENTS.md', 'CLAUDE.md', 'GEMINI.md', '.github/copilot-instructions.md', '.windsurfrules', '.cursorrules',
];

function section(text, heading) {
  const m = text.match(new RegExp(`^## ${heading}\\n([\\s\\S]*?)(?=^## |$(?![\\s\\S]))`, 'm'));
  assert.ok(m, `heading ${heading}`);
  return m[1];
}

test('hubs.md carries every required heading', async () => {
  const text = await read(HUBS);
  for (const h of ['Tiers', 'Flow rule', 'Retrieval scoping', 'Reading hub pages', 'Interim tier rule', 'Harness-loaded files', 'Erasure']) {
    assert.match(text, new RegExp(`^## ${h}$`, 'm'), h);
  }
});

test('protected-paths.txt parses and equals the canonical list', async () => {
  const lines = (await read(PATHS)).split('\n');
  const body = lines.filter((l) => l.trim() && !l.startsWith('#'));
  for (const l of body) assert.doesNotMatch(l, /\t|\s$/, `no tabs or trailing spaces: ${JSON.stringify(l)}`);
  assert.deepEqual(body, EXPECTED);
});

test('key rules are pinned', async () => {
  const text = await read(HUBS);
  const flow = section(text, 'Flow rule');
  assert.match(flow, /Nothing moves between engagement hubs/i);
  assert.match(flow, /Never restricted to local/i);
  assert.match(section(text, 'Reading hub pages'), /longer than the longest run/);
  const erasure = section(text, 'Erasure');
  assert.match(erasure, /\.gitleaksignore/);
  assert.match(erasure, /rotate/i);
  assert.match(erasure, /What stays/);
});

test('shipped hub files do not reference local-only artifact paths', async () => {
  // Scoped to the two new files: other skills legitimately name plans/, specs/, goals/.
  for (const f of [HUBS, PATHS]) {
    assert.doesNotMatch(await read(f), /\b(plans|specs|goals)\//, f);
  }
});

test('router names both files with a read trigger and examples', async () => {
  const text = await read('skills/loam-using/SKILL.md');
  assert.match(text, /references\/hubs\.md`[^\n]*(read|before)/i);
  assert.match(text, /references\/protected-paths\.txt`[^\n]*(read|before)[^\n]*AGENTS\.md[^\n]*\.claude\//i);
});
