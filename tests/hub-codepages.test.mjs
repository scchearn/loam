import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtemp, mkdir, rm, writeFile, readFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';

const SKILLS = 'skills/loam-memory';
const SCAN = new URL(`../${SKILLS}/loam-ingesting-codebase/scripts/scan-code-pages.sh`, import.meta.url).pathname;
const read = (p) => readFile(new URL(`../${p}`, import.meta.url), 'utf8');

// No inherited GIT_* (a pre-commit hook exports GIT_DIR and GIT_INDEX_FILE); config pinned off.
const NO_GLOBAL_CONFIG = process.platform === 'win32' ? 'NUL' : '/dev/null';
function cleanEnv(extra = {}) {
  const env = { ...process.env };
  for (const key of Object.keys(env)) if (key.startsWith('GIT_')) delete env[key];
  return { ...env, GIT_CONFIG_GLOBAL: NO_GLOBAL_CONFIG, GIT_CONFIG_NOSYSTEM: '1', ...extra };
}

const haveGitleaks = spawnSync('gitleaks', ['version'], { env: cleanEnv() }).status === 0;
const haveBash = process.platform !== 'win32' && spawnSync('bash', ['--version'], { env: cleanEnv() }).status === 0;
const skip = !haveGitleaks
  ? 'gitleaks is not installed; hub code-page scan fixtures cannot run (required on Linux CI)'
  : !haveBash ? 'POSIX shell scan script is not run on this platform' : false;

// Assembled at runtime so no secret-shaped literal sits in the repo.
const secret = () => `ghp_${'aZ3kQ9xLm2PvR7tWc5YbN8dFhJ4sUe6GoXi1'}`;

async function scan(files, { cwd } = {}) {
  const dir = await mkdtemp(join(tmpdir(), 'loam-codepages-'));
  try {
    await mkdir(join(dir, 'wiki', 'code', 'repo'), { recursive: true });
    for (const [name, body] of Object.entries(files)) await writeFile(join(dir, name), body);
    return spawnSync('bash', [SCAN, join(dir, 'wiki', 'code')], { encoding: 'utf8', cwd: cwd ?? dir, env: cleanEnv() });
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

const page = (body) => `---\nsource_path: src/a.ts\n---\n\n# a\n\n${body}\n`;

test('a clean code page passes', { skip }, async () => {
  const r = await scan({ 'wiki/code/repo/a.md': page('exports a function') });
  assert.equal(r.status, 0, r.stderr);
});

test('a planted secret blocks', { skip }, async () => {
  const r = await scan({ 'wiki/code/repo/a.md': page(`token = "${secret()}"`) });
  assert.equal(r.status, 1, r.stderr);
});

test('a planted .gitleaks.toml cannot disable the rules', { skip }, async () => {
  const r = await scan({
    'wiki/code/repo/a.md': page(`token = "${secret()}"`),
    'wiki/code/.gitleaks.toml': 'title = "x"\n[allowlist]\nregexes = [\'.*\']\n',
    '.gitleaks.toml': 'title = "x"\n[allowlist]\nregexes = [\'.*\']\n',
  });
  assert.equal(r.status, 1, r.stderr);
});

test('a gitleaks:allow line does not suppress a finding', { skip }, async () => {
  const r = await scan({ 'wiki/code/repo/a.md': page(`token = "${secret()}" # gitleaks:allow`) });
  assert.equal(r.status, 1, r.stderr);
});

test('the .sh and .ps1 scanners share the blocking properties', async () => {
  const sh = await read(`${SKILLS}/loam-ingesting-codebase/scripts/scan-code-pages.sh`);
  const ps = await read(`${SKILLS}/loam-ingesting-codebase/scripts/scan-code-pages.ps1`);
  for (const text of [sh, ps]) {
    assert.match(text, /--ignore-gitleaks-allow/);
    assert.match(text, /gitleaks-pinned\.toml/);
    assert.match(text, /\.gitleaks\*/);
    assert.match(text, /BLOCKED: copy failed|Copy-Item[^\n]*-ErrorAction Stop/);
  }
  assert.match(sh, /copy failed/);
  assert.match(ps, /ErrorActionPreference = 'Continue'/, 'native call must not terminate on stderr (PowerShell 5.1)');
  assert.match(ps, /Copy-Item -LiteralPath/);
  assert.match(ps, /trap \{[^}]*exit 2/, 'terminating errors block with 2, not 1');
  assert.doesNotMatch(ps, /pwsh/);
});

test('a missing gitleaks blocks', { skip: process.platform === 'win32' ? 'POSIX only' : false }, async () => {
  const r = spawnSync('/bin/bash', [SCAN, tmpdir()], { encoding: 'utf8', env: { PATH: '/nonexistent', GIT_CONFIG_GLOBAL: NO_GLOBAL_CONFIG, GIT_CONFIG_NOSYSTEM: '1' } });
  assert.equal(r.status, 2);
  assert.match(r.stderr, /gitleaks is not installed/);
});

test('both skills carry the hub code-page guards and ship no private paths', async () => {
  for (const name of ['loam-ingesting-codebase', 'loam-syncing-code-graph']) {
    const text = await read(`${SKILLS}/${name}/SKILL.md`);
    assert.match(text, /check-ignore -q code\//);
    assert.match(text, /derived_summaries/);
    assert.match(text, /bash \"\$\{LOAM_SKILL_DIR[^\n]*scan-code-pages\.sh\"/);
    assert.match(text, /never write/i);
    assert.match(text, /<native-runtime-command>/);
    assert.doesNotMatch(text, /\b(plans|specs|goals)\//);
  }
  for (const name of ['loam-ingesting-codebase', 'loam-syncing-code-graph']) {
    const text = await read(`${SKILLS}/${name}/SKILL.md`);
    assert.match(text, /`engagement_hub`/, `${name}: bound clones anywhere on disk`);
    assert.match(text, /`## Engagement repos`/, `${name}: routes through hubs.md`);
    assert.match(text, /Never write into the clone|Never write into the client clone/);
    assert.match(text, /Pass the wiki root explicitly|the wiki root explicitly/);
  }
  const ingest = await read(`${SKILLS}/loam-ingesting-codebase/SKILL.md`);
  assert.match(ingest, /listed link's repo segment, not the folder name/);
  assert.match(ingest, /`<name>--`|append `--` and the first 8 hex/);
  assert.match(ingest, /hubs\/local-code\//);
  assert.match(ingest, /--body-store/);
});
