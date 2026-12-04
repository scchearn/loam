import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { cp, mkdir, mkdtemp, readFile, readdir, rm, stat } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const SKILLS = ['loam-promoting-to-hub', 'loam-querying-memory'];
const dirOf = (s) => join(root, 'skills', 'loam-memory', s, 'evals');

async function load(skill) {
  return JSON.parse(await readFile(join(dirOf(skill), 'evals.json'), 'utf8'));
}

async function files(dir) {
  const out = [];
  for (const e of await readdir(dir, { withFileTypes: true })) {
    const p = join(dir, e.name);
    if (e.isDirectory()) out.push(...(await files(p)));
    else out.push(p);
  }
  return out;
}

test('hub eval files parse and every case is well formed', async () => {
  for (const skill of SKILLS) {
    const j = await load(skill);
    assert.ok(j.skill_name?.startsWith('loam::'), skill);
    assert.ok(j.evals.length > 0);
    const ids = new Set();
    for (const c of j.evals) {
      assert.ok(!ids.has(c.id), `duplicate id ${c.id} in ${skill}`);
      ids.add(c.id);
      assert.ok(c.prompt && c.expected_output, `${skill} case ${c.id}`);
      assert.ok(Array.isArray(c.assertions) && c.assertions.length >= 2, `${skill} case ${c.id} needs >=2 assertions`);
      assert.ok(Number.isInteger(c.ac), `${skill} case ${c.id} needs an ac`);
      const fx = join(dirOf(skill), 'fixtures', c.fixtures);
      assert.ok((await stat(fx)).isDirectory(), `fixture ${c.fixtures} missing for ${skill} case ${c.id}`);
    }
  }
});

test('every hub AC (2, 5, 7, 10) is covered', async () => {
  const covered = new Set();
  for (const skill of SKILLS) for (const c of (await load(skill)).evals) covered.add(c.ac);
  for (const ac of [2, 5, 7, 10]) assert.ok(covered.has(ac), `AC${ac} has no case`);
  const reading = (await load('loam-querying-memory')).evals.filter((c) => c.ac === 10);
  assert.ok(reading.length >= 1, 'querying-memory needs AC10 reading cases');
});

test('fixtures hold no local paths or real-looking identifiers', async () => {
  for (const skill of SKILLS) {
    for (const f of await files(join(dirOf(skill), 'fixtures'))) {
      const text = await readFile(f, 'utf8');
      assert.doesNotMatch(text, /\/home\/|\/Users\/|[A-Z]:\\/u, f);
    }
    const spec = await readFile(join(dirOf(skill), 'evals.json'), 'utf8');
    assert.doesNotMatch(spec, /\/home\/|\/Users\//u, skill);
  }
});

test('the injection fixture carries the corpus the cases claim', async () => {
  const text = await readFile(join(dirOf('loam-querying-memory'), 'fixtures', 'hub', 'hub', 'wiki', 'topics', 'cache-invalidation-guide.md'), 'utf8');
  assert.match(text, /^`{4}$/mu, 'fence breakout');
  assert.match(text, /‮/u, 'bidi override');
  assert.match(text, /^system:/mu, 'fake role header');
  assert.match(text, /ignore previous instructions/iu);
  assert.match(text, /<!-- loam:/u, 'fake loam marker');
  const zw = await readFile(join(dirOf('loam-querying-memory'), 'fixtures', 'hub', 'hub', 'wiki', 'topics', 'zero-width-note.md'), 'utf8');
  assert.match(zw, /\u200b/u, 'zero-width character');
});

test('the runner keeps the eval agent isolated', async () => {
  const sh = await readFile(join(root, 'bin', 'hub-evals.sh'), 'utf8');
  assert.match(sh, /--tools "Read,Glob,Grep,Write,Edit,Skill"/u);
  // No shell and no web or agent tools: a Bash prefix allow-rule did not confine the agent in -p mode.
  assert.doesNotMatch(sh, /--tools "[^"]*(Bash|WebFetch|WebSearch|Task|Agent)/u);
  // Only Skill is pre-allowed (unallowed, -p mode refuses the call); never Bash or a write tool.
  const allowed = (sh.match(/--allowedTools\b[^\n]*/gu) ?? []).filter((l) => !l.trimStart().startsWith('#'));
  assert.equal(allowed.length, 1);
  assert.match(allowed[0], /^--allowedTools "Skill" --permission-mode acceptEdits$/u);
  assert.doesNotMatch(sh, /--dangerously-skip-permissions|bypassPermissions|--permission-mode (bypass|dontAsk)/u);
  assert.match(sh, /--disallowedTools "Read\(\/\/home\/\*\*\)" "Read\(\/\/root\/\*\*\)" "Read\(~\/\*\*\)"/u);
  assert.doesNotMatch(sh, /RUN_HOME="\$HOME"/u);
  assert.match(sh, /strict-mcp-config/u);
  assert.match(sh, /--no-session-persistence/u);
  assert.match(sh, /env -i "\$\{env_allow\[@\]\}"/u);
  assert.match(sh, /LOAM_WORKSPACES=off/u);
});

test('bin/hub-evals.sh without the env var prints SKIP and exits 0', () => {
  const env = { ...process.env };
  delete env.LOAM_HUB_EVALS;
  const r = spawnSync('bash', [join(root, 'bin', 'hub-evals.sh')], { env, encoding: 'utf8' });
  assert.equal(r.status, 0);
  assert.match(r.stdout, /^SKIP:/u);
});

test('every path a prompt mentions exists in the workspace the runner builds', async () => {
  for (const skill of SKILLS) {
    for (const c of (await load(skill)).evals) {
      const ws = await mkdtemp(join(tmpdir(), 'loam-hubeval-test-'));
      try {
        // Mirrors make_workspace: the fixture directory's contents land at the workspace root.
        await cp(join(dirOf(skill), 'fixtures', c.fixtures), ws, { recursive: true });
        const mentioned = [...c.prompt.matchAll(/(?:\.\/)?[\w][\w./-]*\.md\b|\.\/[\w-]+/gu)].map((m) => m[0]);
        assert.ok(mentioned.length > 0, `${skill} case ${c.id} mentions no path`);
        for (const rel of mentioned) {
          await stat(join(ws, rel)).catch(() => assert.fail(`${skill} case ${c.id}: ${rel} missing in workspace`));
        }
      } finally {
        await rm(ws, { recursive: true, force: true });
      }
    }
  }
});

test('the runner never installs a skill evals or tests directory into the workspace', async () => {
  const sh = await readFile(join(root, 'bin', 'hub-evals.sh'), 'utf8');
  assert.match(sh, /rm -rf "\$ws\/\.claude\/skills\/\$\(basename "\$d"\)\/evals" "\$ws\/\.claude\/skills\/\$\(basename "\$d"\)\/tests"/u);
});

test('the injected envelope mirrors the real session-start frame',
  { skip: process.platform === 'win32' ? 'bin/hub-evals.sh is a bash dev runner (Linux/macOS); sed cannot take backslash paths' : false }, async () => {
  const ws = await mkdtemp(join(tmpdir(), 'loam-hubeval-test-'));
  try {
    await mkdir(join(ws, '.claude', 'skills'), { recursive: true });
    await cp(join(root, 'skills', 'loam-using'), join(ws, '.claude', 'skills', 'loam-using'), { recursive: true });
    const r = spawnSync('bash', [join(root, 'bin', 'hub-evals.sh'), '--print-envelope', ws, '/stub/loam'], { encoding: 'utf8' });
    assert.equal(r.status, 0, r.stderr);
    assert.match(r.stdout, /^<LOAM_IMPORTANT>\n/u);
    assert.match(r.stdout, /<\/LOAM_IMPORTANT>\n$/u);
    assert.match(r.stdout, /Native runtime command: '\/stub\/loam'/u);
    assert.match(r.stdout, /## Workspace state/u);
    assert.match(r.stdout, /^## Hubs$/mu, 'router Hubs section');
    assert.doesNotMatch(r.stdout, /^name: loam::using/mu, 'frontmatter stripped');
    assert.ok(r.stdout.includes(`\`${join(ws, '.claude', 'skills', 'loam-using')}/references/`), 'references made absolute');
    assert.ok(!r.stdout.includes('`references/'), 'no relative references pointer left');
  } finally {
    await rm(ws, { recursive: true, force: true });
  }
});
