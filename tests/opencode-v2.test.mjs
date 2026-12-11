import assert from 'node:assert/strict';
import { test } from 'node:test';

import adapter, { LoamPlugin } from '../adapters/opencode.mjs';

// Run `fn` with console.error captured, restoring it even on failure.
async function captureStderr(fn) {
  const lines = [];
  const original = console.error;
  console.error = (...args) => { lines.push(args.join(' ')); };
  try {
    await fn();
  } finally {
    console.error = original;
  }
  return lines;
}

test('v2 setup is a no-op for a 1.x-shaped context (client/directory only)', async () => {
  const lines = await captureStderr(async () => {
    assert.equal(await adapter.setup({ client: {}, directory: '/workspace' }), undefined);
  });
  assert.deepEqual(lines, [], 'a v1 ctx must not log, spawn, or listen');
});

test('v2 setup is a no-op for a v2-shaped context without session.hook', async () => {
  // The v2 ctx fields the loader hands every plugin, but no `session` service:
  // the guard keys on `session.hook`, so this must still be a no-op.
  const ctx = { options: {}, agent: {}, aisdk: {}, catalog: {}, command: {}, integration: {}, plugin: {}, reference: {}, skill: {} };
  const lines = await captureStderr(async () => {
    assert.equal(await adapter.setup(ctx), undefined);
  });
  assert.deepEqual(lines, []);
  assert.equal(await adapter.setup(undefined), undefined, 'a missing ctx must not throw');
  assert.equal(await adapter.setup({ session: {} }), undefined, 'a session without hook is not v2');
});

test('appLog writes one stderr line when client.app.log is not a function (v2 ctx.app shape)', async () => {
  const lines = await captureStderr(async () => {
    await LoamPlugin.appLog({ app: { name: 'opencode', version: '2.5.0', channel: 'latest' } }, 'info', 'plugin loading');
  });
  assert.deepEqual(lines, ['[loam] INFO: plugin loading']);
});

test('appLog stderr fallback appends extra as JSON, and a missing client still logs once', async () => {
  const lines = await captureStderr(async () => {
    await LoamPlugin.appLog(undefined, 'warn', 'degraded', { reason: 'x' });
  });
  assert.deepEqual(lines, ['[loam] WARN: degraded {"reason":"x"}']);
});

test('appLog keeps the client.app.log path when it is a function', async () => {
  const entries = [];
  const lines = await captureStderr(async () => {
    await LoamPlugin.appLog({ app: { log: async (entry) => { entries.push(entry); } } }, 'info', 'hello', { a: 1 });
  });
  assert.deepEqual(lines, [], 'no stderr when the app logger works');
  assert.deepEqual(entries, [{ body: { service: 'loam', level: 'info', message: 'hello', extra: { a: 1 } } }]);
});

// ---------------------------------------------------------------------------
// v2 core (T3): builder seam, `context` baseline, `compaction`, bounded state
// ---------------------------------------------------------------------------

const BANNER_SENTINEL = 'Loam is unavailable';

// A fake v2 ctx: `session.hook(name, cb)` resolves a registration and stores the
// callback; `fire(name, event)` invokes it. Registration is async on purpose —
// setup must await it.
function fakeV2Ctx({ hookError = null } = {}) {
  const hooks = new Map();
  const registrations = [];
  const ctx = {
    app: { name: 'opencode', version: '2.5.0', channel: 'latest' },
    location: { directory: '/workspace' },
    session: {
      hook: async (name, callback) => {
        if (hookError) throw hookError;
        await new Promise((resolve) => setImmediate(resolve));
        hooks.set(name, callback);
        registrations.push(name);
        return { dispose() {} };
      },
    },
  };
  // Hook fires open wake listeners detached; let their breadcrumbs land while
  // stderr is captured so they do not leak into the test output.
  const fired = [];
  const fire = async (name, event) => {
    const original = console.error;
    console.error = (...args) => { fired.push(args.join(' ')); };
    try {
      return await hooks.get(name)(event);
    } finally {
      await new Promise((resolve) => setImmediate(resolve));
      console.error = original;
    }
  };
  return { ctx, hooks, registrations, fire, fired };
}

function stubContext(render = () => '<LOAM>baseline</LOAM>') {
  const calls = [];
  const getContext = async (args) => {
    calls.push(args);
    return render(args);
  };
  return { getContext, calls };
}

async function buildSetup(options) {
  const fake = fakeV2Ctx(options?.ctx);
  const { calls, getContext } = stubContext(options?.render);
  const lines = [];
  const original = console.error;
  console.error = (...args) => { lines.push(args.join(' ')); };
  let cleanup;
  try {
    cleanup = await LoamPlugin.createOpenCodeV2Setup({ getContext, wakeServer: async () => ({}) })(fake.ctx);
  } finally {
    console.error = original;
  }
  return { ...fake, calls, cleanup, lines };
}

const sysEvent = (sessionID) => ({ sessionID, system: [] });

test('v2 setup awaits both registrations, logs loading and built, and returns a cleanup', async () => {
  const { registrations, cleanup, lines } = await buildSetup();
  assert.deepEqual(registrations, ['context', 'compaction', 'prompt']);
  assert.equal(typeof cleanup, 'function');
  assert.match(lines[0], /^\[loam\] INFO: plugin loading .*"version":"2\.5\.0"/);
  assert.ok(lines.some((line) => line.startsWith('[loam] INFO: plugin built')));
  await cleanup();
});

test('context hook renders once per session and pushes one text entry per fire', async () => {
  const { fire, calls } = await buildSetup();
  const first = sysEvent('s1');
  const second = sysEvent('s1');
  await fire('context', first);
  await fire('context', second);
  assert.equal(calls.length, 1, 'one spawn for one session');
  assert.deepEqual(calls[0], { harness: 'opencode', workspace: '/workspace', integrationPath: undefined, event: 'SessionStart', sessionId: null });
  assert.deepEqual(first.system, [{ type: 'text', text: '<LOAM>baseline</LOAM>' }]);
  assert.deepEqual(second.system, [{ type: 'text', text: '<LOAM>baseline</LOAM>' }]);
});

test('concurrent first fires for one session share a single spawn', async () => {
  const { fire, calls } = await buildSetup();
  await Promise.all([fire('context', sysEvent('s1')), fire('context', sysEvent('s1'))]);
  assert.equal(calls.length, 1);
});

test('two sessions each render their own baseline', async () => {
  const { fire, calls } = await buildSetup();
  await fire('context', sysEvent('a'));
  await fire('context', sysEvent('b'));
  assert.equal(calls.length, 2);
});

test('an UNAVAILABLE render injects the banner', async () => {
  const { fire } = await buildSetup({ render: () => `<LOAM_IMPORTANT>\nYou have loam.\n${BANNER_SENTINEL}. Run: npx @scchearn/loam install\n</LOAM_IMPORTANT>` });
  const event = sysEvent('s1');
  await fire('context', event);
  assert.equal(event.system.length, 1);
  assert.match(event.system[0].text, new RegExp(BANNER_SENTINEL));
});

test('a throwing getContext leaves the hook resolved and pushes nothing', async () => {
  const { fire } = await buildSetup({ render: () => { throw new Error('spawn failed'); } });
  const event = sysEvent('s1');
  await assert.doesNotReject(fire('context', event));
  assert.deepEqual(event.system, []);
});

test('an empty render pushes nothing', async () => {
  const { fire } = await buildSetup({ render: () => '' });
  const event = sysEvent('s1');
  await fire('context', event);
  assert.deepEqual(event.system, []);
});

test('malformed context events are ignored without throwing', async () => {
  const { fire, calls } = await buildSetup();
  await assert.doesNotReject(fire('context', undefined));
  await assert.doesNotReject(fire('context', { system: [] }));
  await assert.doesNotReject(fire('context', { sessionID: 's1', system: 'nope' }));
  assert.equal(calls.length, 0);
});

test('compaction pushes the cached baseline into e.system', async () => {
  const { fire, calls } = await buildSetup();
  await fire('context', sysEvent('s1'));
  const event = sysEvent('s1');
  await fire('compaction', event);
  assert.deepEqual(event.system, [{ type: 'text', text: '<LOAM>baseline</LOAM>' }]);
  assert.equal(calls.length, 1, 'compaction reuses the cached render');
});

test('compaction for an unknown session pushes nothing and spawns nothing', async () => {
  const { fire, calls } = await buildSetup();
  const event = sysEvent('ghost');
  await fire('compaction', event);
  assert.deepEqual(event.system, []);
  assert.equal(calls.length, 0);
});

test('per-session state is bounded: the 257th session evicts the least recently used', async () => {
  const { fire, calls } = await buildSetup();
  for (let i = 0; i < 256; i += 1) await fire('context', sysEvent(`s${i}`));
  await fire('context', sysEvent('s0'));
  assert.equal(calls.length, 256, 'touching s0 keeps it cached');
  await fire('context', sysEvent('s256'));
  assert.equal(calls.length, 257);
  // s1 was least recently used once s0 was touched, so it was evicted.
  await fire('context', sysEvent('s1'));
  assert.equal(calls.length, 258, 'evicted session re-renders');
  await fire('context', sysEvent('s0'));
  assert.equal(calls.length, 258, 'recently touched session survives');
});

test('after cleanup, context, compaction and prompt fires are no-ops that recreate no state', async () => {
  const { fire, calls, cleanup } = await buildSetup();
  await fire('context', sysEvent('s1'));
  await cleanup();
  const before = calls.length;
  const event = sysEvent('s1');
  await fire('context', event);
  await fire('compaction', sysEvent('s1'));
  await fire('prompt', { sessionID: 's1', messageID: 'm1', prompt: { text: 'hi' } });
  assert.equal(calls.length, before, 'no spawn after cleanup');
  assert.deepEqual(event.system, []);
});

test('setup resolves, and still returns a cleanup, when hook registration rejects', async () => {
  const { cleanup, lines } = await buildSetup({ ctx: { hookError: new Error('host not ready') } });
  assert.equal(typeof cleanup, 'function');
  assert.ok(lines.some((line) => line.includes('v2 hook registration failed')));
});

test('two setup runs keep independent state (no module-level cache)', async () => {
  const a = await buildSetup();
  const b = await buildSetup();
  await a.fire('context', sysEvent('s1'));
  await b.fire('context', sysEvent('s1'));
  assert.equal(a.calls.length, 1);
  assert.equal(b.calls.length, 1);
});

test('the shipped default setup is the builder with real defaults and stays a v1 no-op', async () => {
  assert.equal(typeof adapter.setup, 'function');
  assert.equal(await adapter.setup({ client: {} }), undefined);
});

// ---------------------------------------------------------------------------
// v2 `prompt` hook (T4): per-turn mailbox drain
// ---------------------------------------------------------------------------

const DRAIN = '<LOAM>drained</LOAM>';
const drainRender = (args) => (args.event === 'UserPromptSubmit' ? DRAIN : '<LOAM>baseline</LOAM>');
const promptCalls = (calls) => calls.filter((c) => c.event === 'UserPromptSubmit');
const promptEvent = (overrides = {}) => ({
  sessionID: 's1',
  messageID: 'msg_1',
  prompt: { text: 'hello @file', files: [{ start: 6, end: 11 }], agents: [], skills: [] },
  metadata: undefined,
  delivery: 'steer',
  ...overrides,
});

test('prompt hook appends the drained text with a blank-line separator and passes --session-id', async () => {
  const { fire, calls } = await buildSetup({ render: drainRender });
  const event = promptEvent();
  await fire('prompt', event);
  assert.equal(event.prompt.text, `hello @file\n\n${DRAIN}`);
  const [call] = promptCalls(calls);
  assert.equal(call.event, 'UserPromptSubmit');
  assert.equal(call.sessionId, 's1');
  assert.equal(call.harness, 'opencode');
  assert.equal(call.workspace, '/workspace');
});

test('mention offsets still index the same substrings after the append', async () => {
  const { fire } = await buildSetup({ render: drainRender });
  const event = promptEvent();
  const before = event.prompt.text.slice(6, 11);
  await fire('prompt', event);
  assert.equal(event.prompt.text.slice(event.prompt.files[0].start, event.prompt.files[0].end), before);
  assert.deepEqual(event.prompt.files, [{ start: 6, end: 11 }]);
});

test('the same messageID fired twice applies identical text with one spawn, even with a discarded first event', async () => {
  const { fire, calls } = await buildSetup({ render: drainRender });
  await fire('prompt', promptEvent());
  const second = promptEvent();
  await fire('prompt', second);
  assert.equal(second.prompt.text, `hello @file\n\n${DRAIN}`);
  assert.equal(promptCalls(calls).length, 1);
});

test('concurrent fires for one messageID share one in-flight spawn', async () => {
  const { fire, calls } = await buildSetup({ render: drainRender });
  const a = promptEvent();
  const b = promptEvent();
  await Promise.all([fire('prompt', a), fire('prompt', b)]);
  assert.equal(promptCalls(calls).length, 1);
  assert.equal(a.prompt.text, b.prompt.text);
});

test('distinct messageIDs with identical text each spawn', async () => {
  const { fire, calls } = await buildSetup({ render: drainRender });
  await fire('prompt', promptEvent({ messageID: 'msg_1' }));
  await fire('prompt', promptEvent({ messageID: 'msg_2' }));
  assert.equal(promptCalls(calls).length, 2);
});

test('a wake-tagged prompt neither spawns nor changes the text', async () => {
  const { fire, calls } = await buildSetup({ render: drainRender });
  const event = promptEvent({ metadata: { loam: 'wake' } });
  await fire('prompt', event);
  assert.equal(event.prompt.text, 'hello @file');
  assert.equal(promptCalls(calls).length, 0);
});

test('a throwing getContext leaves the text unchanged and the hook resolved', async () => {
  const { fire } = await buildSetup({ render: (args) => { if (args.event === 'UserPromptSubmit') throw new Error('boom'); return ''; } });
  const event = promptEvent();
  await assert.doesNotReject(fire('prompt', event));
  assert.equal(event.prompt.text, 'hello @file');
});

test('empty and UNAVAILABLE renders leave the text unchanged', async () => {
  for (const render of [() => '', () => `<LOAM_IMPORTANT>\nYou have loam.\n${BANNER_SENTINEL}. Run: npx @scchearn/loam install\n</LOAM_IMPORTANT>`]) {
    const { fire } = await buildSetup({ render });
    const event = promptEvent();
    await fire('prompt', event);
    assert.equal(event.prompt.text, 'hello @file');
  }
});

test('malformed prompt events are ignored without throwing or spawning', async () => {
  const { fire, calls } = await buildSetup({ render: drainRender });
  await assert.doesNotReject(fire('prompt', undefined));
  await assert.doesNotReject(fire('prompt', { messageID: 'm' }));
  await assert.doesNotReject(fire('prompt', { sessionID: 's1', messageID: 'm', prompt: {} }));
  await assert.doesNotReject(fire('prompt', { sessionID: 's1', messageID: 'm', prompt: { text: 5 } }));
  assert.equal(promptCalls(calls).length, 0);
});

test('a missing messageID drains once per fire without caching and logs once', async () => {
  const { fire, calls, fired } = await buildSetup({ render: drainRender });
  {
    const a = promptEvent({ messageID: undefined });
    const b = promptEvent({ messageID: undefined });
    await fire('prompt', a);
    await fire('prompt', b);
    assert.equal(a.prompt.text, `hello @file\n\n${DRAIN}`);
    assert.equal(b.prompt.text, a.prompt.text);
  }
  assert.equal(promptCalls(calls).length, 2);
  assert.equal(fired.filter((l) => l.includes('prompt without messageID')).length, 1);
});

test('the prompt idempotency cache is bounded at 512 entries (oldest evicted)', async () => {
  const { fire, calls } = await buildSetup({ render: drainRender });
  for (let i = 0; i < 513; i += 1) await fire('prompt', promptEvent({ messageID: `m${i}` }));
  assert.equal(promptCalls(calls).length, 513);
  await fire('prompt', promptEvent({ messageID: 'm512' }));
  assert.equal(promptCalls(calls).length, 513, 'newest still cached');
  await fire('prompt', promptEvent({ messageID: 'm0' }));
  assert.equal(promptCalls(calls).length, 514, 'oldest was evicted and re-spawns');
});

test('a prompt touches the session LRU so an active session survives eviction', async () => {
  const { fire, calls } = await buildSetup({ render: drainRender });
  const baselines = () => calls.filter((c) => c.event === 'SessionStart').length;
  await fire('context', sysEvent('s0'));
  for (let i = 1; i < 256; i += 1) await fire('context', sysEvent(`s${i}`));
  await fire('prompt', promptEvent({ sessionID: 's0', messageID: 'x' }));
  await fire('context', sysEvent('s256')); // evicts the LRU, which is s1 now, not s0
  const before = baselines();
  await fire('context', sysEvent('s0'));
  assert.equal(baselines(), before, 's0 stayed cached');
});

// ---------------------------------------------------------------------------
// v2 per-session wake, event subscription, cleanup, idle skip (T5)
// ---------------------------------------------------------------------------

const settle = async () => { for (let i = 0; i < 8; i += 1) await new Promise((resolve) => setImmediate(resolve)); };

// An async iterable the test pushes events into; it ends when `signal` aborts,
// like the host's subscription must.
function pushableStream(signal) {
  const queue = [];
  let wake = null;
  const wakeUp = () => { if (wake) { const w = wake; wake = null; w(); } };
  signal?.addEventListener('abort', wakeUp);
  return {
    push(event) { queue.push(event); wakeUp(); },
    async *[Symbol.asyncIterator]() {
      while (true) {
        if (queue.length) { yield queue.shift(); continue; }
        if (signal?.aborted) return;
        await new Promise((resolve) => { wake = resolve; });
      }
    },
  };
}

const WAKE_TEXT = '<io.loam.item>x</io.loam.item>';
const wakeRender = (args) => (args.event === 'Wake' ? WAKE_TEXT : '<LOAM>baseline</LOAM>');

// Full T5 harness: stub wakeServer recording listeners, spy session calls, and a
// pushable event subscription.
async function buildWakeSetup({
  render = wakeRender,
  get,
  synthetic,
  prompt,
  ingestion,
  wakeServer,
  subscribe,
  withEvents = true,
  closeTimeoutMs,
} = {}) {
  const hooks = new Map();
  const listeners = [];
  const synthCalls = [];
  const promptCalls = [];
  const getCalls = [];
  const subscribeCalls = [];
  let stream = null;
  const session = {
    hook: async (name, callback) => { hooks.set(name, callback); return { dispose() {} }; },
  };
  if (get !== null) session.get = async (args) => { getCalls.push(args); return get ? get(args) : {}; };
  if (synthetic !== null) session.synthetic = async (args) => { synthCalls.push(args); return synthetic ? synthetic(args) : { type: 'synthetic' }; };
  if (prompt !== undefined) session.prompt = async (args) => { promptCalls.push(args); return prompt ? prompt(args) : { type: 'user' }; };
  const ctx = {
    app: { name: 'opencode', version: '2.5.0', channel: 'latest' },
    location: { directory: '/workspace' },
    session,
  };
  if (withEvents) {
    ctx.event = {
      subscribe: async (options) => {
        subscribeCalls.push(options);
        if (subscribe) return subscribe(options);
        stream = pushableStream(options.signal);
        return stream;
      },
    };
  }
  const calls = [];
  const getContext = async (args) => { calls.push(args); return render(args); };
  const stubWakeServer = wakeServer || (async (args) => {
    const listener = { ...args, closed: 0, reregistered: 0 };
    listener.close = async () => { listener.closed += 1; };
    listener.reregister = async () => { listener.reregistered += 1; };
    listeners.push(listener);
    return listener;
  });
  const lines = [];
  const original = console.error;
  console.error = (...args) => { lines.push(args.join(' ')); };
  let cleanup;
  try {
    cleanup = await LoamPlugin.createOpenCodeV2Setup({ getContext, wakeServer: stubWakeServer, ingestion, closeTimeoutMs })(ctx);
    await settle();
  } finally {
    console.error = original;
  }
  // The adapter's bounded-wait timers are unref'd (a plugin must never keep the
  // host alive). Tests that hang a promise on purpose would then leave Node with
  // an empty event loop before the bound fires (Node 22 cancels the whole file),
  // so hold a ref'd keep-alive while the awaited step runs.
  const withStderr = async (fn) => {
    console.error = (...args) => { lines.push(args.join(' ')); };
    const keepAlive = setInterval(() => {}, 1000);
    try { return await fn(); } finally { clearInterval(keepAlive); console.error = original; }
  };
  return {
    hooks, listeners, synthCalls, promptCalls, getCalls, subscribeCalls, calls, lines, cleanup,
    emit: async (event) => { stream.push(event); await settle(); },
    context: async (id) => { await withStderr(async () => { await hooks.get('context')(sysEvent(id)); await settle(); }); },
    fire: (name, event) => withStderr(() => hooks.get(name)(event)),
    withStderr,
    listenerFor: (id) => listeners.filter((l) => l.sessionId === id),
  };
}

test('each session opens its own listener, registered with its own session id', async () => {
  const h = await buildWakeSetup();
  await h.context('A');
  await h.context('B');
  await h.context('A');
  assert.deepEqual(h.listeners.map((l) => l.sessionId), ['A', 'B']);
  assert.equal(h.listeners[0].workspace, '/workspace');
  assert.equal(typeof h.listeners[0].globalRoot, 'string');
  assert.equal(typeof h.listeners[0].onWake, 'function');
});

test('a wake delivers only into its own session, tagged, via synthetic with steer', async () => {
  const h = await buildWakeSetup();
  await h.context('A');
  await h.context('B');
  await h.withStderr(() => h.listenerFor('B')[0].onWake());
  assert.deepEqual(h.synthCalls, [{ sessionID: 'B', text: WAKE_TEXT, metadata: { loam: 'wake' }, delivery: 'steer' }]);
  const wakeRenders = h.calls.filter((c) => c.event === 'Wake');
  assert.deepEqual(wakeRenders.map((c) => c.sessionId), ['B'], 'the Wake drain carries the session id');
  assert.equal(h.promptCalls.length, 0);
});

test('an empty or UNAVAILABLE wake drain delivers nothing', async () => {
  for (const render of [() => '', () => `<LOAM_IMPORTANT>\nYou have loam.\n${BANNER_SENTINEL}. Run: npx @scchearn/loam install\n</LOAM_IMPORTANT>`]) {
    const h = await buildWakeSetup({ render });
    await h.context('A');
    await h.withStderr(() => h.listenerFor('A')[0].onWake());
    assert.equal(h.synthCalls.length, 0);
  }
});

test('a wake falls back to session.prompt, same tag, when synthetic is missing', async () => {
  const h = await buildWakeSetup({ synthetic: null, prompt: null });
  await h.context('A');
  await h.withStderr(() => h.listenerFor('A')[0].onWake());
  assert.deepEqual(h.promptCalls, [{ sessionID: 'A', text: WAKE_TEXT, metadata: { loam: 'wake' }, delivery: 'steer' }]);
});

test('a wake with no delivery API logs and does not throw', async () => {
  const h = await buildWakeSetup({ synthetic: null });
  await h.context('A');
  await assert.doesNotReject(h.withStderr(() => h.listenerFor('A')[0].onWake()));
  assert.ok(h.lines.some((l) => l.includes('wake inject') && l.includes('no-session-api')));
});

test('a rejecting delivery logs a wake inject warning and does not throw', async () => {
  const h = await buildWakeSetup({ synthetic: () => { throw new Error('boom'); } });
  await h.context('A');
  await assert.doesNotReject(h.withStderr(() => h.listenerFor('A')[0].onWake()));
  assert.ok(h.lines.some((l) => l.startsWith('[loam] WARN: wake inject') && l.includes('"outcome":"threw"')));
});

test('a delivery resolving { error } logs a wake inject warning', async () => {
  const h = await buildWakeSetup({ synthetic: () => ({ error: { message: 'nope' } }) });
  await h.context('A');
  await h.withStderr(() => h.listenerFor('A')[0].onWake());
  assert.ok(h.lines.some((l) => l.startsWith('[loam] WARN: wake inject') && l.includes('resolved-error')));
});

test('overlapping wakes for one session collapse into one delivery, and the guard releases', async () => {
  let release;
  const gate = new Promise((resolve) => { release = resolve; });
  const h = await buildWakeSetup({ synthetic: () => gate });
  await h.context('B');
  const wake = h.listenerFor('B')[0].onWake;
  const first = h.withStderr(() => wake());
  await settle();
  await h.withStderr(() => wake());
  release({ type: 'synthetic' });
  await first;
  assert.equal(h.synthCalls.length, 1);
  await h.withStderr(() => wake());
  assert.equal(h.synthCalls.length, 2, 'a later wake delivers again');
});

test('a session.deleted event closes that session listener and drops its cache only', async () => {
  const h = await buildWakeSetup();
  await h.context('A');
  await h.context('B');
  const baselines = () => h.calls.filter((c) => c.event === 'SessionStart').length;
  await h.withStderr(() => h.emit({ type: 'session.deleted', data: { sessionID: 'A' } }));
  assert.equal(h.listenerFor('A')[0].closed, 1);
  assert.equal(h.listenerFor('B')[0].closed, 0);
  await h.context('B');
  assert.equal(baselines(), 2, 'B stays cached');
  await h.context('A');
  assert.equal(baselines(), 3, 'A was dropped and re-renders');
  assert.equal(h.listenerFor('A').length, 2, 'A re-opens a fresh listener');
});

test('a session.archived event closes the listener too', async () => {
  const h = await buildWakeSetup();
  await h.context('A');
  await h.withStderr(() => h.emit({ type: 'session.archived', data: { sessionID: 'A' } }));
  assert.equal(h.listenerFor('A')[0].closed, 1);
});

test('end events for unknown or malformed ids do nothing', async () => {
  const h = await buildWakeSetup();
  await h.context('A');
  await h.withStderr(async () => {
    await h.emit({ type: 'session.deleted', data: { sessionID: 'nope' } });
    await h.emit({ type: 'session.deleted', data: {} });
    await h.emit({ type: 'session.deleted' });
    await h.emit(undefined);
  });
  assert.equal(h.listenerFor('A')[0].closed, 0);
});

test('a session deleted while its listener is still opening has the listener closed once it resolves', async () => {
  let resolveServer;
  const opened = { closed: 0 };
  const h = await buildWakeSetup({
    wakeServer: () => new Promise((resolve) => { resolveServer = () => resolve({ close: async () => { opened.closed += 1; } }); }),
  });
  await h.context('A');
  await h.withStderr(() => h.emit({ type: 'session.deleted', data: { sessionID: 'A' } }));
  assert.equal(opened.closed, 0, 'nothing to close yet');
  resolveServer();
  await settle();
  assert.equal(opened.closed, 1);
});

test('session-cap eviction closes the evicted session listener; the session re-opens it on its next context fire', async () => {
  const h = await buildWakeSetup();
  for (let i = 0; i < 256; i += 1) await h.context(`s${i}`);
  assert.equal(h.listeners.length, 256);
  assert.ok(h.listeners.every((l) => l.closed === 0));
  await h.context('s256');
  assert.equal(h.listenerFor('s0')[0].closed, 1, 'the oldest session listener closed');
  assert.equal(h.listenerFor('s256')[0].closed, 0);
  await h.context('s0');
  assert.equal(h.listenerFor('s0').length, 2, 'an evicted session re-opens its listener');
});

test('a failing wakeServer logs an error, leaves the baseline working, and retries on the next fire', async () => {
  let attempts = 0;
  const h = await buildWakeSetup({ wakeServer: async () => { attempts += 1; throw new Error('listen failed'); } });
  const event = sysEvent('A');
  await h.withStderr(async () => { await h.hooks.get('context')(event); await settle(); });
  assert.deepEqual(event.system, [{ type: 'text', text: '<LOAM>baseline</LOAM>' }]);
  assert.ok(h.lines.some((l) => l.startsWith('[loam] ERROR: wake listener failed')));
  await h.context('A');
  assert.equal(attempts, 2);
});

test('a throwing session.get is treated as a root session and opens a listener', async () => {
  const h = await buildWakeSetup({ get: () => { throw new Error('no get'); } });
  await h.context('A');
  assert.equal(h.listeners.length, 1);
});

test('a child session (parentID set) gets its baseline but opens no listener, and is looked up once', async () => {
  const h = await buildWakeSetup({ get: ({ sessionID }) => (sessionID === 'child' ? { parentID: 'root' } : {}) });
  const childEvent = sysEvent('child');
  await h.withStderr(async () => { await h.hooks.get('context')(childEvent); await settle(); });
  await h.context('child');
  await h.context('root');
  assert.deepEqual(childEvent.system, [{ type: 'text', text: '<LOAM>baseline</LOAM>' }]);
  assert.deepEqual(h.listeners.map((l) => l.sessionId), ['root']);
  assert.equal(h.getCalls.filter((c) => c.sessionID === 'child').length, 1);
});

test('child sessions never evict a root session listener', async () => {
  const h = await buildWakeSetup({ get: ({ sessionID }) => (sessionID.startsWith('c') ? { parentID: 'root' } : {}) });
  await h.context('root');
  for (let i = 0; i < 100; i += 1) await h.context(`c${i}`);
  assert.equal(h.listenerFor('root')[0].closed, 0);
});

test('a prompt re-registers the session wake listener', async () => {
  const h = await buildWakeSetup();
  await h.context('A');
  await h.fire('prompt', promptEvent({ sessionID: 'A', messageID: 'm1' }));
  assert.equal(h.listenerFor('A')[0].reregistered, 1);
});

test('the subscription asks for delete, archive and the execution-idle types with an abort signal', async () => {
  const h = await buildWakeSetup();
  assert.equal(h.subscribeCalls.length, 1);
  const [{ types, signal }] = h.subscribeCalls;
  for (const type of ['session.deleted', 'session.archived', 'session.idle', 'session.execution.succeeded', 'session.execution.failed', 'session.execution.interrupted']) {
    assert.ok(types.includes(type), type);
  }
  assert.equal(signal.aborted, false);
});

test('cleanup aborts the subscription, closes every listener, and clears state', async () => {
  const h = await buildWakeSetup();
  await h.context('A');
  await h.context('B');
  await h.cleanup();
  assert.equal(h.subscribeCalls[0].signal.aborted, true);
  assert.deepEqual(h.listeners.map((l) => l.closed), [1, 1]);
  const before = h.calls.length;
  await h.context('A');
  assert.equal(h.calls.length, before, 'state cleared and nothing re-rendered after cleanup');
});

test('after cleanup a context fire opens no listener and registers nothing', async () => {
  const h = await buildWakeSetup();
  await h.context('A');
  await h.cleanup();
  const opened = h.listeners.length;
  await h.context('B');
  await h.fire('prompt', promptEvent({ sessionID: 'B', messageID: 'm9' }));
  assert.equal(h.listeners.length, opened, 'no listener opened after cleanup');
  assert.equal(h.listenerFor('B').length, 0);
});

test('a hung listener close does not stall later events, and is bounded with a breadcrumb', async () => {
  const { record, ingestion } = idleIngestion();
  const h = await buildWakeSetup({
    ingestion,
    closeTimeoutMs: 40,
    wakeServer: async (args) => (args.sessionId === 'A' ? { close: () => new Promise(() => {}) } : { close: async () => {} }),
  });
  await h.context('A');
  await h.context('B');
  await h.withStderr(async () => {
    await h.emit({ type: 'session.deleted', data: { sessionID: 'A' } });
    await h.emit({ type: 'session.execution.succeeded', data: { sessionID: 'B' } });
  });
  assert.equal(record.gate.length, 1, 'the idle event was handled while A teardown is hung');
  await h.withStderr(() => new Promise((resolve) => setTimeout(resolve, 120)));
  assert.ok(h.lines.some((l) => l.includes('wake close timed out')));
});

test('cleanup is bounded when a listener close or its open hangs', async () => {
  const h = await buildWakeSetup({
    closeTimeoutMs: 40,
    wakeServer: async (args) => (args.sessionId === 'A' ? { close: () => new Promise(() => {}) } : new Promise(() => {})),
  });
  await h.context('A');
  await h.context('B');
  const started = Date.now();
  await h.withStderr(() => h.cleanup());
  assert.ok(Date.now() - started < 2000);
});

test('a hung session.get does not stall cleanup', async () => {
  const h = await buildWakeSetup({ closeTimeoutMs: 40, get: () => new Promise(() => {}) });
  await h.context('A');
  const started = Date.now();
  await h.withStderr(() => h.cleanup());
  assert.ok(Date.now() - started < 2000);
});

test('a listener that opens after a timed-out close is closed, not leaked', async () => {
  let resolveServer;
  const opened = { closed: 0 };
  const h = await buildWakeSetup({
    closeTimeoutMs: 20,
    wakeServer: () => new Promise((resolve) => { resolveServer = () => resolve({ close: async () => { opened.closed += 1; } }); }),
  });
  await h.context('A');
  await h.withStderr(() => h.cleanup());
  resolveServer();
  await settle();
  assert.equal(opened.closed, 1);
});

test('cleanup also closes a listener that is still opening', async () => {
  let resolveServer;
  const opened = { closed: 0 };
  const h = await buildWakeSetup({
    wakeServer: () => new Promise((resolve) => { resolveServer = () => resolve({ close: async () => { opened.closed += 1; } }); }),
  });
  await h.context('A');
  const done = h.cleanup();
  resolveServer();
  await done;
  assert.equal(opened.closed, 1);
});

test('a setup without event.subscribe still works', async () => {
  const h = await buildWakeSetup({ withEvents: false });
  await h.context('A');
  assert.equal(h.listeners.length, 1);
  await assert.doesNotReject(h.cleanup());
});

test('a failing event subscription is logged and does not break setup or hooks', async () => {
  const h = await buildWakeSetup({ subscribe: () => { throw new Error('no events'); } });
  assert.ok(h.lines.some((l) => l.startsWith('[loam] ERROR: v2 event subscription failed')));
  await h.context('A');
  assert.equal(h.listeners.length, 1);
});

// Idle: only the read-only gate runs; v2 never launches a worker or a harvest.
function idleIngestion({ action = 'spawn_worker', reason, gateError } = {}) {
  const record = { gate: [], begin: [], finish: [], harvest: 0, worker: 0 };
  return {
    record,
    ingestion: {
      gate: async (args) => {
        record.gate.push(args);
        if (gateError) throw gateError;
        return { action, ...(reason ? { reason } : {}), workspace: '/workspace' };
      },
      resolveGlobalRoot: () => '/global',
      beginHookRun: async (args) => { record.begin.push(args); return { id: 7 }; },
      finishHookRun: async (args) => { record.finish.push(args); return true; },
      harvestTick: async () => { record.harvest += 1; },
      runWorker: async () => { record.worker += 1; },
    },
  };
}

test('idle for a cached session with a spawn_worker gate launches nothing and records unsupported_on_v2', async () => {
  const { record, ingestion } = idleIngestion();
  const h = await buildWakeSetup({ ingestion });
  await h.context('A');
  await h.withStderr(() => h.emit({ id: 'evt1', type: 'session.execution.succeeded', data: { sessionID: 'A' } }));
  assert.equal(record.gate.length, 1);
  assert.equal(record.gate[0].harness, 'opencode');
  assert.equal(record.gate[0].payload.session_id, 'A');
  assert.equal(record.gate[0].payload.cwd, '/workspace');
  assert.equal(record.worker, 0);
  assert.equal(record.harvest, 0, 'harvestTick is never called on v2');
  assert.equal(h.lines.filter((l) => l.includes('unsupported_on_v2')).length, 1);
  assert.equal(record.begin[0].hook, 'session_idle');
  assert.equal(record.begin[0].sessionId, 'A');
  assert.deepEqual(record.finish.map(({ status, action, reason }) => ({ status, action, reason })), [
    { status: 'succeeded', action: 'skip', reason: 'unsupported_on_v2' },
  ]);
});

test('every idle signal type triggers the gate, including session.idle for forward compat', async () => {
  const { record, ingestion } = idleIngestion();
  const h = await buildWakeSetup({ ingestion });
  await h.context('A');
  await h.withStderr(async () => {
    for (const type of ['session.idle', 'session.execution.succeeded', 'session.execution.failed', 'session.execution.interrupted']) {
      await h.emit({ type, data: { sessionID: 'A' } });
    }
  });
  assert.equal(record.gate.length, 4);
});

test('a skip verdict from the gate is recorded as-is', async () => {
  const { record, ingestion } = idleIngestion({ action: 'skip', reason: 'debounced' });
  const h = await buildWakeSetup({ ingestion });
  await h.context('A');
  await h.withStderr(() => h.emit({ type: 'session.execution.succeeded', data: { sessionID: 'A' } }));
  assert.equal(h.lines.filter((l) => l.includes('unsupported_on_v2')).length, 0);
  assert.deepEqual(record.finish.map(({ status, action, reason }) => ({ status, action, reason })), [
    { status: 'succeeded', action: 'skip', reason: 'debounced' },
  ]);
});

test('idle for an unknown session never calls the gate', async () => {
  const { record, ingestion } = idleIngestion();
  const h = await buildWakeSetup({ ingestion });
  await h.context('A');
  await h.withStderr(() => h.emit({ type: 'session.execution.succeeded', data: { sessionID: 'ghost' } }));
  assert.equal(record.gate.length, 0);
  assert.equal(record.begin.length, 0);
});

test('a throwing gate records a failed hook run and never escapes the event loop', async () => {
  const { record, ingestion } = idleIngestion({ gateError: new Error('gate down') });
  const h = await buildWakeSetup({ ingestion });
  await h.context('A');
  await h.withStderr(() => h.emit({ type: 'session.execution.failed', data: { sessionID: 'A' } }));
  assert.equal(record.finish[0].status, 'failed');
  assert.match(record.finish[0].detail, /gate down/);
  // The loop survives: a later event is still handled.
  await h.withStderr(() => h.emit({ type: 'session.execution.failed', data: { sessionID: 'A' } }));
  assert.equal(record.gate.length, 2);
});
