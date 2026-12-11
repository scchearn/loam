import { readFile, stat } from 'node:fs/promises';
import { randomUUID } from 'node:crypto';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

import { readInstallMetadata, readSkillContent } from '../integration/metadata.mjs';
import { resolveExclusions } from '../integration/ingest.mjs';
import { checkReadiness, probeState } from '../integration/runtime.mjs';
import { resolveRuntimePath } from '../integration/ledger.mjs';
import { verifyGlobalSkills, skillsAgentsFor } from './skills.mjs';
import { isOwnedCommand, nativeHookCommand, renderOpenCodePlugin } from './harnesses.mjs';
import { federationDefinitionExists, verifyFederationService } from './federation.mjs';
import { verifyShim } from './shim.mjs';

async function fileExists(path) {
  try {
    return (await stat(path)).isFile();
  } catch {
    return false;
  }
}

async function localSkills(skillsRoot) {
  try {
    // Presence-only: a readable `loam-using/SKILL.md` proves the global skills
    // are installed; the skills tree no longer carries a runtime version.
    await readSkillContent({ skillsRoot });
    return { ready: true };
  } catch (error) {
    return { ready: false, category: 'skills_missing', detail: error instanceof Error ? error.message : String(error) };
  }
}

async function verifyIngestExclusions(skillsRoot) {
  try { return { ready: true, path: await resolveExclusions(skillsRoot) }; }
  catch (error) { return { ready: false, category: error.reason || 'exclusions_unavailable' }; }
}

// OpenCode 2.x loads the same file through `default.setup(ctx)`. Build the
// setup with stubbed spawn and listener seams (never the real `default.setup`:
// no runtime spawn, no network listener), run it against a minimal fake v2 ctx,
// fire one `context` event and expect exactly one text system entry. A v1-only
// asset has no `createOpenCodeV2Setup` and fails here, as does a setup that
// registers no `context` hook.
async function verifyOpenCodeV2Envelope(module, workspace, context) {
  const build = module.LoamPlugin?.createOpenCodeV2Setup;
  if (typeof build !== 'function') return false;
  // The record OpenCode 2.x decodes: id + setup. `server` stays the v1 factory.
  const record = module.default;
  if (record?.id !== 'loam' || typeof record.setup !== 'function' || record.server !== module.LoamPlugin) return false;

  const hooks = new Map();
  const abort = new AbortController();
  const ctx = {
    // Silent logger: without `app.log` the adapter breadcrumbs fall back to stderr.
    app: { version: 'verify', log: async () => {} },
    location: { directory: workspace },
    session: {
      hook: async (name, callback) => { hooks.set(name, callback); },
      // Present so wake/drain wiring layered on the core never silently
      // changes what this check exercises; they must never be reached here.
      prompt: async () => ({}),
      synthetic: async () => ({}),
      get: async () => ({}),
    },
    event: {
      // An async iterable that ends when the plugin aborts it, so a
      // subscription loop cannot keep the verifying process alive.
      subscribe: ({ signal } = {}) => ({
        async *[Symbol.asyncIterator]() {
          const done = new Promise((resolve) => {
            const stop = signal ?? abort.signal;
            if (stop.aborted) resolve();
            else stop.addEventListener('abort', resolve, { once: true });
          });
          await done;
        },
      }),
    },
  };

  const previous = process.env.LOAM_INGEST_BACKGROUND;
  process.env.LOAM_INGEST_BACKGROUND = '0';
  let cleanup;
  try {
    cleanup = await build({
      // Only the baseline carries context; the per-turn drain renders empty.
      getContext: async ({ event } = {}) => (event === 'UserPromptSubmit' ? '' : context),
      wakeServer: async () => ({ wakeRef: 'notify-tcp://127.0.0.1:0', registered: false, close: async () => {} }),
    })(ctx);
    const hook = hooks.get('context');
    if (typeof hook !== 'function') return false;
    const event = { sessionID: 'verify-v2', system: [] };
    await hook(event);
    const baselineOk = event.system.length === 1
      && event.system[0]?.type === 'text'
      && event.system[0]?.text === context;
    if (!baselineOk) return false;
    // The prompt hook must leave the user's text intact when nothing is drained.
    const prompt = hooks.get('prompt');
    if (typeof prompt === 'function') {
      const turn = { sessionID: 'verify-v2', messageID: 'verify-message', prompt: { text: 'hello' } };
      await prompt(turn);
      if (turn.prompt.text !== 'hello') return false;
    }
    return true;
  } finally {
    abort.abort();
    if (typeof cleanup === 'function') await cleanup();
    if (previous === undefined) delete process.env.LOAM_INGEST_BACKGROUND;
    else process.env.LOAM_INGEST_BACKGROUND = previous;
  }
}

async function verifyAdapterEnvelope(id, assetPath, workspace, integrationPath, globalRoot) {
  const hadIntegrationPath = Object.hasOwn(process.env, 'LOAM_INTEGRATION_PATH');
  const previousIntegrationPath = process.env.LOAM_INTEGRATION_PATH;
  if (integrationPath) process.env.LOAM_INTEGRATION_PATH = integrationPath;
  let module;
  try {
    module = await import(`${pathToFileURL(assetPath).href}?verify=${randomUUID()}`);
  } finally {
    if (hadIntegrationPath) process.env.LOAM_INTEGRATION_PATH = previousIntegrationPath;
    else delete process.env.LOAM_INTEGRATION_PATH;
  }
  const context = '<LOAM_IMPORTANT>\nverification context\n</LOAM_IMPORTANT>';
  if (id === 'opencode') {
    // The plugin file exports only LoamPlugin (OpenCode's loader calls every
    // top-level export as a plugin factory); the adapter factory rides on it.
    const adapter = await module.LoamPlugin.createOpenCodeAdapter({
      // Silent logger: without a client the adapter breadcrumbs go to stderr.
      client: { app: { log: async () => {} } },
      getContext: async () => context,
      // The envelope check fires the system-transform, which starts the notify
      // listener on its first fire; a real listener would keep the process
      // alive, so verification uses a stub.
      wakeServer: async () => ({ wakeRef: 'notify-tcp://127.0.0.1:0', registered: false, close: async () => {} }),
    })({ directory: workspace });
    const output = { system: [] };
    await adapter['experimental.chat.system.transform']({ sessionID: 'verify' }, output);
    const previous = process.env.LOAM_INGEST_BACKGROUND;
    const previousGlobal = process.env.LOAM_INGEST_GLOBAL_ROOT;
    process.env.LOAM_INGEST_BACKGROUND = '0';
    if (globalRoot) process.env.LOAM_INGEST_GLOBAL_ROOT = globalRoot;
    try {
      await adapter.event({ event: { type: 'session.updated', sessionID: 'verify' } });
      await adapter.event({ event: { type: 'session.idle', sessionID: 'verify' } });
    } finally {
      if (previous === undefined) delete process.env.LOAM_INGEST_BACKGROUND;
      else process.env.LOAM_INGEST_BACKGROUND = previous;
      if (globalRoot) {
        if (previousGlobal === undefined) delete process.env.LOAM_INGEST_GLOBAL_ROOT;
        else process.env.LOAM_INGEST_GLOBAL_ROOT = previousGlobal;
      }
    }
    const v1Ready = output.system.filter((entry) => entry === context).length === 1
      && typeof adapter.event === 'function';
    return v1Ready && (await verifyOpenCodeV2Envelope(module, workspace, context));
  }
  const result = await module.handleCursorHook({ cwd: workspace }, { getContext: async () => context });
  return result?.additional_context === context;
}

// Cursor's own hooks.json registers the runtime directly, as the one shell
// string Cursor's schema takes (#135; `args` is not part of that schema and was
// dropped on the floor). One registration is correct only when it runs the
// staged private runtime as a `hook <id>` read; anything else — a Node shim, a
// stale asset path, a runtime from a previous install, or an entry still in the
// ignored args-array form — is a mismatch.
function nativeHookCommands(entries, runtimePath, harnessId, event) {
  const expected = nativeHookCommand(runtimePath, harnessId, event);
  return entries
    .flatMap((entry) => (Array.isArray(entry?.hooks) ? entry.hooks : [entry]))
    .filter((entry) => entry?.type === 'command' && entry.command === expected);
}

// #137: claude/codex load their hooks from the marketplace SOURCE hooks.json,
// which carries self-resolving node shims (landed with #114), not a setup-staged
// runtime path. Verify asserts what the harness actually loads: one shim per
// native read surface. The three-surfaces contract is SessionStart (baseline)
// and UserPromptSubmit (per-turn drain); the Stop long-poll wake is a Stop entry
// verified through its own shim, not here.
const NATIVE_SHIMS = {
  SessionStart: 'session-start.mjs',
  UserPromptSubmit: 'user-prompt-submit.mjs',
};

function pluginShimCommands(entries, shimFile) {
  return entries
    .flatMap((entry) => (Array.isArray(entry?.hooks) ? entry.hooks : [entry]))
    .filter((entry) => entry?.type === 'command'
      && typeof entry.command === 'string'
      && entry.command.startsWith('node ')
      && entry.command.includes(`hooks/${shimFile}`));
}

async function verifyHarness(id, harness, { packageRoot, globalRoot, install, workspace, home, platform }) {
  if (harness.state === 'absent') return { ...harness, ready: true };
  if (id === 'codex') {
    const profilePath = join(harness.root, 'agents', 'loam_ingestor.toml');
    try {
      const [actual, expected] = await Promise.all([
        readFile(profilePath, 'utf8'),
        readFile(join(packageRoot, 'adapters', 'loam_ingestor.toml'), 'utf8'),
      ]);
      if (actual !== expected) return { ...harness, ready: false, category: 'agent_profile_mismatch' };
    } catch (error) {
      return {
        ...harness,
        ready: false,
        category: error?.code === 'ENOENT' ? 'agent_profile_missing' : 'agent_profile_invalid',
        detail: error instanceof Error ? error.message : String(error),
      };
    }
    if (harness.state === 'skipped') return { ...harness, ready: true, owner: 'setup' };
  } else if (harness.state === 'skipped') return { ...harness, ready: true };
  if (!install) return { ...harness, ready: false, category: 'install_metadata_missing' };
  // The injected hook command runs the config-dir store binary; compare against
  // the ledger's store_path (schema-1 install.json runtime_path as migration
  // fallback), never a dropped schema-2 field.
  // An invalid ledger makes this strict resolver throw; report the harness as
  // not ready (so install/update proceeds to replace the ledger) rather than
  // letting it escape verification.
  let runtimePath;
  try {
    runtimePath = (await resolveRuntimePath({ globalRoot, home, platform })) ?? install.runtime_path;
  } catch (error) {
    return {
      ...harness,
      ready: false,
      category: 'runtime_ledger_invalid',
      detail: error instanceof Error ? error.message : String(error),
    };
  }
  try {
    if (id === 'claude' || id === 'codex') {
      if (!harness.marketplaceReady || !harness.marketplaceRoot) return { ...harness, ready: false, category: 'plugin_incomplete' };
      const configPath = id === 'claude' ? join(harness.root, 'settings.json') : join(harness.root, 'hooks.json');
      let config = {};
      try { config = JSON.parse(await readFile(configPath, 'utf8')); }
      catch (error) { if (error?.code !== 'ENOENT') throw error; }
      const session = Array.isArray(config.hooks?.SessionStart) ? config.hooks.SessionStart : [];
      const stop = Array.isArray(config.hooks?.Stop) ? config.hooks.Stop : [];
      if (session.some((entry) => isOwnedCommand(entry, globalRoot, `${id}-session-start.mjs`))
        || stop.some((entry) => isOwnedCommand(entry, globalRoot, `${id}-stop.mjs`))) {
        return { ...harness, ready: false, category: 'registration_duplicate' };
      }
      const plugin = JSON.parse(await readFile(join(harness.marketplaceRoot, 'hooks', 'hooks.json'), 'utf8'));
      const counts = Object.entries(NATIVE_SHIMS).map(([event, shimFile]) =>
        pluginShimCommands(Array.isArray(plugin.hooks?.[event]) ? plugin.hooks[event] : [], shimFile).length);
      if (counts.some((n) => n !== 1)) {
        return { ...harness, ready: false, category: counts.some((n) => n > 1) ? 'registration_duplicate' : 'registration_missing' };
      }
      return { ...harness, ready: true, owner: 'marketplace' };
    }
    if (id === 'opencode') {
      const stablePath = join(harness.root, 'plugins', 'loam.js');
      const [actual, source] = await Promise.all([
        readFile(stablePath, 'utf8'),
        readFile(join(packageRoot, 'adapters', 'opencode.mjs'), 'utf8'),
      ]);
      if (actual !== renderOpenCodePlugin(source, runtimePath)) {
        return { ...harness, ready: false, category: 'registration_mismatch' };
      }
      const assetPath = join(install.adapter_root, 'opencode.mjs');
      if (!(await fileExists(assetPath)) || !(await verifyAdapterEnvelope(id, assetPath, workspace, install.integration_path, globalRoot))) {
        return { ...harness, ready: false, category: 'adapter_envelope_invalid' };
      }
      return { ...harness, ready: true, owner: 'setup' };
    }
    const config = JSON.parse(await readFile(join(harness.root, 'hooks.json'), 'utf8'));
    const owned = nativeHookCommands(
      Array.isArray(config.hooks?.sessionStart) ? config.hooks.sessionStart : [],
      runtimePath,
      id,
      'sessionStart',
    );
    if (owned.length !== 1) {
      return { ...harness, ready: false, category: owned.length ? 'registration_duplicate' : 'registration_missing' };
    }
    return { ...harness, ready: true, owner: 'setup' };
  } catch (error) {
    return { ...harness, ready: false, category: 'adapter_envelope_invalid', detail: error instanceof Error ? error.message : String(error) };
  }
}

async function verifyHarvesterAgent(packageRoot, install, installPluginVersion) {
  const packageAgent = join(packageRoot, 'plugins', 'loam-adapter', 'agents', 'harvester.md');
  try {
    if (!(await fileExists(packageAgent))) return { ready: false, category: 'harvester_agent_missing' };
    if (!install) return { ready: true, source: 'package' };
    const version = installPluginVersion || install.plugin_version;
    const cacheAgent = join(install.adapter_root, '..', '..', 'plugins', 'loam-adapter', 'agents', 'harvester.md');
    try {
      const [expected, actual] = await Promise.all([
        readFile(packageAgent, 'utf8'),
        readFile(cacheAgent, 'utf8'),
      ]);
      return { ready: actual === expected, source: 'installed', category: actual === expected ? null : 'harvester_agent_mismatch' };
    } catch {
      return { ready: true, source: 'package' };
    }
  } catch {
    return { ready: false, category: 'harvester_agent_missing' };
  }
}

export async function verifyInstallation({
  discovery,
  packageRoot,
  runner,
  legacy,
  install: suppliedInstall,
  runtimeRunner,
  runtimeTimeoutMs,
  federationRunner,
} = {}) {
  let install = suppliedInstall;
  if (!install) {
    try {
      install = await readInstallMetadata(discovery.globalRoot);
    } catch {
      install = null;
    }
  }

  const skills = install
    ? await localSkills(discovery.skillsRoot)
    : await verifyGlobalSkills({ packageRoot, skillsRoot: discovery.skillsRoot, runner, agents: skillsAgentsFor(discovery.harnesses) });
  let runtime = install
    ? await checkReadiness({
        globalRoot: discovery.globalRoot,
        skillsRoot: discovery.skillsRoot,
        target: discovery.target,
        platform: discovery.platform,
        arch: discovery.arch,
        home: discovery.home,
        env: discovery.env || process.env,
        install,
      })
    : { ready: false, category: 'install_metadata_missing' };
  if (runtime.ready) {
    runtime = await probeState({
      readiness: runtime,
      workspace: discovery.workspace,
      runner: runtimeRunner,
      timeoutMs: runtimeTimeoutMs,
    });
  }
  const shim = install
    ? await verifyShim({
        home: discovery.home,
        globalRoot: discovery.globalRoot,
        platform: discovery.platform,
        env: discovery.env || process.env,
        integrationPath: install.integration_path,
        expectedRuntimePath: runtime.runtimePath,
      })
    : { ready: false, category: 'install_metadata_missing' };
  const harnesses = {};
  for (const [id, harness] of Object.entries(discovery.harnesses)) {
    harnesses[id] = await verifyHarness(id, harness, {
      packageRoot,
      globalRoot: discovery.globalRoot,
      install,
      workspace: discovery.workspace,
      home: discovery.home,
      platform: discovery.platform,
    });
  }
  const migration = legacy || discovery.legacy;
  const harnessReady = Object.values(harnesses).every((harness) => harness.ready);
  const pluginVersionReady = install?.plugin_version === discovery.packageVersion;
  const ingestExclusions = await verifyIngestExclusions(discovery.skillsRoot);
  const harvestAgent = await verifyHarvesterAgent(packageRoot, install, discovery.packageVersion);
  // Opt-in native connector lifecycle check: only runs when a runner is supplied
  // (default callers stay unchanged). Read-only status through the runtime proves
  // the definition is present/inspectable and references the trusted runtime
  // without starting the connector or contacting a broker.
  let federation = { ready: true, checked: false };
  // #125: if federation was enabled here (a service definition existed at
  // discovery time), that definition MUST still be present after setup. The
  // enrollment-state wipe deleted the plist and verify passed anyway because it
  // asserted zero federation state — this makes a vanished definition a hard
  // verification failure. File-only; win32's Task Scheduler definition is out of
  // scope (#100), and a never-enabled machine (federationEnabled false) is
  // unaffected.
  if (discovery.federationEnabled && discovery.platform !== 'win32') {
    const definition = await federationDefinitionExists({ globalRoot: discovery.globalRoot, platform: discovery.platform });
    if (!definition.exists) {
      federation = {
        ready: false,
        checked: true,
        category: 'federation_definition_missing',
        detail: 'federation was enabled but its service definition is missing after setup',
      };
    }
  }
  const federationRuntimePath = federation.ready && federationRunner !== undefined
    ? (await resolveRuntimePath({ globalRoot: discovery.globalRoot, home: discovery.home, platform: discovery.platform })) ?? install?.runtime_path
    : undefined;
  if (federation.ready && federationRunner !== undefined && federationRuntimePath) {
    federation = {
      ...(await verifyFederationService({
        runtimePath: federationRuntimePath,
        globalRoot: discovery.globalRoot,
        runner: federationRunner,
      })),
      checked: true,
    };
  }
  return {
    ready: Boolean(pluginVersionReady && skills.ready && runtime.ready && shim.ready && harnessReady && migration.ready && ingestExclusions.ready && federation.ready),
    install,
    skills,
    runtime,
    shim,
    harnesses,
    ingestExclusions,
    harvestAgent,
    migration,
    federation,
    native: { ready: runtime.ready, federation: federation.ready },
  };
}
