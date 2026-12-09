import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmod, mkdir, mkdtemp, realpath, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import nodeTest from 'node:test';
import { fileURLToPath } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const SCRIPTS = join(root, 'skills', 'loam-memory', 'loam-promoting-to-hub', 'scripts');
const GUARD = join(SCRIPTS, 'graduation-guard.sh');
const TWIN = join(SCRIPTS, 'graduation-guard.ps1');
const have = (cmd) => spawnSync(cmd, ['--version'], { stdio: 'ignore' }).status === 0;
const isWin = process.platform === 'win32';
const noGitleaks = !have('gitleaks') && 'gitleaks is not installed; the guard fails closed';

const dirs = [];
let emptyConfig;
function cleanEnv(extra = {}) {
  const env = { ...process.env };
  for (const key of Object.keys(env)) if (key.startsWith('GIT_')) delete env[key];
  return { ...env, GIT_CONFIG_GLOBAL: emptyConfig, GIT_CONFIG_NOSYSTEM: '1', GIT_TERMINAL_PROMPT: '0', LOAM_WORKSPACES: 'off', ...extra };
}
const GIT_C = ['-c', 'user.name=t', '-c', 'user.email=t@example.invalid', '-c', 'commit.gpgsign=false', '-c', 'core.autocrlf=false', '-c', 'core.hooksPath='];
function git(cwd, args, env = {}) {
  const r = spawnSync('git', [...GIT_C, ...args], { cwd, env: cleanEnv(env), encoding: 'utf8' });
  assert.equal(r.status, 0, `git ${args.join(' ')} failed: ${r.stderr}`);
  return r.stdout.trim();
}
// The twin takes the same arguments as PowerShell parameters; -Text is one comma-joined string
// because -File mode does not split arrays.
const PS_FLAGS = { '--engagement': '-Engagement', '--commercial': '-Commercial', '--client': '-Client', '--deny-file': '-DenyFile' };
function psArgs(a) {
  const out = [];
  const texts = [];
  for (let i = 0; i < a.length; i++) {
    if (a[i] === '--text') texts.push(a[++i]);
    else if (PS_FLAGS[a[i]]) out.push(PS_FLAGS[a[i]], ...(i + 1 < a.length ? [a[++i]] : []));
    else out.push(a[i]);
  }
  return texts.length ? [...out, '-Text', texts.join(',')] : out;
}
const runners = [
  { name: 'bash', ps: false, skip: isWin ? 'POSIX script fixtures do not run on Windows' : noGitleaks,
    guard: (a, env = {}) => spawnSync('bash', [GUARD, ...a], { env: cleanEnv(env), encoding: 'utf8' }) },
  { name: 'powershell', ps: true, skip: !isWin ? 'the PowerShell twin runs on Windows only' : noGitleaks,
    guard: (a, env = {}) => spawnSync('powershell.exe', ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass',
      '-File', TWIN, ...psArgs(a)], { env: cleanEnv(env), encoding: 'utf8' }) },
];
// A directory link: a junction on Windows (no privilege needed), a symlink elsewhere.
const linkDir = (target, path) => symlink(target, path, isWin ? 'junction' : 'dir');

nodeTest.before(async () => {
  const d = await realpath(await mkdtemp(join(tmpdir(), 'loam-grad-cfg-')));
  dirs.push(d);
  emptyConfig = join(d, 'gitconfig');
  await writeFile(emptyConfig, '');
});
nodeTest.after(async () => { for (const d of dirs) await rm(d, { recursive: true, force: true, maxRetries: 5 }); });

async function fixture() {
  const base = await realpath(await mkdtemp(join(tmpdir(), 'loam-grad-')));
  dirs.push(base);
  const com = join(base, 'commercial');
  const eng = join(base, 'engagement');
  await mkdir(join(com, 'clients', 'zebra-holdings'), { recursive: true });
  await writeFile(join(com, 'clients', 'zebra-holdings', 'proposal-quokka.md'),
    '---\ntitle: Quokka Platform Proposal\n---\n\n# Quokka Platform Proposal\n\nRate is 150000 per month.\n');
  await mkdir(join(com, 'clients', 'acme-corp'), { recursive: true });
  await writeFile(join(com, 'clients', 'acme-corp', 'kickoff.md'), '# Acme Kickoff\n');
  git(base, ['init', '-q', com]);
  git(com, ['add', '-A']);
  git(com, ['commit', '-q', '-m', 'commercial history']);
  git(base, ['init', '-q', eng]);
  await writeFile(join(eng, 'scope.md'), '# Delivery Scope\n\nBuild the ingestion service.\n\n## Out of scope\n\nMobile apps.\n');
  await writeFile(join(eng, '.loam-hub.json'), '{"tier":"engagement","derived_summaries":false}\n');
  const deny = join(base, 'deny.txt');
  await writeFile(deny, 'figure:150000\n');
  return { base, com, eng, deny };
}
const args = (f, extra = [], client = 'clients/acme-corp') => ['--engagement', f.eng, '--commercial', f.com, '--deny-file', f.deny, '--client', client, ...extra];
const argsZ = (f, extra = []) => args(f, extra, 'clients/zebra-holdings');

for (const R of runners) {
  const { skip, guard, ps } = R;
  const test = (name, opts, fn) => nodeTest(`${R.name}: ${name}`, opts, fn);

  test('clean graduation passes', { skip }, async () => {
    const f = await fixture();
    const r = guard(args(f));
    assert.equal(r.status, 0, r.stderr);
    assert.match(r.stdout, /GRADUATION CLEAN/);
  });

  const denyWith = async (f, text) => { await writeFile(f.deny, text); };
  for (const [label, text, fig] of [
    ['separators', '150,000', '150000'],
    ['currency symbol and space', 'R150 000.00', '150000'],
    ['plain space groups', 'R150 000', '150000'],
    ['no-break space', 'R150\u00a0000', '150000'],
    ['narrow no-break space', '150\u202f000', '150000'],
    ['decimal comma', '150.000,00', '150000'],
    ['decimal comma, small', '1.500,00', '1500'],
    ['k suffix', 'about $150k', '150000'],
    ['m suffix', '0.15m', '150000'],
    ['suffix glued to a unit', '150000MB', '150000'],
  ]) {
    test(`reformatted figure is caught: ${label}`, { skip }, async () => {
      const f = await fixture();
      await denyWith(f, `figure:${fig}\n`);
      await writeFile(join(f.eng, 'budget.md'), `Cost: ${text} a month\n`);
      const r = guard(args(f));
      assert.equal(r.status, 1, r.stdout + r.stderr);
      assert.match(r.stderr, /restricted figure/);
      assert.ok(!r.stderr.includes(fig), 'the figure itself is never echoed');
    });
  }

  test('commercial title is caught in a page, normalized', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.eng, 'notes.md'), 'See the QUOKKA-platform   proposal for more.\n');
    const r = guard(args(f));
    assert.equal(r.status, 1, r.stderr);
    assert.match(r.stderr, /commercial title, slug/);
    assert.ok(!r.stderr.toLowerCase().includes('quokka'), 'the term is never echoed');
  });

  test('commercial client folder slug is caught', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.eng, 'notes.md'), 'Client: Zebra Holdings\n');
    const r = guard(args(f));
    assert.equal(r.status, 1, r.stderr);
  });

  test('commercial slug is caught in .loam-hub.json', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.eng, '.loam-hub.json'), '{"tier":"engagement","source":"proposal-quokka"}\n');
    const r = guard(args(f));
    assert.equal(r.status, 1, r.stderr);
    assert.match(r.stderr, /\.loam-hub\.json/);
  });

  test('commercial title is caught in the commit message', { skip }, async () => {
    const f = await fixture();
    git(f.eng, ['add', '-A']);
    git(f.eng, ['commit', '-q', '-m', 'graduate Quokka Platform Proposal scope']);
    const r = guard(args(f));
    assert.equal(r.status, 1, r.stderr);
    assert.match(r.stderr, /git objects/);
  });

  test('a drafted commit message is checked before the commit', { skip }, async () => {
    const f = await fixture();
    const msg = join(f.base, 'msg.txt');
    await writeFile(msg, 'graduate zebra-holdings scope\n');
    const r = guard(args(f, ['--text', msg]));
    assert.equal(r.status, 1, r.stderr);
  });

  test('a leak committed then removed is still caught in history', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.eng, 'budget.md'), 'Cost: 150000\n');
    git(f.eng, ['add', '-A']);
    git(f.eng, ['commit', '-q', '-m', 'add scope']);
    git(f.eng, ['rm', '-q', 'budget.md']);
    git(f.eng, ['commit', '-q', '-m', 'remove']);
    const r = guard(args(f));
    assert.equal(r.status, 1, r.stderr);
  });

  test('a planted secret is caught', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.eng, 'creds.md'), 'token: ghp_' + 'a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8\n');
    const r = guard(args(f));
    assert.equal(r.status, 1, r.stderr);
    assert.match(r.stderr, /gitleaks/);
  });

  test('an engagement repo sharing history with the commercial hub is refused', { skip }, async () => {
    const f = await fixture();
    await rm(f.eng, { recursive: true, force: true });
    git(f.base, ['clone', '-q', f.com, f.eng]);
    const r = guard(args(f));
    assert.equal(r.status, 1, r.stderr);
    assert.match(r.stderr, /shares history/);
  });

  test('bad usage and non-repos fail closed', { skip }, async () => {
    const f = await fixture();
    assert.equal(guard([]).status, 2);
    assert.equal(guard(['--engagement', join(f.base, 'nope'), '--commercial', f.com]).status, 2);
    assert.equal(guard(['--engagement', f.eng, '--commercial', f.com, '--deny-file', join(f.base, 'missing')]).status, 2);
  });

  test('annotated tag message is caught', { skip }, async () => {
    const f = await fixture();
    git(f.eng, ['add', '-A']);
    git(f.eng, ['commit', '-q', '-m', 'add scope']);
    git(f.eng, ['tag', '-a', 'v1', '-m', 'for Zebra Holdings']);
    const r = guard(args(f));
    assert.equal(r.status, 1, r.stderr);
    assert.match(r.stderr, /git objects/);
  });

  test('author email is caught', { skip }, async () => {
    const f = await fixture();
    git(f.eng, ['add', '-A']);
    git(f.eng, ['commit', '-q', '-m', 'add scope'], { GIT_AUTHOR_EMAIL: 'zebra-holdings@example.invalid' });
    const r = guard(args(f));
    assert.equal(r.status, 1, r.stderr);
  });

  test('a leak under "* -diff" removed in history is still caught', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.eng, '.gitattributes'), '* -diff\n');
    await writeFile(join(f.eng, 'budget.md'), 'Cost: 150000\n');
    git(f.eng, ['add', '-A']);
    git(f.eng, ['commit', '-q', '-m', 'add scope']);
    git(f.eng, ['rm', '-q', 'budget.md']);
    git(f.eng, ['commit', '-q', '-m', 'remove']);
    const r = guard(args(f));
    assert.equal(r.status, 1, r.stderr);
  });

  test('a staged leak with a clean working tree is caught', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.eng, 'budget.md'), 'Cost: 150000\n');
    git(f.eng, ['add', 'budget.md']);
    await rm(join(f.eng, 'budget.md'));
    const r = guard(args(f));
    assert.equal(r.status, 1, r.stderr);
  });

  test('an uncommitted file named after a commercial slug is caught', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.eng, 'proposal-quokka-notes.md'), 'ok\n');
    const r = guard(args(f));
    assert.equal(r.status, 1, r.stderr);
    assert.match(r.stderr, /paths/);
  });

  test('a symlink target is caught', { skip: skip || (ps && 'the twin reads only SymbolicLink targets, which Windows creates only with Developer Mode or admin') }, async () => {
    const f = await fixture();
    await symlink('../clients/zebra-holdings/x', join(f.eng, 'link'));
    const r = guard(args(f));
    assert.equal(r.status, 1, r.stderr);
  });

  test('an unreadable file fails closed', { skip: skip || (ps && 'chmod 000 does not make a file unreadable on Windows') || (process.getuid && process.getuid() === 0 && 'root can read it') }, async () => {
    const f = await fixture();
    await writeFile(join(f.eng, 'secret.md'), 'x\n');
    await chmod(join(f.eng, 'secret.md'), 0o000);
    const r = guard(args(f));
    assert.equal(r.status, 2, r.stdout + r.stderr);
  });

  test('short deny entries are matched whole', { skip }, async () => {
    const f = await fixture();
    await denyWith(f, 'figure:none\nIBM\nxyz\n');
    await writeFile(join(f.eng, 'a.md'), 'Built for IBM.\n');
    assert.equal(guard(args(f)).status, 1);
    await writeFile(join(f.eng, 'a.md'), 'fine\n');
    await writeFile(join(f.eng, 'b.md'), 'the XYZ team\n');
    assert.equal(guard(args(f)).status, 1);
  });

  test('a non-Latin deny name is matched', { skip }, async () => {
    const f = await fixture();
    await denyWith(f, 'figure:none\n\u0396\u03ad\u03b2\u03c1\u03b1\n');
    await writeFile(join(f.eng, 'a.md'), 'Client \u0396\u03ad\u03b2\u03c1\u03b1\n');
    const r = guard(args(f));
    assert.equal(r.status, 1, r.stderr);
  });

  test('a deny entry with no letters or digits is refused', { skip }, async () => {
    const f = await fixture();
    await denyWith(f, 'figure:none\n---\n');
    assert.equal(guard(args(f)).status, 2);
  });

  test('multi-word names match with spaces removed', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.eng, 'a.md'), 'ZebraHoldings is a client\n');
    const r = guard(args(f));
    assert.equal(r.status, 1, r.stderr);
  });

  test('the deny file is required and needs a figure entry or figure:none', { skip }, async () => {
    const f = await fixture();
    assert.equal(guard(['--engagement', f.eng, '--commercial', f.com]).status, 2);
    assert.equal(guard(['--engagement', f.eng, '--commercial', f.com, '--deny-file', join(f.base, 'missing')]).status, 2);
    await denyWith(f, 'SomeName\n');
    assert.equal(guard(args(f)).status, 2);
    await denyWith(f, 'figure:none\n');
    assert.equal(guard(args(f)).status, 0);
  });

  test('no commercial pages blocks, a trailing slash is accepted', { skip }, async () => {
    const f = await fixture();
    const emptyCom = join(f.base, 'emptycom');
    git(f.base, ['init', '-q', emptyCom]);
    assert.equal(guard(['--engagement', f.eng, '--commercial', emptyCom, '--deny-file', f.deny]).status, 2);
    assert.equal(guard(['--engagement', `${f.eng}/`, '--commercial', `${f.com}/`, '--deny-file', f.deny, '--client', 'clients/acme-corp']).status, 0);
  });

  test('an LFS filter is refused', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.eng, '.gitattributes'), '*.bin filter=lfs diff=lfs merge=lfs -text\n');
    const r = guard(args(f));
    assert.equal(r.status, 1, r.stderr);
    assert.match(r.stderr, /lfs/);
  });

  test('inherited GIT_* variables do not redirect the guard', { skip }, async () => {
    const f = await fixture();
    const r = guard(args(f), { GIT_DIR: '/nonexistent', GIT_INDEX_FILE: '/nonexistent' });
    assert.equal(r.status, 0, r.stderr);
  });

  test('git-internal numbers do not trip the figure check on a clean repo', { skip }, async () => {
    const f = await fixture();
    await denyWith(f, 'figure:40000\nfigure:200\nfigure:100644\nfigure:100755\nfigure:120000\nfigure:1700000000\n');
    await mkdir(join(f.eng, 'docs', 'deep'), { recursive: true });
    await writeFile(join(f.eng, 'docs', 'deep', 'design.md'), '# Design\n\nIngest service.\n');
    await writeFile(join(f.eng, 'run.sh'), '#!/bin/sh\necho ok\n');
    await chmod(join(f.eng, 'run.sh'), 0o755);
    git(f.eng, ['add', '-A']);
    git(f.eng, ['commit', '-q', '-m', 'first'], { GIT_AUTHOR_DATE: '2023-11-14T22:13:20+0200', GIT_COMMITTER_DATE: '2023-11-14T22:13:20+0200' });
    await writeFile(join(f.eng, 'docs', 'more.md'), 'More.\n');
    git(f.eng, ['add', '-A']);
    git(f.eng, ['commit', '-q', '-m', 'second']);
    if (!ps) { // a committed symlink needs Developer Mode or admin on Windows
      await symlink('docs', join(f.eng, 'ln'));
      git(f.eng, ['add', '-A']);
      git(f.eng, ['commit', '-q', '-m', 'third']);
    }
    const r = guard(args(f));
    assert.equal(r.status, 0, r.stdout + r.stderr);
  });

  test('a commit id containing the figure digits does not match; USD150000 still does', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.eng, 'refs.md'), 'Fixed in abc150000def3456789abcdef0123456789abcdef and 0x150000ff.\n');
    assert.equal(guard(args(f)).status, 0);
    await writeFile(join(f.eng, 'refs.md'), 'Budget USD150000 total.\n');
    assert.equal(guard(args(f)).status, 1);
  });

  const noNames = (r) => {
    const all = (r.stdout + r.stderr).toLowerCase();
    assert.ok(!all.includes('zebra') && !all.includes('acme'), `a client name was echoed: ${r.stderr}`);
  };

  test('own folder name is allowed', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.eng, 'notes.md'), 'Client: Zebra Holdings\n');
    const r = guard(argsZ(f));
    assert.equal(r.status, 0, r.stderr);
    assert.match(r.stderr, /NOTE: the graduating client's own name was exempt\./);
    assert.equal(r.stderr.split('own name was exempt').length, 2, 'the NOTE is printed once');
    noNames(r);
  });

  test('own overview page title is allowed', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.com, 'clients', 'zebra-holdings', 'index.md'), '# Zebra Holdings\n');
    await writeFile(join(f.com, 'clients', 'zebra-holdings', 'zebra-holdings.md'), '---\ntitle: Zebra Holdings\n---\n\nOverview.\n');
    await writeFile(join(f.eng, 'notes.md'), 'Client: Zebra Holdings (zebra-holdings, ZebraHoldings)\n');
    const r = guard(argsZ(f));
    assert.equal(r.status, 0, r.stderr);
    noNames(r);
  });

  test('a longer client page title is still caught', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.com, 'clients', 'zebra-holdings', 'deal.md'), '# Zebra Holdings deal\n');
    await writeFile(join(f.eng, 'notes.md'), 'The Zebra Holdings deal closed.\n');
    const r = guard(argsZ(f));
    assert.equal(r.status, 1, r.stderr);
    noNames(r);
  });

  test('a page slug inside the client folder is still caught', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.eng, 'notes.md'), 'see proposal-quokka\n');
    const r = guard(argsZ(f));
    assert.equal(r.status, 1, r.stderr);
  });

  test('a deny-file entry equal to the client name is still caught', { skip }, async () => {
    const f = await fixture();
    await denyWith(f, 'figure:none\nZebra Holdings\n');
    await writeFile(join(f.eng, 'notes.md'), 'Client: Zebra Holdings\n');
    const r = guard(argsZ(f));
    assert.equal(r.status, 1, r.stderr);
    noNames(r);
  });

  test('the client name from another source is still caught', { skip }, async () => {
    const f = await fixture();
    await mkdir(join(f.com, 'partners'), { recursive: true });
    await writeFile(join(f.com, 'partners', 'zebra-holdings.md'), 'Partner page.\n');
    await writeFile(join(f.eng, 'notes.md'), 'Client: Zebra Holdings\n');
    const r = guard(argsZ(f));
    assert.equal(r.status, 1, r.stderr);
    noNames(r);
  });

  test('the commercial hub name is caught', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.eng, 'notes.md'), 'Moved from the commercial hub.\n');
    const r = guard(argsZ(f));
    assert.equal(r.status, 1, r.stderr);
  });

  test('the commercial remote is caught', { skip }, async () => {
    const f = await fixture();
    git(f.com, ['remote', 'add', 'origin', 'https://example.invalid/org/pangolin-hub.git']);
    await writeFile(join(f.eng, 'notes.md'), 'From Pangolin Hub.\n');
    const r = guard(argsZ(f));
    assert.equal(r.status, 1, r.stderr);
  });

  test('bad --client fails closed', { skip }, async () => {
    const f = await fixture();
    const outside = join(f.base, 'outside-acme');
    await mkdir(outside, { recursive: true });
    await writeFile(join(outside, 'zebra-holdings.md'), '# Zebra Holdings\n');
    await linkDir(join(f.com, 'clients', 'acme-corp'), join(f.com, 'clients', 'zebra'));
    await linkDir(outside, join(f.com, 'clients', 'escape'));
    await mkdir(join(f.com, 'clients', 'zebra-empty', 'sub'), { recursive: true });
    await writeFile(join(f.com, 'clients', 'zebra-empty', 'sub', 'note.txt'), 'x\n');
    await writeFile(join(f.eng, 'notes.md'), 'Client: Zebra Holdings\n');
    const base = ['--engagement', f.eng, '--commercial', f.com, '--deny-file', f.deny];
    const cases = [
      ['absent', base],
      ['trailing flag', [...base, '--client']],
      ['empty', [...base, '--client', '']],
      ['a file', [...base, '--client', 'clients/acme-corp/kickoff.md']],
      ['root', [...base, '--client', '.']],
      ['root absolute', [...base, '--client', f.com]],
      ['root absolute slash', [...base, '--client', `${f.com}/`]],
      ['missing', [...base, '--client', 'clients/zebra-missing']],
      ['parent', [...base, '--client', '../x']],
      ['outside absolute', [...base, '--client', outside]],
      ['.git', [...base, '--client', '.git']],
      ['dot-dot inside', [...base, '--client', 'clients/../clients/zebra-holdings']],
      ['symlink inside', [...base, '--client', 'clients/zebra']],
      ['symlink escaping', [...base, '--client', 'clients/escape']],
      ['no pages', [...base, '--client', 'clients/zebra-empty']],
      ['newline before a symlink', [...base, '--client', 'clients\nescape']],
      ['case mismatch', [...base, '--client', 'clients/Zebra-Holdings']],
      ['flag as value', [...base, '--client', '--text', 'zebra-x']],
      ['stray positional', [...base, '--client', 'clients/zebra-holdings', 'zebra-stray']],
    ];
    // The twin never sees these: PowerShell's binder rejects a missing value (and -File may drop an
    // empty argument) before the script runs, with its own exit code.
    const binderOnly = new Set(['trailing flag', 'empty', 'flag as value']);
    for (const [label, a] of cases) {
      if (ps && binderOnly.has(label)) continue;
      const r = guard(a);
      assert.equal(r.status, 2, `${label}: ${r.stdout}${r.stderr}`);
      assert.match(r.stderr, /BLOCKED:/, label);
      assert.ok(!r.stderr.toLowerCase().includes('zebra') && !r.stderr.toLowerCase().includes('acme'), `${label} echoed a client name: ${r.stderr}`);
      assert.ok(!/FINDING|GRADUATION CLEAN/.test(r.stdout + r.stderr), `${label} scanned`);
    }
  });

  test('--client is accepted absolute and with slashes', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.eng, 'notes.md'), 'Client: Zebra Holdings\n');
    for (const c of [join(f.com, 'clients', 'zebra-holdings'), 'clients//zebra-holdings/', `${f.com}//clients/zebra-holdings`, './clients/zebra-holdings']) {
      const r = guard(args(f, [], c));
      assert.equal(r.status, 0, `${c}: ${r.stderr}`);
    }
  });

  for (const [label, setup] of [
    ['a sibling folder sharing the prefix', async (f) => {
      await mkdir(join(f.com, 'clients', 'zebra-holdings-old'), { recursive: true });
      await writeFile(join(f.com, 'clients', 'zebra-holdings-old', 'zebra-holdings.md'), 'Old.\n');
    }],
    ['a title elsewhere', async (f) => {
      await mkdir(join(f.com, 'partners'), { recursive: true });
      await writeFile(join(f.com, 'partners', 'p.md'), '# Zebra Holdings\n');
    }],
    ['the commercial remote', async (f) => {
      git(f.com, ['remote', 'add', 'origin', 'https://example.invalid/org/zebra-holdings.git']);
    }],
    ['a nested folder of the same name', async (f) => {
      await mkdir(join(f.com, 'clients', 'zebra-holdings', 'zebra-holdings'), { recursive: true });
      await writeFile(join(f.com, 'clients', 'zebra-holdings', 'zebra-holdings', 'x.md'), 'Nested.\n');
    }],
  ]) {
    test(`the client name from ${label} is still caught`, { skip }, async () => {
      const f = await fixture();
      await setup(f);
      await writeFile(join(f.eng, 'notes.md'), 'Client: Zebra Holdings\n');
      const r = guard(argsZ(f));
      assert.equal(r.status, 1, r.stderr);
      noNames(r);
    });
  }

  test('a finding in a tree file named after a term does not echo the file name', { skip }, async () => {
    const f = await fixture();
    await writeFile(join(f.eng, 'proposal-quokka.md'), 'Cost: 150000\n');
    const r = guard(argsZ(f));
    assert.equal(r.status, 1, r.stderr);
    assert.match(r.stderr, /tree file #\d+/);
    assert.ok(!r.stderr.toLowerCase().includes('quokka'), r.stderr);
  });

  test('a short client name exempts nothing and prints no NOTE', { skip }, async () => {
    const f = await fixture();
    await mkdir(join(f.com, 'clients', 'abc'), { recursive: true });
    await writeFile(join(f.com, 'clients', 'abc', 'p.md'), 'Page.\n');
    git(f.com, ['add', '-A']);
    git(f.com, ['commit', '-q', '-m', 'abc']);
    const r = guard(args(f, [], 'clients/abc'));
    assert.equal(r.status, 0, r.stderr);
    assert.ok(!r.stderr.includes('own name was exempt'), r.stderr);
  });
}

nodeTest('graduation.md passes --client in both command forms and allows the client\'s own name', async () => {
  const { readFile } = await import('node:fs/promises');
  const text = await readFile(join(root, 'skills', 'loam-memory', 'loam-promoting-to-hub', 'references', 'graduation.md'), 'utf8');
  const bash = text.match(/```bash\n([\s\S]*?)```/);
  assert.ok(bash, 'graduation.md has a bash code block');
  assert.match(bash[1], /--client <client folder/);
  const win = text.split('\n').find((l) => l.includes('powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File'));
  assert.ok(win, 'graduation.md has the pinned powershell.exe line');
  assert.match(win, /-Client/);
  assert.doesNotMatch(text, /holds no commercial name either\./);
});
