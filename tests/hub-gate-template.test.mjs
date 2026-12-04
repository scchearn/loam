import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync, existsSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';

// Assembled at runtime so secret scanners do not flag this test file itself.
const SECRET = `aws_access_key_id = ${'AKIA'}IOSFODNN7EXAMPLQ\naws_secret = "${'wJalrXUtnFEMI'}/K7MDENG/bPxRfiCYzq9fN3kLpT"\n`;

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const tpl = (name) => readFileSync(join(root, 'docs/hub/templates', name), 'utf8');
const gh = tpl('loam-hub-gate.yml');
const ado = tpl('azure-pipelines.yml');

// Job names are the exact required checks; docs/hub-setup.md (when present)
// must list the same names.
const GATE_NAME = 'loam-hub-gate';
const FULL_SCAN_NAME = 'loam-hub-full-history-scan';

const stripComments = (s) => s.split('\n').filter((l) => !/^\s*#/.test(l)).join('\n');
const ghBody = stripComments(gh);
const adoBody = stripComments(ado);

function tmp() {
  return mkdtempSync(join(tmpdir(), 'loam-hubgate-'));
}

// Drop every inherited GIT_* variable: under a pre-commit hook GIT_DIR and
// GIT_INDEX_FILE would otherwise point fixture git commands at the real repo.
function hermeticEnv(cfg) {
  const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !k.startsWith('GIT_')));
  return { ...env, GIT_CONFIG_GLOBAL: cfg, GIT_CONFIG_NOSYSTEM: '1' };
}

const GIT_FLAGS = ['-c', 'user.name=t', '-c', 'user.email=t@example.invalid', '-c', 'commit.gpgsign=false',
  '-c', 'core.autocrlf=false', '-c', 'core.hooksPath='];

function hermeticGit(dir, cfg) {
  const env = hermeticEnv(cfg);
  return (...args) => {
    const r = spawnSync('git', [...GIT_FLAGS, ...args], { cwd: dir, env, encoding: 'utf8' });
    assert.equal(r.status, 0, `git ${args.join(' ')}: ${r.stderr}`);
    return r.stdout.trim();
  };
}

test('github template: trigger, permissions, credentials, secrets', () => {
  assert.match(ghBody, /^on:\n\s+pull_request:/m);
  assert.doesNotMatch(ghBody, /pull_request_target/);
  assert.match(ghBody, /^permissions:\n\s+contents: read/m);
  assert.match(ghBody, /persist-credentials: false/);
  assert.match(ghBody, /fetch-depth: 0/);
  assert.doesNotMatch(ghBody, /secrets\./);
  assert.doesNotMatch(ghBody, /GITHUB_TOKEN/);
  assert.equal((ghBody.match(/runs-on:/g) || []).length, (ghBody.match(/runs-on: ubuntu-24\.04\b/g) || []).length);
  assert.match(ghBody, /runs-on: ubuntu-24\.04/);
});

test('github template: every uses is a 40-hex SHA with a tag comment', () => {
  const uses = gh.split('\n').filter((l) => /^\s*-?\s*uses:/.test(l));
  assert.ok(uses.length >= 2);
  for (const l of uses) assert.match(l, /uses: [\w.-]+\/[\w.-]+@[0-9a-f]{40} # v\d/, l);
});

test('templates: runtime pin and manifest SHA-256 check', () => {
  for (const body of [ghBody, adoBody]) {
    assert.match(body, /LOAM_RUNTIME_VERSION: "1\.2\.0"/);
    assert.match(body, /releases\/download\/cli-v\$\{LOAM_RUNTIME_VERSION\}/);
    assert.match(body, /loam-runtime-manifest\.json/);
    assert.match(body, /sha256sum -c -/);
    assert.match(body, /chmod \+x/);
  }
  assert.match(gh, /# Pinned runtime release/);
});

test('templates: gitleaks pinned, config forced from base, allow-comments rejected', () => {
  for (const body of [ghBody, adoBody]) {
    assert.match(body, /GITLEAKS_VERSION: "\d+\.\d+\.\d+"/);
    assert.match(body, /GITLEAKS_SHA256: [0-9a-f]{64}/);
    assert.match(body, /git show "\$BASE_SHA:\.gitleaks\.toml"/);
    assert.match(body, /--config "[^"]*gitleaks\.toml"/);
    assert.match(body, /git show "\$BASE_SHA:\.gitleaksignore"/);
    assert.match(body, /--gitleaks-ignore-path "[^"]*gitleaksignore"/);
    assert.match(body, /git clone -q --bare \./);
    assert.match(body, /echo '\* !diff' >> "\$\(git rev-parse --git-dir\)\/info\/attributes"/);
    assert.match(body, /base commit has no \.gitleaks\.toml/);
    assert.match(body, /--ignore-gitleaks-allow/);
    assert.match(body, /--log-opts "-m \$BASE_SHA\.\.HEAD"/);
    assert.match(body, /grep -qF 'gitleaks:allow'/);
    assert.doesNotMatch(body, /\| grep -F/);
    // every step that uses BASE_SHA validates it first
    for (const m of body.matchAll(/(?:run|bash): \|\n((?:\s{10,}.*\n|\n)+)/g)) {
      if (/\$BASE_SHA/.test(m[1].replace(/\[\[ "\$BASE_SHA" =~[^\n]*\n/, ''))) {
        assert.match(m[1], /\[\[ "\$BASE_SHA" =~ \^\[0-9a-f\]\{40\}\$ \]\]/);
      }
    }
    assert.doesNotMatch(body, /--baseline-path/);
  }
  const t = tpl('gitleaks.toml');
  assert.match(t, /useDefault = true/);
});

test('templates: lint runs one domain per run with --changed-from', () => {
  for (const body of [ghBody, adoBody]) {
    assert.match(body, /for domain in hub memory markdown seals/);
    assert.match(body, /--only "\$domain"/);
    assert.match(body, /--changed-from "\$BASE_SHA"/);
    assert.match(body, /"severity":"error"\|"rule":"\(SEL002\|SEL004\|HUB/);
    assert.doesNotMatch(body, /--only [a-z]+ --only/);
  }
});

test('templates: runtime SHA-256 pinned (hex or marked placeholder) and checked against the manifest', () => {
  for (const body of [ghBody, adoBody]) {
    assert.match(body, /LOAM_RUNTIME_SHA256: (?:[0-9a-f]{64}|PLACEHOLDER)\n/);
    assert.match(body, /\[ "\$expected" = "\$LOAM_RUNTIME_SHA256" \]/);
    assert.match(body, /\[\[ "\$LOAM_RUNTIME_SHA256" =~ \^\[0-9a-f\]\{64\}\$ \]\]/);
  }
  assert.match(gh, /PLACEHOLDER until the/);
});

test('templates: bare clone HEAD is asserted, lint stderr is filtered, full scan scope is documented', () => {
  assert.equal((ghBody.match(/rev-parse HEAD\)" = /g) || []).length, 2);
  assert.equal((adoBody.match(/rev-parse HEAD\)" = /g) || []).length, 1);
  for (const body of [ghBody, adoBody]) {
    assert.match(body, /2> "[^"]*lint-\$domain\.err"/);
    assert.match(body, /sed 's\/##vso\\\[\/##\[blocked\]\/g; s\/::\/: :\/g' "[^"]*lint-\$domain\.err" >&2/);
  }
  assert.match(gh, /covers the default branch's history/);
});

test('headers state what protects the gate and the bootstrap order', () => {
  for (const t of [gh, ado]) {
    assert.match(t, /BOOTSTRAP ORDER: first commit \.gitleaks\.toml/);
    assert.match(t, /WHAT PROTECTS THE GATE/);
    assert.match(t, /PR's own/);
  }
  assert.match(gh, /deliberately excluded/);
  assert.doesNotMatch(tpl('gitattributes'), /^wiki\/index\.md/m);
  assert.match(tpl('gitattributes'), /^wiki\/log\.md merge=union$/m);
});

test('azure template: no variable can be set except BASE_SHA and LOAM_BIN', () => {
  const steps = adoBody.split(/^      - (?=bash:)/m).slice(1);
  assert.equal(steps.length, 6);
  let none = 0;
  for (const st of steps) {
    if (/task\.setvariable variable=BASE_SHA/.test(st)) {
      assert.match(st, /settableVariables:\n\s+- BASE_SHA/);
    } else if (/task\.setvariable variable=LOAM_BIN/.test(st)) {
      assert.match(st, /settableVariables:\n\s+- LOAM_BIN/);
    } else {
      assert.match(st, /settableVariables: none/);
      none += 1;
    }
  }
  assert.equal(none, 4);
  assert.doesNotMatch(adoBody, /\|\| true/);
  assert.match(adoBody, /git rev-parse --verify HEAD\^1/);
  assert.match(adoBody, /git rev-parse --verify -q HEAD\^2 > \/dev\/null \|\| \{ echo "HEAD is not a merge commit/);
  assert.equal((adoBody.match(/commands: restricted/g) || []).length, 6);
});

test('azure template: pinned image, no persisted credentials, full history, no secrets', () => {
  assert.match(adoBody, /vmImage: ubuntu-24\.04/);
  assert.match(adoBody, /persistCredentials: false/);
  assert.match(adoBody, /fetchDepth: 0/);
  assert.match(adoBody, /^trigger: none/m);
  assert.doesNotMatch(adoBody, /\$\(System\.AccessToken\)|variableGroup|group:|secureFile|\bsecrets?:/i);
});

test('job names are fixed and match docs/hub-setup.md when present', () => {
  assert.match(ghBody, new RegExp(`^name: ${GATE_NAME}$`, 'm'));
  assert.match(ghBody, new RegExp(`^    name: ${GATE_NAME}$`, 'm'));
  assert.match(ghBody, new RegExp(`^    name: ${FULL_SCAN_NAME}$`, 'm'));
  assert.match(ado, new RegExp(`displayName: ${GATE_NAME}$`, 'm'));
  assert.match(ado, new RegExp(`^name: ${GATE_NAME}$`, 'm'));
  const setup = join(root, 'docs/hub-setup.md');
  if (existsSync(setup)) {
    const text = readFileSync(setup, 'utf8');
    assert.ok(text.includes(GATE_NAME));
    assert.ok(text.includes(FULL_SCAN_NAME));
  }
});

test('full-history job is schedule-only with an empty ignore path', () => {
  assert.match(ghBody, /schedule:/);
  assert.doesNotMatch(ghBody, /continue-on-error/);
  assert.match(gh, /full-history-scan:\n    # Scheduled only[^\n]*\n    name: loam-hub-full-history-scan\n    if: github\.event_name == 'schedule'/);
  assert.match(ghBody, /--log-opts "-m --all"/);
  assert.match(ghBody, /--gitleaks-ignore-path "\$RUNNER_TEMP\/empty"/);
  assert.match(ghBody, /git clone -q --bare/);
});

test('CODEOWNERS matches the protected list and starts with the catch-all', () => {
  const generated = spawnSync('bash', [join(root, 'bin/gen-hub-codeowners.sh')], { encoding: 'utf8' });
  assert.equal(generated.status, 0, generated.stderr);
  assert.equal(tpl('CODEOWNERS'), generated.stdout);
  const rules = generated.stdout.split('\n').filter((l) => l && !l.startsWith('#'));
  assert.equal(rules[0], '* @<owners>');
  const protectedLines = readFileSync(join(root, 'skills/loam-using/references/protected-paths.txt'), 'utf8')
    .split('\n').filter((l) => l && !l.startsWith('#'));
  assert.equal(rules.length - 1, protectedLines.length);
  protectedLines.forEach((p, i) => {
    const expected = p.includes('/') ? `/${p}` : p;
    assert.equal(rules[i + 1], `${expected} @<owners>`);
  });
});

const hasGitleaks = spawnSync('gitleaks', ['version']).status === 0;

test('erasure safety: PR-range scan stays green, full-history scan fails',
  { skip: hasGitleaks ? false : 'gitleaks not installed; skipping erasure fixture' }, () => {
    const dir = tmp();
    try {
      const cfg = join(dir, 'gitconfig');
      writeFileSync(cfg, '');
      const repo = join(dir, 'repo');
      mkdirSync(repo);
      const git = hermeticGit(repo, cfg);
      git('init', '-q', '-b', 'main');
      const toml = join(dir, 'gitleaks.toml');
      writeFileSync(toml, tpl('gitleaks.toml'));
      writeFileSync(join(repo, 'README.md'), 'hub\n');
      git('add', '.');
      git('commit', '-q', '-m', 'init');
      // Planted secret (generic AWS-style key id with a high-entropy secret).
      writeFileSync(join(repo, 'wiki.md'), SECRET);
      git('add', '.');
      git('commit', '-q', '-m', 'oops');
      const planted = git('rev-parse', 'HEAD');
      const scan = (extra, ignorePath, report) => spawnSync('gitleaks', [
        'git', '--config', toml, '--gitleaks-ignore-path', ignorePath, '--ignore-gitleaks-allow',
        '--no-banner', '--redact', '--report-format', 'json', '--report-path', report, ...extra, repo,
      ], { encoding: 'utf8', env: { ...hermeticEnv(cfg), HOME: dir } });
      // Learn the fingerprints of the historical finding.
      const probe = scan([], join(dir, 'none'), join(dir, 'probe.json'));
      assert.notEqual(probe.status, 0, 'planted secret must be detected');
      const findings = JSON.parse(readFileSync(join(dir, 'probe.json'), 'utf8'));
      assert.ok(findings.length > 0);
      // Erasure commit: remove the secret, record the fingerprints.
      writeFileSync(join(repo, 'wiki.md'), 'redacted\n');
      writeFileSync(join(repo, '.gitleaksignore'), findings.map((f) => f.Fingerprint).join('\n') + '\n');
      git('add', '.');
      git('commit', '-q', '-m', 'erase');
      const empty = join(dir, 'empty');
      mkdirSync(empty);
      const pr = scan(['--log-opts', `${planted}..HEAD`], join(repo, '.gitleaksignore'), join(dir, 'pr.json'));
      assert.equal(pr.status, 0, `PR-range scan should be green: ${pr.stdout}${pr.stderr}`);
      // The scheduled job scans a bare mirror so no worktree .gitleaksignore applies.
      const mirror = join(dir, 'mirror.git');
      git('clone', '-q', '--bare', repo, mirror);
      const full = spawnSync('gitleaks', ['git', '--config', toml, '--gitleaks-ignore-path', empty,
        '--no-banner', '--redact', mirror], { encoding: 'utf8', env: { ...hermeticEnv(cfg), HOME: dir } });
      assert.notEqual(full.status, 0, 'full-history scan with an empty ignore path must fail');
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

test('concurrency: two branches merge under the template gitattributes without loss', () => {
  const dir = tmp();
  try {
    const cfg = join(dir, 'gitconfig');
    writeFileSync(cfg, '');
    const repo = join(dir, 'repo');
    mkdirSync(join(repo, 'wiki'), { recursive: true });
    const git = hermeticGit(repo, cfg);
    git('init', '-q', '-b', 'main');
    writeFileSync(join(repo, '.gitattributes'), tpl('gitattributes'));
    writeFileSync(join(repo, 'wiki/index.md'), '# Index\n');
    writeFileSync(join(repo, 'wiki/log.md'), '# Log\n');
    git('add', '.');
    git('commit', '-q', '-m', 'base');
    for (const n of ['a', 'b']) {
      git('checkout', '-q', '-b', `promo-${n}`, 'main');
      writeFileSync(join(repo, `wiki/page-${n}.md`), `page ${n}\n`);
      writeFileSync(join(repo, 'wiki/index.md'), `# Index\n- [[page-${n}]]\n`);
      writeFileSync(join(repo, 'wiki/log.md'), `# Log\n- promoted page-${n}\n`);
      git('add', '.');
      git('commit', '-q', '-m', `promote ${n}`);
    }
    git('checkout', '-q', 'main');
    git('merge', '-q', '--no-edit', 'promo-a');
    const merged = spawnSync('git', [...GIT_FLAGS, 'merge', '--no-edit', 'promo-b'],
      { cwd: repo, encoding: 'utf8', env: hermeticEnv(cfg) });
    const read = (f) => readFileSync(join(repo, f), 'utf8');
    // Only log.md is unioned: it must never conflict. The index either merges
    // or surfaces a real conflict; either way no line may be lost.
    assert.ok(!/^[<=>]{7}/m.test(read('wiki/log.md')), 'log.md must union without markers');
    for (const n of ['a', 'b']) {
      assert.ok(existsSync(join(repo, `wiki/page-${n}.md`)));
      assert.ok(read('wiki/index.md').includes(`- [[page-${n}]]`), `index lost ${n}`);
      assert.ok(read('wiki/log.md').includes(`- promoted page-${n}`), `log lost ${n}`);
    }
    if (merged.status !== 0) assert.match(merged.stdout + merged.stderr, /CONFLICT.*wiki\/index\.md/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

const skipNoGl = hasGitleaks ? false : 'gitleaks not installed; skipping fixture';

// Mirror of the template's scan step: base-side config and ignore list, bare
// clone with the diff override, merge commits included.
function gateScan(dir, repo, base, cfg, { overrideDiff = true, mFlag = true } = {}) {
  const env = { ...hermeticEnv(cfg), HOME: dir };
  const run = (cmd, args, cwd) => spawnSync(cmd, args, { cwd, env, encoding: 'utf8' });
  const g = (...a) => run('git', [...GIT_FLAGS, ...a], repo);
  const toml = join(dir, 'gate.toml');
  writeFileSync(toml, tpl('gitleaks.toml'));
  const ign = join(dir, 'gate.ignore');
  const shown = g('show', `${base}:.gitleaksignore`);
  writeFileSync(ign, shown.status === 0 ? shown.stdout : '');
  const bare = join(dir, `pr-${Math.random().toString(36).slice(2)}.git`);
  assert.equal(g('clone', '-q', '--bare', '.', bare).status, 0);
  if (overrideDiff) writeFileSync(join(bare, 'info/attributes'), '* !diff\n', { flag: 'a' });
  return run('gitleaks', ['git', '--config', toml, '--gitleaks-ignore-path', ign, '--ignore-gitleaks-allow',
    '--log-opts', `${mFlag ? '-m ' : ''}${base}..HEAD`, '--redact', '--no-banner', bare], dir);
}

function fixtureRepo() {
  const dir = tmp();
  const cfg = join(dir, 'gitconfig');
  writeFileSync(cfg, '');
  const repo = join(dir, 'repo');
  mkdirSync(repo);
  const git = hermeticGit(repo, cfg);
  git('init', '-q', '-b', 'main');
  writeFileSync(join(repo, 'README.md'), 'hub\n');
  git('add', '.');
  git('commit', '-q', '-m', 'base');
  return { dir, cfg, repo, git, base: git('rev-parse', 'HEAD') };
}

test('bypass: a PR-supplied -diff attribute does not hide secrets or gitleaks:allow',
  { skip: skipNoGl }, () => {
    const { dir, cfg, repo, git, base } = fixtureRepo();
    try {
      writeFileSync(join(repo, '.gitattributes'), 'secret.txt -diff\n');
      writeFileSync(join(repo, 'secret.txt'), `${SECRET}# gitleaks:allow\n`);
      git('add', '.');
      git('commit', '-q', '-m', 'hide');
      const grepAllow = () => spawnSync('bash', ['-c', "git diff \"$B\"...HEAD | grep '^+' | grep -qF 'gitleaks:allow'"],
        { cwd: repo, env: { ...hermeticEnv(cfg), B: base } }).status;
      assert.notEqual(grepAllow(), 0, 'control: -diff hides the marker from git diff');
      writeFileSync(join(repo, '.git/info/attributes'), '* !diff\n', { flag: 'a' });
      assert.equal(grepAllow(), 0, 'override exposes the marker');
      assert.notEqual(gateScan(dir, repo, base, cfg).status, 0, 'scan with override must find the secret');
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

test('bypass: a secret introduced only in a merge commit is caught with -m',
  { skip: skipNoGl }, () => {
    const { dir, cfg, repo, git, base } = fixtureRepo();
    try {
      git('checkout', '-q', '-b', 'side');
      writeFileSync(join(repo, 'side.md'), 'side\n');
      git('add', '.');
      git('commit', '-q', '-m', 'side');
      git('checkout', '-q', 'main');
      writeFileSync(join(repo, 'main.md'), 'main\n');
      git('add', '.');
      git('commit', '-q', '-m', 'main');
      git('merge', '-q', '--no-commit', '--no-ff', 'side');
      writeFileSync(join(repo, 'evil.txt'), SECRET);
      git('add', '.');
      git('commit', '-q', '-m', 'evil merge');
      assert.notEqual(gateScan(dir, repo, base, cfg).status, 0, 'with -m the evil merge is caught');
      assert.equal(gateScan(dir, repo, base, cfg, { mFlag: false }).status, 0, 'negative control: without -m the evil merge is missed');
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

test('bypass: a head-side .gitleaksignore entry does not suppress a new secret',
  { skip: skipNoGl }, () => {
    const { dir, cfg, repo, git, base } = fixtureRepo();
    try {
      writeFileSync(join(repo, 'leak.txt'), SECRET);
      git('add', '.');
      git('commit', '-q', '-m', 'leak');
      const probe = join(dir, 'probe.json');
      const toml = join(dir, 'probe.toml');
      writeFileSync(toml, tpl('gitleaks.toml'));
      spawnSync('gitleaks', ['git', '--config', toml, '--no-banner', '--redact', '--report-format', 'json',
        '--report-path', probe, repo], { env: { ...hermeticEnv(cfg), HOME: dir } });
      const fps = JSON.parse(readFileSync(probe, 'utf8')).map((f) => f.Fingerprint);
      assert.ok(fps.length > 0);
      writeFileSync(join(repo, '.gitleaksignore'), fps.join('\n') + '\n');
      git('add', '.');
      git('commit', '-q', '-m', 'self-ignore');
      assert.notEqual(gateScan(dir, repo, base, cfg).status, 0, 'base-side (empty) ignore list must apply');
      const old = spawnSync('gitleaks', ['git', '--config', toml, '--gitleaks-ignore-path', join(repo, '.gitleaksignore'),
        '--log-opts', `${base}..HEAD`, '--redact', '--no-banner', repo], { env: { ...hermeticEnv(cfg), HOME: dir }, encoding: 'utf8' });
      assert.equal(old.status, 0, 'negative control: the old worktree scan with the head ignore file is suppressed');
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

test('generator ps1 twin matches the shell output on Windows',
  { skip: process.platform === 'win32' ? false : 'Windows only' }, () => {
    const r = spawnSync('powershell.exe', ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass',
      '-File', join(root, 'bin/gen-hub-codeowners.ps1')], { encoding: 'utf8' });
    assert.equal(r.status, 0, r.stderr);
    assert.equal(r.stdout.replace(/\r\n/g, '\n'), tpl('CODEOWNERS'));
  });
