import assert from 'node:assert/strict';
import { chmod, mkdir, mkdtemp, readFile, realpath, rm, writeFile, appendFile } from 'node:fs/promises';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';

import { commitMemoryWrites, readMemoryCommitConfig, runGit, snapshotMemory } from '../integration/memory-commit.mjs';
import { createGitWorkspace } from './fixtures/git-workspace.mjs';
import { writeCloneMap } from './fixtures/clone-map.mjs';

// Ambient identity and loam toggles in the developer's shell must never change a result.
const AMBIENT = ['GIT_AUTHOR_NAME', 'GIT_AUTHOR_EMAIL', 'GIT_COMMITTER_NAME', 'GIT_COMMITTER_EMAIL', 'EMAIL', 'LOAM_MEMORY_COMMITS'];
async function withWorkspace(options, body) {
  if (typeof options === 'function') { body = options; options = {}; }
  const saved = Object.fromEntries(AMBIENT.map((key) => [key, process.env[key]]));
  for (const key of AMBIENT) delete process.env[key];
  const ws = await createGitWorkspace(options);
  try { await body(ws); } finally {
    await ws.cleanup();
    for (const [key, value] of Object.entries(saved)) if (value !== undefined) process.env[key] = value;
  }
}

const run = (ws, kind = 'harvest') => async () => {
  const snapshot = await snapshotMemory({ wikiRoot: ws.wiki, env: ws.env });
  return { snapshot, commit: (summary = 'test run') => commitMemoryWrites({ snapshot, kind, summary, env: ws.env }) };
};

test('memory_commit: commits exactly the written set and leaves an unrelated staged file staged', async () => {
  await withWorkspace(async (ws) => {
    const { commit } = await run(ws)();
    await ws.write('src/staged.js', 'export const staged = 1;\n');
    ws.git(['add', 'src/staged.js']);
    await ws.write('wiki/topics/new.md', '# New\n');
    await appendFile(join(ws.wiki, 'index.md'), '- [[new]]\n');
    const before = ws.commitCount();
    const result = await commit('2 turns');
    assert.equal(result.memory_commit, 'committed');
    assert.deepEqual([...result.memory_commit_files].sort(), ['wiki/index.md', 'wiki/topics/new.md']);
    assert.equal(ws.commitCount(), before + 1);
    assert.equal(result.memory_commit_hash, ws.head());
    assert.equal(ws.git(['log', '-1', '--format=%s']).trim(), 'loam(harvest): 2 turns');
    assert.deepEqual(ws.git(['diff', '--cached', '--name-only']).trim().split('\n'), ['src/staged.js']);
    assert.deepEqual(ws.git(['show', '--name-only', '--format=', 'HEAD']).trim().split('\n').sort(), ['wiki/index.md', 'wiki/topics/new.md']);
  });
});

test('memory_commit: a written path containing pathspec magic (wiki/topics/[draft].md) is committed literally', async () => {
  await withWorkspace(async (ws) => {
    const { commit } = await run(ws)();
    await ws.write('wiki/topics/[draft].md', '# Draft\n');
    await ws.write('wiki/topics/d.md', '# Decoy\n');
    const result = await commit();
    assert.equal(result.memory_commit, 'committed');
    assert.deepEqual(result.memory_commit_files, ['wiki/topics/[draft].md', 'wiki/topics/d.md'].sort());
    assert.equal(ws.git(['status', '--porcelain']).trim(), '');
  });
});

test('memory_commit: pre-existing dirty files unchanged by the run are not committed', async () => {
  await withWorkspace(async (ws) => {
    await appendFile(join(ws.wiki, 'topics', 'a.md'), 'human edit\n');
    await ws.write('src/a.js', 'export const a = 2;\n');
    const { commit } = await run(ws)();
    await ws.write('wiki/topics/b.md', '# B\n');
    const result = await commit();
    assert.equal(result.memory_commit, 'committed');
    assert.deepEqual(result.memory_commit_files, ['wiki/topics/b.md']);
    assert.match(ws.git(['status', '--porcelain']), / M wiki\/topics\/a\.md/);
    assert.match(ws.git(['status', '--porcelain']), / M src\/a\.js/);
  });
});

test('memory_commit: a run that changes nothing records commit_skipped:no_changes', async () => {
  await withWorkspace(async (ws) => {
    await appendFile(join(ws.wiki, 'log.md'), 'dirty before\n');
    const { commit } = await run(ws)();
    const before = ws.commitCount();
    assert.equal((await commit()).memory_commit, 'commit_skipped:no_changes');
    assert.equal(ws.commitCount(), before);
  });
});

test('memory_commit: a pre-dirty wiki/log.md the run also appended to is committed in full', async () => {
  await withWorkspace(async (ws) => {
    await appendFile(join(ws.wiki, 'log.md'), 'human line\n');
    const { commit } = await run(ws)();
    await appendFile(join(ws.wiki, 'log.md'), 'run line\n');
    const result = await commit();
    assert.equal(result.memory_commit, 'committed');
    assert.deepEqual(result.memory_commit_files, ['wiki/log.md']);
    assert.equal(ws.git(['show', 'HEAD:wiki/log.md']), '# Log\nhuman line\nrun line\n');
    assert.equal(ws.git(['status', '--porcelain']).trim(), '');
  });
});

test('memory_commit: deletions and archive moves are committed', async () => {
  await withWorkspace(async (ws) => {
    const { commit } = await run(ws)();
    await rm(join(ws.wiki, 'topics', 'a.md'));
    await ws.write('wiki/archive/a.md', '# A\n');
    const result = await commit('archive');
    assert.equal(result.memory_commit, 'committed');
    assert.deepEqual(result.memory_commit_files, ['wiki/archive/a.md', 'wiki/topics/a.md']);
    assert.equal(ws.git(['status', '--porcelain']).trim(), '');
    assert.equal(ws.git(['ls-tree', '-r', '--name-only', 'HEAD']).includes('wiki/topics/a.md'), false);
  });
});

test('memory_commit: excluded wiki records commit_skipped:untracked and never runs add or commit', async () => {
  await withWorkspace({ seed: false }, async (ws) => {
    await ws.write('src/a.js', 'x\n');
    ws.git(['add', '-A']);
    ws.git(['-c', 'user.name=S', '-c', 'user.email=s@e.test', 'commit', '-q', '-m', 'seed']);
    await ws.write('.git/info/exclude', 'wiki/\n');
    await ws.write('wiki/index.md', '# I\n');
    const calls = [];
    const git = async (args, options) => {
      calls.push(args);
      const { runGit } = await import('../integration/memory-commit.mjs');
      return runGit(args, options);
    };
    const snapshot = await snapshotMemory({ wikiRoot: ws.wiki, env: ws.env, git });
    await appendFile(join(ws.wiki, 'index.md'), 'more\n');
    const result = await commitMemoryWrites({ snapshot, kind: 'ingest', summary: 's', env: ws.env, git });
    assert.equal(result.memory_commit, 'commit_skipped:untracked');
    assert.equal(calls.some((args) => args.includes('add') || args.includes('commit')), false);
    assert.equal(ws.commitCount(), 1);
  });
});

async function skipCase(ws, expected, arrange, { mutateFirst = true } = {}) {
  const { commit } = await run(ws)();
  if (mutateFirst) await appendFile(join(ws.wiki, 'index.md'), 'run\n');
  await arrange?.();
  const before = ws.commitCount?.();
  const result = await commit();
  assert.equal(result.memory_commit, `commit_skipped:${expected}`, JSON.stringify(result));
  return before;
}

test('memory_commit: merge, rebase, cherry-pick, index lock, missing identity, detached HEAD and non-repo each record a typed skip with zero new commits', async () => {
  for (const [expected, arrange] of [
    ['mid_operation', (ws) => ws.write('.git/MERGE_HEAD', `${ws.head()}\n`)],
    ['mid_operation', (ws) => mkdir(join(ws.root, '.git', 'rebase-merge'), { recursive: true })],
    ['mid_operation', (ws) => mkdir(join(ws.root, '.git', 'rebase-apply'), { recursive: true })],
    ['mid_operation', (ws) => ws.write('.git/CHERRY_PICK_HEAD', `${ws.head()}\n`)],
    ['mid_operation', (ws) => ws.write('.git/REVERT_HEAD', `${ws.head()}\n`)],
    ['mid_operation', (ws) => ws.write('.git/BISECT_LOG', '')],
    ['locked', (ws) => ws.write('.git/index.lock', '')],
    ['detached_head', (ws) => ws.git(['checkout', '-q', '--detach'])],
  ]) {
    await withWorkspace(async (ws) => {
      const before = ws.commitCount();
      await skipCase(ws, expected, () => arrange(ws));
      await rm(join(ws.root, '.git', 'index.lock'), { force: true });
      assert.equal(ws.commitCount(), before);
    });
  }
  await withWorkspace({ identity: false }, async (ws) => {
    const before = ws.commitCount();
    await skipCase(ws, 'no_identity');
    assert.equal(ws.commitCount(), before);
  });
  const plain = await realpath(await mkdtemp(join(tmpdir(), 'loam-norepo-')));
  try {
    await mkdir(join(plain, 'wiki'));
    await writeFile(join(plain, 'wiki', 'index.md'), '#\n');
    const env = { GIT_CEILING_DIRECTORIES: tmpdir() };
    const snapshot = await snapshotMemory({ wikiRoot: join(plain, 'wiki'), env });
    assert.deepEqual(snapshot, { skip: 'not_a_repo' });
    const result = await commitMemoryWrites({ snapshot, kind: 'harvest', summary: 's', env });
    assert.equal(result.memory_commit, 'commit_skipped:not_a_repo');
  } finally { await rm(plain, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 }); }
});

test('memory_commit: a missing git binary records commit_skipped:git_unavailable', { skip: process.platform === 'win32' }, async () => {
  await withWorkspace(async (ws) => {
    const snapshot = await snapshotMemory({ wikiRoot: ws.wiki, env: { ...ws.env, PATH: '' } });
    assert.deepEqual(snapshot, { skip: 'git_unavailable' });
  });
});

test('memory_commit: an active pre-commit hook records commit_skipped:hooks_present and commit.gpgsign=true records commit_skipped:signing_required, each with zero commits', async () => {
  {
    await withWorkspace(async (ws) => {
      await ws.addHook('pre-commit', 'exit 0');
      const before = ws.commitCount();
      await skipCase(ws, 'hooks_present');
      assert.equal(ws.commitCount(), before);
    });
    await withWorkspace(async (ws) => {
      await ws.addHook('commit-msg', 'exit 0');
      await skipCase(ws, 'hooks_present');
    });
    for (const hook of ['post-commit', 'post-index-change', 'reference-transaction']) {
      await withWorkspace(async (ws) => {
        await ws.addHook(hook, 'exit 0');
        const before = ws.commitCount();
        await skipCase(ws, 'hooks_present');
        assert.equal(ws.commitCount(), before);
      });
    }
    await withWorkspace(async (ws) => {
      const dir = await ws.tempDir('custom-hooks');
      await writeFile(join(dir, 'pre-commit'), '#!/bin/sh\nexit 0\n');
      await chmod(join(dir, 'pre-commit'), 0o755);
      ws.git(['config', 'core.hooksPath', dir.replace(/\\/g, '/')]);
      await skipCase(ws, 'hooks_present');
    });
    await withWorkspace(async (ws) => {
      await ws.addHook('pre-commit.sample', 'exit 1');
      const { commit } = await run(ws)();
      await appendFile(join(ws.wiki, 'index.md'), 'x\n');
      assert.equal((await commit()).memory_commit, 'committed');
    });
  }
  await withWorkspace(async (ws) => {
    ws.git(['config', 'commit.gpgsign', 'true']);
    const before = ws.commitCount();
    await skipCase(ws, 'signing_required');
    assert.equal(ws.commitCount(), before);
  });
});

test('memory_commit: linked worktree commit lands only on that worktree branch', async () => {
  await withWorkspace(async (ws) => {
    const dir = await ws.tempDir('linked');
    const tree = join(dir, 'tree');
    ws.git(['worktree', 'add', '-q', '-b', 'feat', tree]);
    const wikiRoot = join(tree, 'wiki');
    const snapshot = await snapshotMemory({ wikiRoot, env: ws.env });
    await writeFile(join(wikiRoot, 'topics', 'w.md'), '# W\n');
    const mainBefore = ws.git(['rev-parse', 'main']).trim();
    const result = await commitMemoryWrites({ snapshot, kind: 'ingest', summary: 'linked', env: ws.env });
    assert.equal(result.memory_commit, 'committed', JSON.stringify(result));
    assert.equal(ws.git(['rev-parse', 'main']).trim(), mainBefore);
    assert.equal(ws.git(['rev-parse', 'feat']).trim(), result.memory_commit_hash);
  });
});

test('memory_commit: a failing commit reports commit_skipped:commit_failed and does not leave the written paths staged', async () => {
  await withWorkspace(async (ws) => {
    const { commit } = await run(ws)();
    await ws.write('wiki/topics/n.md', '# N\n');
    const calls = [];
    const { runGit } = await import('../integration/memory-commit.mjs');
    const snapshot = await snapshotMemory({ wikiRoot: ws.wiki, env: ws.env });
    await ws.write('wiki/topics/n2.md', '# N2\n');
    const git = async (args, options) => {
      calls.push(args);
      if (args.includes('commit')) return { code: 1, stdout: '', stderr: 'fatal: boom', timedOut: false };
      return runGit(args, options);
    };
    const result = await commitMemoryWrites({ snapshot, kind: 'harvest', summary: 's', env: ws.env, git });
    assert.equal(result.memory_commit, 'commit_skipped:commit_failed');
    assert.equal(ws.git(['diff', '--cached', '--name-only']).trim(), '');
    void commit;
  });
});

test('memory_commit: git timeouts and index.lock stderr map to timeout and locked', async () => {
  await withWorkspace(async (ws) => {
    const { runGit } = await import('../integration/memory-commit.mjs');
    for (const [fake, expected] of [
      [{ code: null, stdout: '', stderr: '', timedOut: true }, 'timeout'],
      [{ code: 128, stdout: '', stderr: "fatal: Unable to create '/x/.git/index.lock': File exists.", timedOut: false }, 'locked'],
    ]) {
      const snapshot = await snapshotMemory({ wikiRoot: ws.wiki, env: ws.env });
      await ws.write(`wiki/topics/${expected}.md`, 'x\n');
      const git = async (args, options) => (args.includes('add') ? fake : runGit(args, options));
      const result = await commitMemoryWrites({ snapshot, kind: 'harvest', summary: 's', env: ws.env, git });
      assert.equal(result.memory_commit, `commit_skipped:${expected}`);
      ws.git(['reset', '-q']);
    }
  });
});

test('memory_commit: disabled by config or LOAM_MEMORY_COMMITS=0 spawns no git and leaves .git/index byte-identical', async () => {
  await withWorkspace(async (ws) => {
    const globalRoot = await ws.tempDir('global');
    await writeFile(join(globalRoot, 'config.json'), JSON.stringify({ memory_commits: { enabled: false } }));
    const indexBefore = await readFile(join(ws.root, '.git', 'index'));
    let spawned = 0;
    const git = async () => { spawned += 1; return { code: 0, stdout: '', stderr: '' }; };
    for (const [root, env] of [[globalRoot, ws.env], [undefined, { ...ws.env, LOAM_MEMORY_COMMITS: '0' }]]) {
      const snapshot = await snapshotMemory({ wikiRoot: ws.wiki, globalRoot: root, env, git });
      assert.deepEqual(snapshot, { enabled: false });
      await appendFile(join(ws.wiki, 'index.md'), 'x\n');
      const result = await commitMemoryWrites({ snapshot, kind: 'harvest', summary: 's', env, git });
      assert.deepEqual(result, { memory_commit: 'disabled' });
    }
    assert.equal(spawned, 0);
    assert.deepEqual(await readFile(join(ws.root, '.git', 'index')), indexBefore);
  });
});

test('memory_commit: readMemoryCommitConfig precedence: env override, then config, then default on', async () => {
  const root = await realpath(await mkdtemp(join(tmpdir(), 'loam-mc-config-')));
  try {
    assert.deepEqual(await readMemoryCommitConfig(root, {}), { enabled: true });
    await writeFile(join(root, 'config.json'), JSON.stringify({ memory_commits: { enabled: false } }));
    assert.equal((await readMemoryCommitConfig(root, {})).enabled, false);
    assert.equal((await readMemoryCommitConfig(root, { LOAM_MEMORY_COMMITS: '1' })).enabled, true);
    await writeFile(join(root, 'config.json'), JSON.stringify({ memory_commits: { enabled: true } }));
    assert.equal((await readMemoryCommitConfig(root, { LOAM_MEMORY_COMMITS: '0' })).enabled, false);
    await writeFile(join(root, 'config.json'), '{not json');
    assert.equal((await readMemoryCommitConfig(root, {})).enabled, true);
  } finally { await rm(root, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 }); }
});

test('memory_commit: a run that writes only gitignored files inside a non-ignored wiki records commit_skipped:untracked and spawns no add or commit', async () => {
  await withWorkspace(async (ws) => {
    await ws.write('.gitignore', 'wiki/drafts/\n');
    ws.git(['add', '.gitignore']);
    ws.git(['commit', '-q', '-m', 'ignore']);
    const calls = [];
    const git = async (args, options) => { calls.push(args); return runGit(args, options); };
    const snapshot = await snapshotMemory({ wikiRoot: ws.wiki, env: ws.env, git });
    const before = ws.commitCount();
    await ws.write('wiki/drafts/x.md', '# X\n');
    const result = await commitMemoryWrites({ snapshot, kind: 'harvest', summary: 's', env: ws.env, git });
    assert.equal(result.memory_commit, 'commit_skipped:untracked');
    assert.equal(calls.some((args) => args.includes('add') || args.includes('commit')), false);
    assert.equal(ws.commitCount(), before);
  });
});

test('memory_commit: ignored files written beside committable ones are never added', async () => {
  await withWorkspace(async (ws) => {
    await ws.write('.gitignore', 'wiki/drafts/\n');
    ws.git(['add', '.gitignore']);
    ws.git(['commit', '-q', '-m', 'ignore']);
    const { commit } = await run(ws)();
    await ws.write('wiki/drafts/x.md', '# X\n');
    await ws.write('wiki/topics/ok.md', '# OK\n');
    const result = await commit();
    assert.equal(result.memory_commit, 'committed');
    assert.deepEqual(result.memory_commit_files, ['wiki/topics/ok.md']);
  });
});

test('memory_commit: an unknown kind records commit_skipped:commit_failed', async () => {
  await withWorkspace(async (ws) => {
    const snapshot = await snapshotMemory({ wikiRoot: ws.wiki, env: ws.env });
    await appendFile(join(ws.wiki, 'index.md'), 'x\n');
    const result = await commitMemoryWrites({ snapshot, kind: 'bogus', summary: 's', env: ws.env });
    assert.equal(result.memory_commit, 'commit_skipped:commit_failed');
  });
});

test('memory_commit: a failed commit restores a human-staged version of a written path', async () => {
  await withWorkspace(async (ws) => {
    await appendFile(join(ws.wiki, 'log.md'), 'staged by human\n');
    ws.git(['add', 'wiki/log.md']);
    const stagedBlob = ws.git(['rev-parse', ':wiki/log.md']).trim();
    const snapshot = await snapshotMemory({ wikiRoot: ws.wiki, env: ws.env });
    await appendFile(join(ws.wiki, 'log.md'), 'run line\n');
    const git = async (args, options) => (args.includes('commit') ? { code: 1, stdout: '', stderr: 'fatal: boom', timedOut: false } : runGit(args, options));
    const result = await commitMemoryWrites({ snapshot, kind: 'harvest', summary: 's', env: ws.env, git });
    assert.equal(result.memory_commit, 'commit_skipped:commit_failed');
    assert.equal(ws.git(['rev-parse', ':wiki/log.md']).trim(), stagedBlob);
  });
});

test('memory_commit: a summary function receives the written set', async () => {
  const ws = await createGitWorkspace();
  try {
    const snapshot = await snapshotMemory({ wikiRoot: ws.wiki, config: { enabled: true }, env: ws.env });
    await ws.write('wiki/topics/n.md', '# N\n');
    const result = await commitMemoryWrites({ snapshot, kind: 'harvest', summary: (w) => `${w.length} files`, env: ws.env });
    assert.equal(result.memory_commit, 'committed');
    assert.equal(ws.git(['log', '-1', '--format=%s']).trim(), 'loam(harvest): 1 files');
  } finally { await ws.cleanup(); }
});

test('memory_commit: a hub workspace (.loam-hub.json at the repo root) never receives a commit', async () => {
  await withWorkspace(async (ws) => {
    await ws.write('.loam-hub.json', '{}\n');
    ws.git(['add', '-A']);
    ws.git(['commit', '-q', '-m', 'hub marker']);
    const { snapshot, commit } = await run(ws)();
    assert.deepEqual(snapshot, { skip: 'hub_workspace' });
    await ws.write('wiki/topics/new.md', '# New\n');
    const before = ws.commitCount();
    const result = await commit();
    assert.equal(result.memory_commit, 'commit_skipped:hub_workspace');
    assert.equal(ws.commitCount(), before);
    assert.match(ws.git(['status', '--porcelain']), /wiki\/topics\/new\.md/);
  });
});

test('isHubWorkspace: only the marker at the git root counts, from any subdirectory', async () => {
  const { isHubWorkspace } = await import('../integration/hub.mjs');
  await withWorkspace(async (ws) => {
    assert.equal(await isHubWorkspace(ws.root), false);
    assert.equal(await isHubWorkspace(ws.wiki), false);
    await ws.write('.loam-hub.json', '{}\n');
    assert.equal(await isHubWorkspace(ws.root), true);
    assert.equal(await isHubWorkspace(ws.wiki), true);
    assert.equal(await isHubWorkspace(join(ws.root, 'missing', 'dir')), true);
  });
});

test('isHubWorkspace: a linked worktree (.git file) of a hub and a nested repo inside a hub', async () => {
  const { isHubWorkspace } = await import('../integration/hub.mjs');
  const { mkdir } = await import('node:fs/promises');
  await withWorkspace(async (ws) => {
    await ws.write('.loam-hub.json', '{}\n');
    ws.git(['add', '-A']);
    ws.git(['commit', '-q', '-m', 'hub marker']);
    const wt = join(await ws.tempDir('wt'), 'linked');
    ws.git(['worktree', 'add', '-q', '-b', 'linked', wt]);
    assert.equal(await isHubWorkspace(wt), true, 'linked worktree carries the committed marker');
    // A nested repo has its own git root, so the outer hub marker does not apply to it.
    const nested = join(ws.root, 'vendor', 'nested');
    await mkdir(nested, { recursive: true });
    ws.git(['init', '-q'], { cwd: nested });
    assert.equal(await isHubWorkspace(nested), false);
    await ws.write('vendor/nested/.loam-hub.json', '{}\n');
    assert.equal(await isHubWorkspace(nested), true);
  });
});

test('isHubWorkspace: bound and candidate engagement clones count, released ones do not, a bad map fails closed', async () => {
  const { isHubWorkspace, isEngagementClone } = await import('../integration/hub.mjs');
  await withWorkspace(async (ws) => {
    const configDir = await ws.tempDir('config');
    const env = { LOAM_CONFIG_DIR: configDir };
    assert.equal(await isHubWorkspace(ws.root, { env }), false, 'no map means no clones');
    assert.equal(await isHubWorkspace(ws.root, { env: {} }), false, 'no config root means no clones');
    // A repo with its own loam keeps its memory: bound or not, it is never skipped.
    for (const state of ['bound', 'candidate']) {
      await writeCloneMap(configDir, { records: [[ws.root, state]] });
      assert.equal(await isHubWorkspace(ws.root, { env }), false, `${state} with its own wiki`);
    }
    await writeCloneMap(configDir, { text: '{not json' });
    assert.equal(await isHubWorkspace(ws.root, { env }), false, 'own wiki, unreadable map');
    // Without a wiki of its own, a bound or candidate clone is skipped.
    await rm(join(ws.root, 'wiki'), { recursive: true, force: true });
    for (const state of ['bound', 'candidate']) {
      await writeCloneMap(configDir, { records: [[ws.root, state]] });
      assert.equal(await isHubWorkspace(ws.root, { env }), true, state);
      await mkdir(join(ws.root, 'src'), { recursive: true });
      assert.equal(await isHubWorkspace(join(ws.root, 'src'), { env }), true, `${state} from a subdirectory`);
    }
    await writeCloneMap(configDir, { records: [[ws.root, 'released'], [join(ws.root, 'other'), 'bound']] });
    assert.equal(await isHubWorkspace(ws.root, { env }), false, 'released and other paths are not skipped');
    for (const text of ['', '{not json', '[]', '{"schema":"2","records":[]}', '{"schema":"1"}']) {
      await writeCloneMap(configDir, { text });
      assert.equal(await isHubWorkspace(ws.root, { env }), true, `fail closed on ${JSON.stringify(text)}`);
    }
    // Component-wise: separators and trailing slashes do not matter; case folds only on win32/darwin.
    const spelled = `${ws.root.replaceAll('\\', '/')}//`;
    await writeCloneMap(configDir, { records: [[spelled.toUpperCase(), 'bound']] });
    assert.equal(await isEngagementClone(ws.root, { env, platform: 'darwin' }), true);
    assert.equal(await isEngagementClone(ws.root, { env, platform: 'linux' }), ws.root.toUpperCase() === ws.root);
    await writeCloneMap(configDir, { records: [[spelled, 'bound']] });
    assert.equal(await isEngagementClone(ws.root, { env, platform: 'linux' }), true);
    // Windows verbatim spellings fold to the plain drive and UNC forms.
    for (const [stored, top] of [['\\\\?\\C:\\Work\\App', 'C:/work/app'], ['\\\\?\\UNC\\srv\\share\\app', '\\\\srv\\share\\app']]) {
      await writeCloneMap(configDir, { records: [[stored, 'bound']] });
      assert.equal(await isEngagementClone(top, { env, platform: 'win32' }), true, stored);
    }
    // A nested repo inside a clone is inside the client's tree; a sibling with a shared prefix is not.
    await writeCloneMap(configDir, { records: [[ws.root, 'bound']] });
    assert.equal(await isEngagementClone(join(ws.root, 'vendor', 'lib'), { env }), true, 'nested repo');
    assert.equal(await isEngagementClone(`${ws.root}-sibling`, { env }), false, 'shared-prefix sibling');
    // An unknown state (a later runtime's) or a malformed record fails closed.
    await writeCloneMap(configDir, { records: [[ws.root, 'bound_missing']] });
    assert.equal(await isHubWorkspace(ws.root, { env }), true, 'unknown state');
    for (const records of [[null], [{ state: 'bound' }], [{ state: 'bound', path: '' }]]) {
      await writeCloneMap(configDir, { text: JSON.stringify({ schema: '1', records }) });
      assert.equal(await isEngagementClone(join(ws.root, '..', 'elsewhere'), { env }), true, JSON.stringify(records));
    }
  });
});

test('isHubWorkspace: an adopted hub checkout counts, a candidate does not, a bad checkout map fails closed', async () => {
  const { isHubWorkspace, isAdoptedCheckout } = await import('../integration/hub.mjs');
  await withWorkspace(async (ws) => {
    const configDir = await ws.tempDir('config');
    const env = { LOAM_CONFIG_DIR: configDir };
    const hubs = join(configDir, 'hubs');
    await mkdir(hubs, { recursive: true });
    const file = join(hubs, 'hub-checkouts.json');
    const record = (path, state) => ({
      state, path, collection: 'hub-0123abcd', key: { host: 'github.com', path: 'acme/hub' }, match: 'exact',
      adopted_by: state === 'adopted' ? 'add' : '', adopted_at: state === 'adopted' ? '2026-12-09T10:00:00+00:00' : '',
      superseded_note_shown: false, clone_url: 'https://github.com/acme/hub', landed_oid: '',
    });
    const writeMap = (records, text) => writeFile(file, text ?? `${JSON.stringify({ schema: '1', listed: {}, records })}\n`);
    assert.equal(await isHubWorkspace(ws.root, { env }), false, 'missing file means no adopted checkouts');
    await writeMap([record(ws.root, 'candidate')]);
    assert.equal(await isHubWorkspace(ws.root, { env }), false, 'a candidate is not adopted');
    await writeMap([record(ws.root, 'adopted')]);
    assert.equal(await isHubWorkspace(ws.root, { env }), true, 'adopted');
    assert.equal(await isHubWorkspace(ws.wiki, { env }), true, 'adopted, from a subdirectory');
    await writeMap([record(join(ws.root, 'other'), 'adopted')]);
    assert.equal(await isHubWorkspace(ws.root, { env }), false, 'another adopted path');
    assert.equal(await isAdoptedCheckout(`${ws.root}-sibling`, { env }), false, 'shared-prefix sibling');
    await writeMap(null, '{"schema":"1"}');
    assert.equal(await isHubWorkspace(ws.root, { env }), false, 'no records');
    for (const text of ['', '{not json', '[]', '{"schema":"2","records":[]}', '{"schema":"1","records":{}}',
      '{"schema":"1","records":[null]}', '{"schema":"1","records":[{"state":"adopted"}]}',
      '{"schema":"1","records":[{"state":"adopted","path":""}]}', '{"schema":"1","records":[{"state":"later","path":"/x"}]}']) {
      await writeMap(null, text);
      assert.equal(await isHubWorkspace(ws.root, { env }), true, `fail closed on ${JSON.stringify(text)}`);
    }
    // Canonical paths compare component-wise; case folds only on win32/darwin.
    await writeMap([record(`${ws.root.replaceAll('\\', '/')}/`.toUpperCase(), 'adopted')]);
    assert.equal(await isAdoptedCheckout(ws.root, { env, platform: 'darwin' }), true);
    assert.equal(await isAdoptedCheckout(ws.root, { env, platform: 'linux' }), ws.root.toUpperCase() === ws.root);
    await writeMap([record('\\\\?\\C:\\Work\\Hub', 'adopted')]);
    assert.equal(await isAdoptedCheckout('C:/work/hub', { env, platform: 'win32' }), true, 'verbatim prefix');
  });
});

// Real writer → real reader: the native `hub code add` writes the map this reader parses.
const repoRoot = join(import.meta.dirname, '..');
const runtime = ['target/release/loam', 'target/debug/loam', 'target/release/loam.exe', 'target/debug/loam.exe']
  .map((p) => join(repoRoot, p)).find((p) => existsSync(p));
test('isHubWorkspace: reads the clone map `loam hub code add` writes and forgets it after remove', { skip: runtime ? false : 'no built runtime' }, async () => {
  const { isHubWorkspace } = await import('../integration/hub.mjs');
  const base = await realpath(await mkdtemp(join(tmpdir(), 'loam-code-rt-')));
  try {
    const configDir = join(base, 'config');
    const hubs = join(configDir, 'hubs');
    await mkdir(hubs, { recursive: true });
    const hubPath = join(base, 'clones', 'hub-e');
    const repoId = 'github:github.com:42';
    const collection = `hub-${createHash('sha256').update(repoId).digest('hex').slice(0, 8)}`;
    await writeFile(join(hubs, 'registry.json'), `${JSON.stringify({
      schema: '1',
      entries: [{
        sources: ['s-eng'], forge_repo_id: repoId, remote_digest: '', tier: 'engagement',
        path: hubPath, wiki_root: join(hubPath, 'wiki'), collection, state: 'live',
        pending_links: [], refusals: 0,
        progress: { cloned: true, indexed_add: false, indexed_update: false, indexed_embed: false },
      }],
    })}\n`);
    await writeFile(join(hubs, 'code-clones.json'), `${JSON.stringify({
      schema: '1',
      hubs: { [collection]: { listed: [{ key: { host: 'github.com', path: 'acme/app' }, url: 'https://github.com/acme/app', shape: 'path' }], legacy_notes_shown: [], migrated: true } },
      records: [],
      notes_shown: [],
    })}\n`);
    const clone = join(base, 'work', 'app');
    await mkdir(clone, { recursive: true });
    // A git hook's GIT_DIR/GIT_INDEX_FILE must not steer the fixture repo.
    const clean = Object.fromEntries(Object.entries(process.env).filter(([k]) => !k.startsWith('GIT_')));
    const git = (args) => spawnSync('git', args, { cwd: clone, encoding: 'utf8', env: clean });
    assert.equal(git(['init', '-q']).status, 0);
    assert.equal(git(['remote', 'add', 'origin', 'git@github.com:acme/app.git']).status, 0);
    const env = { ...clean, LOAM_CONFIG_DIR: configDir, LOAM_WORKSPACES: 'off' };
    const loam = (args) => spawnSync(runtime, ['hub', 'code', ...args], { env, encoding: 'utf8' });
    assert.equal(await isHubWorkspace(clone, { env }), false, 'unbound clone');
    const added = loam(['add', clone]);
    assert.equal(added.status, 0, `${added.stdout}${added.stderr}`);
    const map = JSON.parse(await readFile(join(hubs, 'code-clones.json'), 'utf8'));
    assert.equal(map.records[0].state, 'bound');
    assert.match(map.updated_at, /[+-]\d\d:\d\d$|Z$/);
    assert.equal(await isHubWorkspace(clone, { env }), true, 'bound clone');
    assert.equal(await isHubWorkspace(join(base, 'work'), { env }), false, 'outside the clone');
    const removed = loam(['remove', clone]);
    assert.equal(removed.status, 0, `${removed.stdout}${removed.stderr}`);
    assert.equal(await isHubWorkspace(clone, { env }), false, 'removed');
  } finally {
    await rm(base, { recursive: true, force: true });
  }
});

test('memory_commit: a bound repo with its own loam keeps committing its own memory', async () => {
  await withWorkspace(async (ws) => {
    const configDir = await ws.tempDir('config');
    await writeCloneMap(configDir, { records: [[ws.root, 'bound']] });
    const env = { ...ws.env, LOAM_CONFIG_DIR: configDir };
    const snapshot = await snapshotMemory({ wikiRoot: ws.wiki, config: { enabled: true }, env });
    assert.equal(snapshot.skip, undefined, 'own wiki: not skipped');
    await ws.write('wiki/topics/new.md', '# New\n');
    const before = ws.commitCount();
    const result = await commitMemoryWrites({ snapshot, kind: 'harvest', summary: 's', env });
    assert.equal(result.memory_commit, 'committed');
    assert.equal(ws.commitCount(), before + 1);
  });
});

test('checkpointing contract: the skill routes hub workspaces to an ignored path and never commits', async () => {
  const text = await readFile(new URL('../skills/loam-work/loam-checkpointing/SKILL.md', import.meta.url), 'utf8');
  assert.match(text, /\.loam-hub\.json/);
  assert.match(text, /info\/exclude/);
  assert.match(text, /do NOT write the note/);
  assert.match(text, /Never edit `\.gitignore`/);
});
