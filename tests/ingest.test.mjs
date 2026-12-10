import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtempSync } from 'node:fs';
import { appendFile, chmod, mkdir, mkdtemp, readdir, readFile, realpath, rm, stat, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { delimiter, join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { test } from 'node:test';

import { fingerprintActionable } from '../integration/ingest-fingerprint.mjs';
import { createGitWorkspace } from './fixtures/git-workspace.mjs';
import { writeCloneMap } from './fixtures/clone-map.mjs';
import {
  bindNativeAgent, claudeSessionName, dispatchBoundary, finalizeNativeAgentRun,
  finalizeWorkerRun, gate, ingestStatus, inspectIntent, prepareNativeAgentRun, prepareWorkerRun,
  readIngestConfig, runRoot, runWorker, startWorker,
} from '../integration/ingest.mjs';
import { bootIdentity, childIdentity, processDescriptor, resolveExecutable, startTracked } from '../integration/ingest-process.mjs';

// Background ingest is opt-in; tests that exercise the run path opt in through the environment.
// Every real gate read pins LOAM_CONFIG_DIR to an empty temp dir so no test reads the developer's config.
const PIN = Object.freeze({ LOAM_CONFIG_DIR: mkdtempSync(join(tmpdir(), 'loam-ingest-pin-')) });
const ON = Object.freeze({ ...PIN, LOAM_INGEST_BACKGROUND: '1' });

// process.env minus LOAM_* and HCOM_* (the dev shell exports HCOM_LAUNCHED_BY=user), config dir pinned.
function hermeticEnv(extra = {}) {
  const base = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!/^(LOAM_|HCOM_)/.test(key)) base[key] = value;
  }
  return { ...base, ...PIN, ...extra };
}

async function fixture() {
  const root = await realpath(await mkdtemp(join(tmpdir(), 'loam-ingest-')));
  const workspace = join(root, 'workspace');
  const wiki = join(workspace, 'wiki');
  const skills = join(root, 'skills');
  await mkdir(join(workspace, 'src'), { recursive: true });
  await mkdir(join(wiki, 'code'), { recursive: true });
  await mkdir(join(skills, 'loam-ingesting-codebase', 'references'), { recursive: true });
  await writeFile(join(workspace, 'src', 'a.js'), 'export const a = 1;\n');
  const exclusions = join(skills, 'loam-ingesting-codebase', 'references', 'ingestion-exclusions.md');
  await writeFile(exclusions, '# exclusions\n');
  return { root, workspace, wiki, skills, exclusions };
}

async function nativeInstall(root) {
  const adapterRoot = join(root, 'plugins', '0.9.10');
  const integrationPath = join(root, 'integration', 'loam.mjs');
  await mkdir(adapterRoot, { recursive: true });
  await mkdir(join(root, 'integration'), { recursive: true });
  await writeFile(join(adapterRoot, 'ingest-worker.mjs'), '// installed worker\n');
  await writeFile(integrationPath, '// installed integration\n');
  await writeFile(join(root, 'install.json'), JSON.stringify({
    schema_version: 1,
    plugin_version: '0.9.10',
    runtime_version: '0.9.5',
    target: 'x86_64-unknown-linux-musl',
    runtime_sha256: 'a'.repeat(64),
    runtime_path: join(root, 'bin', 'loam'),
    adapter_root: adapterRoot,
    integration_path: integrationPath,
    skills_scope: 'global',
    skills_source: 'scchearn/loam',
    configured_harnesses: ['codex'],
  }));
  return { adapterRoot, integrationPath };
}

function actionableRuntime(wiki, entries = [{ path: 'src/a.js', mtime: '1', reason: 'new' }]) {
  return {
    readiness: { ready: true, runtimePath: '/private/loam' },
    runtimeRunner: async ({ args }) => args[0] === 'state'
      ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' }
      : { code: 0, stdout: JSON.stringify(entries), stderr: '' },
  };
}

test('fingerprints the complete UTF-8 actionable set and includes exclusions identity', async () => {
  const { workspace, exclusions } = await fixture();
  const entries = [
    { path: 'src/a.js', mtime: '10', reason: 'stale' },
    { path: 'src/ä.js', mtime: '11', reason: 'new' },
  ];
  await writeFile(join(workspace, 'src', 'ä.js'), 'unicode\n');
  const first = await fingerprintActionable({ workspace, entries, exclusionsPath: exclusions });
  const reversed = await fingerprintActionable({ workspace, entries: [...entries].reverse(), exclusionsPath: exclusions });
  assert.equal(first.complete, true);
  assert.equal(first.count, 2);
  assert.equal(first.fingerprint, reversed.fingerprint);
  assert.equal(first.fingerprint.length, 64);

  await writeFile(exclusions, '# changed exclusions\n');
  const changedExclusions = await fingerprintActionable({ workspace, entries, exclusionsPath: exclusions });
  assert.notEqual(first.fingerprint, changedExclusions.fingerprint);
  await assert.rejects(
    () => fingerprintActionable({ workspace, entries: [{ path: '../outside.js', mtime: '1', reason: 'new' }], exclusionsPath: exclusions }),
    (error) => error.reason === 'fingerprint_unavailable',
  );
  const empty = await fingerprintActionable({ workspace, entries: [], exclusionsPath: exclusions });
  assert.equal(empty.complete, true);
  assert.equal(empty.count, 0);
});

test('fingerprint validation rejects controls/traversal and normalizes Windows separators deterministically', async () => {
  const { workspace, exclusions } = await fixture();
  await writeFile(join(workspace, 'src', 'utils.js'), 'export const ok = true;\n');
  const slash = await fingerprintActionable({ workspace, exclusionsPath: exclusions, entries: [{ path: 'src/utils.js', mtime: '1', reason: 'new' }] });
  const backslash = await fingerprintActionable({ workspace, exclusionsPath: exclusions, entries: [{ path: 'src\\utils.js', mtime: '1', reason: 'new' }] });
  assert.equal(slash.fingerprint, backslash.fingerprint);
  for (const path of ['src/\n.js', 'src/\u0000.js', 'src/../outside.js', 'C:/outside.js']) {
    await assert.rejects(
      () => fingerprintActionable({ workspace, exclusionsPath: exclusions, entries: [{ path, mtime: '1', reason: 'new' }] }),
      (error) => error.reason === 'fingerprint_unavailable',
    );
  }
});

test('boundary gate defaults off without an environment override or config file', async () => {
  const workspace = await mkdtemp(join(tmpdir(), 'loam-gate-'));
  const globalRoot = join(await mkdtemp(join(tmpdir(), 'loam-gate-parent-')), 'missing-global');
  const options = { harness: 'claude', payload: { cwd: workspace, event_id: 'same-event' }, globalRoot };

  assert.deepEqual(await gate({ ...options, env: { ...PIN } }), { action: 'skip', reason: 'disabled' });
  await assert.rejects(() => realpath(globalRoot), (error) => error.code === 'ENOENT');
  const result = await gate({ ...options, env: { ...ON } });
  assert.equal(result.action, 'spawn_worker');
  assert.equal(result.config.enabled, true);
  assert.equal((await stat(globalRoot)).isDirectory(), true);
  await assert.rejects(() => realpath(join(globalRoot, 'config.json')), (error) => error.code === 'ENOENT');
});

test('boundary gate skips a hub workspace even when background ingest is opted in', async () => {
  const ws = await createGitWorkspace();
  const globalRoot = join(await ws.tempDir('global-parent'), 'global');
  try {
    await ws.write('.loam-hub.json', '{}\n');
    const result = await gate({ harness: 'claude', payload: { cwd: ws.root }, globalRoot, env: { ...ON } });
    assert.equal(result.action, 'skip');
    assert.equal(result.reason, 'nothing_to_do');
    assert.equal(result.detail, 'hub_workspace');
  } finally {
    await ws.cleanup();
  }
});

test('boundary gate skips bound and candidate engagement clones, not released ones, and fails closed on a bad map', async () => {
  const ws = await createGitWorkspace();
  const globalRoot = join(await ws.tempDir('global-parent'), 'global');
  const configDir = await ws.tempDir('config');
  const env = { ...ON, LOAM_CONFIG_DIR: configDir };
  try {
    await rm(join(ws.root, 'wiki'), { recursive: true, force: true }); // a clone without its own loam
    await mkdir(join(ws.root, 'src'), { recursive: true });
    for (const state of ['bound', 'candidate']) {
      await writeCloneMap(configDir, { records: [[ws.root, state]] });
      const result = await gate({ harness: 'claude', payload: { cwd: join(ws.root, 'src') }, globalRoot, env });
      assert.equal(result.action, 'skip', state);
      assert.equal(result.reason, 'nothing_to_do', state);
      assert.equal(result.detail, 'hub_workspace', state);
    }
    for (const text of ['{not json', '{"schema":"2","records":[]}\n']) {
      await writeCloneMap(configDir, { text });
      const result = await gate({ harness: 'claude', payload: { cwd: ws.root }, globalRoot, env });
      assert.equal(result.detail, 'hub_workspace', text);
    }
    await writeCloneMap(configDir, { records: [[ws.root, 'released']] });
    const released = await gate({ harness: 'claude', payload: { cwd: ws.root }, globalRoot, env });
    assert.notEqual(released.detail, 'hub_workspace');
  } finally {
    await ws.cleanup();
  }
});

test('explicitly disabled boundary gate rejects before creating state or probing native runtime', async () => {
  const workspace = await mkdtemp(join(tmpdir(), 'loam-gate-disabled-'));
  const globalRoot = join(await mkdtemp(join(tmpdir(), 'loam-gate-disabled-parent-')), 'missing-global');

  assert.deepEqual(await gate({ harness: 'claude', payload: { cwd: workspace }, globalRoot, env: { ...PIN, LOAM_INGEST_BACKGROUND: '0' } }), { action: 'skip', reason: 'disabled' });
  await assert.rejects(() => realpath(globalRoot), (error) => error.code === 'ENOENT');
});

test('boundary gate honors environment precedence and blocks worker recursion', async () => {
  const workspace = await mkdtemp(join(tmpdir(), 'loam-gate-precedence-'));
  const globalRoot = await mkdtemp(join(tmpdir(), 'loam-gate-precedence-global-'));
  const options = { harness: 'claude', payload: { cwd: workspace, event_id: 'same-event' }, globalRoot };

  await writeFile(join(globalRoot, 'config.json'), JSON.stringify({ background_ingest: { enabled: false } }));
  assert.deepEqual(await gate({ ...options, env: { ...PIN } }), { action: 'skip', reason: 'disabled' });
  assert.equal((await gate({ ...options, env: { ...ON } })).action, 'spawn_worker');

  await writeFile(join(globalRoot, 'config.json'), JSON.stringify({ background_ingest: { enabled: true } }));
  assert.deepEqual(await gate({ ...options, env: { ...PIN, LOAM_INGEST_BACKGROUND: '0' } }), { action: 'skip', reason: 'disabled' });
  assert.deepEqual(await gate({ ...options, env: { ...ON, LOAM_INGEST_WORKER: '1' } }), { action: 'skip', reason: 'disabled', recursion: true });
  assert.deepEqual(await gate({ ...options, payload: { cwd: workspace, agent_type: 'loam:ingestor' }, env: { ...ON } }), { action: 'skip', reason: 'disabled', recursion: true });
  assert.equal((await gate({ ...options, payload: { cwd: workspace, agent_type: 'other-agent' }, env: { ...ON } })).action, 'spawn_worker');
});

test('boundary debounce trusts only coherent successful or nothing-to-do outcomes', async () => {
  const workspace = await realpath(await mkdtemp(join(tmpdir(), 'loam-gate-outcomes-')));
  const globalRoot = await mkdtemp(join(tmpdir(), 'loam-gate-outcomes-global-'));
  const options = { harness: 'codex', payload: { cwd: workspace }, globalRoot, env: { ...ON }, now: 1_000 };
  await writeFile(join(globalRoot, 'config.json'), JSON.stringify({ background_ingest: { min_interval_seconds: 300 } }));
  await mkdir(runRoot(globalRoot, workspace), { recursive: true });

  for (const previous of [
    { status: 'ok' },
    { status: 'skipped', reason: 'nothing_to_do' },
  ]) {
    await writeFile(join(runRoot(globalRoot, workspace), 'last-run.json'), JSON.stringify({ schema: 1, completed_at: 900, ...previous }));
    assert.deepEqual(await gate(options), { action: 'skip', reason: 'too_soon', workspace });
  }
  for (const previous of [
    { status: 'failed', reason: 'nothing_to_do' },
    { status: 'skipped', reason: 'unavailable' },
  ]) {
    await writeFile(join(runRoot(globalRoot, workspace), 'last-run.json'), JSON.stringify({ schema: 1, completed_at: 900, ...previous }));
    assert.equal((await gate(options)).action, 'spawn_worker');
  }
});

test('visibility config accepts supported values and silently normalizes everything else', async () => {
  const globalRoot = await mkdtemp(join(tmpdir(), 'loam-visibility-config-'));
  assert.equal((await readIngestConfig(globalRoot, {})).visibility, 'native');
  assert.equal((await readIngestConfig(globalRoot, {})).require_visible_worker, false);
  for (const visibility of ['silent', 'toast', 'native']) {
    await writeFile(join(globalRoot, 'config.json'), JSON.stringify({ background_ingest: { visibility } }));
    assert.equal((await readIngestConfig(globalRoot, {})).visibility, visibility);
  }
  await writeFile(join(globalRoot, 'config.json'), JSON.stringify({ background_ingest: { require_visible_worker: true } }));
  assert.equal((await readIngestConfig(globalRoot, {})).require_visible_worker, true);
  await writeFile(join(globalRoot, 'config.json'), JSON.stringify({ background_ingest: { require_visible_worker: 'true' } }));
  assert.equal((await readIngestConfig(globalRoot, {})).require_visible_worker, false);
  await writeFile(join(globalRoot, 'config.json'), JSON.stringify({ background_ingest: { visibility: 'loud' } }));
  assert.equal((await readIngestConfig(globalRoot, {})).visibility, 'native');
});

test('Claude session name is deterministic, Loam-attributable, and workspace scoped', () => {
  const first = claudeSessionName('/workspace/one');
  assert.equal(first, claudeSessionName('/workspace/one'));
  assert.notEqual(first, claudeSessionName('/workspace/two'));
  assert.match(first, /^loam-ingest-[a-f0-9]{10}$/u);
  assert.doesNotMatch(first, /workspace/u);
});

test('notification launch is non-blocking and terminal status follows persisted outcome', async (context) => {
  context.mock.timers.enable({ apis: ['setTimeout'] });
  const { root, workspace, wiki, skills } = await fixture();
  await writeFile(join(root, 'config.json'), JSON.stringify({ background_ingest: { visibility: 'toast' } }));
  const calls = [];
  let modelCompleted = false;
  let launchNotificationSettled = false;
  let markLaunchCalled;
  const launchCalled = new Promise((resolvePromise) => { markLaunchCalled = resolvePromise; });
  const resultPromise = runWorker({
    harness: 'opencode', workspace, globalRoot: root, skillsRoot: skills, env: { ...ON },
    readiness: { ready: true, runtimePath: '/private/loam' },
    runtimeRunner: async ({ args }) => args[0] === 'state'
      ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' }
      : { code: 0, stdout: JSON.stringify([{ path: 'src/a.js', mtime: '1', reason: 'new' }]), stderr: '' },
    modelRunner: async () => ({
      completion: Promise.resolve().then(() => { modelCompleted = true; return { code: 0 }; }),
    }),
    notify: async (event) => {
      calls.push(event);
      if (event.phase === 'launch') {
        markLaunchCalled();
        await new Promise((resolvePromise) => event.signal.addEventListener('abort', resolvePromise, { once: true }));
        launchNotificationSettled = true;
      }
    },
  });

  await launchCalled;
  assert.equal(modelCompleted, true, 'launch notification must not block worker completion');
  context.mock.timers.tick(249);
  assert.equal(calls[0].signal.aborted, false, 'notification deadline must not fire early');
  assert.equal(launchNotificationSettled, false);
  context.mock.timers.tick(1);
  assert.equal(calls[0].signal.aborted, true, 'notification deadline must fire at 250 ms');
  const result = await resultPromise;
  const stored = JSON.parse(await readFile(join(runRoot(root, workspace), 'last-run.json'), 'utf8'));
  assert.equal(result.reason, 'ok');
  assert.equal(stored.status, 'failed');
  assert.deepEqual(calls.map(({ phase }) => phase), ['launch', 'terminal']);
  assert.equal(launchNotificationSettled, true, 'deadline must settle an abort-aware notification resource');
  assert.equal(calls[1].signal.aborted, false);
  assert.equal(calls[1].status, stored.status);
  // T5: the worker buffered visibility launch/terminal + delivery events in order.
  assert.deepEqual(result.events.map((e) => `${e.event}/${e.phase ?? 'none'}`), [
    'ingest_preparation/none',
    'ingest_visibility/launch',
    'ingest_finalization/none',
    'ingest_visibility/terminal',
    'visibility_delivery/launch',
    'visibility_delivery/terminal',
  ]);
  assert.equal(result.events[1].visibility, 'toast');
  assert.equal(result.events[1].launch_mode, result.events[3].launch_mode);
  assert.equal(result.events[3].outcome, stored.status);
  assert.ok(['emitted', 'failed', 'aborted'].includes(result.events[4].outcome));
  assert.ok(['emitted', 'failed', 'aborted'].includes(result.events[5].outcome));
});

test('silent and failing notifications cannot change ingestion state or exceed two calls', async () => {
  for (const visibility of ['silent', 'toast']) {
    const { root, workspace, wiki, skills } = await fixture();
    await writeFile(join(root, 'config.json'), JSON.stringify({ background_ingest: { visibility } }));
    const calls = [];
    const result = await runWorker({
      harness: 'opencode', workspace, globalRoot: root, skillsRoot: skills, env: { ...ON },
      readiness: { ready: true, runtimePath: '/private/loam' },
      runtimeRunner: async ({ args }) => args[0] === 'state'
        ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' }
        : { code: 0, stdout: JSON.stringify([{ path: 'src/a.js', mtime: '1', reason: 'new' }]), stderr: '' },
      modelRunner: async () => ({ completion: Promise.resolve({ code: 0 }) }),
      notify: async (event) => { calls.push(event); throw new Error('toast failed'); },
    });
    const stored = JSON.parse(await readFile(join(runRoot(root, workspace), 'last-run.json'), 'utf8'));
    assert.equal(result.reason, 'ok');
    assert.equal(stored.status, 'failed');
    assert.equal(await readFile(join(runRoot(root, workspace), 'lease.json')).then(() => true).catch(() => false), false);
    assert.equal(calls.length, visibility === 'silent' ? 0 : 2);
  }
});

test('detached worker launch forwards the hook-run correlation id', () => {
  let request;
  const workspace = resolve('/workspace');
  const result = startWorker({
    harness: 'codex',
    workspace,
    globalRoot: '/global',
    skillsRoot: '/skills',
    workerPath: '/worker.mjs',
    hookRunId: 17,
    env: { ...ON },
    spawn: (input) => { request = input; return 'started'; },
  });
  assert.equal(result, 'started');
  assert.deepEqual(request.args, [
    '/worker.mjs', '--harness', 'codex', '--workspace', workspace, '--hook-run-id', '17',
  ]);
});

test('Codex native boundary records one intent and falls back exactly once on the continuation Stop', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  const adapterRoot = join(root, 'plugins', 'version');
  await mkdir(adapterRoot, { recursive: true });
  await writeFile(join(root, 'install.json'), JSON.stringify({ adapter_root: adapterRoot }));
  await writeFile(join(root, 'config.json'), JSON.stringify({ background_ingest: { visibility: 'native', min_interval_seconds: 0 } }));
  const spawns = [];
  const options = {
    harness: 'codex', globalRoot: root, skillsRoot: skills, env: { ...ON },
    payload: { cwd: workspace, session_id: 'session-1', stop_hook_active: false },
    hookRunId: 41,
    spawn: (request) => { spawns.push(request); return { pid: 123 }; },
    ...actionableRuntime(wiki),
  };

  const first = await dispatchBoundary(options);
  assert.equal(first.action, 'spawn_worker');
  assert.equal(first.native_continuation.decision, 'block');
  assert.match(first.native_continuation.reason, /fork_turns set to "none"/u);
  assert.match(first.native_continuation.reason, /task_name set to "loam_ingest_stop_<N>"/u);
  assert.equal(spawns.length, 0, 'first native Stop must not start a detached worker');
  const intentPath = join(runRoot(root, workspace), 'native-intent.json');
  const intent = JSON.parse(await readFile(intentPath, 'utf8'));
  assert.equal(intent.workspace, workspace);
  assert.equal(intent.session_id, 'session-1');
  assert.equal(intent.claim, 'pending');

  assert.deepEqual(await dispatchBoundary(options), { action: 'skip', reason: 'busy', workspace });
  assert.equal(spawns.length, 0, 'duplicate first Stop must not issue another continuation or spawn');

  const fallback = await dispatchBoundary({
    ...options,
    hookRunId: 42,
    payload: { ...options.payload, stop_hook_active: true },
  });
  assert.equal(fallback.action, 'spawn_worker');
  assert.equal(fallback.native_fallback, true);
  assert.equal(spawns.length, 1);
  assert.ok(spawns[0].args.includes('42'));
  const claim = JSON.parse(await readFile(join(runRoot(root, workspace), 'native-claim.json'), 'utf8'));
  assert.equal(claim.claim, 'fallback');
  assert.equal(claim.intent_id, intent.intent_id);

  assert.deepEqual(await dispatchBoundary({
    ...options,
    payload: { ...options.payload, stop_hook_active: true },
  }), { action: 'skip', reason: 'busy', workspace });
  assert.equal(spawns.length, 1, 'duplicate continuation must not start a second fallback');
});

test('Codex native cheap skips, bound intents, stale intents, and corrupt state are deterministic', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  const adapterRoot = join(root, 'plugins', 'version');
  await mkdir(adapterRoot, { recursive: true });
  await writeFile(join(root, 'install.json'), JSON.stringify({ adapter_root: adapterRoot }));
  await writeFile(join(root, 'config.json'), JSON.stringify({ background_ingest: { visibility: 'native', timeout_seconds: 1 } }));
  const intentRoot = runRoot(root, workspace);
  let spawns = 0;
  const base = {
    harness: 'codex', globalRoot: root, skillsRoot: skills, now: 100,
    payload: { cwd: workspace, session_id: 'session-2' }, env: { ...ON },
    spawn: () => { spawns += 1; return { pid: 1 }; },
    ...actionableRuntime(wiki),
  };

  assert.deepEqual(await dispatchBoundary({ ...base, env: { ...PIN, LOAM_INGEST_BACKGROUND: '0' } }), { action: 'skip', reason: 'disabled' });
  await assert.rejects(() => readFile(join(intentRoot, 'native-intent.json')), { code: 'ENOENT' });

  const first = await dispatchBoundary(base);
  assert.equal(first.native_continuation.decision, 'block');
  const intent = JSON.parse(await readFile(join(intentRoot, 'native-intent.json'), 'utf8'));
  await writeFile(join(intentRoot, 'native-claim.json'), JSON.stringify({ ...intent, claim: 'agent', agent_id: 'agent-1' }));
  await rm(join(intentRoot, 'native-intent.json'));
  assert.deepEqual(await dispatchBoundary({
    ...base,
    payload: { ...base.payload, stop_hook_active: true },
  }), { action: 'skip', reason: 'busy', workspace });
  assert.equal(spawns, 0, 'a bound native intent must never fall back');

  await rm(join(intentRoot, 'native-claim.json'));
  const replacement = await dispatchBoundary({ ...base, now: 2_000 });
  assert.equal(replacement.native_continuation.decision, 'block', 'an expired intent must not suppress a later continuation');
  const replacedIntent = JSON.parse(await readFile(join(intentRoot, 'native-intent.json'), 'utf8'));
  assert.notEqual(replacedIntent.intent_id, intent.intent_id);

  await writeFile(join(intentRoot, 'native-intent.json'), '{malformed');
  const degraded = await dispatchBoundary({
    ...base,
    now: 2_001,
    payload: { ...base.payload, stop_hook_active: true },
  });
  assert.equal(degraded.action, 'spawn_worker');
  assert.equal(degraded.native_fallback, true);
  assert.equal(spawns, 1, 'corrupt intent state must degrade to one detached worker');
});

test('Codex native fallback launch failure clears its claim for a later attempt', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  await writeFile(join(root, 'config.json'), JSON.stringify({ background_ingest: { visibility: 'native' } }));
  const options = {
    harness: 'codex', globalRoot: root, skillsRoot: skills, env: { ...ON },
    payload: { cwd: workspace, session_id: 'retry-session' },
    ...actionableRuntime(wiki),
  };

  assert.equal((await dispatchBoundary(options)).native_continuation.decision, 'block');
  assert.deepEqual(await dispatchBoundary({
    ...options,
    payload: { ...options.payload, stop_hook_active: true },
  }), { action: 'skip', reason: 'unavailable', detail: 'installed ingestion worker is unavailable' });
  await assert.rejects(() => readFile(join(runRoot(root, workspace), 'native-claim.json')), { code: 'ENOENT' });
  assert.equal((await dispatchBoundary(options)).native_continuation.decision, 'block');
});

test('Codex native boundary skips every no-work state before recording an intent', async () => {
  const cases = [
    { detail: 'wiki_missing', state: ({ wiki }) => ({ wiki_root: join(wiki, 'missing'), hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }) },
    { detail: 'codegraph_missing', removeCodegraph: true, state: ({ wiki }) => ({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }) },
    { detail: 'no_pending', state: ({ wiki }) => ({ wiki_root: wiki, hints: [] }) },
    { detail: 'no_actionable_work', entries: [], state: ({ wiki }) => ({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }) },
  ];
  for (const item of cases) {
    const { root, workspace, wiki, skills } = await fixture();
    if (item.removeCodegraph) await rm(join(wiki, 'code'), { recursive: true });
    await writeFile(join(root, 'config.json'), JSON.stringify({ background_ingest: { visibility: 'native', min_interval_seconds: 0 } }));
    const state = item.state({ wiki });
    const result = await dispatchBoundary({
      harness: 'codex', payload: { cwd: workspace }, globalRoot: root, skillsRoot: skills, env: { ...ON },
      readiness: { ready: true, runtimePath: '/private/loam' },
      runtimeRunner: async ({ args }) => args[0] === 'state'
        ? { code: 0, stdout: JSON.stringify(state), stderr: '' }
        : { code: 0, stdout: JSON.stringify(item.entries), stderr: '' },
    });
    assert.deepEqual(result, { action: 'skip', reason: 'nothing_to_do', workspace }, item.detail);
    await assert.rejects(() => readFile(join(runRoot(root, workspace), 'native-intent.json')), { code: 'ENOENT' });
    const stored = JSON.parse(await readFile(join(runRoot(root, workspace), 'last-run.json'), 'utf8'));
    assert.equal(stored.status, 'skipped', item.detail);
    assert.equal(stored.reason, 'nothing_to_do', item.detail);
    assert.equal(stored.detail, item.detail, item.detail);
  }
});

test('Codex native boundary fails closed when its zero-token preflight is unavailable', async () => {
  for (const item of [
    { detail: 'runtime_missing', readiness: { ready: false, category: 'runtime_missing' } },
    { detail: 'probe_timeout', response: { code: null, category: 'timeout', stdout: '', stderr: '' } },
    { detail: 'probe_failed', response: { code: 1, stdout: '', stderr: 'failed' } },
  ]) {
    const { root, workspace, skills } = await fixture();
    await writeFile(join(root, 'config.json'), JSON.stringify({ background_ingest: { visibility: 'native', min_interval_seconds: 0 } }));
    const result = await dispatchBoundary({
      harness: 'codex', payload: { cwd: workspace }, globalRoot: root, skillsRoot: skills, env: { ...ON },
      readiness: item.readiness || { ready: true, runtimePath: '/private/loam' },
      runtimeRunner: async () => item.response,
    });
    assert.deepEqual(result, { action: 'skip', reason: 'unavailable', workspace }, item.detail);
    await assert.rejects(() => readFile(join(runRoot(root, workspace), 'native-intent.json')), { code: 'ENOENT' });
    const stored = JSON.parse(await readFile(join(runRoot(root, workspace), 'last-run.json'), 'utf8'));
    assert.equal(stored.detail, item.detail, item.detail);
  }
});

test('Codex native agent revalidates if work disappears after the boundary preflight', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  await nativeInstall(root);
  await writeFile(join(root, 'config.json'), JSON.stringify({ background_ingest: { visibility: 'native', min_interval_seconds: 0 } }));
  let pending = true;
  const readiness = { ready: true, runtimePath: '/private/loam' };
  const runtimeRunner = async ({ args }) => args[0] === 'state'
    ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: pending ? 1 : 0 } }] }), stderr: '' }
    : { code: 0, stdout: JSON.stringify(pending ? [{ path: 'src/a.js', mtime: '1', reason: 'new' }] : []), stderr: '' };
  const boundary = await dispatchBoundary({
    harness: 'codex', payload: { cwd: workspace }, globalRoot: root, skillsRoot: skills,
    readiness, runtimeRunner, env: { ...ON },
  });
  assert.equal(boundary.native_continuation.decision, 'block');
  assert.equal((await bindNativeAgent({ globalRoot: root, workspace, agentId: 'agent-race' })).status, 'bound');

  pending = false;
  assert.deepEqual(await prepareNativeAgentRun({
    globalRoot: root, workspace, agentId: 'agent-race', skillsRoot: skills,
    readiness, runtimeRunner, env: { ...ON },
  }), { action: 'skip', reason: 'nothing_to_do' });
  await assert.rejects(() => readFile(join(runRoot(root, workspace), 'lease.json')), { code: 'ENOENT' });
  const finalized = await finalizeNativeAgentRun({ globalRoot: root, workspace, agentId: 'agent-race', env: { ...ON } });
  assert.equal(finalized.reason, 'nothing_to_do');
  assert.equal(finalized.owns_claim, true);
});

test('Codex native race admits only the first lease holder in either ordering', async () => {
  for (const order of ['fallback-first', 'native-first']) {
    const { root, workspace, wiki, skills } = await fixture();
    let diffCalls = 0;
    const runtimeRunner = async ({ args }) => args[0] === 'state'
      ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' }
      : { code: 0, stdout: JSON.stringify(diffCalls++ === 0 ? [{ path: 'src/a.js', mtime: '1', reason: 'new' }] : []), stderr: '' };
    const options = {
      harness: 'codex', workspace, globalRoot: root, skillsRoot: skills,
      readiness: { ready: true, runtimePath: '/private/loam' }, runtimeRunner,
      env: { ...PIN, LOAM_INGEST_BACKGROUND: '1' },
    };

    const first = await prepareWorkerRun(options);
    const late = await prepareWorkerRun(options);
    assert.equal(first.action, 'run', order);
    assert.deepEqual(late, { action: 'skip', result: { reason: 'busy' } }, order);
    await finalizeWorkerRun(first, { launch: { background: false }, result: { code: 0 } });
    await assert.rejects(() => readFile(join(runRoot(root, workspace), 'lease.json')), { code: 'ENOENT' });
  }
});

test('Codex loam_ingestor binding prepares first and finalizes from verified state', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  const { adapterRoot, integrationPath } = await nativeInstall(root);
  await writeFile(join(root, 'config.json'), JSON.stringify({ background_ingest: { visibility: 'native', min_interval_seconds: 0 } }));
  let ingested = false;
  const readiness = { ready: true, runtimePath: '/private/loam' };
  const runtimeRunner = async ({ args }) => args[0] === 'state'
    ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: ingested ? 0 : 1 } }] }), stderr: '' }
    : { code: 0, stdout: JSON.stringify(ingested ? [] : [{ path: 'src/a.js', mtime: '1', reason: 'new' }]), stderr: '' };

  const boundary = {
    harness: 'codex', payload: { cwd: workspace, session_id: 'parent-1' },
    globalRoot: root, skillsRoot: skills, readiness, runtimeRunner, env: { ...ON },
  };
  assert.equal((await dispatchBoundary(boundary)).native_continuation.decision, 'block');
  const bound = await bindNativeAgent({ globalRoot: root, workspace, agentId: 'agent-1' });
  assert.equal(bound.status, 'bound');
  assert.equal(bound.owns_claim, true);
  assert.equal(bound.integration_path, integrationPath);
  assert.equal(bound.adapter_path, adapterRoot);
  assert.equal(bound.worker_path, join(adapterRoot, 'ingest-worker.mjs'));
  const claim = JSON.parse(await readFile(join(runRoot(root, workspace), 'native-claim.json'), 'utf8'));
  assert.equal(claim.claim, 'agent');
  assert.equal(claim.agent_id, 'agent-1');

  const prepared = await prepareNativeAgentRun({
    globalRoot: root, workspace, agentId: 'agent-1', skillsRoot: skills,
    readiness, runtimeRunner, env: { ...ON },
  });
  assert.deepEqual(prepared, { action: 'run' });
  const lease = JSON.parse(await readFile(join(runRoot(root, workspace), 'lease.json'), 'utf8'));
  assert.equal(lease.launch_mode, 'codex_native');
  assert.equal(lease.child_identity.agent_id, 'agent-1');
  const agentFile = (await readdir(runRoot(root, workspace))).find((name) => name.startsWith('native-agent-'));
  const agentRecord = JSON.parse(await readFile(join(runRoot(root, workspace), agentFile), 'utf8'));
  await writeFile(join(runRoot(root, workspace), agentFile), JSON.stringify({ ...agentRecord, expires_at: 0 }));

  ingested = true;
  const finalized = await finalizeNativeAgentRun({
    globalRoot: root, workspace, agentId: 'agent-1', runtimeRunner, env: { ...ON },
  });
  assert.equal(finalized.reason, 'ok');
  assert.equal(finalized.owns_claim, true);
  const stored = JSON.parse(await readFile(join(runRoot(root, workspace), 'last-run.json'), 'utf8'));
  assert.equal(stored.status, 'ok');
  await assert.rejects(() => readFile(join(runRoot(root, workspace), 'lease.json')), { code: 'ENOENT' });
  assert.deepEqual(await finalizeNativeAgentRun({ globalRoot: root, workspace, agentId: 'agent-1', env: { ...ON } }), { reason: 'busy' });
});

test('Codex loam_ingestor preparation skips after fallback wins and missing or malformed intents stay inert', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  await nativeInstall(root);
  await writeFile(join(root, 'config.json'), JSON.stringify({ background_ingest: { visibility: 'native', min_interval_seconds: 0 } }));
  const readiness = { ready: true, runtimePath: '/private/loam' };
  const runtimeRunner = async ({ args }) => args[0] === 'state'
    ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' }
    : { code: 0, stdout: JSON.stringify([{ path: 'src/a.js', mtime: '1', reason: 'new' }]), stderr: '' };
  const options = {
    harness: 'codex', payload: { cwd: workspace, session_id: 'parent-2' }, globalRoot: root,
    skillsRoot: skills, readiness, runtimeRunner, env: { ...ON }, spawn: () => ({ pid: 1 }),
  };
  assert.equal((await dispatchBoundary(options)).native_continuation.decision, 'block');
  assert.equal((await dispatchBoundary({ ...options, payload: { ...options.payload, stop_hook_active: true } })).native_fallback, true);
  const late = await bindNativeAgent({ globalRoot: root, workspace, agentId: 'agent-late' });
  assert.equal(late.status, 'late');
  assert.equal(late.owns_claim, false);

  const fallback = await prepareWorkerRun({
    harness: 'codex', workspace, globalRoot: root, skillsRoot: skills,
    readiness, runtimeRunner, env: { ...ON },
  });
  assert.equal(fallback.action, 'run');
  assert.deepEqual(await prepareNativeAgentRun({
    globalRoot: root, workspace, agentId: 'agent-late', skillsRoot: skills,
    readiness, runtimeRunner, env: { ...ON },
  }), { action: 'skip', reason: 'busy' });
  await finalizeWorkerRun(fallback, { launch: { background: false }, result: { code: 0 } });

  const missingWorkspace = join(root, 'missing-workspace');
  await mkdir(missingWorkspace);
  assert.deepEqual(await bindNativeAgent({ globalRoot: root, workspace: missingWorkspace, agentId: 'agent-none' }), { status: 'missing' });
  await mkdir(runRoot(root, missingWorkspace), { recursive: true });
  await writeFile(join(runRoot(root, missingWorkspace), 'native-intent.json'), '{malformed');
  assert.deepEqual(await bindNativeAgent({ globalRoot: root, workspace: missingWorkspace, agentId: 'agent-bad' }), { status: 'malformed' });
  assert.deepEqual(await bindNativeAgent({ globalRoot: root, workspace, agentId: 'bad\nagent' }), { status: 'invalid' });
});

test('Codex loam_ingestor stop aborts an unprepared bound intent without trusting assistant text', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  await nativeInstall(root);
  await writeFile(join(root, 'config.json'), JSON.stringify({ background_ingest: { visibility: 'native' } }));
  assert.equal((await dispatchBoundary({
    harness: 'codex', payload: { cwd: workspace }, globalRoot: root, skillsRoot: skills, env: { ...ON },
    ...actionableRuntime(wiki),
  })).native_continuation.decision, 'block');
  await bindNativeAgent({ globalRoot: root, workspace, agentId: 'agent-abort' });
  const aborted = await finalizeNativeAgentRun({ globalRoot: root, workspace, agentId: 'agent-abort', env: { ...ON } });
  assert.equal(aborted.reason, 'unavailable');
  assert.equal(aborted.owns_claim, true);
});

test('worker leases before full state and issues the exact exclusions-aware diff argv', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  const calls = [];
  let modelCalls = 0;
  const readiness = { ready: true, runtimePath: '/private/loam' };
  const runtimeRunner = async ({ args }) => {
    calls.push(args);
    if (args[0] === 'state') {
      return {
        code: 0,
        stdout: JSON.stringify({
          wiki_root: wiki,
          hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }],
        }),
        stderr: '',
      };
    }
    return { code: 0, stdout: JSON.stringify([{ path: 'src/a.js', mtime: '1', reason: 'new' }]), stderr: '' };
  };
  const result = await runWorker({
    harness: 'opencode', workspace, globalRoot: root, skillsRoot: skills,
    readiness, runtimeRunner, env: { ...PIN, LOAM_INGEST_BACKGROUND: '1' },
    modelRunner: async ({ lease }) => {
      modelCalls += 1;
      assert.equal(lease.launch_state, 'planned');
      assert.equal(lease.actionable_fingerprint.length, 64);
      return { completion: Promise.resolve({ code: 0 }) };
    },
  });
  assert.equal(result.reason, 'ok');
  assert.equal(modelCalls, 1);
  assert.deepEqual(calls[0], ['state', workspace]);
  assert.deepEqual(calls[1], [
    'codegraph', 'diff', workspace, wiki, '--exclusions', join(skills, 'loam-ingesting-codebase', 'references', 'ingestion-exclusions.md'),
  ]);
  assert.equal(calls[2][0], 'state');
  assert.equal(calls[2].includes('--fast'), false);
  assert.equal(await readFile(join(runRoot(root, workspace), 'last-run.json'), 'utf8').then((value) => value.includes('"status":"failed"')), true);
});

test('worker preparation and finalization expose one reusable safety lifecycle', async () => {
  const lifecycle = await import('../integration/ingest.mjs');
  assert.equal(typeof lifecycle.prepareWorkerRun, 'function');
  assert.equal(typeof lifecycle.finalizeWorkerRun, 'function');
  const { root, workspace, wiki, skills } = await fixture();
  let diffCalls = 0;
  const runtimeRunner = async ({ args }) => {
    if (args[0] === 'state') {
      return { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' };
    }
    diffCalls += 1;
    return {
      code: 0,
      stdout: JSON.stringify(diffCalls === 1 ? [{ path: 'src/a.js', mtime: '1', reason: 'new' }] : []),
      stderr: '',
    };
  };
  const prepared = await lifecycle.prepareWorkerRun({
    harness: 'codex', workspace, globalRoot: root, skillsRoot: skills,
    readiness: { ready: true, runtimePath: '/private/loam' }, runtimeRunner,
    env: { ...PIN, LOAM_INGEST_BACKGROUND: '1' },
  });
  assert.equal(prepared.action, 'run', JSON.stringify(prepared));
  assert.equal(prepared.intent.lease_id, prepared.lease.lease_id);
  assert.equal(prepared.intent.actionable_fingerprint.length, 64);
  const persistedIntent = JSON.parse(await readFile(join(runRoot(root, workspace), 'lease.json'), 'utf8'));
  assert.equal(persistedIntent.lease_id, prepared.intent.lease_id);
  assert.equal(persistedIntent.actionable_count, 1);

  const result = await lifecycle.finalizeWorkerRun(prepared, {
    launch: { background: false },
    result: { code: 0 },
  });
  assert.equal(result.reason, 'ok');
  // T5: the worker buffered a typed preparation-admitted then finalization event.
  assert.equal(prepared.events.length, 2);
  assert.deepEqual(prepared.events[0], {
    event: 'ingest_preparation', outcome: 'admitted',
    launch_mode: prepared.lease.launch_mode, lease_id: prepared.lease.lease_id,
    actionable_digest: prepared.fingerprint.fingerprint, actionable_count: 1,
    deadline_ms: prepared.events[0].deadline_ms,
  });
  assert.ok(Number.isInteger(prepared.events[0].deadline_ms) && prepared.events[0].deadline_ms > 0);
  assert.equal(prepared.events[1].event, 'ingest_finalization');
  assert.equal(prepared.events[1].outcome, 'ok');
  assert.equal(prepared.events[1].pre_digest, prepared.fingerprint.fingerprint);
  assert.equal(prepared.events[1].post_digest.length, 64);
  assert.equal(prepared.events[1].actionable_count, 1);
  assert.equal(JSON.parse(await readFile(join(runRoot(root, workspace), 'last-run.json'), 'utf8')).status, 'ok');
  await assert.rejects(() => readFile(join(runRoot(root, workspace), 'lease.json')), (error) => error.code === 'ENOENT');

  const skippedRoot = join(root, 'skip');
  const skipped = await lifecycle.prepareWorkerRun({
    harness: 'codex', workspace, globalRoot: skippedRoot, skillsRoot: skills,
    readiness: { ready: true, runtimePath: '/private/loam' },
    runtimeRunner: async () => ({ code: 0, stdout: JSON.stringify({ wiki_root: '', hints: [] }), stderr: '' }),
    env: { ...PIN, LOAM_INGEST_BACKGROUND: '1' },
  });
  assert.deepEqual(skipped, {
    action: 'skip',
    result: {
      reason: 'nothing_to_do',
      events: [{ event: 'ingest_preparation', outcome: 'skipped', reason: 'nothing_to_do' }],
    },
  });
  await assert.rejects(() => readFile(join(runRoot(skippedRoot, workspace), 'lease.json')), (error) => error.code === 'ENOENT');
});

test('worker preparation preserves skip classifications and never strands its lease', async () => {
  const { prepareWorkerRun } = await import('../integration/ingest.mjs');
  const cases = [
    { name: 'disabled', expected: 'disabled', detail: undefined, config: { enabled: false }, env: { ...PIN } },
    { name: 'backoff', expected: 'too_soon', detail: 'backoff', previous: { schema: 1, backoff_until: Date.now() + 60_000 } },
    { name: 'debounced', expected: 'too_soon', detail: 'debounced', previous: { schema: 1, status: 'ok', completed_at: Date.now() } },
    { name: 'runtime', expected: 'unavailable', detail: 'runtime_missing', readiness: { ready: false, category: 'runtime_missing' } },
    { name: 'probe-timeout', expected: 'unavailable', detail: 'probe_timeout', stateResponse: { code: null, category: 'timeout', stdout: '', stderr: '' } },
    { name: 'probe-malformed', expected: 'unavailable', detail: 'malformed_state', stateResponse: { code: 0, stdout: '{', stderr: '' } },
    { name: 'probe-failed', expected: 'unavailable', detail: 'probe_failed', stateResponse: { code: 1, stdout: '', stderr: 'failed' } },
    { name: 'wiki', expected: 'nothing_to_do', detail: 'wiki_missing', state: { wiki_root: '', hints: [] } },
    { name: 'codegraph', expected: 'nothing_to_do', detail: 'codegraph_missing', removeCodegraph: true },
    { name: 'pending', expected: 'nothing_to_do', detail: 'no_pending', state: { hints: [] } },
    { name: 'exclusions', expected: 'unavailable', detail: 'exclusions_unavailable', missingSkills: true },
    { name: 'diff-timeout', expected: 'unavailable', detail: 'probe_timeout', diffResponse: { code: null, category: 'timeout', stdout: '', stderr: '' } },
    { name: 'diff-failed', expected: 'unavailable', detail: 'probe_failed', diffResponse: { code: 1, stdout: '', stderr: 'failed' } },
    { name: 'diff-malformed', expected: 'unavailable', detail: 'malformed_state', diffResponse: { code: 0, stdout: '{', stderr: '' } },
    { name: 'fingerprint', expected: 'unavailable', detail: 'fingerprint_unavailable', entries: [{ path: '../outside.js', mtime: '1', reason: 'new' }] },
    { name: 'empty', expected: 'nothing_to_do', detail: 'no_actionable_work', entries: [] },
  ];
  for (const item of cases) {
    const { root, workspace, wiki, skills } = await fixture();
    const globalRoot = join(root, `global-${item.name}`);
    await mkdir(globalRoot, { recursive: true });
    if (item.config) await writeFile(join(globalRoot, 'config.json'), JSON.stringify({ background_ingest: item.config }));
    if (item.previous) {
      await mkdir(runRoot(globalRoot, workspace), { recursive: true });
      await writeFile(join(runRoot(globalRoot, workspace), 'last-run.json'), JSON.stringify(item.previous));
    }
    if (item.removeCodegraph) await rm(join(wiki, 'code'), { recursive: true });
    const defaultState = {
      wiki_root: wiki,
      hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }],
    };
    const state = { ...defaultState, ...(item.state || {}) };
    const runtimeRunner = async ({ args }) => {
      if (args[0] === 'state') {
        return item.stateResponse || { code: 0, stdout: JSON.stringify(state), stderr: '' };
      }
      return item.diffResponse || {
        code: 0,
        stdout: JSON.stringify(item.entries === undefined ? [{ path: 'src/a.js', mtime: '1', reason: 'new' }] : item.entries),
        stderr: '',
      };
    };
    const skipped = await prepareWorkerRun({
      harness: 'codex', workspace, globalRoot,
      skillsRoot: item.missingSkills ? join(root, 'missing-skills') : skills,
      readiness: item.readiness || { ready: true, runtimePath: '/private/loam' },
      runtimeRunner, env: item.env || { LOAM_INGEST_BACKGROUND: '1' },
    });
    assert.deepEqual(skipped, {
      action: 'skip',
      result: {
        reason: item.expected,
        events: [{ event: 'ingest_preparation', outcome: 'skipped', reason: item.expected }],
      },
    }, item.name);
    const stored = JSON.parse(await readFile(join(runRoot(globalRoot, workspace), 'last-run.json'), 'utf8'));
    assert.equal(stored.status, 'skipped', item.name);
    assert.equal(stored.detail, item.detail, item.name);
    await assert.rejects(() => readFile(join(runRoot(globalRoot, workspace), 'lease.json')), (error) => error.code === 'ENOENT');
  }
});

test('maintenance worker distinguishes missing wiki and missing codegraph before diff or model launch', async () => {
  const { root, workspace, skills, wiki } = await fixture();
  const cases = [
    { name: 'wiki_missing', state: { wiki_root: '', hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] } },
    { name: 'wiki_missing', state: { wiki_root: join(root, 'missing-wiki'), hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] } },
    { name: 'codegraph_missing', state: { wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }, removeCode: true },
  ];
  for (const item of cases) {
    if (item.removeCode) await rm(join(wiki, 'code'), { recursive: true, force: true });
    const calls = [];
    let modelCalls = 0;
    const result = await runWorker({
      harness: 'codex', workspace, globalRoot: join(root, item.name), skillsRoot: skills,
      readiness: { ready: true, runtimePath: '/private/loam' }, env: { ...PIN, LOAM_INGEST_BACKGROUND: '1' },
      runtimeRunner: async ({ args }) => {
        calls.push(args);
        return { code: 0, stdout: JSON.stringify({ ...item.state, hints: item.state.hints }), stderr: '' };
      },
      modelRunner: async () => { modelCalls += 1; return { completion: Promise.resolve({ code: 0 }) }; },
    });
    assert.equal(result.reason, 'nothing_to_do');
    assert.equal(modelCalls, 0);
    assert.equal(calls.length, 1);
    assert.equal(calls[0][0], 'state');
    if (item.removeCode) await assert.rejects(() => readFile(join(wiki, 'code')));
  }
});

test('a live lease blocks before runtime, capability, or model work', async () => {
  const { root, workspace, skills } = await fixture();
  const leaseRoot = runRoot(root, workspace);
  await mkdir(leaseRoot, { recursive: true });
  const identity = await childIdentity(process.pid);
  await writeFile(join(leaseRoot, 'lease.json'), JSON.stringify({
    schema: 1, lease_id: 'live', owner_pid: process.pid, ...identity, started_at: Date.now(),
  }));
  let runtimeCalls = 0;
  const result = await runWorker({
    harness: 'codex', workspace, globalRoot: root, skillsRoot: skills,
    runtimeRunner: async () => { runtimeCalls += 1; return { code: 0, stdout: '{}', stderr: '' }; },
    modelRunner: async () => { throw new Error('model must not launch'); },
  });
  assert.equal(result.reason, 'busy');
  assert.equal(runtimeCalls, 0);
});

test('a complete no-progress attempt backs off without fingerprint suppression state', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  let modelCalls = 0;
  const runtimeRunner = async ({ args }) => args[0] === 'state'
    ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' }
    : { code: 0, stdout: JSON.stringify([{ path: 'src/a.js', mtime: '1', reason: 'new' }]), stderr: '' };
  const run = () => runWorker({
    harness: 'codex', workspace, globalRoot: root, skillsRoot: skills,
    readiness: { ready: true, runtimePath: '/private/loam' }, runtimeRunner,
    env: { ...PIN, LOAM_INGEST_BACKGROUND: '1' },
    modelRunner: async () => { modelCalls += 1; return { completion: Promise.resolve({ code: 0 }) }; },
  });
  assert.equal((await run()).reason, 'ok');
  assert.equal((await run()).reason, 'too_soon');
  assert.equal(modelCalls, 1);
  const outcome = JSON.parse(await readFile(join(runRoot(root, workspace), 'last-run.json'), 'utf8'));
  assert.equal(outcome.no_progress_count, undefined);
  assert.equal(outcome.suppressed_fingerprint, undefined);
  assert.equal(typeof outcome.backoff_until, 'number');
});

test('a second admitted worker rechecks backoff after acquiring the lease', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  let modelCalls = 0;
  const runtimeRunner = async ({ args }) => args[0] === 'state'
    ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' }
    : { code: 0, stdout: JSON.stringify([{ path: 'src/a.js', mtime: '1', reason: 'new' }]), stderr: '' };
  const options = {
    harness: 'codex', workspace, globalRoot: root, skillsRoot: skills,
    readiness: { ready: true, runtimePath: '/private/loam' }, runtimeRunner,
    env: { ...PIN, LOAM_INGEST_BACKGROUND: '1' },
    modelRunner: async () => {
      modelCalls += 1;
      return { completion: Promise.resolve({ code: 1 }) };
    },
  };
  assert.equal((await runWorker(options)).reason, 'ok');
  assert.equal((await runWorker(options)).reason, 'too_soon');
  assert.equal(modelCalls, 1);
});

test('OpenCode creates a child, records identity before prompt, and verifies terminal ownership', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  const calls = [];
  let statusCalls = 0;
  const result = await runWorker({
    harness: 'opencode', workspace, globalRoot: root, skillsRoot: skills,
    readiness: { ready: true, runtimePath: '/private/loam' }, env: { ...PIN, LOAM_INGEST_BACKGROUND: '1' },
    runtimeRunner: async ({ args }) => args[0] === 'state'
      ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' }
      : { code: 0, stdout: JSON.stringify([{ path: 'src/a.js', mtime: '1', reason: 'new' }]), stderr: '' },
    openCodeSession: {
      parentSessionId: 'parent-1',
      createChild: async (input) => { calls.push(['create', input]); return { id: 'child-1' }; },
      promptAsync: async (input) => { calls.push(['prompt', input]); },
      status: async (id) => { calls.push(['status', id]); statusCalls += 1; return { type: statusCalls === 1 ? 'busy' : 'idle' }; },
      abort: async () => { calls.push(['abort']); },
    },
  });
  assert.equal(result.reason, 'ok');
  assert.equal(calls[0][0], 'create');
  assert.equal(calls[0][1].parentId, 'parent-1');
  assert.equal(calls[1][0], 'prompt');
  assert.equal(calls[1][1].sessionId, 'child-1');
  assert.ok(calls.some(([kind]) => kind === 'status'));
});

test('a dead worker and dead child lease is recovered before the first runtime probe', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  const runPath = runRoot(root, workspace);
  await mkdir(runPath, { recursive: true });
  await writeFile(join(runPath, 'lease.json'), JSON.stringify({
    schema: 1, lease_id: 'old-lease', workspace, harness: 'codex', owner_pid: 999998,
    boot_id: await bootIdentity(), process_start: '1',
    actionable_fingerprint: 'old-fingerprint', launch_mode: 'codex_exec', launch_state: 'launched',
    planned_identity: {}, child_identity: { pid: 999999, boot_id: await bootIdentity(), process_start: '1' },
  }));
  const calls = [];
  const result = await runWorker({
    harness: 'codex', workspace, globalRoot: root, skillsRoot: skills,
    readiness: { ready: true, runtimePath: '/private/loam' }, env: { ...PIN, LOAM_INGEST_BACKGROUND: '1' },
    runtimeRunner: async ({ args }) => {
      calls.push(args);
      return args[0] === 'state'
        ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' }
        : { code: 0, stdout: JSON.stringify([{ path: 'src/a.js', mtime: '1', reason: 'new' }]), stderr: '' };
    },
    modelRunner: async () => ({ completion: Promise.resolve({ code: 0 }) }),
  });
  assert.equal(result.reason, 'ok');
  assert.equal(calls[0][0], 'state');
  assert.equal(await readFile(join(runPath, 'lease.json')).then(() => true).catch(() => false), false);
});

test('expired orphan deadlines are terminal across every launch mode', async () => {
  for (const launchMode of ['opencode_child', 'claude_bg', 'claude_print', 'codex_exec', 'codex_native']) {
    const intent = await inspectIntent({
      present: true,
      malformed: false,
      value: {
        schema: 1,
        launch_mode: launchMode,
        launch_state: 'launched',
        hard_deadline: '1970-01-01T00:00:00.000Z',
        child_identity: { agent_id: 'agent-1' },
      },
    }, '/workspace', undefined, { PATH: '/definitely-missing' });
    assert.equal(intent.state, 'terminal', launchMode);
  }
});

test('expired deadlines do not reclaim a child still known to be live', async () => {
  const processChild = await childIdentity(process.pid);
  const common = {
    schema: 1,
    launch_state: 'launched',
    hard_deadline: '1970-01-01T00:00:00.000Z',
  };
  const processIntent = await inspectIntent({
    present: true,
    malformed: false,
    value: { ...common, launch_mode: 'codex_exec', child_identity: processChild },
  }, '/workspace');
  const openCodeIntent = await inspectIntent({
    present: true,
    malformed: false,
    value: { ...common, launch_mode: 'opencode_child', child_identity: { session_id: 'child-live' } },
  }, '/workspace', { status: async () => ({ type: 'busy' }) });

  assert.equal(processIntent.state, 'live');
  assert.equal(openCodeIntent.state, 'live');
});

test('an expired unknown OpenCode orphan is reclaimed before a new run', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  const runPath = runRoot(root, workspace);
  await mkdir(runPath, { recursive: true });
  await writeFile(join(runPath, 'lease.json'), JSON.stringify({
    schema: 1,
    lease_id: 'expired-opencode',
    workspace,
    harness: 'opencode',
    owner_pid: 999998,
    boot_id: await bootIdentity(),
    process_start: '1',
    launch_mode: 'opencode_child',
    launch_state: 'launched',
    hard_deadline: '1970-01-01T00:00:00.000Z',
    child_identity: { session_id: 'unknown-child' },
  }));
  let launches = 0;
  const result = await runWorker({
    harness: 'opencode', workspace, globalRoot: root, skillsRoot: skills,
    readiness: { ready: true, runtimePath: '/private/loam' }, env: { ...PIN, LOAM_INGEST_BACKGROUND: '1' },
    runtimeRunner: async ({ args }) => args[0] === 'state'
      ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' }
      : { code: 0, stdout: JSON.stringify([{ path: 'src/a.js', mtime: '1', reason: 'new' }]), stderr: '' },
    openCodeSession: {
      parentSessionId: 'new-parent',
      status: async () => ({ type: 'mystery' }),
    },
    modelRunner: async () => { launches += 1; return { completion: Promise.resolve({ code: 0 }) }; },
  });

  assert.equal(result.reason, 'ok');
  assert.equal(launches, 1);
  await assert.rejects(() => readFile(join(runPath, 'lease.json')), { code: 'ENOENT' });
});

test('OpenCode live child keeps the lease and intent when abort/requery cannot verify death', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  const result = await runWorker({
    harness: 'opencode', workspace, globalRoot: root, skillsRoot: skills,
    readiness: { ready: true, runtimePath: '/private/loam' }, env: { ...PIN, LOAM_INGEST_BACKGROUND: '1', LOAM_INGEST_TIMEOUT: '1' },
    runtimeRunner: async ({ args }) => args[0] === 'state'
      ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' }
      : { code: 0, stdout: JSON.stringify([{ path: 'src/a.js', mtime: '1', reason: 'new' }]), stderr: '' },
    openCodeSession: {
      parentSessionId: 'parent-1',
      createChild: async () => ({ id: 'child-live' }),
      promptAsync: async () => {},
      status: async () => ({ type: 'busy' }),
    },
  });
  assert.equal(result.reason, 'busy');
  const runPath = runRoot(root, workspace);
  assert.equal(JSON.parse(await readFile(join(runPath, 'lease.json'), 'utf8')).child_identity.session_id, 'child-live');
});

test('OpenCode prompt transport failure keeps ownership after child identity was published', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  const result = await runWorker({
    harness: 'opencode', workspace, globalRoot: root, skillsRoot: skills,
    readiness: { ready: true, runtimePath: '/private/loam' }, env: { ...PIN, LOAM_INGEST_BACKGROUND: '1' },
    runtimeRunner: async ({ args }) => args[0] === 'state'
      ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' }
      : { code: 0, stdout: JSON.stringify([{ path: 'src/a.js', mtime: '1', reason: 'new' }]), stderr: '' },
    openCodeSession: {
      parentSessionId: 'parent-1',
      createChild: async () => ({ id: 'child-transport-failed' }),
      promptAsync: async () => { throw new Error('ambiguous transport'); },
      status: async () => ({ type: 'busy' }),
    },
  });
  assert.equal(result.reason, 'busy');
  const runPath = runRoot(root, workspace);
  assert.equal(JSON.parse(await readFile(join(runPath, 'lease.json'), 'utf8')).child_identity.session_id, 'child-transport-failed');
});

test('published adapters load only the staged integration after the source tree disappears', async () => {
  const root = await mkdtemp(join(tmpdir(), 'loam-published-'));
  const integrationRoot = join(root, 'integration', 'version');
  const adapterRoot = join(root, 'plugins', 'version');
  await mkdir(integrationRoot, { recursive: true });
  await mkdir(adapterRoot, { recursive: true });
  for (const name of await readdir(new URL('../integration/', import.meta.url))) {
    if (name.endsWith('.mjs')) await writeFile(join(integrationRoot, name), await readFile(new URL(`../integration/${name}`, import.meta.url)));
  }
  for (const name of ['claude-stop.mjs', 'codex-stop.mjs', 'ingest-worker.mjs', 'ingest-modules.mjs', 'opencode.mjs']) {
    await writeFile(join(adapterRoot, name), await readFile(new URL(`../adapters/${name}`, import.meta.url)));
  }
  const previousPath = process.env.LOAM_INTEGRATION_PATH;
  process.env.LOAM_INTEGRATION_PATH = join(integrationRoot, 'loam.mjs');
  const env = { ...hermeticEnv(), LOAM_INTEGRATION_PATH: join(integrationRoot, 'loam.mjs'), LOAM_INGEST_BACKGROUND: '0', LOAM_INGEST_GLOBAL_ROOT: join(root, 'global'), LOAM_INGEST_SKILLS_ROOT: join(root, 'skills') };
  try {
    const claude = await import(`${pathToFileURL(join(adapterRoot, 'claude-stop.mjs')).href}?test=claude`);
    assert.equal((await claude.main({ env, payload: { cwd: root } })).reason, 'disabled');
    assert.equal((await claude.main({
      env: { ...env, LOAM_INGEST_BACKGROUND: '1' },
      payload: { cwd: root, agent_type: 'loam:ingestor' },
    })).reason, 'disabled');
    const codex = await import(`${pathToFileURL(join(adapterRoot, 'codex-stop.mjs')).href}?test=codex`);
    assert.deepEqual(await codex.main({ env, input: { cwd: root } }), {});
    const stdout = await new Promise((resolvePromise, reject) => {
      const child = spawn(process.execPath, [join(adapterRoot, 'codex-stop.mjs')], {
        env, stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true,
      });
      let output = '';
      let error = '';
      child.stdout.on('data', (chunk) => { output += chunk; });
      child.stderr.on('data', (chunk) => { error += chunk; });
      child.once('error', reject);
      child.once('close', (code) => code === 0 ? resolvePromise(output) : reject(new Error(error)));
      child.stdin.end(JSON.stringify({ cwd: root, session_id: 'verify', stop_hook_active: false }));
    });
    assert.equal(stdout, '{}');
    const worker = await import(`${pathToFileURL(join(adapterRoot, 'ingest-worker.mjs')).href}?test=worker`);
    assert.equal(typeof worker.main, 'function');
    const opencode = await import(`${pathToFileURL(join(adapterRoot, 'opencode.mjs')).href}?test=opencode`);
    // The plugin file exports exactly one symbol (the OpenCode loader calls every
    // top-level export as a plugin factory); the adapter factory rides on it.
    assert.equal(typeof opencode.LoamPlugin, 'function');
    assert.equal(typeof opencode.LoamPlugin.createOpenCodeAdapter, 'function');
  } finally {
    if (previousPath === undefined) delete process.env.LOAM_INTEGRATION_PATH;
    else process.env.LOAM_INTEGRATION_PATH = previousPath;
  }
});

test('process descriptors quote Windows batch commands without a shell', async () => {
  const descriptor = processDescriptor({
    command: process.execPath,
    args: ['--version'],
    platform: process.platform,
  });
  assert.equal(descriptor.shell, false);
  assert.equal(descriptor.executable, process.execPath);
  const batch = join(tmpdir(), 'loam-tool.cmd');
  await writeFile(batch, '@echo off\n');
  const windows = processDescriptor({
    command: batch,
    args: ['path with spaces & punctuation'],
    platform: 'win32',
    env: { ComSpec: process.execPath, SystemRoot: '/Windows' },
  });
  assert.equal(windows.kind, 'cmd');
  assert.deepEqual(windows.args, ['/d', '/s', '/c', `""${batch}" "path with spaces & punctuation""`]);
  assert.equal(windows.windowsVerbatimArguments, true);
  const quoted = processDescriptor({
    command: batch,
    args: ['say "yes"', '!value!'],
    platform: 'win32',
    env: { ComSpec: process.execPath },
  });
  assert.equal(quoted.args[3], `""${batch}" "say ""yes""" "!value!""`);
  assert.throws(() => processDescriptor({
    command: batch,
    args: ['%PATH%'],
    platform: 'win32',
    env: { ComSpec: process.execPath },
  }), /percent expansion/);
  assert.throws(() => processDescriptor({
    command: batch, platform: 'win32', env: { ComSpec: join(tmpdir(), 'missing-cmd.exe') },
  }), /ComSpec/);
  assert.equal(resolveExecutable(process.execPath), process.execPath);
});

test('Windows batch launch executes from a spaced path', { skip: process.platform !== 'win32' }, async () => {
  const root = await mkdtemp(join(tmpdir(), 'loam batch '));
  const batch = join(root, 'echo args.cmd');
  try {
    await writeFile(batch, '@echo off\r\necho %~1^|%~2\r\n');
    const started = startTracked({
      command: batch,
      args: ['alpha beta', 'gamma'],
      cwd: root,
      env: hermeticEnv(),
      timeoutMs: 10_000,
    });
    const result = await started.completion;
    assert.equal(result.code, 0, result.stderr);
    assert.equal(result.stdout.trim(), 'alpha beta|gamma');
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test('Claude uses a help-only capability check, falls back cleanly, and receives the source-safety prompt', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  await writeFile(join(root, 'config.json'), JSON.stringify({ background_ingest: { visibility: 'toast' } }));
  const bin = await mkdtemp(join(tmpdir(), 'loam-claude-'));
  const command = join(bin, process.platform === 'win32' ? 'claude.cmd' : 'claude');
  const script = process.platform === 'win32' ? join(bin, 'claude-shim.cjs') : command;
  const calls = join(bin, 'calls.jsonl');
  await writeFile(script, `#!/usr/bin/env node
const fs = require('node:fs');
const args = process.argv.slice(2);
fs.appendFileSync(process.env.LOAM_TEST_CALLS, JSON.stringify(args) + '\\n');
if (args[0] === '--help') { process.stdout.write('--bg'); process.exit(0); }
process.exit(args[0] === '--bg' ? 1 : 0);
`);
  if (process.platform === 'win32') {
    await writeFile(command, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);
  } else {
    await chmod(command, 0o700);
  }
  const source = await readFile(join(workspace, 'src', 'a.js'), 'utf8');
  const notifications = [];
  const result = await runWorker({
    harness: 'claude', workspace, globalRoot: root, skillsRoot: skills,
    readiness: { ready: true, runtimePath: '/private/loam' },
    env: hermeticEnv({ PATH: [bin, process.env.PATH || ''].filter(Boolean).join(delimiter), LOAM_TEST_CALLS: calls, LOAM_INGEST_BACKGROUND: '1' }),
    runtimeRunner: async ({ args }) => args[0] === 'state'
      ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' }
      : { code: 0, stdout: JSON.stringify([{ path: 'src/a.js', mtime: '1', reason: 'new' }]), stderr: '' },
    notify: async (event) => {
      if (event.phase === 'launch' && event.launchMode === 'claude_bg') notifications.push(event);
    },
  });
  const argv = (await readFile(calls, 'utf8')).trim().split('\n').map(JSON.parse);
  assert.equal(result.reason, 'ok');
  assert.deepEqual(argv.map((args) => args[0]), ['--help', '--bg', '-p']);
  assert.match(argv.at(-1)[1], /Do not modify source files, commit, or push/u);
  assert.match(argv.at(-1)[1], /Do not spawn other agents or subagents\./u);
  assert.equal(notifications.length, 0, 'failed background registration must not report a planned Agent View name');
  assert.equal(await readFile(join(workspace, 'src', 'a.js'), 'utf8'), source);
});

test('Claude loam:ingestor uses a unique registered Agent View session with non-interactive launch arguments', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  const bin = await mkdtemp(join(tmpdir(), 'loam-claude-visible-'));
  const command = join(bin, process.platform === 'win32' ? 'claude.cmd' : 'claude');
  const script = process.platform === 'win32' ? join(bin, 'claude-shim.cjs') : command;
  const calls = join(bin, 'calls.jsonl');
  const state = join(bin, 'agent.json');
  await writeFile(script, `#!/usr/bin/env node
const fs = require('node:fs');
const args = process.argv.slice(2);
fs.appendFileSync(process.env.LOAM_TEST_CALLS, JSON.stringify(args) + '\\n');
if (args[0] === '--help') { process.stdout.write('--bg'); process.exit(0); }
if (args[0] === '--bg') {
  let agents = [];
  try { agents = JSON.parse(fs.readFileSync(process.env.LOAM_TEST_AGENT, 'utf8')); } catch {}
  agents.push({ name: args[args.indexOf('--name') + 1], id: 'agent-' + (agents.length + 1), queries: 0 });
  fs.writeFileSync(process.env.LOAM_TEST_AGENT, JSON.stringify(agents));
  process.stdout.write('backgrounded · stdout-wrong');
  process.exit(0);
}
if (args[0] === 'agents') {
  const agents = JSON.parse(fs.readFileSync(process.env.LOAM_TEST_AGENT, 'utf8'));
  agents[agents.length - 1].queries += 1;
  fs.writeFileSync(process.env.LOAM_TEST_AGENT, JSON.stringify(agents));
  process.stdout.write(JSON.stringify([
    { name: 'unrelated-agent', id: 'agent-wrong', status: 'done' },
    ...agents.map((agent, index) => ({
      ...agent,
      status: index === agents.length - 1 && agent.queries === 1 ? 'working' : 'done',
    })),
  ]));
  process.exit(0);
}
process.exit(0);
`);
  if (process.platform === 'win32') {
    await writeFile(command, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);
  } else {
    await chmod(command, 0o700);
  }

  const namePrefix = claudeSessionName(workspace);
  const sessionNames = [];
  for (const configuredVisibility of ['toast', 'native', 'silent']) {
    const globalRoot = join(root, `global-${configuredVisibility}`);
    await mkdir(globalRoot, { recursive: true });
    await writeFile(join(globalRoot, 'config.json'), JSON.stringify({ background_ingest: { visibility: configuredVisibility } }));
    const launchEvents = [];
    const result = await runWorker({
      harness: 'claude', workspace, globalRoot, skillsRoot: skills,
      readiness: { ready: true, runtimePath: '/private/loam' },
      env: {
        ...hermeticEnv(),
        PATH: [bin, process.env.PATH || ''].filter(Boolean).join(delimiter),
        LOAM_TEST_CALLS: calls,
        LOAM_TEST_AGENT: state,
        LOAM_INGEST_BACKGROUND: '1',
      },
      runtimeRunner: async ({ args }) => args[0] === 'state'
        ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' }
        : { code: 0, stdout: JSON.stringify([{ path: 'src/a.js', mtime: '1', reason: 'new' }]), stderr: '' },
      notify: async (event) => { if (event.phase === 'launch') launchEvents.push(event); },
    });
    const argv = (await readFile(calls, 'utf8')).trim().split('\n').map(JSON.parse);
    const background = argv.filter((args) => args[0] === '--bg').at(-1);
    const sessionName = background[background.indexOf('--name') + 1];
    const settings = background[background.indexOf('--settings') + 1];
    sessionNames.push(sessionName);
    assert.equal(result.reason, 'ok');
    assert.equal(background[background.indexOf('--agent') + 1], 'loam:ingestor');
    assert.match(sessionName, new RegExp(`^${namePrefix}-[a-f0-9]{8}$`, 'u'));
    assert.deepEqual(JSON.parse(settings), { worktree: { bgIsolation: 'none' } });
    assert.equal(background[background.indexOf('--setting-sources') + 1], 'user');
    assert.notEqual(background.indexOf('--strict-mcp-config'), -1);
    assert.equal(background[background.indexOf('--permission-mode') + 1], 'dontAsk');
    assert.match(background[background.indexOf('--allowedTools') + 1], /\bSkill\b/u);
    assert.equal(background.at(-2), '--');
    assert.match(background.at(-1), /Run the existing loam::ingesting-codebase skill/u);
    assert.equal(launchEvents.length, configuredVisibility === 'silent' ? 0 : 1);
    if (launchEvents.length) {
      assert.equal(launchEvents[0].launchMode, 'claude_bg');
      assert.equal(launchEvents[0].identity.manager_name, sessionName);
      assert.equal(launchEvents[0].identity.manager_id, `agent-${sessionNames.length}`);
    }
  }
  assert.equal(new Set(sessionNames).size, sessionNames.length);
});

test('Claude ingest sessions are pruned to the newest few and never touch records Loam did not create', async () => {
  const { root, workspace, wiki, skills } = await fixture();
  const bin = await mkdtemp(join(tmpdir(), 'loam-claude-prune-'));
  const command = join(bin, process.platform === 'win32' ? 'claude.cmd' : 'claude');
  const script = process.platform === 'win32' ? join(bin, 'claude-shim.cjs') : command;
  const calls = join(bin, 'calls.jsonl');
  const prefix = claudeSessionName(workspace);
  // Eight prior runs plus the one this worker registers; only the newest five may survive.
  const existing = Array.from({ length: 8 }, (unused, index) => ({
    name: `${prefix}-old${index + 1}`, id: `old-${index + 1}`, state: 'done', startedAt: index + 1,
  }));
  await writeFile(script, `#!/usr/bin/env node
const fs = require('node:fs');
const args = process.argv.slice(2);
fs.appendFileSync(process.env.LOAM_TEST_CALLS, JSON.stringify(args) + '\\n');
if (args[0] === '--help') { process.stdout.write('--bg'); process.exit(0); }
if (args[0] === '--bg') { fs.writeFileSync(process.env.LOAM_TEST_AGENT, args[args.indexOf('--name') + 1]); process.exit(0); }
if (args[0] === 'agents') {
  const current = fs.readFileSync(process.env.LOAM_TEST_AGENT, 'utf8');
  process.stdout.write(JSON.stringify([
    { name: 'someone-elses-agent', id: 'keep-me', state: 'done', startedAt: 0 },
    { name: ${JSON.stringify(prefix)} + '-busy', id: 'still-working', state: 'working', startedAt: 9 },
    ...${JSON.stringify(existing)},
    { name: current, id: 'current', state: 'done', startedAt: 100 },
  ]));
  process.exit(0);
}
process.exit(0);
`);
  if (process.platform === 'win32') {
    await writeFile(command, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);
  } else {
    await chmod(command, 0o700);
  }
  const result = await runWorker({
    harness: 'claude', workspace, globalRoot: root, skillsRoot: skills,
    readiness: { ready: true, runtimePath: '/private/loam' },
    env: {
      ...hermeticEnv(),
      PATH: [bin, process.env.PATH || ''].filter(Boolean).join(delimiter),
      LOAM_TEST_CALLS: calls,
      LOAM_TEST_AGENT: join(bin, 'current.txt'),
      LOAM_INGEST_BACKGROUND: '1',
    },
    runtimeRunner: async ({ args }) => args[0] === 'state'
      ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' }
      : { code: 0, stdout: JSON.stringify([{ path: 'src/a.js', mtime: '1', reason: 'new' }]), stderr: '' },
  });
  const argv = (await readFile(calls, 'utf8')).trim().split('\n').map(JSON.parse);
  const removed = argv.filter((args) => args[0] === 'rm').map((args) => args[1]);
  assert.equal(result.reason, 'ok');
  // Newest five of the nine terminal Loam records survive: current, old8, old7, old6, old5.
  assert.deepEqual(removed, ['old-4', 'old-3', 'old-2', 'old-1']);
  assert.equal(removed.includes('keep-me'), false, 'a record Loam did not create must never be removed');
  assert.equal(removed.includes('still-working'), false, 'a live session must never be removed');
  assert.equal(removed.includes('current'), false, 'this run must never remove its own record');
});

test('Claude downgrade reasons survive every visibility tier and require_visible_worker can refuse fallback', async () => {
  const cases = [
    ['disabled', 'agent_view_disabled', []],
    ['unavailable', 'agent_view_unavailable', ['--help']],
    ['launch_failed', 'agent_view_launch_failed', ['--help', '--bg']],
  ];
  for (const visibility of ['silent', 'toast', 'native']) {
    for (const [mode, reason, refusedCalls] of cases) {
      for (const requireVisibleWorker of [false, true]) {
        const { root, workspace, wiki, skills } = await fixture();
        await writeFile(join(root, 'config.json'), JSON.stringify({
          background_ingest: { visibility, require_visible_worker: requireVisibleWorker },
        }));
        const bin = await mkdtemp(join(tmpdir(), 'loam-claude-downgrade-'));
        const command = join(bin, process.platform === 'win32' ? 'claude.cmd' : 'claude');
        const script = process.platform === 'win32' ? join(bin, 'claude-shim.cjs') : command;
        const calls = join(bin, 'calls.jsonl');
        await writeFile(calls, '');
        await writeFile(script, `#!/usr/bin/env node
const fs = require('node:fs');
const args = process.argv.slice(2);
fs.appendFileSync(process.env.LOAM_TEST_CALLS, JSON.stringify(args) + '\\n');
if (args[0] === '--help') {
  process.stdout.write(process.env.LOAM_TEST_AGENT_VIEW_MODE === 'unavailable' ? 'usage' : '--bg');
  process.exit(0);
}
if (args[0] === '--bg') process.exit(process.env.LOAM_TEST_AGENT_VIEW_MODE === 'launch_failed' ? 1 : 0);
process.exit(0);
`);
        if (process.platform === 'win32') {
          await writeFile(command, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);
        } else {
          await chmod(command, 0o700);
        }
        const result = await runWorker({
          harness: 'claude', workspace, globalRoot: root, skillsRoot: skills,
          readiness: { ready: true, runtimePath: '/private/loam' },
          env: {
            ...hermeticEnv(),
            PATH: [bin, process.env.PATH || ''].filter(Boolean).join(delimiter),
            LOAM_TEST_CALLS: calls,
            LOAM_TEST_AGENT_VIEW_MODE: mode,
            LOAM_INGEST_BACKGROUND: '1',
            ...(mode === 'disabled' ? { CLAUDE_CODE_DISABLE_AGENT_VIEW: '1' } : {}),
          },
          runtimeRunner: async ({ args }) => args[0] === 'state'
            ? { code: 0, stdout: JSON.stringify({ wiki_root: wiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' }
            : { code: 0, stdout: JSON.stringify([{ path: 'src/a.js', mtime: '1', reason: 'new' }]), stderr: '' },
        });
        const argv = await readFile(calls, 'utf8').then((value) => value.trim() ? value.trim().split('\n').map(JSON.parse) : []);
        const stored = JSON.parse(await readFile(join(runRoot(root, workspace), 'last-run.json'), 'utf8'));
        assert.equal(stored.downgrade_reason, reason, `${visibility}/${mode}/${requireVisibleWorker}`);
        assert.equal(result.reason, requireVisibleWorker ? 'unavailable' : 'ok');
        assert.deepEqual(
          argv.map((args) => args[0]),
          requireVisibleWorker ? refusedCalls : [...refusedCalls, '-p'],
          `${visibility}/${mode}/${requireVisibleWorker}`,
        );
        if (requireVisibleWorker) assert.equal(stored.status, 'skipped');
      }
    }
  }
});

test('separate workspaces proceed independently while a live workspace lease remains held', async () => {
  const { root, workspace, skills } = await fixture();
  const identity = await childIdentity(process.pid);
  const heldRoot = runRoot(root, workspace);
  await mkdir(heldRoot, { recursive: true });
  await writeFile(join(heldRoot, 'lease.json'), JSON.stringify({
    schema: 1, lease_id: 'held', workspace, harness: 'codex', owner_pid: process.pid, ...identity,
  }));

  const second = join(root, 'workspace-two');
  const secondWiki = join(second, 'wiki');
  await mkdir(join(second, 'src'), { recursive: true });
  await mkdir(join(secondWiki, 'code'), { recursive: true });
  await writeFile(join(second, 'src', 'b.js'), 'export const b = 2;\n');
  let launches = 0;
  const result = await runWorker({
    harness: 'codex', workspace: second, globalRoot: root, skillsRoot: skills,
    readiness: { ready: true, runtimePath: '/private/loam' }, env: { ...PIN, LOAM_INGEST_BACKGROUND: '1' },
    runtimeRunner: async ({ args }) => args[0] === 'state'
      ? { code: 0, stdout: JSON.stringify({ wiki_root: secondWiki, hints: [{ kind: 'code_ingest_pending', evidence: { pending_count: 1 } }] }), stderr: '' }
      : { code: 0, stdout: JSON.stringify([{ path: 'src/b.js', mtime: '1', reason: 'new' }]), stderr: '' },
    modelRunner: async () => { launches += 1; return { completion: Promise.resolve({ code: 0 }) }; },
  });
  assert.equal(result.reason, 'ok');
  assert.equal(launches, 1);
  assert.ok(await readFile(join(heldRoot, 'lease.json'), 'utf8'));
});

test('a live model child on a dead worker lease prevents a second launch', async () => {
  const { root, workspace, skills } = await fixture();
  const child = await childIdentity(process.pid);
  const leaseRoot = runRoot(root, workspace);
  await mkdir(leaseRoot, { recursive: true });
  await writeFile(join(leaseRoot, 'lease.json'), JSON.stringify({
    schema: 1, lease_id: 'orphan-child', workspace, harness: 'codex',
    owner_pid: 999999, boot_id: child.boot_id, process_start: 'dead',
    launch_mode: 'codex_exec', launch_state: 'launched', child_identity: child,
  }));
  let launches = 0;
  const result = await runWorker({
    harness: 'codex', workspace, globalRoot: root, skillsRoot: skills,
    env: { ...PIN, LOAM_INGEST_BACKGROUND: '1' },
    runtimeRunner: async () => { throw new Error('must not probe while child is live'); },
    modelRunner: async () => { launches += 1; },
  });
  assert.equal(result.reason, 'busy');
  assert.equal(launches, 0);
});

test('ingestStatus always returns JSON-shaped state, including malformed leases', async () => {
  const { root, workspace } = await fixture();
  const leaseRoot = runRoot(root, workspace);
  await mkdir(leaseRoot, { recursive: true });
  await writeFile(join(leaseRoot, 'lease.json'), '{malformed');
  const status = await ingestStatus({ globalRoot: root, workspace, env: { ...PIN, LOAM_INGEST_BACKGROUND: '1' } });
  assert.equal(JSON.parse(JSON.stringify(status)).lease_state, 'unknown');
  assert.equal(status.intent_state, 'unknown');
});

// ---- ingest_commit: memory-write commits ----
async function gitIngestFixture() {
  const ws = await createGitWorkspace();
  await ws.write('wiki/code/_index.md', '# Code\n');
  ws.git(['add', '-A']);
  ws.git(['commit', '-q', '-m', 'codegraph']);
  const globalRoot = await ws.tempDir('global');
  const skills = await ws.tempDir('skills');
  await mkdir(join(skills, 'loam-ingesting-codebase', 'references'), { recursive: true });
  await writeFile(join(skills, 'loam-ingesting-codebase', 'references', 'ingestion-exclusions.md'), '# exclusions\n');
  return { ws, globalRoot, skills };
}

// Stand-in for the ingestor child: writes memory pages and, wrongly, edits a source file.
async function ingestorWrites(dir) {
  await mkdir(join(dir, 'wiki', 'code', 'src'), { recursive: true });
  await writeFile(join(dir, 'wiki', 'code', 'src', 'a.js.md'), '# a.js\n');
  await appendFile(join(dir, 'wiki', 'code', '_index.md'), '- [[a.js]]\n');
  await appendFile(join(dir, 'src', 'a.js'), 'export const b = 2;\n');
}

test('ingest_commit: git log -1 --name-only lists only memory paths and source edits stay unstaged', async () => {
  const { ws, globalRoot, skills } = await gitIngestFixture();
  try {
    const before = ws.commitCount();
    const result = await runWorker({
      harness: 'opencode', workspace: ws.root, globalRoot, skillsRoot: skills, env: { ...ws.env, ...ON },
      ...actionableRuntime(ws.wiki),
      modelRunner: async () => { await ingestorWrites(ws.root); return { completion: Promise.resolve({ code: 0 }) }; },
    });
    assert.equal(result.reason, 'ok');
    assert.equal(ws.commitCount(), before + 1);
    const names = ws.git(['show', '--name-only', '--format=', 'HEAD']).split('\n').filter(Boolean).sort();
    assert.deepEqual(names, ['wiki/code/_index.md', 'wiki/code/src/a.js.md']);
    assert.match(ws.git(['log', '-1', '--format=%s']), /^loam\(ingest\): code graph, 1 source file, 2 memory files/);
    assert.equal(ws.git(['diff', '--cached', '--name-only']).trim(), '');
    assert.match(ws.git(['status', '--porcelain']), /^ M src\/a\.js$/m);
    const stored = JSON.parse(await readFile(join(runRoot(globalRoot, ws.root), 'last-run.json'), 'utf8'));
    assert.equal(stored.memory_commit, 'committed');
    assert.equal(stored.memory_commit_hash, ws.head());
    assert.deepEqual([...stored.memory_commit_files].sort(), names);
    const status = await ingestStatus({ globalRoot, workspace: ws.root, env: { ...ws.env, ...ON } });
    assert.equal(status.last_run.memory_commit, 'committed');
    assert.equal(status.last_run.memory_commit_hash, ws.head());
  } finally { await ws.cleanup(); }
});

test('ingest_commit: a linked worktree on a feature branch commits only there', async () => {
  const { ws, globalRoot, skills } = await gitIngestFixture();
  try {
    const parent = await ws.tempDir('linked');
    const tree = join(parent, 'feature-tree');
    ws.git(['worktree', 'add', tree, '-b', 'feature']);
    assert.equal(ws.git(['log', '-1', '--format=%s'], { cwd: tree }).trim(), 'codegraph');
    const mainHead = ws.head();
    const treeWorkspace = await realpath(tree);
    const result = await runWorker({
      harness: 'opencode', workspace: treeWorkspace, globalRoot, skillsRoot: skills, env: { ...ws.env, ...ON },
      ...actionableRuntime(join(treeWorkspace, 'wiki')),
      modelRunner: async () => { await ingestorWrites(treeWorkspace); return { completion: Promise.resolve({ code: 0 }) }; },
    });
    assert.equal(result.reason, 'ok');
    assert.equal(ws.head(), mainHead, 'main checkout HEAD must not move');
    assert.equal(ws.git(['rev-parse', 'main']).trim(), mainHead);
    assert.equal(ws.git(['log', 'main..feature', '--format=%s']).trim().split('\n').length, 1);
    assert.match(ws.git(['log', '-1', '--format=%s'], { cwd: tree }), /^loam\(ingest\): /);
    const names = ws.git(['show', '--name-only', '--format=', 'feature']).split('\n').filter(Boolean).sort();
    assert.deepEqual(names, ['wiki/code/_index.md', 'wiki/code/src/a.js.md']);
    assert.equal(ws.git(['status', '--porcelain', '--', 'wiki']).trim(), '');
  } finally { await ws.cleanup(); }
});

test('ingest_commit: Codex native prepare/finalize carries the snapshot and commits', async () => {
  const { ws, globalRoot, skills } = await gitIngestFixture();
  try {
    await nativeInstall(globalRoot);
    const { readiness, runtimeRunner } = actionableRuntime(ws.wiki);
    const boundary = {
      harness: 'codex', payload: { cwd: ws.root, session_id: 'parent-1' },
      globalRoot, skillsRoot: skills, readiness, runtimeRunner, env: { ...ws.env, ...ON },
    };
    assert.equal((await dispatchBoundary(boundary)).native_continuation.decision, 'block');
    assert.equal((await bindNativeAgent({ globalRoot, workspace: ws.root, agentId: 'agent-1' })).status, 'bound');
    assert.deepEqual(await prepareNativeAgentRun({
      globalRoot, workspace: ws.root, agentId: 'agent-1', skillsRoot: skills, readiness, runtimeRunner, env: { ...ws.env, ...ON },
    }), { action: 'run' });
    const dir = runRoot(globalRoot, ws.root);
    const agentFile = (await readdir(dir)).find((name) => name.startsWith('native-agent-'));
    const record = JSON.parse(await readFile(join(dir, agentFile), 'utf8'));
    assert.equal(record.prepared.memorySnapshot.enabled, true, 'snapshot persisted as plain JSON');
    assert.ok(record.prepared.memorySnapshot.toplevel);

    const before = ws.commitCount();
    await ingestorWrites(ws.root);
    const finalized = await finalizeNativeAgentRun({
      globalRoot, workspace: ws.root, agentId: 'agent-1', runtimeRunner, env: { ...ws.env, ...ON },
    });
    assert.equal(finalized.reason, 'ok');
    assert.equal(ws.commitCount(), before + 1);
    const names = ws.git(['show', '--name-only', '--format=', 'HEAD']).split('\n').filter(Boolean).sort();
    assert.deepEqual(names, ['wiki/code/_index.md', 'wiki/code/src/a.js.md']);
    assert.match(ws.git(['status', '--porcelain']), /^ M src\/a\.js$/m);
    const stored = JSON.parse(await readFile(join(dir, 'last-run.json'), 'utf8'));
    assert.equal(stored.memory_commit, 'committed');
    assert.equal(stored.memory_commit_hash, ws.head());
  } finally { await ws.cleanup(); }
});

test('ingest_commit: LOAM_MEMORY_COMMITS=0 performs no git staging or commit', async () => {
  const { ws, globalRoot, skills } = await gitIngestFixture();
  try {
    const indexBefore = await readFile(join(ws.root, '.git', 'index'));
    const before = ws.commitCount();
    const env = { ...ws.env, ...ON, LOAM_MEMORY_COMMITS: '0' };
    const result = await runWorker({
      harness: 'opencode', workspace: ws.root, globalRoot, skillsRoot: skills, env,
      ...actionableRuntime(ws.wiki),
      modelRunner: async () => { await ingestorWrites(ws.root); return { completion: Promise.resolve({ code: 0 }) }; },
    });
    assert.equal(result.reason, 'ok');
    assert.equal(ws.commitCount(), before);
    assert.ok(indexBefore.equals(await readFile(join(ws.root, '.git', 'index'))), 'index must be untouched');
    const stored = JSON.parse(await readFile(join(runRoot(globalRoot, ws.root), 'last-run.json'), 'utf8'));
    assert.equal(stored.memory_commit, 'disabled');
    assert.equal('memory_commit_hash' in stored, false);
  } finally { await ws.cleanup(); }
});

test('ingest_commit: a live orphan child (busy) never commits and keeps the lease', async () => {
  const { ws, globalRoot, skills } = await gitIngestFixture();
  try {
    const before = ws.commitCount();
    const result = await runWorker({
      harness: 'opencode', workspace: ws.root, globalRoot, skillsRoot: skills,
      env: { ...ws.env, LOAM_INGEST_BACKGROUND: '1', LOAM_INGEST_TIMEOUT: '1' },
      ...actionableRuntime(ws.wiki),
      openCodeSession: {
        parentSessionId: 'parent-1',
        createChild: async () => { await ingestorWrites(ws.root); return { id: 'child-live' }; },
        promptAsync: async () => {},
        status: async () => ({ type: 'busy' }),
      },
    });
    assert.equal(result.reason, 'busy');
    assert.equal(ws.commitCount(), before);
    assert.equal(ws.git(['diff', '--cached', '--name-only']).trim(), '');
    assert.match(ws.git(['status', '--porcelain', '--', 'wiki']), /\?\? wiki\/code\/src\/|M wiki\/code\/_index\.md/);
    const runPath = runRoot(globalRoot, ws.root);
    assert.equal(JSON.parse(await readFile(join(runPath, 'lease.json'), 'utf8')).child_identity.session_id, 'child-live');
    let last = {};
    try { last = JSON.parse(await readFile(join(runPath, 'last-run.json'), 'utf8')); } catch { /* none recorded */ }
    assert.notEqual(last.memory_commit, 'committed');
  } finally { await ws.cleanup(); }
});

// ---- opt-in gate: config-dir allowlist, precedence, delegated lane, diagnostics ----
// Hermetic by construction: env is built from scratch (never spread from process.env,
// which may carry LOAM_* and HCOM_* from the developer shell).

async function optInFixture() {
  const root = await realpath(await mkdtemp(join(tmpdir(), 'loam-optin-')));
  const configDir = join(root, 'config');
  const globalRoot = join(root, 'global');
  const home = join(root, 'home');
  const workspace = join(root, 'projects', 'app');
  await mkdir(configDir, { recursive: true });
  await mkdir(globalRoot, { recursive: true });
  await mkdir(home, { recursive: true });
  await mkdir(workspace, { recursive: true });
  const env = (extra = {}) => ({ LOAM_CONFIG_DIR: configDir, HOME: home, ...extra });
  const writeConfig = (section, extra = {}) => writeFile(join(configDir, 'config.json'), JSON.stringify({ ...extra, background_ingest: section }));
  const writeLegacy = (section) => writeFile(join(globalRoot, 'config.json'), JSON.stringify({ background_ingest: section }));
  const verdict = async (extraEnv = {}, ws = workspace) => {
    const result = await gate({ harness: 'claude', payload: { cwd: ws }, globalRoot, env: env(extraEnv) });
    return result.action === 'spawn_worker' ? 'spawn' : `skip:${result.reason}${result.delegated ? ':delegated' : ''}`;
  };
  return { root, configDir, globalRoot, home, workspace, env, writeConfig, writeLegacy, verdict };
}

test('opt-in gate: default off, enabled, allowlist, ancestors and trailing separators', async () => {
  const f = await optInFixture();
  assert.equal(await f.verdict(), 'skip:disabled');
  assert.equal((await readIngestConfig(f.globalRoot, f.env(), f.workspace)).enabled_by, 'default_off');

  await f.writeConfig({ enabled: true });
  assert.equal(await f.verdict(), 'spawn');
  assert.equal((await readIngestConfig(f.globalRoot, f.env(), f.workspace)).enabled_by, 'config_on');

  await f.writeConfig({ workspaces: [f.workspace] });
  assert.equal(await f.verdict(), 'spawn');
  assert.equal((await readIngestConfig(f.globalRoot, f.env(), f.workspace)).enabled_by, 'allowlist');
  assert.equal((await readIngestConfig(f.globalRoot, f.env(), f.workspace)).config_path, join(f.configDir, 'config.json'));

  await f.writeConfig({ workspaces: [join(f.root, 'projects')] });
  assert.equal(await f.verdict(), 'spawn');
  await f.writeConfig({ workspaces: [`${f.workspace}/`] });
  assert.equal(await f.verdict(), 'spawn');

  const other = join(f.root, 'elsewhere');
  await mkdir(other);
  assert.equal(await f.verdict({}, other), 'skip:disabled');
  // Sibling sharing a name prefix is not contained.
  const sibling = join(f.root, 'projects', 'app-two');
  await mkdir(sibling);
  assert.equal(await f.verdict({}, sibling), 'skip:disabled');
  // A workspace-less read never matches the allowlist.
  assert.equal((await readIngestConfig(f.globalRoot, f.env())).enabled, false);
});

test('opt-in gate: precedence between env, delegated lane, kill switches and allowlist', async () => {
  const f = await optInFixture();
  await f.writeConfig({ enabled: false, workspaces: [f.workspace] });
  assert.equal(await f.verdict(), 'skip:disabled');
  assert.equal((await readIngestConfig(f.globalRoot, f.env(), f.workspace)).enabled_by, 'config_off');

  await f.writeConfig({ workspaces: [f.workspace] });
  await f.writeLegacy({ enabled: false });
  assert.equal(await f.verdict(), 'skip:disabled');
  assert.equal(await f.verdict({ LOAM_INGEST_BACKGROUND: '1' }), 'spawn');
  await rm(join(f.globalRoot, 'config.json'));

  assert.equal(await f.verdict({ LOAM_INGEST_BACKGROUND: '0' }), 'skip:disabled');
  assert.equal((await readIngestConfig(f.globalRoot, f.env({ LOAM_INGEST_BACKGROUND: '0' }), f.workspace)).enabled_by, 'env_off');
  assert.equal((await readIngestConfig(f.globalRoot, f.env({ LOAM_INGEST_BACKGROUND: '1' }), f.workspace)).enabled_by, 'env_on');

  assert.equal(await f.verdict({ HCOM_LAUNCHED_BY: 'lead' }), 'skip:disabled:delegated');
  assert.equal((await readIngestConfig(f.globalRoot, f.env({ HCOM_LAUNCHED_BY: 'lead' }), f.workspace)).enabled_by, 'delegated_lane');
  assert.equal(await f.verdict({ HCOM_LAUNCHED_BY: 'user' }), 'spawn');
  assert.equal(await f.verdict({ HCOM_LAUNCHED_BY: '' }), 'spawn');
  assert.equal(await f.verdict({ HCOM_LAUNCHED_BY: 'lead', LOAM_INGEST_BACKGROUND: '1' }), 'spawn');
  assert.equal(await f.verdict({ HCOM_LAUNCHED_BY: 'lead', LOAM_INGEST_BACKGROUND: '0' }), 'skip:disabled');

  await f.writeConfig({ enabled: true });
  assert.equal(await f.verdict({ HCOM_LAUNCHED_BY: 'lead' }), 'skip:disabled:delegated');
});

test('opt-in gate: entries are validated, expanded and ignored with a report', async () => {
  const f = await optInFixture();
  await f.writeConfig({ workspaces: ['.', 'relative', '', 42, f.workspace] });
  const config = await readIngestConfig(f.globalRoot, f.env(), f.workspace);
  assert.equal(config.enabled, true);
  assert.deepEqual(config.ignored_entries, ['.', 'relative', '', 42]);

  await f.writeConfig({ workspaces: ['.'] });
  assert.equal(await f.verdict(), 'skip:disabled');

  await f.writeConfig({ workspaces: ['~/code'] });
  const homeWs = join(f.home, 'code', 'x');
  await mkdir(homeWs, { recursive: true });
  assert.equal(await f.verdict({}, homeWs), 'spawn');
  assert.deepEqual((await readIngestConfig(f.globalRoot, f.env(), homeWs)).ignored_entries, []);

  // Non-existent listed path is tolerated and simply does not match.
  await f.writeConfig({ workspaces: [join(f.root, 'does-not-exist')] });
  assert.equal(await f.verdict(), 'skip:disabled');
});

test('opt-in gate: symlinked entries and symlinked workspaces canonicalize', async () => {
  const f = await optInFixture();
  const { symlink } = await import('node:fs/promises');
  const link = join(f.root, 'entry-link');
  await symlink(f.workspace, link);
  await f.writeConfig({ workspaces: [link] });
  assert.equal(await f.verdict(), 'spawn');
  await f.writeConfig({ workspaces: [f.workspace] });
  assert.equal(await f.verdict({}, link), 'spawn');
});

test('opt-in gate: Windows matching is case-insensitive and separator-tolerant', async () => {
  const f = await optInFixture();
  await f.writeConfig({ workspaces: ['C:\\Work\\Proj', 'rel\\dir'] });
  const config = await readIngestConfig(f.globalRoot, f.env(), 'c:\\work\\proj\\Sub', { platform: 'win32' });
  assert.equal(config.enabled, true);
  assert.equal(config.enabled_by, 'allowlist');
  assert.deepEqual(config.ignored_entries, ['rel\\dir']);
  const miss = await readIngestConfig(f.globalRoot, f.env(), 'C:\\Work\\Proj2', { platform: 'win32' });
  assert.equal(miss.enabled, false);
});

test('opt-in gate: malformed config is reported and never silently enabled', async () => {
  const f = await optInFixture();
  await writeFile(join(f.configDir, 'config.json'), '{ not json');
  const config = await readIngestConfig(f.globalRoot, f.env(), f.workspace);
  assert.equal(config.enabled, false);
  assert.equal(config.enabled_by, 'default_off');
  assert.equal(typeof config.config_error, 'string');
  assert.ok(config.config_error.length > 0);
  assert.equal(await f.verdict(), 'skip:disabled');
  assert.equal(await f.verdict({ LOAM_INGEST_BACKGROUND: '1' }), 'spawn');

  await f.writeConfig({ enabled: true });
  assert.equal((await readIngestConfig(f.globalRoot, f.env(), f.workspace)).config_error, null);
});

test('opt-in gate: empty or whitespace config file is absent, not malformed', async () => {
  const f = await optInFixture();
  for (const text of ['', '  \n\t ']) {
    await writeFile(join(f.configDir, 'config.json'), text);
    const config = await readIngestConfig(f.globalRoot, f.env(), f.workspace);
    assert.equal(config.config_error, null);
    assert.equal(config.enabled_by, 'default_off');
  }
  await writeFile(join(f.globalRoot, 'config.json'), '');
  assert.equal((await readIngestConfig(f.globalRoot, f.env(), f.workspace)).config_error, null);
});

test('opt-in gate: a legacy enabled:false kill switch beats config-dir enabled:true and allowlist', async () => {
  const f = await optInFixture();
  await f.writeConfig({ enabled: true, workspaces: [f.workspace] });
  await f.writeLegacy({ enabled: false });
  const config = await readIngestConfig(f.globalRoot, f.env(), f.workspace);
  assert.equal(config.enabled_by, 'config_off');
  assert.equal(config.enabled, false);
  assert.equal(await f.verdict({ LOAM_INGEST_BACKGROUND: '1' }), 'spawn');
});

test('opt-in gate: tuning keys read from legacy and config dir, config dir wins', async () => {
  const f = await optInFixture();
  await f.writeLegacy({ min_interval_seconds: 11, timeout_seconds: 22 });
  await f.writeConfig({ min_interval_seconds: 33 });
  const config = await readIngestConfig(f.globalRoot, f.env(), f.workspace);
  assert.equal(config.min_interval_seconds, 33);
  assert.equal(config.timeout_seconds, 22);
});

test('opt-in gate: worker, native prepare and status honour the allowlist without env override', async () => {
  const f = await optInFixture();
  const { workspace: ws, wiki, skills } = await fixture();
  const common = { workspace: ws, globalRoot: f.globalRoot, skillsRoot: skills, ...actionableRuntime(wiki) };

  // Unlisted: skipped at the run step.
  const off = await runWorker({ ...common, harness: 'opencode', env: f.env() });
  assert.equal(off.reason, 'disabled');
  // Bind a native agent through a forced-on boundary, then prepare it under the allowlist-only env.
  const boundNative = async (agentId) => {
    const nativeRoot = await mkdtemp(join(tmpdir(), 'loam-optin-native-'));
    await nativeInstall(nativeRoot);
    const { readiness, runtimeRunner } = actionableRuntime(wiki);
    const boundary = await dispatchBoundary({
      harness: 'codex', payload: { cwd: ws }, globalRoot: nativeRoot, skillsRoot: skills,
      readiness, runtimeRunner, env: { ...ON },
    });
    assert.equal(boundary.native_continuation.decision, 'block');
    assert.equal((await bindNativeAgent({ globalRoot: nativeRoot, workspace: ws, agentId })).status, 'bound');
    return { ...common, globalRoot: nativeRoot, agentId };
  };
  const offNative = await prepareNativeAgentRun({ ...(await boundNative('agent-1')), env: f.env() });
  assert.equal(offNative.action, 'skip');
  assert.equal(offNative.reason, 'disabled');
  const offStatus = await ingestStatus({ workspace: ws, globalRoot: f.globalRoot, env: f.env() });
  assert.equal(offStatus.enabled, false);
  assert.equal(offStatus.enabled_by, 'default_off');

  // Listed: reaches the run step (prepareWorkerRun returns a run action) and status agrees.
  await f.writeConfig({ workspaces: [ws] });
  const prepared = await prepareWorkerRun({ ...common, harness: 'opencode', env: f.env() });
  assert.equal(prepared.action, 'run', JSON.stringify(prepared));
  await rm(prepared.root, { recursive: true, force: true });
  const ran = await runWorker({ ...common, harness: 'opencode', env: f.env(), modelRunner: async () => ({ completion: Promise.resolve({ code: 0 }) }) });
  assert.notEqual(ran.reason, 'disabled', JSON.stringify(ran));
  await rm(runRoot(f.globalRoot, ws), { recursive: true, force: true }).catch(() => {});
  const onNative = await prepareNativeAgentRun({ ...(await boundNative('agent-2')), env: f.env() });
  assert.equal(onNative.action, 'run', JSON.stringify(onNative));
  const onStatus = await ingestStatus({ workspace: ws, globalRoot: f.globalRoot, env: f.env() });
  assert.equal(onStatus.enabled, true);
  assert.equal(onStatus.enabled_by, 'allowlist');
  assert.ok(Array.isArray(onStatus.ignored_entries));
  assert.equal(onStatus.config_error, null);
});

// ---- end-to-end: every harness stop path is inert without opt-in ----

async function withProcessEnv(overrides, fn) {
  const saved = new Map();
  for (const key of Object.keys(process.env)) {
    if (/^(LOAM_|HCOM_)/.test(key)) { saved.set(key, process.env[key]); delete process.env[key]; }
  }
  for (const [key, value] of Object.entries(overrides)) {
    if (!saved.has(key)) saved.set(key, undefined);
    process.env[key] = value;
  }
  try { return await fn(); } finally {
    for (const key of Object.keys(process.env)) if (/^(LOAM_|HCOM_)/.test(key)) delete process.env[key];
    for (const [key, value] of saved) if (value !== undefined) process.env[key] = value;
  }
}

test('e2e: Codex stop returns {} with no block on both the stop_hook_active fallback and the normal path', async () => {
  const f = await optInFixture();
  const { dispatchBoundary: dispatch, readIngestConfig: readConfig } = await import('../integration/ingest.mjs');
  const { resolveGlobalRoot, resolveSkillsRoot } = await import('../integration/paths.mjs');
  const codex = await import(`${pathToFileURL(resolve('adapters/codex-stop.mjs')).href}?e2e=codex`);
  const loadIngest = async () => ({ resolveGlobalRoot, resolveSkillsRoot, readIngestConfig: readConfig, dispatchBoundary: dispatch });
  const env = f.env({ LOAM_INGEST_GLOBAL_ROOT: f.globalRoot, LOAM_INGEST_SKILLS_ROOT: join(f.root, 'skills'), LOAM_HOME: f.globalRoot });
  const errors = [];
  const errorOutput = { write: (text) => errors.push(text) };
  for (const stop_hook_active of [false, true]) {
    const result = await codex.main({
      env, loadIngest, errorOutput,
      input: { cwd: f.workspace, session_id: `e2e-${stop_hook_active}`, stop_hook_active },
    });
    assert.deepEqual(result, {});
  }
  assert.deepEqual(errors, []);
  // Anchor: the empty response comes from the opt-in gate, not from an unavailable runtime.
  const verdict = (extra) => gate({ harness: 'codex', payload: { cwd: f.workspace }, globalRoot: f.globalRoot, env: { ...env, ...extra } });
  assert.deepEqual(await verdict({}), { action: 'skip', reason: 'disabled' });
  assert.equal((await verdict({ LOAM_INGEST_BACKGROUND: '1' })).action, 'spawn_worker');
  await assert.rejects(() => readdir(join(f.globalRoot, 'ingest')), { code: 'ENOENT' }, 'no ingest state is created for an unlisted workspace');
});

test('e2e: Claude stop reports disabled for an unlisted workspace', async () => {
  const f = await optInFixture();
  await withProcessEnv({ LOAM_INTEGRATION_PATH: resolve('integration/loam.mjs') }, async () => {
    const claude = await import(`${pathToFileURL(resolve('adapters/claude-stop.mjs')).href}?e2e=claude`);
    const env = f.env({ LOAM_INGEST_GLOBAL_ROOT: f.globalRoot, LOAM_INGEST_SKILLS_ROOT: join(f.root, 'skills') });
    assert.deepEqual(await claude.main({ env, payload: { cwd: f.workspace } }), { action: 'skip', reason: 'disabled' });
  });
});

test('e2e: OpenCode session.idle creates no child session for an unlisted workspace', async () => {
  const f = await optInFixture();
  const { LoamPlugin } = await import('../adapters/opencode.mjs');
  const run = async () => {
    const verdicts = [];
    const workers = [];
    const created = [];
    let finished;
    const settled = new Promise((resolvePromise) => { finished = resolvePromise; });
    const plugin = await LoamPlugin.createOpenCodeAdapter({
      client: {
        session: {
          create: async (input) => { created.push(input); return { data: { id: 'child' } }; },
          promptAsync: async () => ({}),
          status: async () => ({ data: {} }),
        },
      },
      ingestion: {
        gate: async (args) => { const out = await gate(args); verdicts.push(out); return out; },
        resolveGlobalRoot: () => f.globalRoot,
        resolveSkillsRoot: () => join(f.root, 'skills'),
        runWorker: async (args) => { workers.push(args); finished(); return { reason: 'ok' }; },
      },
      hookRuns: {
        resolveGlobalRoot: () => f.globalRoot,
        beginHookRun: async () => ({ id: 1 }),
        finishHookRun: async () => undefined,
        startHookWorker: async () => undefined,
        finishHookWorker: async () => undefined,
      },
    })({ directory: f.workspace });
    await plugin.event({ event: { type: 'session.idle', sessionID: 'parent-e2e', id: 'e2e' } });
    return { verdicts, workers, created, settled };
  };
  const base = { LOAM_CONFIG_DIR: f.configDir, LOAM_INGEST_GLOBAL_ROOT: f.globalRoot, HOME: f.home };
  await withProcessEnv(base, async () => {
    const off = await run();
    assert.deepEqual(off.verdicts.map((v) => [v.action, v.reason]), [['skip', 'disabled']]);
    assert.equal(off.workers.length, 0);
    assert.equal(off.created.length, 0);
  });
  await f.writeConfig({ workspaces: [f.workspace] });
  await withProcessEnv(base, async () => {
    const on = await run();
    assert.equal(on.verdicts[0].action, 'spawn_worker', 'control: the same path runs once the workspace is listed');
    await on.settled;
    assert.equal(on.workers.length, 1);
  });
});

test('e2e: an intent recorded before upgrade reaching prepareNativeAgentRun for an unlisted workspace skips disabled', async () => {
  const f = await optInFixture();
  const { workspace: ws, wiki, skills } = await fixture();
  const nativeRoot = await mkdtemp(join(tmpdir(), 'loam-preupgrade-'));
  await nativeInstall(nativeRoot);
  const { readiness, runtimeRunner } = actionableRuntime(wiki);
  // The intent was recorded while ingest was default-on (modelled by a forced-on boundary).
  const boundary = await dispatchBoundary({
    harness: 'codex', payload: { cwd: ws }, globalRoot: nativeRoot, skillsRoot: skills, readiness, runtimeRunner, env: { ...ON },
  });
  assert.equal(boundary.native_continuation.decision, 'block');
  assert.equal((await bindNativeAgent({ globalRoot: nativeRoot, workspace: ws, agentId: 'agent-pre' })).status, 'bound');
  // After upgrade there is no opt-in: the subagent's prepare step must skip.
  const prepared = await prepareNativeAgentRun({
    globalRoot: nativeRoot, workspace: ws, agentId: 'agent-pre', skillsRoot: skills, readiness, runtimeRunner, env: f.env(),
  });
  assert.equal(prepared.action, 'skip');
  assert.equal(prepared.reason, 'disabled');
  await assert.rejects(() => readFile(join(runRoot(nativeRoot, ws), 'lease.json')), { code: 'ENOENT' });
});
