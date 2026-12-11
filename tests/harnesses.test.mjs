import assert from 'node:assert/strict';
import { chmod, mkdir, readFile, readdir, writeFile } from 'node:fs/promises';
import { mkdtemp } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { test } from 'node:test';

import { LoamPlugin } from '../adapters/opencode.mjs';

// adapters/opencode.mjs exports only LoamPlugin (OpenCode's loader calls every
// top-level export as a plugin factory); test helpers ride on it as properties.
const { createOpenCodeAdapter } = LoamPlugin;
import { main as runIngestWorker } from '../adapters/ingest-worker.mjs';
import { ConfigError, dedupe, mergeJsonConfig } from '../setup/config.mjs';
import {
  detectHarnesses,
  installHarnesses,
  reconcileOpenCodePluginEntry,
} from '../setup/harnesses.mjs';

test('opencode config: loam-owned plugin entries are removed, everything else survives in order', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-opencode-remove-'));
  const configDir = join(home, '.config', 'opencode');
  const configPath = join(configDir, 'opencode.json');
  const stable = join(configDir, 'plugins', 'loam.js');
  await mkdir(join(configDir, 'plugins'), { recursive: true });
  await writeFile(
    configPath,
    JSON.stringify({
      plugin: [
        'superpowers@git+https://github.com/obra/superpowers.git',
        '/repo/.opencode/plugins/loam.js',
        stable,
        ['/repo/.opencode/plugins/loam.js', { enabled: true }],
        [stable, { enabled: true }],
        '/repo/plugins/loam.js',
        'other-plugin',
      ],
      plugins: [
        { package: stable, options: { a: 1 } },
        { package: 'keep-me', options: {} },
        '/repo/.opencode/plugins/loam.js',
        'also-keep',
      ],
      mcp: { exa: { type: 'remote' } },
    }),
  );

  const result = await reconcileOpenCodePluginEntry(home, stable);
  assert.equal(result.action, 'removed');
  assert.equal(result.path, configPath);
  const config = JSON.parse(await readFile(configPath, 'utf8'));
  assert.deepEqual(config.plugin, [
    'superpowers@git+https://github.com/obra/superpowers.git',
    '/repo/plugins/loam.js',
    'other-plugin',
  ], 'owned string and tuple entries go; a path without .opencode is not owned; order is preserved');
  assert.deepEqual(config.plugins, [{ package: 'keep-me', options: {} }, 'also-keep']);
  assert.deepEqual(config.mcp, { exa: { type: 'remote' } }, 'unrelated sections survive');

  const again = await reconcileOpenCodePluginEntry(home, stable);
  assert.equal(again.action, 'unchanged', 'second run is idempotent');
});

test('opencode config: an emptied plugin array is kept as [] and untouched keys are not written', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-opencode-empty-'));
  const configDir = join(home, '.config', 'opencode');
  const stable = join(configDir, 'plugins', 'loam.js');
  await mkdir(configDir, { recursive: true });
  await writeFile(join(configDir, 'opencode.json'), JSON.stringify({ plugin: [stable], plugins: ['keep'] }));
  const result = await reconcileOpenCodePluginEntry(home, stable);
  assert.equal(result.action, 'removed');
  assert.deepEqual(JSON.parse(await readFile(join(configDir, 'opencode.json'), 'utf8')), { plugin: [], plugins: ['keep'] });
});

test('opencode config: absent, entry-free and commented configs', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-opencode-states-'));
  const configDir = join(home, '.config', 'opencode');
  const stable = join(configDir, 'plugins', 'loam.js');
  assert.deepEqual(await reconcileOpenCodePluginEntry(home, stable), { path: null, action: 'absent' });

  await mkdir(configDir, { recursive: true });
  const jsonPath = join(configDir, 'opencode.json');
  await writeFile(jsonPath, JSON.stringify({ plugin: ['other-plugin'] }));
  assert.equal((await reconcileOpenCodePluginEntry(home, stable)).action, 'unchanged');
  assert.deepEqual(JSON.parse(await readFile(jsonPath, 'utf8')), { plugin: ['other-plugin'] });

  // opencode.jsonc wins when both exist; comments make it unparsable -> skipped, bytes untouched.
  const jsoncPath = join(configDir, 'opencode.jsonc');
  const commented = `{\n  // keep my comment\n  "plugin": ["${stable.replaceAll('\\', '\\\\')}"]\n}\n`;
  await writeFile(jsoncPath, commented);
  const skipped = await reconcileOpenCodePluginEntry(home, stable);
  assert.equal(skipped.action, 'skipped');
  assert.equal(skipped.path, jsoncPath);
  assert.equal(await readFile(jsoncPath, 'utf8'), commented, 'an unparsed config is never rewritten');
  assert.deepEqual(JSON.parse(await readFile(jsonPath, 'utf8')), { plugin: ['other-plugin'] });
  const leftovers = (await readdir(configDir)).filter((name) => name.includes('.backup-'));
  assert.deepEqual(leftovers, [], 'no backup is created for a skipped config');
});

test('installHarnesses reports a commented opencode config as a warning and does not touch it', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-opencode-warn-'));
  const globalRoot = join(home, '.agents', 'loam');
  const runtimePath = join(globalRoot, 'bin', '0.9.1', 'target', 'loam');
  const configDir = join(home, '.config', 'opencode');
  await mkdir(configDir, { recursive: true });
  const stable = join(configDir, 'plugins', 'loam.js');
  const commented = `{\n  // note\n  "plugin": [${JSON.stringify(stable)}]\n}\n`;
  await writeFile(join(configDir, 'opencode.jsonc'), commented);
  const result = await installHarnesses({ home, globalRoot, pluginVersion: '0.8.3', runtimePath });
  assert.equal(result.opencode.state, 'ready');
  assert.deepEqual(result.opencode.warnings, [
    { kind: 'opencode_config_skipped', detail: join(configDir, 'opencode.jsonc'), reason: 'malformed JSON' },
  ]);
  assert.equal(await readFile(join(configDir, 'opencode.jsonc'), 'utf8'), commented);
});

test('a later harness failure restores the opencode config entry byte-for-byte and leaves no backup', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-opencode-rollback-'));
  const globalRoot = join(home, '.agents', 'loam');
  const runtimePath = join(globalRoot, 'bin', '0.9.1', 'target', 'loam');
  const configDir = join(home, '.config', 'opencode');
  const stable = join(configDir, 'plugins', 'loam.js');
  await mkdir(configDir, { recursive: true });
  await mkdir(join(home, '.claude'), { recursive: true });
  const original = `${JSON.stringify({ plugin: ['keep', stable, '/repo/.opencode/plugins/loam.js'] }, null, 4)}\n`;
  await writeFile(join(configDir, 'opencode.json'), original);
  // Malformed Claude settings make the Claude step (after OpenCode) fail.
  await writeFile(join(home, '.claude', 'settings.json'), '{ not json');

  const result = await installHarnesses({ home, globalRoot, pluginVersion: '0.8.3', runtimePath });
  assert.equal(result.claude.state, 'partial');
  assert.equal(await readFile(join(configDir, 'opencode.json'), 'utf8'), original);
  const backups = (await readdir(configDir)).filter((name) => name.includes('.backup-'));
  assert.deepEqual(backups, [], 'the reconcile backup is cleaned up on rollback');
});

test('OpenCode carries the full block in the system prompt and the federation refresh per turn', async () => {
  // #209: the SessionStart block rides the system prompt (rebuilt per model call,
  // cached per session); the per-turn federation refresh rides the persisted
  // user message.
  const calls = [];
  const wakeStarts = [];
  const plugin = await createOpenCodeAdapter({
    getContext: async ({ workspace, event }) => {
      calls.push({ workspace, event });
      return event === 'SessionStart'
        ? `<LOAM_IMPORTANT>\nYou have loam.\n${workspace}\n</LOAM_IMPORTANT>`
        : `<LOAM_IMPORTANT>\n## Federation\nrefresh\n</LOAM_IMPORTANT>`;
    },
    wakeServer: async ({ workspace, sessionId }) => {
      wakeStarts.push({ workspace, sessionId });
      return { wakeRef: 'notify-tcp://127.0.0.1:0', registered: false, close: async () => {} };
    },
  })({ directory: '/workspace' });

  // Two model calls (system-transform) and two user turns (chat.message).
  const system = [];
  await plugin['experimental.chat.system.transform']({ sessionID: 'sess-1' }, { system });
  await plugin['experimental.chat.system.transform']({ sessionID: 'sess-1' }, { system });
  const turn1 = { message: { id: 'msg_1' }, parts: [{ id: 'prt_00112233445566778899', sessionID: 'sess-1', messageID: 'msg_1', type: 'text', text: 'superpowers context' }] };
  const turn2 = { message: { id: 'msg_2' }, parts: [{ id: 'prt_00112233445566778899', sessionID: 'sess-1', messageID: 'msg_2', type: 'text', text: 'next prompt' }] };
  await plugin['chat.message']({ sessionID: 'sess-1' }, turn1);
  await plugin['chat.message']({ sessionID: 'sess-1' }, turn2);

  // SessionStart renders once (cached); the two turns each render UserPromptSubmit.
  assert.deepEqual(calls, [
    { workspace: '/workspace', event: 'SessionStart' },
    { workspace: '/workspace', event: 'UserPromptSubmit' },
    { workspace: '/workspace', event: 'UserPromptSubmit' },
  ]);
  // The notify listener opens once, on the first system-transform fire.
  assert.deepEqual(wakeStarts, [{ workspace: '/workspace', sessionId: 'sess-1' }]);
  // The full block is appended to the system prompt on every model call, byte-stable.
  assert.equal(system.length, 2, 'the baseline is pushed on every model call');
  assert.ok(system[0].includes('You have loam') && system[0] === system[1], 'byte-stable full block');
  // Each user turn carries the federation refresh as a persisted, prepended part.
  assert.ok(turn1.parts[0].text.includes('## Federation'), 'turn 1 gets the refresh');
  assert.ok(turn2.parts[0].text.includes('## Federation'), 'turn 2 gets the refresh');
});

test('OpenCode background events queue work and normalize the all-session status map', async () => {
  const root = await mkdtemp(join(tmpdir(), 'loam-opencode-worker-'));
  let observed;
  let finished;
  let gateCalls = 0;
  const hookRuns = [];
  const workerRuns = [];
  const order = [];
  const done = new Promise((resolve) => { finished = resolve; });
  const plugin = await createOpenCodeAdapter({
    client: {
      session: {
        create: async () => ({ id: 'child-1' }),
        promptAsync: async () => undefined,
        status: async (input) => {
          assert.deepEqual(input, { query: { directory: '/workspace' } });
          return { data: { 'child-1': { type: 'idle' } } };
        },
      },
    },
    ingestion: {
      gate: async () => { order.push('gate'); gateCalls += 1; return { action: 'spawn_worker', workspace: '/workspace' }; },
      resolveGlobalRoot: () => root,
      resolveSkillsRoot: () => root,
      runWorker: async ({ openCodeSession, hookRun, notify }) => {
        assert.deepEqual(hookRun, { id: 9 });
        assert.equal(notify, undefined, 'missing showToast must be detected before use');
        const child = await openCodeSession.createChild({ parentId: 'parent-1', title: 'test' });
        await openCodeSession.promptAsync({ sessionId: child.id, parts: [] });
        observed = await openCodeSession.status(child.id);
        return { reason: 'ok' };
      },
    },
    hookRuns: {
      resolveGlobalRoot: () => root,
      beginHookRun: async (input) => {
        order.push('begin');
        hookRuns.push(['begin', input]);
        return { id: 9 };
      },
      finishHookRun: async (input) => {
        order.push('finish');
        hookRuns.push(['finish', input]);
      },
      startHookWorker: async (input) => workerRuns.push(['start', input]),
      finishHookWorker: async (input) => {
        workerRuns.push(['finish', input]);
        finished();
      },
    },
  })({ directory: '/workspace' });

  await plugin.event({ event: { type: 'session.idle', sessionID: 'parent-1', id: 'event-1' } });
  await done;
  await plugin.event({ event: { type: 'session.idle', sessionID: 'child-1', id: 'event-2' } });
  assert.deepEqual(observed, { type: 'idle' });
  assert.equal(gateCalls, 1);
  assert.deepEqual(order.slice(0, 3), ['begin', 'gate', 'finish']);
  assert.deepEqual(hookRuns, [
    ['begin', {
      globalRoot: root,
      harness: 'opencode',
      hook: 'session_idle',
      workspace: '/workspace',
      sessionId: 'parent-1',
    }],
    ['finish', { run: { id: 9 }, status: 'succeeded', action: 'spawn_worker' }],
  ]);
  assert.deepEqual(workerRuns, [
    ['start', { run: { id: 9 } }],
    ['finish', { run: { id: 9 }, reason: 'ok' }],
  ]);
});

test('OpenCode toast visibility uses the pinned SDK shape for launch and terminal outcomes', async () => {
  const root = await mkdtemp(join(tmpdir(), 'loam-opencode-toast-'));
  const calls = [];
  let finished;
  const done = new Promise((resolvePromise) => { finished = resolvePromise; });
  const plugin = await createOpenCodeAdapter({
    client: {
      session: {},
      tui: { showToast: async (input) => { calls.push(input); return true; } },
    },
    ingestion: {
      gate: async () => ({ action: 'spawn_worker', workspace: '/workspace' }),
      resolveGlobalRoot: () => root,
      resolveSkillsRoot: () => root,
      runWorker: async ({ notify }) => {
        const launch = new AbortController();
        const terminal = new AbortController();
        await notify({ phase: 'launch', visibility: 'toast', signal: launch.signal });
        await notify({ phase: 'terminal', visibility: 'toast', status: 'failed', signal: terminal.signal });
        await notify({ phase: 'terminal', visibility: 'native', status: 'ok', signal: terminal.signal });
        return { reason: 'ok' };
      },
    },
    hookRuns: {
      resolveGlobalRoot: () => root,
      beginHookRun: async () => ({ id: 1 }),
      finishHookRun: async () => undefined,
      startHookWorker: async () => undefined,
      finishHookWorker: async () => { finished(); },
    },
  })({ directory: '/workspace' });

  await plugin.event({ event: { type: 'session.idle', sessionID: 'parent-toast' } });
  await done;
  assert.equal(calls.length, 2);
  assert.deepEqual(calls.map(({ query, body }) => ({ query, body })), [
    {
      query: { directory: '/workspace' },
      body: { title: 'Loam', message: 'Background code ingestion started.', variant: 'info' },
    },
    {
      query: { directory: '/workspace' },
      body: { title: 'Loam', message: 'Background code ingestion failed.', variant: 'error' },
    },
  ]);
  assert.ok(calls.every(({ signal }) => signal instanceof AbortSignal));
});

test('OpenCode toast request rejects with AbortError when the seam aborts its signal', async () => {
  const root = await mkdtemp(join(tmpdir(), 'loam-opencode-toast-abort-'));
  let aborted = false;
  let finished;
  const done = new Promise((resolvePromise) => { finished = resolvePromise; });
  const plugin = await createOpenCodeAdapter({
    client: {
      session: {},
      tui: {
        showToast: ({ signal }) => new Promise((_resolvePromise, reject) => {
          signal.addEventListener('abort', () => {
            aborted = true;
            reject(new DOMException('toast aborted', 'AbortError'));
          }, { once: true });
        }),
      },
    },
    ingestion: {
      gate: async () => ({ action: 'spawn_worker', workspace: '/workspace' }),
      resolveGlobalRoot: () => root,
      resolveSkillsRoot: () => root,
      runWorker: async ({ notify }) => {
        const controller = new AbortController();
        const request = notify({ phase: 'launch', visibility: 'toast', signal: controller.signal });
        controller.abort();
        await assert.rejects(request, { name: 'AbortError' });
        return { reason: 'ok' };
      },
    },
    hookRuns: {
      resolveGlobalRoot: () => root,
      beginHookRun: async () => ({ id: 2 }),
      finishHookRun: async () => undefined,
      startHookWorker: async () => undefined,
      finishHookWorker: async () => { finished(); },
    },
  })({ directory: '/workspace' });

  await plugin.event({ event: { type: 'session.idle', sessionID: 'parent-abort' } });
  await done;
  assert.equal(aborted, true);
});

test('OpenCode toast maps a successful persisted terminal outcome to success', async () => {
  const root = await mkdtemp(join(tmpdir(), 'loam-opencode-toast-success-'));
  const calls = [];
  let finished;
  const done = new Promise((resolvePromise) => { finished = resolvePromise; });
  const plugin = await createOpenCodeAdapter({
    client: {
      session: {},
      tui: { showToast: async (input) => { calls.push(input); return true; } },
    },
    ingestion: {
      gate: async () => ({ action: 'spawn_worker', workspace: '/workspace' }),
      resolveGlobalRoot: () => root,
      resolveSkillsRoot: () => root,
      runWorker: async ({ notify }) => {
        const controller = new AbortController();
        await notify({ phase: 'terminal', visibility: 'toast', status: 'ok', signal: controller.signal });
        return { reason: 'ok' };
      },
    },
    hookRuns: {
      resolveGlobalRoot: () => root,
      beginHookRun: async () => ({ id: 3 }),
      finishHookRun: async () => undefined,
      startHookWorker: async () => undefined,
      finishHookWorker: async () => { finished(); },
    },
  })({ directory: '/workspace' });

  await plugin.event({ event: { type: 'session.idle', sessionID: 'parent-success' } });
  await done;
  assert.equal(calls.length, 1);
  assert.deepEqual(calls[0].body, {
    title: 'Loam', message: 'Background code ingestion completed.', variant: 'success',
  });
});

test('detached workers report their result without changing worker failures', async () => {
  const calls = [];
  const options = {
    harness: 'codex',
    workspace: '/workspace',
    hookRunId: 12,
    globalRoot: '/global',
    skillsRoot: '/skills',
    env: {},
    startHookWorker: async (input) => { calls.push(['start', input]); throw new Error('locked'); },
    finishHookWorker: async (input) => calls.push(['finish', input]),
  };
  const result = await runIngestWorker({
    ...options,
    runWorker: async () => ({ reason: 'nothing_to_do', detail: 'wiki_missing' }),
  });
  assert.deepEqual(result, { reason: 'nothing_to_do', detail: 'wiki_missing' });
  assert.deepEqual(calls, [
    ['start', { run: { id: 12, globalRoot: '/global', workspace: '/workspace' } }],
    ['finish', {
      run: { id: 12, globalRoot: '/global', workspace: '/workspace' },
      reason: 'nothing_to_do',
      detail: 'wiki_missing',
    }],
  ]);

  calls.length = 0;
  await assert.rejects(() => runIngestWorker({
    ...options,
    startHookWorker: async () => undefined,
    runWorker: async () => { throw new Error('worker crashed'); },
  }), /worker crashed/);
  assert.equal(calls[0][0], 'finish');
  assert.equal(calls[0][1].reason, 'unavailable');
  assert.match(calls[0][1].detail, /worker crashed/);
});

test('a detached fallback worker records codex_native/fallback/taken and finishes as fallback', async () => {
  const calls = [];
  await runIngestWorker({
    harness: 'codex', workspace: '/workspace', hookRunId: 12, globalRoot: '/global',
    skillsRoot: '/skills', env: {}, workerOrigin: 'fallback',
    startHookWorker: async (input) => calls.push(['start', input]),
    finishHookWorker: async (input) => calls.push(['finish', input]),
    runWorker: async () => ({ reason: 'ok' }),
  });
  assert.equal(calls[0][0], 'start');
  assert.equal(calls[0][1].origin, 'fallback');
  assert.deepEqual(calls[0][1].events, [
    { event: 'codex_native', phase: 'fallback', outcome: 'taken', visibility: 'native' },
  ]);
  assert.equal(calls[1][0], 'finish');
  assert.equal(calls[1][1].origin, 'fallback');
  assert.equal(calls[1][1].reason, 'ok');
});

test('OpenCode hook-run logging remains fail-open', async () => {
  let calls = 0;
  const plugin = await createOpenCodeAdapter({
    hookRuns: {
      resolveGlobalRoot: () => '/global',
      beginHookRun: async () => { calls += 1; throw new Error('locked'); },
      finishHookRun: async () => { throw new Error('must not finish'); },
    },
    // The idle event must not spawn the real gate's node subprocess after the
    // test ends; this test is about hook-run logging, not ingestion.
    ingestion: {
      gate: async () => ({ action: 'skip' }),
      resolveGlobalRoot: () => '/global',
      resolveSkillsRoot: () => '/skills',
      runWorker: async () => undefined,
    },
  })({ directory: '/workspace' });

  await assert.doesNotReject(() => plugin.event({ event: { type: 'session.idle', sessionID: 'parent' } }));
  assert.equal(calls, 1);
});

test('OpenCode finishes a catchable gate failure without rejecting the hook', async () => {
  const finished = [];
  const run = { id: 10 };
  const plugin = await createOpenCodeAdapter({
    ingestion: {
      gate: async () => { throw new Error('gate failed'); },
      resolveGlobalRoot: () => '/global',
      resolveSkillsRoot: () => '/skills',
      runWorker: async () => undefined,
    },
    hookRuns: {
      resolveGlobalRoot: () => '/global',
      beginHookRun: async () => run,
      finishHookRun: async (input) => finished.push(input),
    },
  })({ directory: '/workspace' });

  await assert.doesNotReject(() => plugin.event({
    event: { type: 'session.idle', sessionID: 'parent-session' },
  }));
  assert.equal(finished.length, 1);
  assert.equal(finished[0].run, run);
  assert.equal(finished[0].status, 'failed');
  assert.match(finished[0].detail, /gate failed/);
});

test('config merge preserves unrelated JSON, creates a backup, and deduplicates Loam entries', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-config-'));
  const filePath = join(home, 'settings.json');
  await writeFile(filePath, JSON.stringify({ unrelated: { keep: true }, hooks: { SessionStart: [] } }));
  const result = await mergeJsonConfig({
    filePath,
    update: (config) => ({
      ...config,
      hooks: { ...config.hooks, SessionStart: [{ command: 'loam-hook' }, { command: 'loam-hook' }] },
    }),
  });

  assert.ok(result.backupPath);
  assert.deepEqual(JSON.parse(await readFile(filePath, 'utf8')).unrelated, { keep: true });
  assert.equal(JSON.parse(await readFile(filePath, 'utf8')).hooks.SessionStart.length, 1);
  assert.deepEqual(dedupe(['other', 'loam', 'loam']), ['other', 'loam']);
});

test('malformed and policy-owned config is rejected without mutation', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-config-policy-'));
  const malformed = join(home, 'malformed.json');
  await writeFile(malformed, '{not-json');
  await assert.rejects(() => mergeJsonConfig({ filePath: malformed, update: () => ({}) }), /malformed JSON/);
  assert.equal(await readFile(malformed, 'utf8'), '{not-json');

  const managed = join(home, 'managed.json');
  await writeFile(managed, JSON.stringify({ managed: true, keep: 'yes' }));
  await assert.rejects(() => mergeJsonConfig({ filePath: managed, update: () => ({}) }), /policy-owned/);
  assert.deepEqual(JSON.parse(await readFile(managed, 'utf8')), { managed: true, keep: 'yes' });
});

test('config merge removes its own backup when the write fails', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-config-writefail-'));
  const filePath = join(home, 'opencode.json');
  await writeFile(filePath, JSON.stringify({ keep: true }));
  // A BigInt cannot be serialized, so the write step fails after the backup copy.
  await assert.rejects(
    () => mergeJsonConfig({ filePath, update: (config) => ({ ...config, bad: 1n }), dedupe: false }),
    /config write failed/,
  );
  assert.deepEqual(JSON.parse(await readFile(filePath, 'utf8')), { keep: true });
  assert.deepEqual((await readdir(home)).filter((name) => name.includes('.backup-')), []);
});

test('config merge reports an unwritable config directory as a ConfigError', { skip: process.platform === 'win32' || process.getuid?.() === 0 }, async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-config-readonly-'));
  const filePath = join(home, 'opencode.json');
  await writeFile(filePath, JSON.stringify({ keep: true }));
  await chmod(home, 0o500);
  try {
    await assert.rejects(
      () => mergeJsonConfig({ filePath, update: (config) => ({ ...config, extra: 1 }) }),
      (error) => error instanceof ConfigError && /config backup failed/.test(error.message),
    );
  } finally {
    await chmod(home, 0o700);
  }
  assert.deepEqual(JSON.parse(await readFile(filePath, 'utf8')), { keep: true });
});

test('harness installation preserves unrelated hook commands containing loam', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-hook-ownership-'));
  const globalRoot = join(home, '.agents', 'loam');
  const runtimePath = join(globalRoot, 'bin', '0.9.1', 'target', 'loam');
  await mkdir(join(home, '.config', 'opencode'), { recursive: true });
  await mkdir(join(home, '.claude'), { recursive: true });
  await mkdir(join(home, '.cursor'), { recursive: true });
  const unrelatedClaude = { type: 'command', command: 'node "/usr/local/bin/loam-unrelated-hook.mjs"' };
  const unrelatedCursor = { type: 'command', command: 'node "/opt/loam-tools/cursor-hook.mjs"' };
  await writeFile(
    join(home, '.claude', 'settings.json'),
    JSON.stringify({ hooks: { SessionStart: [{ matcher: 'startup', hooks: [unrelatedClaude] }] } }),
  );
  await writeFile(join(home, '.cursor', 'hooks.json'), JSON.stringify({ hooks: { sessionStart: [unrelatedCursor] } }));

  const result = await installHarnesses({
    home,
    globalRoot,
    pluginVersion: '0.8.3',
    runtimePath,
    detected: await detectHarnesses({ home }),
  });
  const claude = JSON.parse(await readFile(join(home, '.claude', 'settings.json'), 'utf8'));
  const cursor = JSON.parse(await readFile(join(home, '.cursor', 'hooks.json'), 'utf8'));
  const claudeHooks = claude.hooks.SessionStart.flatMap((entry) => entry.hooks || []);
  const cursorHooks = cursor.hooks.sessionStart;

  assert.deepEqual(claudeHooks[0], unrelatedClaude);
  assert.deepEqual(cursorHooks[0], unrelatedCursor);
  assert.equal(claudeHooks.filter((entry) => entry.command === runtimePath).length, 0, 'Claude is registered in its plugin, not in user settings');
  assert.deepEqual(
    cursorHooks.filter((entry) => entry.command.includes(runtimePath)).map((entry) => entry.command),
    [`"${runtimePath}" hook cursor --event sessionStart`],
  );
  await result.rollback();
});

test('installation replaces a legacy args-array cursor registration instead of stacking beside it', async () => {
  // #135: the pre-fix entry Cursor silently ignored (`args` is not in its
  // schema). An update has to recognize it as ours and take it out — a machine
  // that already ran setup would otherwise keep the dead registration and gain
  // a second, working one beside it.
  const home = await mkdtemp(join(tmpdir(), 'loam-cursor-legacy-'));
  const globalRoot = join(home, '.agents', 'loam');
  const runtimePath = join(globalRoot, 'bin', '0.9.1', 'target', 'loam');
  await mkdir(join(home, '.cursor'), { recursive: true });
  const legacy = {
    type: 'command',
    command: runtimePath,
    args: ['hook', 'cursor', '--event', 'sessionStart'],
    async: false,
  };
  await writeFile(join(home, '.cursor', 'hooks.json'), JSON.stringify({ hooks: { sessionStart: [legacy] } }));

  const result = await installHarnesses({
    home,
    globalRoot,
    pluginVersion: '0.8.3',
    runtimePath,
    detected: await detectHarnesses({ home }),
  });
  const cursor = JSON.parse(await readFile(join(home, '.cursor', 'hooks.json'), 'utf8'));
  assert.deepEqual(cursor.hooks.sessionStart, [
    { type: 'command', command: `"${runtimePath}" hook cursor --event sessionStart` },
  ]);
  await result.rollback();
});

test('re-registration replaces a cursor entry naming an older staged runtime', async () => {
  // The staged runtime lives in the versioned config-dir runtime store, not
  // under the global root, so ownership matched nothing and every setup run
  // appended one more entry: observed as four sessionStart registrations on a
  // machine running the cursor lane, three of them pointing at runtime
  // versions that had already been deleted.
  const home = await mkdtemp(join(tmpdir(), 'loam-cursor-stale-'));
  const globalRoot = join(home, '.agents', 'loam');
  const store = join(home, '.config', 'loam', 'runtime');
  const older = join(store, '0.11.0-next.19', 'x86_64-unknown-linux-musl', 'loam');
  const runtimePath = join(store, '0.11.0-next.20', 'x86_64-unknown-linux-musl', 'loam');
  await mkdir(join(home, '.cursor'), { recursive: true });
  await writeFile(join(home, '.cursor', 'hooks.json'), JSON.stringify({
    version: 1,
    hooks: { sessionStart: [{ type: 'command', command: `"${older}" hook cursor --event sessionStart` }] },
  }));

  const result = await installHarnesses({
    home,
    globalRoot,
    pluginVersion: '0.8.3',
    runtimePath,
    detected: await detectHarnesses({ home }),
  });
  const cursor = JSON.parse(await readFile(join(home, '.cursor', 'hooks.json'), 'utf8'));
  assert.deepEqual(cursor.hooks.sessionStart, [
    { type: 'command', command: `"${runtimePath}" hook cursor --event sessionStart` },
  ]);
  await result.rollback();
});

test('harness detection and installation use only user HOME paths and are idempotent', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-home-'));
  const globalRoot = join(home, '.agents', 'loam');
  const runtimePath = join(globalRoot, 'bin', '0.9.1', 'target', 'loam');
  await mkdir(join(home, '.config', 'opencode'), { recursive: true });
  await mkdir(join(home, '.claude'), { recursive: true });
  await mkdir(join(home, '.cursor'), { recursive: true });
  const legacyOpenCodePath = join(home, '.config', 'opencode', 'plugins', 'loam.mjs');
  await mkdir(join(home, '.config', 'opencode', 'plugins'), { recursive: true });
  await writeFile(legacyOpenCodePath, 'legacy adapter');
  const detected = await detectHarnesses({ home });
  assert.equal(detected.opencode.state, 'detected');
  assert.equal(detected.claude.state, 'detected');
  assert.equal(detected.cursor.state, 'detected');

  const first = await installHarnesses({ home, globalRoot, pluginVersion: '0.8.3', runtimePath, detected });
  const second = await installHarnesses({ home, globalRoot, pluginVersion: '0.8.3', runtimePath, detected });
  assert.deepEqual(first.opencode.state, 'ready');
  assert.deepEqual(first.claude.state, 'skipped');
  assert.deepEqual(first.cursor.state, 'ready');
  assert.deepEqual(second.claude.state, 'skipped');
  assert.deepEqual(second.cursor.state, 'ready');
  assert.equal(first.opencode.path, join(home, '.config', 'opencode', 'plugins', 'loam.js'));
  await assert.rejects(() => readFile(legacyOpenCodePath), { code: 'ENOENT' });

  const cursorHooks = JSON.parse(await readFile(join(home, '.cursor', 'hooks.json'), 'utf8'));
  await assert.rejects(() => readFile(join(home, '.claude', 'settings.json')), { code: 'ENOENT' });
  assert.equal(cursorHooks.hooks.sessionStart.filter((hook) => JSON.stringify(hook).includes('loam')).length, 1);
});

test('marketplace plugins own all Claude and Codex lifecycle hooks', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-marketplace-owned-'));
  const globalRoot = join(home, '.agents', 'loam');
  const runtimePath = join(globalRoot, 'bin', '0.9.1', 'target', 'loam');
  const oldRoot = join(globalRoot, 'plugins', 'old');
  const oldClaude = { type: 'command', command: `node ${JSON.stringify(join(oldRoot, 'claude-session-start.mjs'))}` };
  const oldCodex = { type: 'command', command: `node ${JSON.stringify(join(oldRoot, 'codex-session-start.mjs'))}` };
  const unrelated = { type: 'command', command: 'node "/usr/local/bin/unrelated.mjs"' };
  await mkdir(join(home, '.claude'), { recursive: true });
  await mkdir(join(home, '.codex'), { recursive: true });
  await writeFile(join(home, '.claude', 'settings.json'), JSON.stringify({
    enabledPlugins: { 'loam@loam': true },
    hooks: { SessionStart: [{ hooks: [unrelated, oldClaude] }] },
  }));
  await writeFile(join(home, '.codex', 'config.toml'), '[plugins."loam@loam"]\nenabled = true\n');
  const claudeCache = join(home, '.claude', 'plugins', 'cache', 'loam', 'loam', '0.8.6');
  await mkdir(join(claudeCache, 'hooks'), { recursive: true });
  await writeFile(join(claudeCache, 'hooks', 'hooks.json'), JSON.stringify({ hooks: { Stop: [{}] } }));
  await writeFile(join(home, '.claude', 'plugins', 'installed_plugins.json'), JSON.stringify({
    version: 2,
    plugins: { 'loam@loam': [{ scope: 'user', installPath: claudeCache, version: '0.8.6' }] },
  }));
  const codexCache = join(home, '.codex', 'plugins', 'cache', 'loam', 'loam', '0.8.6');
  await mkdir(join(codexCache, 'hooks'), { recursive: true });
  await writeFile(join(codexCache, 'hooks', 'hooks.json'), JSON.stringify({ hooks: { Stop: [{}] } }));
  await writeFile(join(home, '.codex', 'hooks.json'), JSON.stringify({
    hooks: { SessionStart: [{ hooks: [unrelated, oldCodex] }] },
  }));

  const detected = await detectHarnesses({ home, pluginVersion: '0.8.6' });
  assert.equal(detected.claude.marketplaceOwned, true);
  assert.equal(detected.codex.marketplaceOwned, true);
  assert.equal(detected.claude.marketplaceReady, true);
  assert.equal(detected.codex.marketplaceReady, true);
  const stale = await detectHarnesses({ home, pluginVersion: '0.9.4' });
  assert.equal(stale.claude.marketplaceReady, false);
  assert.equal(stale.codex.marketplaceReady, false);
  const owned = await installHarnesses({ home, globalRoot, pluginVersion: '0.8.6', runtimePath, detected });
  const claude = JSON.parse(await readFile(join(home, '.claude', 'settings.json'), 'utf8'));
  const codex = JSON.parse(await readFile(join(home, '.codex', 'hooks.json'), 'utf8'));
  assert.equal(owned.claude.owner, 'marketplace');
  assert.equal(owned.codex.owner, 'marketplace');
  assert.deepEqual(claude.hooks.SessionStart[0].hooks, [unrelated]);
  assert.deepEqual(codex.hooks.SessionStart[0].hooks, [unrelated]);
  const claudeStop = claude.hooks.Stop?.flatMap((entry) => entry.hooks || []) || [];
  const codexStop = codex.hooks.Stop?.flatMap((entry) => entry.hooks || []) || [];
  assert.equal(claudeStop.filter((entry) => JSON.stringify(entry).includes('loam')).length, 0);
  assert.equal(codexStop.filter((entry) => JSON.stringify(entry).includes('loam')).length, 0);

  const fallbackHome = await mkdtemp(join(tmpdir(), 'loam-codex-fallback-'));
  await mkdir(join(fallbackHome, '.codex'), { recursive: true });
  const fallbackDetected = await detectHarnesses({ home: fallbackHome });
  const fallback = await installHarnesses({
    home: fallbackHome,
    globalRoot: join(fallbackHome, '.agents', 'loam'),
    pluginVersion: '0.8.6',
    runtimePath: join(fallbackHome, '.agents', 'loam', 'bin', '0.9.1', 'target', 'loam'),
    detected: fallbackDetected,
  });
  assert.equal(fallback.codex.state, 'skipped');
  await assert.rejects(() => readFile(join(fallbackHome, '.codex', 'hooks.json')), { code: 'ENOENT' });
});

test('enabled marketplace settings without installed plugin bytes do not claim marketplace ownership', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-marketplace-missing-cache-'));
  await mkdir(join(home, '.claude'), { recursive: true });
  await mkdir(join(home, '.codex'), { recursive: true });
  await writeFile(join(home, '.claude', 'settings.json'), JSON.stringify({ enabledPlugins: { 'loam@loam': true } }));
  await writeFile(join(home, '.codex', 'config.toml'), '[plugins."loam@loam"]\nenabled = true\n');

  const detected = await detectHarnesses({ home });

  assert.equal(detected.claude.marketplaceConfigured, true);
  assert.equal(detected.codex.marketplaceConfigured, true);
  assert.equal(detected.claude.marketplaceOwned, false);
  assert.equal(detected.codex.marketplaceOwned, false);
});

test('disabled marketplace plugins remain discoverable for uninstall', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-marketplace-disabled-'));
  const cache = join(home, '.claude', 'plugins', 'cache', 'loam', 'loam', '0.9.2');
  await mkdir(join(cache, 'hooks'), { recursive: true });
  await writeFile(join(cache, 'hooks', 'hooks.json'), JSON.stringify({ hooks: { Stop: [{}] } }));
  await writeFile(join(home, '.claude', 'settings.json'), JSON.stringify({ enabledPlugins: { 'loam@loam': false } }));
  await writeFile(join(home, '.claude', 'plugins', 'installed_plugins.json'), JSON.stringify({
    version: 2,
    plugins: { 'loam@loam': [{ scope: 'user', installPath: cache, version: '0.9.2' }] },
  }));

  const detected = await detectHarnesses({ home });
  assert.equal(detected.claude.marketplaceInstalled, true);
  assert.equal(detected.claude.marketplaceOwned, false);
});

test('orphaned Loam marketplace registrations remain discoverable for uninstall', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-marketplace-registration-'));
  await mkdir(join(home, '.claude', 'plugins'), { recursive: true });
  await mkdir(join(home, '.codex'), { recursive: true });
  await writeFile(join(home, '.claude', 'plugins', 'known_marketplaces.json'), JSON.stringify({
    loam: { source: { source: 'github', repo: 'scchearn/loam' } },
  }));
  await writeFile(join(home, '.codex', 'config.toml'), [
    '[marketplaces.loam]\n',
    'source = "github.com/scchearn/loam.git"\n',
  ].join(''));

  const detected = await detectHarnesses({ home });

  assert.equal(detected.claude.marketplaceRegistered, true);
  assert.equal(detected.codex.marketplaceRegistered, true);
});

test('project-scoped Claude plugins do not satisfy a user-scoped install', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-marketplace-project-scope-'));
  const cache = join(home, '.claude', 'plugins', 'cache', 'loam', 'loam', '0.9.4');
  await mkdir(join(cache, 'hooks'), { recursive: true });
  await writeFile(join(cache, 'hooks', 'hooks.json'), JSON.stringify({ hooks: { Stop: [{}] } }));
  await writeFile(join(home, '.claude', 'settings.json'), JSON.stringify({ enabledPlugins: { 'loam@loam': true } }));
  await writeFile(join(home, '.claude', 'plugins', 'installed_plugins.json'), JSON.stringify({
    version: 2,
    plugins: { 'loam@loam': [{ scope: 'project', installPath: cache, version: '0.9.4' }] },
  }));

  const detected = await detectHarnesses({ home, pluginVersion: '0.9.4' });
  assert.equal(detected.claude.marketplaceConfigured, true);
  assert.equal(detected.claude.marketplaceInstalled, false);
  assert.equal(detected.claude.marketplaceReady, false);
});

test('managed harness policy becomes partial without changing its settings', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-home-policy-'));
  await mkdir(join(home, '.claude'), { recursive: true });
  const settingsPath = join(home, '.claude', 'settings.json');
  await writeFile(settingsPath, JSON.stringify({ managed: true, unrelated: 'keep' }));
  const detected = await detectHarnesses({ home });
  const result = await installHarnesses({
    home,
    globalRoot: join(home, '.agents', 'loam'),
    pluginVersion: '0.8.3',
    runtimePath: join(home, '.agents', 'loam', 'bin', '0.9.1', 'target', 'loam'),
    detected,
  });

  assert.equal(result.claude.state, 'partial');
  assert.equal(result.claude.category, 'policy_owned');
  assert.deepEqual(JSON.parse(await readFile(settingsPath, 'utf8')), { managed: true, unrelated: 'keep' });
});

test('absent harnesses remain absent and do not receive project-local hook files', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-home-absent-'));
  const detected = await detectHarnesses({ home });
  const result = await installHarnesses({
    home,
    globalRoot: join(home, '.agents', 'loam'),
    pluginVersion: '0.8.3',
    runtimePath: join(home, '.agents', 'loam', 'bin', '0.9.1', 'target', 'loam'),
    detected,
  });

  assert.equal(result.opencode.state, 'absent');
  assert.equal(result.claude.state, 'absent');
  assert.equal(result.cursor.state, 'absent');
});

test('Codex cleanup preserves unrelated hook groups without adding setup hooks', async () => {
  const root = await mkdtemp(join(tmpdir(), 'loam-codex-hooks-'));
  const home = join(root, 'RUNNER~1');
  await mkdir(join(home, '.codex'), { recursive: true });
  await writeFile(join(home, '.codex', 'config.toml'), 'model = "keep"\n');
  const unrelated = { type: 'command', command: 'node "/opt/other-stop.mjs"' };
  await writeFile(join(home, '.codex', 'hooks.json'), JSON.stringify({ hooks: { Stop: [{ matcher: "", hooks: [unrelated] }] } }));
  const result = await installHarnesses({
    home,
    globalRoot: join(home, '.agents', 'loam'),
    pluginVersion: '0.8.3',
    runtimePath: join(home, '.agents', 'loam', 'bin', '0.9.1', 'target', 'loam'),
    detected: { opencode: { id: 'opencode', state: 'absent' }, claude: { id: 'claude', state: 'absent' }, cursor: { id: 'cursor', state: 'absent' }, codex: { id: 'codex', state: 'detected', root: join(home, '.codex') } },
  });
  assert.equal(result.codex.state, 'skipped', JSON.stringify(result.codex));
  const config = JSON.parse(await readFile(join(home, '.codex', 'hooks.json'), 'utf8'));
  assert.equal(config.hooks.Stop.length, 1);
  assert.deepEqual(config.hooks.Stop[0].hooks, [unrelated]);
});

test('Claude readiness follows the plugin cache when installed_plugins.json lags behind', async () => {
  // Reproduces the observed race: `claude plugin install` creates the 0.9.15 cache directory,
  // but installed_plugins.json still names 0.9.14 when setup writes install.json. Reading the
  // registry alone dropped Claude from configured_harnesses for the whole release.
  const home = await mkdtemp(join(tmpdir(), 'loam-marketplace-lag-'));
  await mkdir(join(home, '.claude'), { recursive: true });
  await writeFile(join(home, '.claude', 'settings.json'), JSON.stringify({
    enabledPlugins: { 'loam@loam': true },
  }));
  const stale = join(home, '.claude', 'plugins', 'cache', 'loam', 'loam', '0.9.14');
  const fresh = join(home, '.claude', 'plugins', 'cache', 'loam', 'loam', '0.9.15');
  for (const cache of [stale, fresh]) {
    await mkdir(join(cache, 'hooks'), { recursive: true });
    await writeFile(join(cache, 'hooks', 'hooks.json'), JSON.stringify({ hooks: { Stop: [{}] } }));
  }
  // The registry has not caught up: it still points at the previous version.
  await writeFile(join(home, '.claude', 'plugins', 'installed_plugins.json'), JSON.stringify({
    version: 2,
    plugins: { 'loam@loam': [{ scope: 'user', installPath: stale, version: '0.9.14' }] },
  }));

  const detected = await detectHarnesses({ home, pluginVersion: '0.9.15' });
  assert.equal(detected.claude.marketplaceInstalled, true);
  assert.equal(detected.claude.marketplaceOwned, true);
  assert.equal(detected.claude.marketplaceReady, true, 'the freshly installed cache version must count as ready');

  // installHarnesses is what writes the harness state that becomes configured_harnesses.
  const installed = await installHarnesses({
    home,
    globalRoot: join(home, '.agents', 'loam'),
    pluginVersion: '0.9.15',
    runtimePath: join(home, '.agents', 'loam', 'bin', '0.9.1', 'target', 'loam'),
    detected,
  });
  assert.equal(installed.claude.state, 'ready');
  assert.equal(installed.claude.owner, 'marketplace');

  // A version that was never installed still must not report ready.
  const missing = await detectHarnesses({ home, pluginVersion: '0.9.99' });
  assert.equal(missing.claude.marketplaceReady, false);
});

test('Claude readiness works from the plugin cache with no registry file at all', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-marketplace-noregistry-'));
  await mkdir(join(home, '.claude'), { recursive: true });
  await writeFile(join(home, '.claude', 'settings.json'), JSON.stringify({
    enabledPlugins: { 'loam@loam': true },
  }));
  const cache = join(home, '.claude', 'plugins', 'cache', 'loam', 'loam', '0.9.15');
  await mkdir(join(cache, 'hooks'), { recursive: true });
  await writeFile(join(cache, 'hooks', 'hooks.json'), JSON.stringify({ hooks: { Stop: [{}] } }));

  const detected = await detectHarnesses({ home, pluginVersion: '0.9.15' });
  assert.equal(detected.claude.marketplaceInstalled, true);
  assert.equal(detected.claude.marketplaceReady, true);
});

test('Claude is not ready when the cached plugin is missing its required hooks', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-marketplace-nohooks-'));
  await mkdir(join(home, '.claude'), { recursive: true });
  await writeFile(join(home, '.claude', 'settings.json'), JSON.stringify({
    enabledPlugins: { 'loam@loam': true },
  }));
  const cache = join(home, '.claude', 'plugins', 'cache', 'loam', 'loam', '0.9.15');
  await mkdir(join(cache, 'hooks'), { recursive: true });
  await writeFile(join(cache, 'hooks', 'hooks.json'), JSON.stringify({ hooks: {} }));

  const detected = await detectHarnesses({ home, pluginVersion: '0.9.15' });
  assert.equal(detected.claude.marketplaceInstalled, true);
  assert.equal(detected.claude.marketplaceReady, false, 'a cache without a Stop hook is not ready');
});

test('opencode config: unrelated arrays with repeated values survive byte-for-byte', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-opencode-dedupe-'));
  const configDir = join(home, '.config', 'opencode');
  const stable = join(configDir, 'plugins', 'loam.js');
  await mkdir(configDir, { recursive: true });
  const command = ['docker', 'run', '-e', 'A=1', '-e', 'B=2', 'img'];
  await writeFile(join(configDir, 'opencode.json'), JSON.stringify({
    plugin: ['/repo/.opencode/plugins/loam.js', 'other', 'other'],
    mcp: { d: { command } },
  }));
  const result = await reconcileOpenCodePluginEntry(home, stable);
  assert.equal(result.action, 'removed');
  const config = JSON.parse(await readFile(join(configDir, 'opencode.json'), 'utf8'));
  assert.deepEqual(config.mcp.d.command, command);
  assert.deepEqual(config.plugin, ['other', 'other'], 'no array is deduplicated');
});

test('opencode config: a policy-owned config is skipped, not thrown', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-opencode-policy-'));
  const configDir = join(home, '.config', 'opencode');
  const stable = join(configDir, 'plugins', 'loam.js');
  await mkdir(configDir, { recursive: true });
  const body = JSON.stringify({ managed: true, plugin: [stable] });
  await writeFile(join(configDir, 'opencode.json'), body);
  const result = await reconcileOpenCodePluginEntry(home, stable).catch((error) => ({ thrown: error }));
  assert.equal(result.thrown, undefined);
  assert.equal(result.action, 'skipped');
  assert.match(result.reason, /policy-owned/);
  assert.equal(await readFile(join(configDir, 'opencode.json'), 'utf8'), body);
});

test('opencode config: loam-owned stable-path entries as file:// URLs or ~/ paths are removed', async () => {
  const { pathToFileURL } = await import('node:url');
  const home = await mkdtemp(join(tmpdir(), 'loam-opencode-forms-'));
  const configDir = join(home, '.config', 'opencode');
  const stable = join(configDir, 'plugins', 'loam.js');
  await mkdir(configDir, { recursive: true });
  const configPath = join(configDir, 'opencode.json');
  const forms = [
    pathToFileURL(stable).href,
    '~/.config/opencode/plugins/loam.js',
    ['~/.config/opencode/plugins/loam.js', { x: 1 }],
    { package: pathToFileURL(stable).href },
  ];
  for (const form of forms) {
    await writeFile(configPath, JSON.stringify({ plugin: ['keep', form] }));
    const result = await reconcileOpenCodePluginEntry(home, stable);
    assert.equal(result.action, 'removed', JSON.stringify(form));
    assert.deepEqual(JSON.parse(await readFile(configPath, 'utf8')), { plugin: ['keep'] });
  }
});

test('opencode config: an unrelated loam.js (any form) is never treated as owned', async () => {
  const { pathToFileURL } = await import('node:url');
  const home = await mkdtemp(join(tmpdir(), 'loam-opencode-unrelated-'));
  const configDir = join(home, '.config', 'opencode');
  const stable = join(configDir, 'plugins', 'loam.js');
  await mkdir(configDir, { recursive: true });
  const configPath = join(configDir, 'opencode.json');
  const body = JSON.stringify({
    plugin: [
      '/somewhere/else/plugins/loam.js',
      pathToFileURL('/somewhere/else/plugins/loam.js').href,
      '~/other/plugins/loam.js',
      '~/.config/other/plugins/loam.js',
    ],
  });
  await writeFile(configPath, body);
  assert.equal((await reconcileOpenCodePluginEntry(home, stable)).action, 'unchanged');
  assert.equal(await readFile(configPath, 'utf8'), body);
});

test('opencode config: an unparsed config that never mentions a loam plugin is unchanged, not skipped', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-opencode-nomention-'));
  const configDir = join(home, '.config', 'opencode');
  const stable = join(configDir, 'plugins', 'loam.js');
  await mkdir(configDir, { recursive: true });
  const commented = '{\n  // note\n  "plugin": ["other"]\n}\n';
  await writeFile(join(configDir, 'opencode.jsonc'), commented);
  assert.equal((await reconcileOpenCodePluginEntry(home, stable)).action, 'unchanged');
  const result = await installHarnesses({ home, globalRoot: join(home, '.agents', 'loam'), pluginVersion: '0.8.3', runtimePath: join(home, '.agents', 'loam', 'bin', '0.9.1', 'target', 'loam') });
  assert.equal(result.opencode.warnings, undefined);
  assert.equal(await readFile(join(configDir, 'opencode.jsonc'), 'utf8'), commented);
});

test('opencode config: a policy-owned config skip carries a policy reason on the install warning', async () => {
  const home = await mkdtemp(join(tmpdir(), 'loam-opencode-policy-warn-'));
  const globalRoot = join(home, '.agents', 'loam');
  const configDir = join(home, '.config', 'opencode');
  await mkdir(configDir, { recursive: true });
  await writeFile(join(configDir, 'opencode.json'), JSON.stringify({ managed: true, plugin: [join(configDir, 'plugins', 'loam.js')] }));
  const result = await installHarnesses({ home, globalRoot, pluginVersion: '0.8.3', runtimePath: join(globalRoot, 'bin', '0.9.1', 'target', 'loam') });
  assert.equal(result.opencode.warnings[0].kind, 'opencode_config_skipped');
  assert.equal(result.opencode.warnings[0].reason, 'policy-owned config');
});
