import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { cpSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const skeleton = join(root, 'docs/hub/templates/skeleton');
const promote = join(root, 'skills/loam-memory/loam-promoting-to-hub/scripts/promote.sh');
const setup = readFileSync(join(root, 'docs/hub-setup.md'), 'utf8');
const review = readFileSync(join(root, 'docs/hub-review.md'), 'utf8');
const template = readFileSync(join(skeleton, '.github/pull_request_template.md'), 'utf8');
const runtime = join(root, 'target/release', process.platform === 'win32' ? 'loam.exe' : 'loam');

// Every inherited GIT_* variable is dropped so a pre-commit hook cannot point fixtures at the real repo.
function hermeticEnv(extra = {}) {
  const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !k.startsWith('GIT_')));
  return { ...env, GIT_CONFIG_NOSYSTEM: '1', LOAM_WORKSPACES: 'off', ...extra };
}

function withTemp(fn) {
  const dir = mkdtempSync(join(tmpdir(), 'loam-hubskel-'));
  try {
    return fn(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

test('skeleton ships the required files and ignore rules', () => {
  for (const f of ['wiki/index.md', 'wiki/log.md', 'AGENTS.md', '.gitignore', '.loam-hub.json', '.github/pull_request_template.md']) {
    assert.ok(existsSync(join(skeleton, f)), f);
  }
  const ignore = readFileSync(join(skeleton, '.gitignore'), 'utf8').split('\n');
  assert.ok(ignore.includes('/wiki/checkpoints/'));
  assert.ok(ignore.includes('/code/'));
  JSON.parse(readFileSync(join(skeleton, '.loam-hub.json'), 'utf8'));
});

test('skeleton text is generic and carries no local paths', () => {
  for (const text of [template, setup, review, readFileSync(join(skeleton, 'AGENTS.md'), 'utf8')]) {
    assert.doesNotMatch(text, /\/home\/|plans\/|specs\/|goals\//);
    assert.doesNotMatch(text, /pwsh/);
  }
});

test('setup guide and skeleton describe user-kept client clones, not sync-made ones', () => {
  const agents = readFileSync(join(skeleton, 'AGENTS.md'), 'utf8');
  assert.match(agents, /hub code add <path>/);
  assert.doesNotMatch(agents, /`loam hub/, 'the runtime is never on PATH: name it as <native-runtime-command>');
  assert.match(agents, /never into the client repo/);
  assert.match(agents, /HUB009/);
  assert.match(setup, /^### Client code repos$/m);
  assert.match(setup, /hub code add <path> \[--link <url>\] \[--hub <collection>\]/);
  assert.match(setup, /never makes, updates or deletes a copy/);
  assert.match(setup, /`code_clone_inside`/);
  assert.match(setup, /`legacy_clone`/);
  assert.doesNotMatch(setup, /<hub>:<url>|pending client (code )?links/, 'retired link accepts are gone');
  assert.match(setup, /hub sync \[--dry-run\] \[--accept <collection-or-repo-id>@<full-oid>\]\.\.\. /);
  // Re-pinning to 1.4.0 turns on HUB009: clean existing hits first, index.md and log.md above all.
  assert.match(setup, /unscoped `<native-runtime-command> lint --only hub <clone>` and clean every HUB009 hit/);
  assert.match(setup, /`wiki\/index\.md` and `wiki\/log\.md`/);
});

test('PR template headings are filled by the promote script field matcher', () => {
  const src = readFileSync(promote, 'utf8');
  const fn = src.match(/^fill\(\) \{\n[\s\S]*?^\}\n/m);
  assert.ok(fn, 'fill() found in promote.sh');
  const expected = {
    Summary: /\(amend\)\./,
    Provenance: /^Origin /,
    'Flow rule': /^Flow rule applied/,
    'Client detail': /^Client-identifying/,
    Links: /flattened/,
    'Protected paths': /^No protected paths/,
    Secrets: /^gitleaks/,
  };
  const headings = template.split('\n').filter((l) => l.startsWith('## ')).map((l) => l.slice(3));
  assert.deepEqual(headings, Object.keys(expected));
  assert.match(template, /^- \[ \] /m);
  // Single-line comments are skipped by the script; multi-line ones would leak into the body.
  assert.doesNotMatch(template, /<!--(?:(?!-->)[^\n])*\n/);
  for (const h of headings) {
    const script = `${fn[0]}\nmode=amend summary=S origin=o rev12=r actor=a tier=t origin_tier=e nflat=1 files=f\nfill "$1"`;
    const r = spawnSync('bash', ['-c', script, 'bash', `## ${h}`], { encoding: 'utf8', env: hermeticEnv() });
    assert.equal(r.status, 0, r.stderr);
    assert.match(r.stdout, expected[h], `${h}: ${r.stdout}`);
  }
});

test('setup guide names the gate checks and every forge setting loam hub check asserts', () => {
  const lower = setup.toLowerCase();
  const settings = {
    'classic protection': 'classic branch protection',
    'enforce_admins': 'enforce_admins',
    'no bypass actors': 'no bypass actors',
    'pr required': 'require a pull request',
    'code-owner review': 'code owners',
    'dismiss stale': 'dismiss stale',
    'last-push approval': 'last-push approval',
    'checks pinned to actions app': 'github actions app',
    'strict up to date': 'up to date',
    'no force push': 'force push',
    'deletion': 'deletions',
    'codeowners errors': 'codeowners/errors',
    'star rule': '`*` rule',
    'forks disabled': 'forks disabled',
    'delete branch on merge': 'delete head branches on merge',
    'ado reviewers': 'minimum number of reviewers',
    'ado pusher cannot approve': 'Prohibit the most recent pusher from approving their own changes',
    'ado requestors': 'Allow requestors to approve their own changes',
    'ado wait or reject': 'Allow completion even if some reviewers vote to wait or reject',
    'ado reset votes exact': 'Reset all code reviewer votes',
    'ado expiration': 'Immediately when <branch> is updated',
    'ado definition name': 'definition name',
    'ado force push': 'Force push (rewrite history, delete branches and tags)',
    'ado build service pr': 'Contribute to pull requests',
    'ado full-history schedule': 'scheduled pipeline',
    'gh ruleset active': 'enforcement status Active',
    'gh repo admin bypass': 'Repository admin role',
    'gh classic bypass': 'Do not allow bypassing the above settings',
    'gh classic actors': 'Allow specified actors to bypass required pull requests',
    'gh workflow perms': 'workflow permissions read-only',
    'gh create approve prs': 'Allow GitHub Actions to create and approve pull requests',
    'gh push ruleset': 'Restrict file paths',
    'stakes-line mode': '"mode": "stakes-line"',
    'ado required build': 'build validation',
    'ado path policy': 'path policy',
    'ado bypass policies': 'bypass policies',
    'gh base permission': 'no permission',
    'private not internal': 'not internal',
    'org and enterprise owners': 'enterprise owners',
    'security managers': 'security managers',
    'custom roles': 'custom roles',
    'nested teams': 'nested teams',
    'outside collaborators': 'outside collaborators',
    invitations: 'invitations',
    'deploy keys': 'deploy keys',
    'app installations': 'app installations',
    'actions secrets names only': 'actions secrets',
    'ado dedicated project': 'dedicated project',
    'ado readers contributors': 'readers and contributors',
    'ado inheritance': 'inheritance',
    pca: 'project collection administrators',
    'build service': 'build service identities',
    repov2: 'repov2',
    'group expansion': 'group expansion',
    'entra unknown': 'entra groups',
    'ci pivot': 'ci-pivot',
    'no pipelines in restricted project': 'no pipelines in that project',
    'protected-path rule': 'protected-path rule',
    'check.json': 'check.json',
    'redaction': '--verbose',
    json: '--json',
    'allow unknown': '--allow-unknown',
  };
  for (const [name, needle] of Object.entries(settings)) {
    assert.ok(lower.includes(needle.toLowerCase()), `${name}: missing "${needle}"`);
  }
  for (const name of ['loam-hub-gate', 'loam-hub-full-history-scan', 'loam hub check']) {
    assert.ok(setup.includes(name), name);
  }
});

test('setup guide covers rollback, offboarding, adoption and volume fallbacks; review matches template', () => {
  for (const h of ['## Rollback', '## Offboarding checklist', '## Duplicate-merge sweep', '## Volume fallbacks', '## Adopt an existing shared-context repo']) {
    assert.ok(setup.includes(h), h);
  }
  assert.match(setup, /origin: legacy/);
  assert.match(setup, /git revert/);
  for (const field of ['Summary', 'Flow rule', 'Client detail', 'Links', 'Provenance', 'Protected paths', 'Secrets']) {
    assert.ok(review.includes(`**${field}`) || review.includes(`**${field.toLowerCase()}`) || review.toLowerCase().includes(field.toLowerCase()), field);
  }
});

test('skeleton copied to a temp repo lints clean with --only hub and markdown', (t) => {
  if (!existsSync(runtime)) {
    t.skip(`runtime not built at ${runtime}; run cargo build --release -p loam`);
    return;
  }
  withTemp((dir) => {
    const cfg = join(dir, 'gitconfig');
    writeFileSync(cfg, '');
    const repo = join(dir, 'hub');
    cpSync(skeleton, repo, { recursive: true });
    const env = hermeticEnv({ GIT_CONFIG_GLOBAL: cfg, LOAM_CONFIG_DIR: join(dir, 'cfg'), HOME: dir, USERPROFILE: dir });
    const git = (...args) => {
      const r = spawnSync('git', ['-c', 'user.name=t', '-c', 'user.email=t@example.invalid', '-c', 'commit.gpgsign=false', '-c', 'core.autocrlf=false', '-c', 'core.hooksPath=', ...args], { cwd: repo, env, encoding: 'utf8' });
      assert.equal(r.status, 0, r.stderr);
    };
    git('init', '-q');
    git('add', '-A');
    git('commit', '-q', '-m', 'init');
    for (const only of ['hub', 'markdown']) {
      const r = spawnSync(runtime, ['lint', '--only', only, repo], { env, encoding: 'utf8' });
      assert.equal(r.status, 0, `${only}: ${r.stdout}${r.stderr}`);
    }
  });
});
