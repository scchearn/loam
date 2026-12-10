import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { chmod, stat, symlink, mkdir, mkdtemp, readFile, readdir, realpath, rm, writeFile } from 'node:fs/promises';
import { existsSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const SKILL = join(root, 'skills', 'loam-memory', 'loam-promoting-to-hub');
const S = (name) => join(SKILL, 'scripts', name);
// Local date: promote.sh names the branch with `date +%Y%m%d` (local time), not UTC.
const DAY = (() => { const d = new Date(); return `${d.getFullYear()}${String(d.getMonth() + 1).padStart(2, '0')}${String(d.getDate()).padStart(2, '0')}`; })();

const runtime = ['target/release/loam', 'target/debug/loam'].map((p) => join(root, p)).find(existsSync);
const have = (cmd) => spawnSync(cmd, ['--version'], { stdio: 'ignore' }).status === 0;
const skip = process.platform === 'win32' ? 'POSIX script fixtures do not run on Windows'
  : !runtime ? 'native runtime not built (cargo build --release -p loam); promotion fixtures need lint --only hub and seal tier'
  : !have('gitleaks') ? 'gitleaks is not installed; the pre-push scan fails closed'
  : !have('git') ? 'git missing' : false;

// Every inherited GIT_* variable is stripped (the pre-commit hook exports GIT_DIR/GIT_INDEX_FILE).
const bases = [];
let emptyConfig;
let configDir;
function cleanEnv(extra = {}) {
  const env = { ...process.env };
  for (const key of Object.keys(env)) if (key.startsWith('GIT_')) delete env[key];
  return {
    ...env, GIT_CONFIG_GLOBAL: emptyConfig, GIT_CONFIG_NOSYSTEM: '1', GIT_TERMINAL_PROMPT: '0',
    LOAM_WORKSPACES: 'off', LOAM_CONFIG_DIR: configDir, ...extra,
  };
}
const GIT_C = ['-c', 'user.name=t', '-c', 'user.email=t@example.invalid', '-c', 'commit.gpgsign=false', '-c', 'core.autocrlf=false', '-c', 'core.hooksPath='];
function git(cwd, args, env = {}) {
  const r = spawnSync('git', [...GIT_C, ...args], { cwd, env: cleanEnv(env), encoding: 'utf8' });
  assert.equal(r.status, 0, `git ${args.join(' ')} failed: ${r.stderr}`);
  return r.stdout.trim();
}
const sh = (script, args, { cwd, env = {} } = {}) =>
  spawnSync('bash', [script, ...args], { cwd, env: cleanEnv(env), encoding: 'utf8' });

test.before(async () => {
  const dir = await realpath(await mkdtemp(join(tmpdir(), 'loam-hubp-cfg-')));
  bases.push(dir);
  emptyConfig = join(dir, 'gitconfig');
  configDir = join(dir, 'loam-config');
  await writeFile(emptyConfig, '');
});
test.after(async () => { for (const d of bases) await rm(d, { recursive: true, force: true, maxRetries: 5 }); });

const FAKE_GH = `#!/usr/bin/env bash
echo "gh $*" >> "$FAKE_DIR/calls.log"
case "$1 $2" in
  "api user") echo "\${FAKE_GH_LOGIN:-tester}" ;;
  "repo view") echo "\${FAKE_GH_VISIBILITY:-PRIVATE}" ;;
  "pr list") if [[ "$*" == *"--head"* ]]; then cat "$FAKE_DIR/head.tsv" 2>/dev/null; else cat "$FAKE_DIR/prs.tsv" 2>/dev/null; fi; exit 0 ;;
  "pr create")
    while [ "$#" -gt 0 ]; do
      case "$1" in --body-file) cp "$2" "$FAKE_DIR/pr-body.md" ;; --title) printf '%s' "$2" > "$FAKE_DIR/pr-title.txt" ;; --head) printf '%s' "$2" > "$FAKE_DIR/pr-head.txt" ;; esac
      shift
    done
    echo "https://forge.example.test/org/hub/pull/1" ;;
  "auth switch") echo "SWITCHED" >> "$FAKE_DIR/calls.log"; exit 1 ;;
esac
exit 0
`;
const FAKE_AZ = `#!/usr/bin/env bash
echo "az $*" >> "$FAKE_DIR/calls.log"
case "$1 $2" in
  "extension show") exit 0 ;;
  "rest --method")
    while [ "$#" -gt 0 ]; do [ "$1" = --headers ] && cat "\${2#@}" > "$FAKE_DIR/az-headers.json"; shift; done
    echo "\${FAKE_AZ_USER:-tester@example.invalid}" ;;
  "devops project") echo "\${FAKE_AZ_VISIBILITY:-private}" ;;
  "repos pr") if [ "$3" = "list" ]; then cat "$FAKE_DIR/az-prs.tsv" 2>/dev/null; else echo 42; fi ;;
esac
exit 0
`;

const TEMPLATE = `## Summary

<!-- what changed -->

## Provenance

## Flow rule

- [ ] Flow rule applied

## Client detail

- [ ] Client-identifying detail stripped

## Links

## Protected paths

## Secrets

- [ ] Scanned
`;

async function put(file, text) { await mkdir(dirname(file), { recursive: true }); await writeFile(file, text); }

const stamp = (rev = 'a'.repeat(40)) => `provenance:\n  - origin: hub\n    revision: ${rev}\n    actor: seeder\n    promoted_at: 2026-12-01 10:00 +02:00\n    trust_tier_at_promotion: asserted\n`;

// A local bare repo is the forge; the clone is what the skill must never touch.
async function setup({ union = true } = {}) {
  const base = await realpath(await mkdtemp(join(tmpdir(), 'loam-hubp-')));
  bases.push(base);
  const forge = join(base, 'forge', 'org', 'hub.git');
  await mkdir(forge, { recursive: true });
  git(forge, ['init', '--bare', '-q', '-b', 'main']);
  const seed = join(base, 'seed');
  git(base, ['clone', '-q', forge, seed]);
  git(seed, ['checkout', '-q', '-b', 'main']);
  await put(join(seed, 'wiki', 'index.md'), '# Index\n\n- [[existing-topic]] — an existing page\n- [[other-topic]] — another page\n');
  await put(join(seed, 'wiki', 'log.md'), '# Log\n');
  await put(join(seed, 'wiki', 'topics', 'existing-topic.md'), `---\ntitle: "Existing topic"\n${stamp()}---\n\n# Existing topic\n\nSee [[other-topic]].\n`);
  await put(join(seed, 'wiki', 'topics', 'other-topic.md'), `---\ntitle: "Other topic"\n${stamp('b'.repeat(40))}---\n\n# Other topic\n\nBody.\n`);
  await put(join(seed, '.github', 'pull_request_template.md'), TEMPLATE);
  if (union) await put(join(seed, '.gitattributes'), 'wiki/log.md merge=union\nwiki/index.md merge=union\n');
  git(seed, ['add', '-A']);
  git(seed, ['commit', '-q', '-m', 'seed']);
  git(seed, ['push', '-q', 'origin', 'main']);
  git(forge, ['symbolic-ref', 'HEAD', 'refs/heads/main']);
  const clone = join(base, 'clone');
  git(base, ['clone', '-q', forge, clone]);
  for (const [k, v] of [['user.name', 't'], ['user.email', 't@example.invalid'], ['commit.gpgsign', 'false'], ['core.autocrlf', 'false'], ['core.hooksPath', join(base, 'no-hooks')]]) git(clone, ['config', k, v]);

  const fake = join(base, 'fake');
  await mkdir(join(fake, 'bin'), { recursive: true });
  for (const [n, body] of [['gh', FAKE_GH], ['az', FAKE_AZ]]) {
    await writeFile(join(fake, 'bin', n), body);
    await chmod(join(fake, 'bin', n), 0o755);
  }

  const proj = join(base, 'acme-secret-client');
  await mkdir(proj, { recursive: true });
  git(proj, ['init', '-q', '-b', 'main']);
  git(proj, ['remote', 'add', 'origin', 'https://git.client-example.test/acme-secret-client.git']);
  return { base, forge, clone, fake, proj, seed };
}

const PAGE = `# TLS rung order

The connector builds its trust store in this order.

<!-- loam:seal s-tls-rung-order -->
Bundled roots come first, then the system store.
<!-- /loam:seal -->

See [[existing-topic]], [[project-only-thing]] and [project note](../../notes/internal.md).
`;

async function source(f, text = PAGE, name = 'tls-order.md') {
  const file = join(f.proj, 'wiki', 'topics', name);
  await put(file, text);
  git(f.proj, ['add', '-A']);
  git(f.proj, ['commit', '-q', '-m', 'page']);
  return file;
}

function promote(f, page, extra = [], { env = {} } = {}) {
  const args = [
    '--runtime', runtime, '--clone', f.clone, '--page', page, '--session-id', 's1',
    '--forge', 'github', '--repo', 'org/hub', '--hub-source', 'confirmed', '--org-hub', 'org/hub',
    '--origin', 'github.com/org/proj', '--origin-tier', 'org', '--actor', 'tester', '--attest-flow', ...extra,
  ];
  return sh(S('promote.sh'), args, {
    cwd: f.base,
    env: { FAKE_DIR: f.fake, PATH: `${join(f.fake, 'bin')}:${process.env.PATH}`, GH_TOKEN: 'tok', ...env },
  });
}

const remoteBranches = (f) => git(f.forge, ['for-each-ref', '--format=%(refname:short)', 'refs/heads/promote']).split('\n').filter(Boolean);
const show = (f, ref, path) => git(f.forge, ['show', `${ref}:${path}`]);

function cloneState(f) {
  return {
    head: git(f.clone, ['rev-parse', 'HEAD']),
    ref: git(f.clone, ['symbolic-ref', 'HEAD']),
    status: git(f.clone, ['status', '--porcelain', '--untracked-files=all']),
    staged: git(f.clone, ['ls-files', '-s']),
    worktrees: git(f.clone, ['worktree', 'list', '--porcelain']).split('\n').filter((l) => l.startsWith('worktree ')).length,
  };
}

test('a new page lands on a promote branch with a full stamp, clean links and a filled PR', { skip }, async () => {
  const f = await setup();
  const page = await source(f);
  const before = cloneState(f);
  const mainBefore = git(f.forge, ['rev-parse', 'main']);
  const r = promote(f, page, ['--summary', 'TLS trust store ordering']);
  assert.equal(r.status, 0, r.stderr + r.stdout);
  assert.match(r.stdout, /BRANCH promote\/\d{8}-s1/u);
  assert.match(r.stdout, /PR https:\/\/forge\.example\.test\/org\/hub\/pull\/1/u);
  assert.deepEqual(remoteBranches(f), [`promote/${DAY}-s1`]);
  assert.equal(git(f.forge, ['rev-parse', 'main']), mainBefore, 'default branch is untouched');

  const body = show(f, `promote/${DAY}-s1`, 'wiki/topics/tls-order.md');
  assert.match(body, /origin: github\.com\/org\/proj/u);
  assert.match(body, /revision: [0-9a-f]{40}/u);
  assert.match(body, /actor: tester\n/u);
  assert.match(body, /promoted_at: \d{4}-\d\d-\d\d \d\d:\d\d [+-]\d\d:\d\d/u);
  assert.match(body, /trust_tier_at_promotion: asserted/u);
  assert.match(body, /\[\[existing-topic\]\]/u, 'resolving link kept');
  assert.doesNotMatch(body, /project-only-thing\]\]|\[\[project-only-thing/u, 'unresolved wikilink flattened');
  assert.match(body, /project-only-thing/u);
  assert.doesNotMatch(body, /internal\.md/u, 'project-only markdown link flattened');
  assert.doesNotMatch(body, /loam:seal/u, 'seal markers stripped');
  assert.match(body, /Bundled roots come first/u, 'sealed text stays');
  const tree = git(f.forge, ['ls-tree', '-r', '--name-only', `promote/${DAY}-s1`]);
  assert.doesNotMatch(tree, /\.seals/u);
  assert.match(show(f, `promote/${DAY}-s1`, 'wiki/index.md'), /\[\[tls-order\]\]/u);
  assert.match(show(f, `promote/${DAY}-s1`, 'wiki/log.md'), /promote \| tls-order/u);

  const pr = await readFile(join(f.fake, 'pr-body.md'), 'utf8');
  for (const heading of pr.split('\n').filter((l) => l.startsWith('## '))) {
    const after = pr.slice(pr.indexOf(heading) + heading.length).split('\n').slice(1).find((l) => l.trim() !== '');
    assert.ok(after && !after.startsWith('## '), `PR field ${heading} is filled`);
  }
  assert.doesNotMatch(pr, /project-only-thing|internal\.md/u, 'flattened link targets never reach the PR');
  assert.match(pr, /2 link\(s\) with no target in the hub were flattened/u, 'only the count is in the PR');
  assert.match(r.stdout, /FLATTENED_LINKS 2/u);
  assert.match(r.stdout, /project-only-thing/u, 'the agent sees the list on stdout');
  assert.doesNotMatch(pr, /- \[ \]/u, 'template checkboxes are ticked');
  assert.doesNotMatch(await readFile(join(f.fake, 'calls.log'), 'utf8'), /auth switch/u);

  // The clone is untouched: HEAD, index, working tree and worktree list.
  assert.deepEqual(cloneState(f), before);

  // The pushed branch lints clean on the hub (a project-only link and a sealed span included).
  const wt = join(f.base, 'verify');
  git(f.clone, ['worktree', 'add', '-q', '--detach', wt, `origin/promote/${DAY}-s1`]);
  for (const domain of ['hub', 'markdown', 'seals']) {
    const lint = spawnSync(runtime, ['lint', '--only', domain, wt], { encoding: 'utf8', env: cleanEnv() });
    assert.equal(lint.status, 0, `${domain}: ${lint.stdout}${lint.stderr}`);
  }
  git(f.clone, ['worktree', 'remove', '--force', wt]);
});

test('an amend keeps one page with its links and appends a second stamp', { skip }, async () => {
  const f = await setup();
  const page = await source(f, '# Existing topic\n\nSee [[other-topic]] for context. Updated detail.\n', 'existing-topic.md');
  const r = promote(f, page);
  assert.equal(r.status, 0, r.stderr + r.stdout);
  assert.match(r.stdout, /MODE amend/u);
  const ref = `promote/${DAY}-s1`;
  const pages = git(f.forge, ['ls-tree', '-r', '--name-only', ref, 'wiki/topics']).split('\n');
  assert.deepEqual(pages.sort(), ['wiki/topics/existing-topic.md', 'wiki/topics/other-topic.md']);
  const body = show(f, ref, 'wiki/topics/existing-topic.md');
  assert.equal((body.match(/- origin:/gu) ?? []).length, 2, 'one entry per promotion');
  assert.match(body, /origin: hub/u);
  assert.match(body, /\[\[other-topic\]\]/u);
  assert.match(body, /Updated detail/u);
  const index = show(f, ref, 'wiki/index.md');
  assert.equal((index.match(/\[\[existing-topic\]\]/gu) ?? []).length, 1);
});

const token = () => `ghp_${'aZ3kQ9xLm2PvR7tWc5YbN8dFhJ4sUe6GoXi1'}`;

test('a planted token in the page or the PR text is refused with nothing pushed', { skip }, async () => {
  for (const where of ['page', 'summary']) {
    const f = await setup();
    const page = await source(f, where === 'page' ? `${PAGE}\nkey = ${token()}\n` : PAGE);
    const before = cloneState(f);
    const r = promote(f, page, where === 'summary' ? ['--summary', `leaked ${token()}`] : []);
    assert.equal(r.status, 5, `${where}: ${r.stderr}${r.stdout}`);
    assert.deepEqual(remoteBranches(f), [], `${where}: nothing pushed`);
    assert.equal(git(f.clone, ['branch', '--list', 'promote/*']), '', `${where}: no local branch left`);
    assert.doesNotMatch(r.stdout + r.stderr, new RegExp(token().slice(4, 20), 'u'), 'secret not echoed');
    assert.deepEqual(cloneState(f), before);
  }
});

const originId = (f, tier) => sh(S('origin-id.sh'), ['--tier', tier, '--source-repo', f.proj], { cwd: f.base }).stdout.trim();

test('an engagement-origin repo stays out of the stamp, PR and commit; its bare name may stay in the page', { skip }, async () => {
  const f = await setup();
  const page = await source(f);
  const origin = originId(f, 'engagement');
  assert.match(origin, /^engagement:[0-9a-f]{12}$/u);
  // --source-repo is derived from the page's repository when not passed.
  const r = promote(f, page, ['--origin-tier', 'engagement', '--origin', origin]);
  assert.equal(r.status, 0, r.stderr + r.stdout);
  const ref = `promote/${DAY}-s1`;
  const haystack = [
    r.stdout, r.stderr, show(f, ref, 'wiki/topics/tls-order.md'), show(f, ref, 'wiki/log.md'), show(f, ref, 'wiki/index.md'),
    await readFile(join(f.fake, 'pr-body.md'), 'utf8'), await readFile(join(f.fake, 'pr-title.txt'), 'utf8'),
    git(f.forge, ['log', '--format=%B%an%ae', ref]), ref, await readFile(join(f.fake, 'calls.log'), 'utf8'),
  ].join('\n');
  assert.doesNotMatch(haystack, /acme-secret-client|client-example/u);
  assert.match(show(f, ref, 'wiki/topics/tls-order.md'), new RegExp(`origin: ${origin}`, 'u'));

  // Without --origin the helper's value is used.
  const f3 = await setup();
  const p3 = await source(f3);
  const auto = promote(f3, p3, ['--origin-tier', 'engagement', '--origin', '']);
  assert.equal(auto.status, 0, auto.stderr);
  assert.match(show(f3, `promote/${DAY}-s1`, 'wiki/topics/tls-order.md'), new RegExp(`origin: ${originId(f3, 'engagement')}`, 'u'));

  // Client names stay in the org hub: the source repo's bare name in the page passes the scan.
  const f4 = await setup();
  const named = await source(f4, `${PAGE}\nFrom the acme-secret-client codebase.\n`);
  const r4 = promote(f4, named, ['--origin-tier', 'engagement', '--origin', originId(f4, 'engagement')]);
  assert.equal(r4.status, 0, r4.stderr + r4.stdout);
  assert.match(show(f4, `promote/${DAY}-s1`, 'wiki/topics/tls-order.md'), /acme-secret-client codebase/u);

  // The source repo's full remote path is still caught by the automatic deny list (source repo derived).
  const f2 = await setup();
  const leaky = await source(f2, `${PAGE}\nSee git.client-example.test/acme-secret-client for the code.\n`);
  const r2 = promote(f2, leaky, ['--origin-tier', 'engagement', '--origin', originId(f2, 'engagement')]);
  assert.equal(r2.status, 5, r2.stderr);
  assert.deepEqual(remoteBranches(f2), []);
  assert.match(r2.stderr, /restricted name/u);
  assert.doesNotMatch(r2.stdout + r2.stderr, /acme-secret-client/u);

  // An SSH remote is normalised to host/path, so the https-style path in a page is still caught.
  const f5 = await setup();
  git(f5.proj, ['remote', 'set-url', 'origin', 'ssh://git@GIT.client-example.test:22/acme-secret-client.GIT']);
  const viaSsh = await source(f5, `${PAGE}\nSee https://git.client-example.test/acme-secret-client for the code.\n`);
  const r5 = promote(f5, viaSsh, ['--origin-tier', 'engagement', '--origin', originId(f5, 'engagement')]);
  assert.equal(r5.status, 5, r5.stderr);
  assert.match(r5.stderr, /restricted name/u);
  for (const remote of ['git@git.client-example.test:acme-secret-client.git', 'git+ssh://git@git.client-example.test/acme-secret-client']) {
    git(f5.proj, ['remote', 'set-url', 'origin', remote]);
    assert.equal(promote(f5, viaSsh, ['--origin-tier', 'engagement', '--origin', originId(f5, 'engagement')]).status, 5, remote);
  }

  // A non-opaque or foreign origin for a non-org source is refused, local included.
  for (const tier of ['engagement', 'restricted', 'client-shared', 'local']) {
    const bad = promote(f2, leaky, ['--origin-tier', tier, '--origin', 'git.client-example.test/acme/acme-secret-client']);
    assert.equal(bad.status, 4, tier);
    const wrong = promote(f2, leaky, ['--origin-tier', tier, '--origin', `${tier === 'local' ? 'restricted' : tier}:${'0'.repeat(12)}`]);
    assert.equal(wrong.status, 4, `${tier} foreign digest`);
  }
  // --origin-tier has no default.
  const noTier = sh(S('promote.sh'), ['--runtime', runtime, '--clone', f2.clone, '--page', leaky, '--session-id', 's9', '--forge', 'github', '--repo', 'org/hub',
    '--origin', 'github.com/org/proj', '--actor', 'tester', '--attest-flow'], { cwd: f2.base, env: { FAKE_DIR: f2.fake, PATH: `${join(f2.fake, 'bin')}:${process.env.PATH}`, GH_TOKEN: 'tok' } });
  assert.equal(noTier.status, 2);
  assert.match(noTier.stderr, /origin-tier/u);
  assert.deepEqual(remoteBranches(f2), []);
});

test('origin-id is deterministic, salted per machine, and keeps a 0600 salt file', { skip }, async () => {
  const f = await setup();
  const a = originId(f, 'engagement');
  assert.equal(originId(f, 'engagement'), a, 'stable across runs');
  assert.notEqual(originId(f, 'restricted').slice(-12) === a.slice(-12), false, 'same identity, same digest across tiers');
  assert.equal(originId(f, 'local').split(':')[0], 'restricted', 'local is stamped as restricted');
  const salt = join(configDir, 'promotion-origin-salt');
  assert.equal((await stat(salt)).mode & 0o777, 0o600);
  // A different salt gives a different digest; the digest is not a bare hash of the identity.
  const other = await mkdtemp(join(tmpdir(), 'loam-hubp-salt-'));
  bases.push(other);
  const r = sh(S('origin-id.sh'), ['--tier', 'engagement', '--source-repo', f.proj], { cwd: f.base, env: { LOAM_CONFIG_DIR: other } });
  assert.notEqual(r.stdout.trim(), a);
  const plain = createHash('sha256').update('git.client-example.test/acme-secret-client').digest('hex').slice(0, 12);
  assert.notEqual(a.slice(-12), plain);
  // A fresh clone URL spelling of the same repository gives the same identity.
  git(f.proj, ['remote', 'set-url', 'origin', 'git@GIT.client-example.test:acme-secret-client.git']);
  assert.equal(originId(f, 'engagement'), a);
  assert.equal(sh(S('origin-id.sh'), ['--tier', 'public', '--source-repo', f.proj], { cwd: f.base }).status, 2);
});

test('a passed --source-repo must contain the page, and an existing salt is re-restricted to 0600', { skip }, async () => {
  const f = await setup();
  const page = await source(f);
  const other = join(f.base, 'other-repo');
  await mkdir(other, { recursive: true });
  git(other, ['init', '-q', '-b', 'main']);
  const r = promote(f, page, ['--origin-tier', 'engagement', '--origin', '', '--source-repo', other]);
  assert.equal(r.status, 4, r.stderr);
  assert.match(r.stderr, /does not contain the page/u);
  assert.deepEqual(remoteBranches(f), []);

  originId(f, 'engagement');
  const salt = join(configDir, 'promotion-origin-salt');
  await chmod(salt, 0o644);
  originId(f, 'engagement');
  assert.equal((await stat(salt)).mode & 0o777, 0o600);
  // A local source's PR flow-rule field says restricted, like the stamp.
  const lr = promote(f, page, ['--origin-tier', 'local', '--origin', '']);
  assert.equal(lr.status, 0, lr.stderr);
  const pr = await readFile(join(f.fake, 'pr-body.md'), 'utf8');
  assert.match(pr, /Flow rule applied for restricted to org/u);
  assert.match(show(f, `promote/${DAY}-s1`, 'wiki/topics/tls-order.md'), /origin: restricted:[0-9a-f]{12}/u);
});

test('PR text never carries flattened link targets (paths, restricted names)', { skip }, async () => {
  const f = await setup();
  const page = await source(f, `# Links page\n\nSee [note](../../notes/x.md), [file](/home/u/clients/c/n.md), [[Restricted Commercial Terms]] and [[existing-topic]].\n`, 'links-page.md');
  const r = promote(f, page);
  assert.equal(r.status, 0, r.stderr + r.stdout);
  const pr = await readFile(join(f.fake, 'pr-body.md'), 'utf8');
  for (const leak of ['notes/x.md', '/home/u', 'clients/c', 'Restricted Commercial Terms']) {
    assert.ok(!pr.includes(leak), `${leak} not in PR body`);
    assert.ok(!(await readFile(join(f.fake, 'pr-title.txt'), 'utf8')).includes(leak));
  }
  assert.match(pr, /3 link\(s\)/u);
  assert.match(r.stdout, /Restricted Commercial Terms/u);
});

test('source front matter is allowlisted and values with links or paths are refused', { skip }, async () => {
  const f = await setup();
  const page = await source(f, `---\ntitle: "Front matter page"\ntype: topic\ntags:\n  - tls\n  - trust\ncreated: 2026-11-01\nsources: /home/u/clients/c/raw.md\nrelated: "[[x]]"\nowner: someone\nprovenance:\n  - origin: legacy\n---\n\n# Front matter page\n\nBody.\n`, 'fm-page.md');
  const r = promote(f, page);
  assert.equal(r.status, 0, r.stderr + r.stdout);
  const body = show(f, `promote/${DAY}-s1`, 'wiki/topics/fm-page.md');
  const fm = body.split('---')[1];
  for (const gone of ['sources', 'related', 'owner', '/home/u', '[[x]]', 'origin: legacy']) assert.ok(!fm.includes(gone), `${gone} dropped`);
  assert.match(fm, /title: "Front matter page"/u);
  assert.match(fm, /tags:\n  - tls/u);
  assert.match(fm, /created: 2026-11-01/u);
  assert.equal((fm.match(/- origin:/gu) ?? []).length, 1, 'only the new stamp');

  for (const bad of ['title: "See [[secret-page]]"', 'tags:\n  - ../../notes/x', 'type: "https://example.test/x"']) {
    const f2 = await setup();
    const p = await source(f2, `---\n${bad}\n---\n\n# Bad\n\nBody.\n`, 'bad-fm.md');
    const rr = promote(f2, p);
    assert.equal(rr.status, 4, `${bad}: ${rr.stderr}`);
    assert.deepEqual(remoteBranches(f2), []);
  }
});

test('the pinned gitleaks config is byte-identical to the ingest skill copy', async () => {
  const a = await readFile(join(SKILL, 'scripts', 'gitleaks-pinned.toml'));
  const b = await readFile(join(root, 'skills', 'loam-memory', 'loam-ingesting-codebase', 'scripts', 'gitleaks-pinned.toml'));
  assert.ok(a.equals(b));
});

test('public, engagement-tier, client-host, unconfirmed and wrong-identity targets are refused', { skip }, async () => {
  const f = await setup();
  const page = await source(f);
  const before = cloneState(f);
  const cases = [
    ['public repo', [], { FAKE_GH_VISIBILITY: 'PUBLIC' }],
    ['engagement tier', ['--hub-tier', 'engagement'], {}],
    ['restricted tier', ['--hub-tier', 'restricted'], {}],
    ['client host', ['--deny-host', 'forge'], {}],
    ['wrong identity', [], { FAKE_GH_LOGIN: 'someone-else' }],
    ['no token', [], { GH_TOKEN: '' }],
  ];
  for (const [label, extra, env] of cases) {
    const r = promote(f, page, extra, { env });
    assert.equal(r.status, 3, `${label}: ${r.stderr}${r.stdout}`);
    assert.deepEqual(remoteBranches(f), [], label);
  }
  // A confirmed remote must match a configured org hub.
  const args = ['--runtime', runtime, '--clone', f.clone, '--page', page, '--session-id', 's1', '--forge', 'github', '--repo', 'org/hub',
    '--hub-source', 'confirmed', '--origin', 'github.com/org/proj', '--origin-tier', 'org', '--actor', 'tester', '--attest-flow'];
  const r = sh(S('promote.sh'), args, { cwd: f.base, env: { FAKE_DIR: f.fake, PATH: `${join(f.fake, 'bin')}:${process.env.PATH}`, GH_TOKEN: 'tok' } });
  assert.equal(r.status, 3);
  assert.deepEqual(cloneState(f), before);
  assert.doesNotMatch(await readFile(join(f.fake, 'calls.log'), 'utf8').catch(() => ''), /pr create|auth switch/u);
});

test('azure devops binding checks the _git remote, visibility and the PAT identity, then opens the PR', { skip }, async () => {
  const f = await setup();
  const page = await source(f);
  // An Azure DevOps style remote URL that still resolves to the local bare forge.
  const adoDir = join(f.base, 'ado', 'proj', '_git');
  await mkdir(adoDir, { recursive: true });
  await symlink(f.forge, join(adoDir, 'hub'));
  const adoArgs = (extra = []) => [
    '--runtime', runtime, '--clone', f.clone, '--page', page, '--session-id', 's1', '--forge', 'ado',
    '--org', 'https://dev.azure.example.test/org', '--project', 'proj', '--repository', 'hub', '--hub-source', 'registry',
    '--origin', 'github.com/org/proj', '--origin-tier', 'org', '--actor', 'tester', '--expect-identity', 'tester@example.invalid', '--attest-flow', ...extra,
  ];
  const env = { FAKE_DIR: f.fake, PATH: `${join(f.fake, 'bin')}:${process.env.PATH}`, AZURE_DEVOPS_EXT_PAT: 'pat' };
  // The plain clone remote has no proj/_git/hub path: refused.
  assert.equal(sh(S('promote.sh'), adoArgs(), { cwd: f.base, env }).status, 3);
  git(f.clone, ['remote', 'set-url', 'origin', join(adoDir, 'hub')]);
  const bad = sh(S('promote.sh'), adoArgs(), { cwd: f.base, env: { ...env, FAKE_AZ_VISIBILITY: 'public' } });
  assert.equal(bad.status, 3, bad.stderr);
  assert.match(bad.stderr, /not private/u);
  const wrong = sh(S('promote.sh'), adoArgs(), { cwd: f.base, env: { ...env, FAKE_AZ_USER: 'other@example.invalid' } });
  assert.equal(wrong.status, 3, wrong.stderr);
  assert.match(wrong.stderr, /expected identity/u);
  assert.deepEqual(remoteBranches(f), []);
  const noPat = sh(S('promote.sh'), adoArgs(), { cwd: f.base, env: { ...env, AZURE_DEVOPS_EXT_PAT: '' } });
  assert.equal(noPat.status, 3);
  const ok = sh(S('promote.sh'), adoArgs(), { cwd: f.base, env });
  assert.equal(ok.status, 0, ok.stderr + ok.stdout);
  assert.match(ok.stdout, /PR 42/u);
  const calls = await readFile(join(f.fake, 'calls.log'), 'utf8');
  // Identity from connectionData with the PAT as a Basic header read from a
  // file: never `devops invoke` (cloud orgs lack Location), never on argv.
  assert.match(calls, /rest --method get --url https:\/\/dev\.azure\.example\.test\/org\/_apis\/connectionData --skip-authorization-header --headers @/u);
  assert.doesNotMatch(calls, /devops invoke|OnBhdA/u);
  assert.equal(await readFile(join(f.fake, 'az-headers.json'), 'utf8'), '{"Authorization":"Basic OnBhdA=="}');
  assert.doesNotMatch(calls, /account show/u);
  assert.match(calls, /--description @/u, 'description passed by file');
  assert.deepEqual(remoteBranches(f), [`promote/${DAY}-s1`]);
});

test('a closed, unmerged PR stops the promotion and records the rejection on the source page', { skip }, async () => {
  const f = await setup();
  const page = await source(f);
  await writeFile(join(f.fake, 'prs.tsv'), `7\tCLOSED\tpromote/20260101-old\tPromote: TLS rung order tls-order\n`);
  const r = promote(f, page);
  assert.equal(r.status, 11, r.stderr);
  assert.deepEqual(remoteBranches(f), []);
  assert.match(await readFile(page, 'utf8'), /Hub promotion rejected: PR #7 was closed without merge/u);
  // Idempotent.
  promote(f, page);
  assert.equal(((await readFile(page, 'utf8')).match(/Hub promotion rejected/gu) ?? []).length, 1);
});

test('a match in an open PR amends that PR instead of opening another', { skip }, async () => {
  const f = await setup();
  const page = await source(f);
  const first = promote(f, page);
  assert.equal(first.status, 0, first.stderr);
  const branch = remoteBranches(f)[0];
  await writeFile(join(f.fake, 'prs.tsv'), `3\tOPEN\t${branch}\tPromote: TLS rung order tls-order\n`);
  await rm(join(f.fake, 'pr-body.md'), { force: true });
  await writeFile(page, PAGE.replace('Bundled roots', 'Bundled roots (revised)'));
  git(f.proj, ['commit', '-qam', 'revise']);
  const second = promote(f, page);
  assert.equal(second.status, 0, second.stderr + second.stdout);
  assert.match(second.stdout, /MODE new \(amends open PR #3\)|MODE amend \(amends open PR #3\)/u);
  assert.match(second.stdout, /PR #3 \(updated\)/u);
  assert.deepEqual(remoteBranches(f), [branch]);
  assert.equal(existsSync(join(f.fake, 'pr-body.md')), false, 'no second PR created');
  assert.match(show(f, branch, 'wiki/topics/tls-order.md'), /revised/u);
  assert.equal((show(f, branch, 'wiki/topics/tls-order.md').match(/- origin:/gu) ?? []).length, 2);
});

test('a session batches several pages on one branch', { skip }, async () => {
  const f = await setup();
  const a = await source(f, '# Alpha\n\nAlpha body.\n', 'alpha.md');
  const b = await source(f, '# Beta\n\nBeta body.\n', 'beta.md');
  assert.equal(promote(f, a).status, 0);
  await writeFile(join(f.fake, 'head.tsv'), '1\n');
  const r = promote(f, b);
  assert.equal(r.status, 0, r.stderr);
  const ref = `promote/${DAY}-s1`;
  assert.deepEqual(remoteBranches(f), [ref]);
  const files = git(f.forge, ['ls-tree', '-r', '--name-only', ref, 'wiki/topics']);
  assert.match(files, /alpha\.md/u);
  assert.match(files, /beta\.md/u);
  assert.match(r.stdout, /PR #1 \(updated\)/u);
});

test('restricted names and reformatted figures are refused', { skip }, async () => {
  const deny = async (f) => { const p = join(f.base, 'deny.txt'); await writeFile(p, '# restricted\nAcme Holdings\nfigure:12500\n'); return p; };
  for (const [label, text] of [
    ['name', `${PAGE}\nWe work with acme holdings.\n`],
    ['plain figure', `${PAGE}\nThe rate is 12500 per month.\n`],
    ['separators and symbol', `${PAGE}\nThe rate is $12,500.00.\n`],
    ['suffix', `${PAGE}\nThe rate is R12.5k.\n`],
    ['eu separator', `${PAGE}\nThe rate is 12.500.\n`],
  ]) {
    const f = await setup();
    const page = await source(f, text);
    const r = promote(f, page, ['--deny-file', await deny(f)]);
    assert.equal(r.status, 5, `${label}: ${r.stderr}`);
    assert.deepEqual(remoteBranches(f), [], label);
  }
  const f = await setup();
  const ok = await source(f, `${PAGE}\nThere are 125 nodes and version 1.2.0.\n`);
  assert.equal(promote(f, ok, ['--deny-file', await deny(f)]).status, 0);
  const g = await setup();
  const withId = await source(g, `${PAGE}\nFixed in abc12500def3456789abcdef0123456789abcdef.\n`);
  assert.equal(promote(g, withId, ['--deny-file', await deny(g)]).status, 0);
});

test('local-only spans, a stale runtime and non-wiki changes are refused with nothing pushed', { skip }, async () => {
  const f = await setup();
  const localOnly = await source(f, `${PAGE}\n<!-- loam:class c-payroll-notes local-only -->\nsecret rates\n<!-- /loam:class -->\n`);
  const r = promote(f, localOnly);
  assert.equal(r.status, 4, r.stderr);
  assert.deepEqual(remoteBranches(f), []);

  const stale = join(f.base, 'stale-loam');
  await writeFile(stale, '#!/usr/bin/env bash\necho "Usage: loam"\nexit 2\n');
  await chmod(stale, 0o755);
  const page = await source(f, PAGE.replace('TLS', 'TLS two'), 'tls-two.md');
  const args = ['--runtime', stale, '--clone', f.clone, '--page', page, '--session-id', 's2', '--forge', 'github', '--repo', 'org/hub',
    '--hub-source', 'registry', '--origin', 'github.com/org/proj', '--origin-tier', 'org', '--actor', 'tester', '--attest-flow'];
  const s = sh(S('promote.sh'), args, { cwd: f.base, env: { FAKE_DIR: f.fake, PATH: `${join(f.fake, 'bin')}:${process.env.PATH}`, GH_TOKEN: 'tok' } });
  assert.equal(s.status, 3, s.stderr);
  assert.match(s.stderr, /npx @scchearn\/loam setup/u);
  assert.deepEqual(remoteBranches(f), []);

  const noAttest = sh(S('promote.sh'), args.filter((a) => a !== '--attest-flow'), { cwd: f.base, env: { FAKE_DIR: f.fake, PATH: `${join(f.fake, 'bin')}:${process.env.PATH}`, GH_TOKEN: 'tok' } });
  assert.equal(noAttest.status, 4);
});

test('scan-promotion fails closed without a deny file match, gitleaks or a base', { skip }, async () => {
  const f = await setup();
  const out = sh(S('scan-promotion.sh'), ['--runtime', runtime, '--repo', f.clone, '--base', 'does-not-exist'], { cwd: f.base });
  assert.equal(out.status, 2);
  assert.match(out.stderr, /cannot resolve base/u);
  const noRuntime = sh(S('scan-promotion.sh'), ['--repo', f.clone, '--base', 'HEAD'], { cwd: f.base });
  assert.equal(noRuntime.status, 2);
  assert.match(noRuntime.stderr, /usage: scan-promotion\.sh --runtime/u);
  const clean = sh(S('scan-promotion.sh'), ['--runtime', runtime, '--repo', f.clone, '--base', 'HEAD'], { cwd: f.base });
  assert.equal(clean.status, 0, clean.stderr);
  // Without gitleaks on PATH the scan is blocked, never skipped.
  const bin = join(f.base, 'nogl-bin');
  await mkdir(bin, { recursive: true });
  for (const tool of ['bash', 'env', 'git', 'mktemp', 'rm', 'cp', 'grep', 'sed', 'awk', 'cat', 'dirname', 'basename', 'mkdir', 'head', 'sort', 'find', 'tr', 'cut']) {
    const found = spawnSync('which', [tool], { encoding: 'utf8' }).stdout.trim();
    if (found) await symlink(found, join(bin, tool)).catch(() => {});
  }
  const noGitleaks = spawnSync(join(bin, 'bash'), [S('scan-promotion.sh'), '--runtime', runtime, '--repo', f.clone, '--base', 'HEAD'], {
    cwd: f.base, encoding: 'utf8', env: cleanEnv({ PATH: bin }),
  });
  assert.equal(noGitleaks.status, 2, noGitleaks.stderr);
  assert.match(noGitleaks.stderr, /gitleaks is not installed/u);
});

// Two promotions branch from the same base; A is squash-merged first, B is rebased with reapply.
for (const union of [true, false]) {
  test(`squash A then reapply B keeps each page, index line and log entry once (${union ? 'union driver' : 'no driver'})`, { skip }, async () => {
    const f = await setup({ union });
    const a = await source(f, '# Alpha note\n\nAlpha body.\n', 'alpha-note.md');
    const b = await source(f, '# Beta note\n\nBeta body.\n', 'beta-note.md');
    assert.equal(promote(f, a, ['--session-id', 'sa']).status, 0);
    // promote defaults the session from the first --session-id; the later flag wins in the fixture helper below.
    const rb = sh(S('promote.sh'), ['--runtime', runtime, '--clone', f.clone, '--page', b, '--session-id', 'sb', '--forge', 'github', '--repo', 'org/hub',
      '--hub-source', 'registry', '--origin', 'github.com/org/proj', '--origin-tier', 'org', '--actor', 'tester', '--attest-flow'],
    { cwd: f.base, env: { FAKE_DIR: f.fake, PATH: `${join(f.fake, 'bin')}:${process.env.PATH}`, GH_TOKEN: 'tok' } });
    assert.equal(rb.status, 0, rb.stderr);
    const branches = remoteBranches(f);
    assert.equal(branches.length, 2, branches.join());
    const [brA, brB] = [branches.find((x) => x.endsWith('-sa')), branches.find((x) => x.endsWith('-sb'))];

    // Squash-merge A into main on the forge.
    const merger = join(f.base, 'merger');
    git(f.base, ['clone', '-q', f.forge, merger]);
    git(merger, ['merge', '--squash', `origin/${brA}`]);
    git(merger, ['commit', '-q', '-m', 'squash A']);
    git(merger, ['push', '-q', 'origin', 'main']);

    const before = cloneState(f);
    const r = sh(S('reapply.sh'), ['--clone', f.clone, '--branch', brB, '--runtime', runtime, '--push'], { cwd: f.base, env: {} });
    assert.equal(r.status, 0, r.stderr + r.stdout);
    assert.deepEqual(cloneState(f), before, 'clone untouched by reapply');

    const main = git(f.forge, ['rev-parse', 'main']);
    git(f.forge, ['merge-base', '--is-ancestor', main, brB]);
    const index = show(f, brB, 'wiki/index.md');
    const log = show(f, brB, 'wiki/log.md');
    for (const stem of ['alpha-note', 'beta-note']) {
      assert.equal((index.match(new RegExp(`\\[\\[${stem}\\]\\]`, 'gu')) ?? []).length, 1, `index ${stem}`);
      assert.equal((log.match(new RegExp(`promote \\| ${stem} `, 'gu')) ?? []).length, 1, `log ${stem}`);
      assert.equal(git(f.forge, ['ls-tree', '-r', '--name-only', brB, 'wiki/topics']).split('\n').filter((l) => l.endsWith(`${stem}.md`)).length, 1);
    }
    assert.match(index, /\[\[existing-topic\]\]/u);
    // The stamp survives and the rebased branch still lints clean.
    assert.match(show(f, brB, 'wiki/topics/beta-note.md'), /trust_tier_at_promotion: asserted/u);
  });
}

test('reapply stops on a page that both sides changed instead of dropping either', { skip }, async () => {
  const f = await setup();
  const a = await source(f, '# Existing topic\n\nSee [[other-topic]]. A change.\n', 'existing-topic.md');
  assert.equal(promote(f, a, ['--session-id', 'sa']).status, 0);
  const brA = remoteBranches(f)[0];
  // A second promotion branch, hand-made from the same base, edits the same page.
  const merger = join(f.base, 'merger');
  git(f.base, ['clone', '-q', f.forge, merger]);
  const brB = 'promote/20260101-sb';
  git(merger, ['checkout', '-q', '-b', brB, 'origin/main']);
  const pagePath = join(merger, 'wiki', 'topics', 'existing-topic.md');
  await writeFile(pagePath, (await readFile(pagePath, 'utf8')).replace('See [[other-topic]].', 'See [[other-topic]]. B change.'));
  git(merger, ['commit', '-qam', 'B edit']);
  git(merger, ['push', '-q', 'origin', brB]);
  git(merger, ['checkout', '-q', 'main']);
  git(merger, ['merge', '--squash', `origin/${brA}`]);
  git(merger, ['commit', '-q', '-m', 'squash A']);
  git(merger, ['push', '-q', 'origin', 'main']);
  const tip = git(f.forge, ['rev-parse', brB]);
  const r = sh(S('reapply.sh'), ['--clone', f.clone, '--branch', brB, '--runtime', runtime, '--push'], { cwd: f.base });
  assert.equal(r.status, 6, r.stderr);
  assert.equal(git(f.forge, ['rev-parse', brB]), tip, 'remote branch unchanged');
  assert.equal(git(f.clone, ['worktree', 'list']).split('\n').length, 1);
  assert.equal(git(f.clone, ['branch', '--list', 'reapply-tmp-*']), '');
});

test('amend reports removed lines, and reapply without --push is a dry run that rescans', { skip }, async () => {
  const f = await setup();
  const page = await source(f, '# Existing topic\n\nShort.\n', 'existing-topic.md');
  const r = promote(f, page);
  assert.equal(r.status, 0, r.stderr);
  assert.match(r.stdout, /REMOVED 2 line\(s\) from the existing hub page/u);

  const brA = remoteBranches(f)[0];
  const tip = git(f.forge, ['rev-parse', brA]);
  const merger = join(f.base, 'merger');
  git(f.base, ['clone', '-q', f.forge, merger]);
  git(merger, ['checkout', '-q', 'main']);
  await put(join(merger, 'wiki', 'topics', 'unrelated.md'), `---\ntitle: "Unrelated"\n${stamp('c'.repeat(40))}---\n\n# Unrelated\n`);
  await writeFile(join(merger, 'wiki', 'index.md'), `${await readFile(join(merger, 'wiki', 'index.md'), 'utf8')}- [[unrelated]] — x\n`);
  git(merger, ['add', '-A']);
  git(merger, ['commit', '-q', '-m', 'unrelated']);
  git(merger, ['push', '-q', 'origin', 'main']);
  const dry = sh(S('reapply.sh'), ['--clone', f.clone, '--branch', brA, '--runtime', runtime], { cwd: f.base });
  assert.equal(dry.status, 0, dry.stderr);
  assert.equal(git(f.forge, ['rev-parse', brA]), tip, 'dry run leaves the remote branch alone');
  // The source-repo deny is re-applied: the page is clean, a deny file naming it blocks the dry run.
  const deny = join(f.base, 'deny.txt');
  await writeFile(deny, 'Short.\n');
  const blocked = sh(S('reapply.sh'), ['--clone', f.clone, '--branch', brA, '--runtime', runtime, '--deny-file', deny], { cwd: f.base });
  assert.equal(blocked.status, 5, blocked.stderr);
  const named = sh(S('reapply.sh'), ['--clone', f.clone, '--branch', brA, '--runtime', runtime, '--source-repo', f.proj], { cwd: f.base });
  assert.equal(named.status, 0, named.stderr);
  // --runtime is required: reapply always lints and the scan needs hub scan-paths.
  const bare = sh(S('reapply.sh'), ['--clone', f.clone, '--branch', brA], { cwd: f.base });
  assert.equal(bare.status, 2, bare.stderr);
  assert.match(bare.stderr, /--runtime <loam>/u);
});

// A runtime that predates `hub scan-paths`: everything else goes to the real runtime, and the
// unknown subcommand gets the old `run_hub` answer (usage on stderr, exit 1, the code of a finding).
async function oldRuntime(dir) {
  const file = join(dir, 'old-loam');
  await writeFile(file, `#!/usr/bin/env bash\nif [ "$1 $2" = "hub scan-paths" ]; then echo "Usage:" >&2; echo "  loam hub sync" >&2; exit 1; fi\nexec "${runtime}" "$@"\n`);
  await chmod(file, 0o755);
  return file;
}

test('a home-directory path in the page is refused by prepare-page with nothing pushed', { skip }, async () => {
  const f = await setup();
  const page = await source(f, `${PAGE}\nThe connector config sits in /home/jdoe/work/app/config.toml.\n`);
  const before = cloneState(f);
  const r = promote(f, page);
  assert.equal(r.status, 5, r.stderr + r.stdout);
  assert.match(r.stderr, /HUB009 wiki\/topics\/tls-order\.md:\d+ \/home\/<user>/u, 'tree-relative file, line and kind');
  assert.doesNotMatch(r.stdout + r.stderr, /jdoe|work\/app|loam-hubp-/u, 'neither the path nor the temp tree is echoed');
  assert.deepEqual(remoteBranches(f), []);
  assert.deepEqual(cloneState(f), before);
});

test('a home path already in the hub log blocks every promotion until it is cleaned', { skip }, async () => {
  const f = await setup();
  await writeFile(join(f.seed, 'wiki', 'log.md'), '# Log\n\n## [2026-01-01] note | setup\nCloned into ~/work/hub.\n');
  git(f.seed, ['commit', '-qam', 'old log']);
  git(f.seed, ['push', '-q', 'origin', 'main']);
  const page = await source(f);
  const r = promote(f, page);
  assert.equal(r.status, 5, r.stderr + r.stdout);
  assert.match(r.stderr, /HUB009 wiki\/log\.md:4 ~\//u);
  assert.deepEqual(remoteBranches(f), []);
});

test('a home-directory path in the summary is refused with nothing pushed', { skip }, async () => {
  const f = await setup();
  const page = await source(f);
  const r = promote(f, page, ['--summary', 'see ~/work/app for the setup']);
  assert.equal(r.status, 5, r.stderr + r.stdout);
  assert.doesNotMatch(r.stdout + r.stderr, /work\/app/u);
  assert.deepEqual(remoteBranches(f), []);
});

test('scan-promotion blocks home paths in PR text, branch names and commit messages', { skip }, async () => {
  const f = await setup();
  const scan = (args) => sh(S('scan-promotion.sh'), ['--runtime', runtime, '--repo', f.clone, '--base', 'HEAD', ...args], { cwd: f.base });
  const text = async (name, body) => { const p = join(f.base, name); await writeFile(p, body); return p; };

  const clean = scan(['--text', await text('clean.md', 'Adds the TLS note. Paths: <path>, ~/.config/loam, /home/runner/work.\n'), '--branch', 'promote/20260101-s1']);
  assert.equal(clean.status, 0, clean.stderr);
  assert.match(clean.stdout, /SCAN CLEAN/u);

  const body = scan(['--text', await text('title.txt', 'TLS note\n'), '--text', await text('body.md', 'Summary\n\nsee ~/work/app\n')]);
  assert.equal(body.status, 1, body.stderr);
  assert.match(body.stderr, /FINDING: local home path in text-2\.txt/u);
  assert.doesNotMatch(body.stderr + body.stdout, /work\/app|loam-pscan|HUB009/u, 'neither the path nor the temp file is echoed');

  const branch = scan(['--branch', 'promote/C:/Users/jdoe/x']);
  assert.equal(branch.status, 1, branch.stderr);
  assert.match(branch.stderr, /FINDING: local home path in branch\.txt/u);
  assert.doesNotMatch(branch.stderr, /jdoe/u);

  const before = git(f.clone, ['rev-parse', 'HEAD']);
  git(f.clone, ['commit', '-q', '--allow-empty', '-m', 'notes', '-m', 'copied from /Users/jdoe/src/app']);
  const commit = sh(S('scan-promotion.sh'), ['--runtime', runtime, '--repo', f.clone, '--base', before], { cwd: f.base });
  assert.equal(commit.status, 1, commit.stderr);
  assert.match(commit.stderr, /FINDING: local home path in commit-messages/u);
  assert.doesNotMatch(commit.stderr, /jdoe/u);
});

test('a runtime without hub scan-paths blocks the scan and the promotion', { skip }, async () => {
  const f = await setup();
  const old = await oldRuntime(f.base);
  const scan = sh(S('scan-promotion.sh'), ['--runtime', old, '--repo', f.clone, '--base', 'HEAD'], { cwd: f.base });
  assert.equal(scan.status, 2, scan.stderr);
  assert.match(scan.stderr, /BLOCKED: runtime refused 'hub scan-paths': run npx @scchearn\/loam setup/u);
  assert.doesNotMatch(scan.stderr, /FINDING/u, 'a refusal is not reported as a finding');

  const page = await source(f);
  const before = cloneState(f);
  const args = ['--runtime', old, '--clone', f.clone, '--page', page, '--session-id', 's1', '--forge', 'github', '--repo', 'org/hub',
    '--hub-source', 'confirmed', '--org-hub', 'org/hub', '--origin', 'github.com/org/proj', '--origin-tier', 'org', '--actor', 'tester', '--attest-flow'];
  const r = sh(S('promote.sh'), args, { cwd: f.base, env: { FAKE_DIR: f.fake, PATH: `${join(f.fake, 'bin')}:${process.env.PATH}`, GH_TOKEN: 'tok' } });
  // prepare-page asks for hub scan-paths first, so the refusal stops the run before the scan.
  assert.equal(r.status, 3, r.stderr + r.stdout);
  assert.match(r.stderr, /runtime refused 'hub scan-paths': run npx @scchearn\/loam setup/u);
  assert.deepEqual(remoteBranches(f), []);
  assert.deepEqual(cloneState(f), before);
});

test('the skill ships a ps1 twin per script, a reading pointer and no private paths', { skip: false }, async () => {
  const scripts = await readdir(join(SKILL, 'scripts'));
  for (const name of ['prepare-page', 'promote', 'reapply', 'scan-promotion', 'origin-id']) {
    assert.ok(scripts.includes(`${name}.sh`) && scripts.includes(`${name}.ps1`), `${name} has .sh and .ps1`);
  }
  const text = await readFile(join(SKILL, 'SKILL.md'), 'utf8');
  assert.match(text, /^name: loam::promoting-to-hub$/mu);
  assert.match(text, /loam-using\/references\/hubs\.md` `## Reading hub pages`/u);
  assert.match(text, /powershell\.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File/u);
  assert.match(text, /npx @scchearn\/loam setup/u);
  assert.match(text, /`<native-runtime-command> hub scan-paths <file>` must be accepted/u);
  assert.match(text, /Never promote a local path/u);
  assert.match(await readFile(join(SKILL, 'references', 'forge-prs.md'), 'utf8'), /HUB009[^\n]*`hub scan-paths`/u);
  // A pre-1.4.0 runtime is refused inside prepare-page, so promote exits 3, not the scan's 2.
  assert.match(await readFile(join(SKILL, 'references', 'forge-prs.md'), 'utf8'), /^\| 3 \|[^\n]*`hub scan-paths`/mu);
  for (const name of ['scan-promotion.ps1', 'reapply.ps1', 'promote.ps1']) {
    const ps = await readFile(join(SKILL, 'scripts', name), 'utf8');
    assert.match(ps, /Runtime = \$Runtime|\$Runtime hub scan-paths/u, `${name} passes the runtime to the scan`);
  }
  assert.match(await readFile(join(SKILL, 'scripts', 'scan-promotion.ps1'), 'utf8'), /Usage:\|unknown subcommand/u);
  assert.ok(text.split('\n').length < 500);
  for (const file of [text, await readFile(join(SKILL, 'references', 'forge-prs.md'), 'utf8')]) {
    assert.doesNotMatch(file, /\b(plans|specs|goals)\/|\/home\//u);
  }
  for (const name of scripts.filter((n) => n.endsWith('.ps1'))) {
    const ps = await readFile(join(SKILL, 'scripts', name), 'utf8');
    assert.doesNotMatch(ps, /\bpwsh\b/u);
  }
});
