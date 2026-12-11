import { mkdir, open, readdir, readFile, rename, rm, rmdir, unlink, writeFile } from 'node:fs/promises';
import { dirname, join } from 'node:path';
import { randomUUID } from 'node:crypto';

import { cleanupStaging, createStagingDirectory, writeAtomicFile, publishJson } from './atomic.mjs';
import { resolveRuntimeTarget } from './constants.mjs';
import {
  confirmSetup,
  finish,
  harnessLabel,
  optionalIntegrationSummary,
  renderDiscovery,
  selectHarnesses,
  selectIntegrations,
  stepDetail,
  stepDone,
  stepSkip,
  stepStart,
  summaryNote,
} from './wizard.mjs';
import { ensureGlobalSkills, verifyGlobalSkills, skillsAgentsFor } from './skills.mjs';
import { installRuntime } from './runtime.mjs';
import { ingestUpgradeNotice } from './ingest-config.mjs';
import { ledgerPath, readLedgerLenient, samePath } from '../integration/ledger.mjs';
import { detectHarnesses, installHarnesses } from './harnesses.mjs';
import { installMarketplacePlugins } from './marketplace.mjs';
import { migrateEnrollment, migrateLegacyProject, migrateRuntimeLedger } from './migration.mjs';
import { openCodeConfigWarning, removeHarnesses } from './uninstall.mjs';
import { verifyInstallation } from './verify.mjs';
import { stageFederationService, federationDefinitionExists } from './federation.mjs';
import { installShim } from './shim.mjs';
import { provisionSealTrust } from './seal.mjs';
import { configureIntegration } from './configure.mjs';
import { CATALOG } from './integrations/catalog.mjs';
import { readLedger as readIntegrationLedger } from './integrations/ledger.mjs';

// #97 fix 1 — a destructive rollback decision must name its reason. Turn the
// per-check breakdown the verifier already computes into one operator-readable
// line instead of discarding it behind "Final readiness verification failed".
function verifyFailureDetail(result, discovery) {
  const failed = [];
  if (result?.install?.plugin_version !== discovery.packageVersion) {
    failed.push(`plugin version (${result?.install?.plugin_version ?? 'none'} != ${discovery.packageVersion})`);
  }
  if (result?.skills && !result.skills.ready) failed.push(`skills (${result.skills.category || result.skills.detail || 'not ready'})`);
  if (result?.runtime && !result.runtime.ready) {
    // The runtime check now fails on the config-dir ledger/store: name the
    // category and, when present, the verb that converges it (install/update).
    failed.push(`runtime (${result.runtime.category || 'not ready'}${result.runtime.hint ? `, run ${result.runtime.hint}` : ''})`);
  }
  if (result?.shim && !result.shim.ready) {
    const detail = result.shim.detail ? `: ${result.shim.detail}` : '';
    failed.push(`launcher (${result.shim.category || 'not ready'}${detail})`);
  }
  for (const [id, harness] of Object.entries(result?.harnesses || {})) {
    if (!harness.ready) failed.push(`harness ${id} (${harness.category || 'not ready'})`);
  }
  if (result?.migration && !result.migration.ready) failed.push(`legacy migration (${result.migration.category || 'not ready'})`);
  if (result?.ingestExclusions && !result.ingestExclusions.ready) failed.push(`ingest exclusions (${result.ingestExclusions.category || 'not ready'})`);
  if (result?.federation && result.federation.checked && !result.federation.ready) failed.push(`federation (${result.federation.category || 'not ready'})`);
  return failed.length ? failed.join('; ') : (result?.category || 'unknown check');
}

// ponytail: trivial lockfile — no polling, no stale-PID detection.
// Two concurrent setups on the same HOME is a near-zero event; the second
// exits 1. Upgrade to bounded waits only if real contention is reported.
async function withSetupLock({ globalRoot }, callback) {
  const lockPath = join(globalRoot, 'setup.lock');
  await mkdir(globalRoot, { recursive: true, mode: 0o700 });
  let handle;
  try {
    handle = await open(lockPath, 'wx', 0o600);
  } catch (error) {
    if (error?.code === 'EEXIST') throw new Error(`setup is already running: ${lockPath}`);
    throw error;
  }
  try {
    return await callback();
  } finally {
    await handle.close().catch(() => {});
    await unlink(lockPath).catch(() => {});
  }
}

async function stageIntegration({ packageRoot, globalRoot, pluginVersion }) {
  const sourceRoot = join(packageRoot, 'integration');
  const staging = await createStagingDirectory(globalRoot, { prefix: 'integration' });
  let candidateRoot;
  try {
    const stagedRoot = join(staging, 'integration');
    await mkdir(stagedRoot, { recursive: true, mode: 0o700 });
    for (const entry of await readdir(sourceRoot, { withFileTypes: true })) {
      if (!entry.isFile() || !entry.name.endsWith('.mjs')) continue;
      await writeAtomicFile(join(stagedRoot, entry.name), await readFile(join(sourceRoot, entry.name), 'utf8'));
    }
    candidateRoot = join(globalRoot, 'integration', `${pluginVersion}-${randomUUID()}`);
    await mkdir(join(globalRoot, 'integration'), { recursive: true, mode: 0o700 });
    await rename(stagedRoot, candidateRoot);
    await cleanupStaging(staging);
  } catch (error) {
    await cleanupStaging(staging);
    throw error;
  }
  return { root: candidateRoot, path: join(candidateRoot, 'loam.mjs') };
}

async function enableSelectedIntegrations(ids, { discovery, install, parsed, options }) {
  const enabled = [];
  for (const id of ids) {
    const result = await configureIntegration(id, 'enable', { discovery, install, parsed, options });
    if (result.ok) enabled.push(id);
  }
  return { enabled, failed: enabled.length !== ids.length };
}

export async function executeSetup(parsed, discovery, options = {}) {
  const output = options.output || process.stdout;
  const errorOutput = options.errorOutput || process.stderr;
  const refresh = parsed.command === 'update';
  const yes = parsed.yes || refresh;
  const integrationCatalog = options.integrationCatalog ?? CATALOG;
  const tilde = (p) => (typeof p === 'string' && p.startsWith(discovery.home) ? `~${p.slice(discovery.home.length)}` : p);
  await renderDiscovery(discovery, output, { action: refresh ? 'Update' : 'Install', dryRun: parsed.dryRun });
  if (parsed.dryRun) {
    stepSkip(output, 'Would provision seal key through the runtime (dry-run: no call made)');
    finish(output, 'Dry run', 'no files, configuration, downloads, or mutating Skills CLI commands will run');
    return 0;
  }
  if (!(await confirmSetup({ yes, confirm: options.confirm, input: options.input, output }))) {
    finish(output, 'Setup cancelled');
    return 130;
  }
  let previouslyConfigured = [];
  // An install.json means this machine already has an install — so the `install`
  // verb must PRESERVE existing federation state (re-render the service against
  // the new runtime), not run as first-time. This is the reciprocal of update's
  // refuse-when-fresh guard (#125 Q1): update refuses a fresh machine; install
  // refreshes an existing one instead of skipping the preservation the `refresh`
  // flag gated.
  let existingInstall = false;
  let existingMetadata = null;
  try {
    const existing = JSON.parse(await readFile(join(discovery.globalRoot, 'install.json'), 'utf8'));
    existingInstall = true;
    existingMetadata = existing;
    if (Array.isArray(existing.configured_harnesses)) previouslyConfigured = existing.configured_harnesses;
  } catch {}
  // An earlier install is also evidenced by a runtime ledger alone.
  // `update` refuses fresh machines, so it always implies an earlier install
  // (a legacy machine may have no install.json or ledger yet at this point).
  let earlierInstall = refresh || existingInstall;
  if (!earlierInstall) {
    try {
      earlierInstall = Boolean((await readLedgerLenient({ home: discovery.home, platform: discovery.platform, env: discovery.env || process.env })).ledger);
    } catch {}
  }
  const preserveExisting = refresh || existingInstall;

  const selection = await selectHarnesses({
    yes,
    refresh,
    harnesses: discovery.harnesses,
    previouslyConfigured,
    select: options.marketplaceSelect,
    input: options.input,
    output,
  });
  if (selection === null) {
    finish(output, 'Setup cancelled');
    return 130;
  }
  const explicitIntegrations = parsed.command === 'install' && Array.isArray(parsed.integrations)
    ? [...new Set(parsed.integrations)]
    : [];
  const selectedIntegrations = explicitIntegrations.length
    ? explicitIntegrations
    : await selectIntegrations({
        yes,
        catalog: integrationCatalog,
        select: options.integrationSelect,
        input: options.input,
        output,
      });
  if (selectedIntegrations === null) {
    finish(output, 'Setup cancelled');
    return 130;
  }
  const previousIntegrationLedger = await readIntegrationLedger(discovery.globalRoot);
  const previouslyEnabledIntegrations = Object.keys(previousIntegrationLedger.integrations || {});
  const selectedSet = new Set(selection.selected);
  const toRemove = selection.toRemove;
  const selectedMarketplaceHarnesses = selection.selected.filter((id) => id === 'claude' || id === 'codex');

  const requestedHarnesses = Object.fromEntries(Object.entries(discovery.harnesses).map(([id, harness]) => {
    if (harness.state === 'absent') return [id, harness];
    if (id === 'claude' || id === 'codex') {
      return [id, !selectedSet.has(id) && !harness.marketplaceReady ? { ...harness, state: 'skipped' } : harness];
    }
    // opencode / cursor: adapters gated purely by selection.
    return [id, selectedSet.has(id) ? harness : { ...harness, state: 'absent' }];
  }));
  const requestedDiscovery = { ...discovery, harnesses: requestedHarnesses };

  return withSetupLock({ globalRoot: discovery.globalRoot, ...(options.lockOptions || {}) }, async () => {
    // Salvage-before-destroy (#125): copy legacy global-root state into the
    // durable config dir BEFORE the workspace legacy sweep below. That sweep is
    // now guarded from the global root (protectedRoots in migrateLegacyProject),
    // but copying first is an independent second layer — if the guard ever
    // regresses, the enrollment registry and runtime binary were already copied
    // to safety. Both are copy-not-move + idempotent, run up front under
    // setup.lock before staging/verify (preserves the #97-fix-2 property).
    //
    // Enrollment registry: legacy <global-root>/loam.sqlite3 -> config-dir, so an
    // enrolled machine's enrollment survives a global-root rebuild.
    await migrateEnrollment({
      globalRoot: discovery.globalRoot,
      home: discovery.home,
      platform: discovery.platform,
    });
    // Runtime ledger/store: seed the config-dir ledger from a legacy machine
    // (install.json or a binary under bin/) with no ledger yet. Idempotent — a
    // fresh or already-migrated machine is a no-op. Also makes the update-refusal
    // check see a legacy machine as upgradable, not fresh.
    await migrateRuntimeLedger({
      globalRoot: discovery.globalRoot,
      home: discovery.home,
      platform: discovery.platform,
      arch: discovery.arch,
      target: discovery.target,
    });

    // #97 fix 2 — migrate BEFORE staging and BEFORE any verify. Legacy migration
    // mutates workspace state (removes legacy project skills/markers); running it
    // mid-transaction let it fail the very verification of the transaction that
    // performed it, which then rolled back and wiped a working install. Doing it
    // up front, once, and feeding its post-migration result into every later
    // verify means migration can no longer fail its own transaction. It is
    // workspace cleanup, independent of and outside the staged global install.
    let migration = { ...discovery.legacy, ready: true };
    if (discovery.legacy.needed) {
      migration = await migrateLegacyProject({
        workspace: discovery.workspace,
        packageRoot: discovery.packageRoot,
        protectedRoots: discovery.protectedRoots,
        yes,
        prompt: options.migrationConfirm || options.confirm,
        runner: options.runner,
      });
      if (!migration.ready) {
        errorOutput.write(`Migration incomplete: ${migration.category || 'legacy project remains'}\n`);
        return 1;
      }
      stepDone(output, 'Legacy project Loam migrated');
    }
    const migratedLegacy = { ...migration, ready: true };

    const alreadyReady = await verifyInstallation({
      discovery: requestedDiscovery,
      packageRoot: discovery.packageRoot,
      runner: options.runner,
      runtimeRunner: options.smokeRunner,
      legacy: migratedLegacy,
    });
    if (alreadyReady.ready && !refresh && toRemove.length === 0) {
      const integrations = await enableSelectedIntegrations(selectedIntegrations, {
        discovery,
        install: alreadyReady.install,
        parsed,
        options,
      });
      const integrationSummary = !refresh
        ? optionalIntegrationSummary(integrationCatalog, integrations.enabled, previouslyEnabledIntegrations)
        : '';
      if (integrationSummary) summaryNote(output, 'Installed', integrationSummary);
      const ingestNotice = await ingestUpgradeNotice({ earlierInstall, env: discovery.env || process.env, home: discovery.home, platform: discovery.platform });
      if (ingestNotice) summaryNote(output, 'Background ingest', ingestNotice);
      finish(output, integrations.failed ? '🌱 Loam core is ready' : '🌱 Loam is ready', 'already ready; no replacement or network operation required');
      return integrations.failed ? 1 : 0;
    }

    stepStart(output, 'Checking environment');
    stepDone(output, preserveExisting ? 'Environment checked — refreshing existing install' : 'Environment checked');
    const metadataPath = join(discovery.globalRoot, 'install.json');
    let candidateIntegration;
    let harnessInstall;
    let federationRollback;
    let shimInstall;
    let activated = false;
    let skillCount;
    let runtime;
    let priorLedger = null;
    let ledgerStaged = false;
    try {
      stepStart(output, 'Installing global skills via the Skills CLI');
      const skills = await ensureGlobalSkills({
        packageRoot: discovery.packageRoot,
        skillsRoot: discovery.skillsRoot,
        cwd: discovery.workspace,
        refresh,
        runner: options.runner,
        agents: skillsAgentsFor(discovery.harnesses),
      });
      if (!skills.ready) {
        errorOutput.write(`Skills CLI: ${skills.detail || skills.category}\n`);
        return 1;
      }
      skillCount = skills.inventory?.skills?.length;
      stepDone(output, `Skills ${skills.changed ? 'installed' : 'already current'}${skillCount ? ` — ${skillCount} skills` : ''}  →  ${tilde(discovery.skillsRoot)}`);

      // The runtime version is resolved from the package constant / env pin —
      // never the skills tree. A `channel: pinned` ledger keeps its target on a
      // plain update without LOAM_RUNTIME_VERSION (locked-ref semantics), noted
      // volta-style; the env var moves the pin.
      const setupEnv = discovery.env || process.env;
      // An invalid prior ledger is replaced, not trusted: priorLedger stays null,
      // so its unvalidated store_path is never reused or deleted, and
      // installRuntime writes a fresh ledger.
      const prior = await readLedgerLenient({ home: discovery.home, platform: discovery.platform, env: setupEnv });
      priorLedger = prior.ledger;
      if (prior.invalid) stepDetail(output, `ignoring invalid runtime ledger (${prior.invalid}); reinstalling`);
      let resolved = resolveRuntimeTarget({ env: setupEnv });
      if (priorLedger?.channel === 'pinned' && !setupEnv.LOAM_RUNTIME_VERSION) {
        resolved = { target: priorLedger.target, channel: 'pinned' };
        stepDetail(output, `runtime pinned at ${resolved.target}; set LOAM_RUNTIME_VERSION to move or release the pin`);
      }
      stepStart(output, `Preparing native runtime v${resolved.target} (${discovery.target})`);
      runtime = await installRuntime({
        home: discovery.home,
        env: setupEnv,
        version: resolved.target,
        target: discovery.target,
        platform: discovery.platform,
        arch: discovery.arch,
        channel: resolved.channel,
        releaseBaseUrl: options.releaseBaseUrl,
        workspace: discovery.workspace,
        smokeRunner: options.smokeRunner,
        expectedSha256: priorLedger?.sha256,
      });
      if (runtime.pending) {
        // Relocated 78/75 wait-retry: the target is not published yet. Never a
        // wipe or downgrade — nothing was staged, so this run made no changes.
        errorOutput.write(`Runtime ${resolved.target} is not published yet; waiting to retry (no changes made).\n`);
        return 75;
      }
      // A new store/ledger was staged only when the target differs from the prior
      // ledger's store; a same-version reuse restages nothing to roll back.
      ledgerStaged = !priorLedger || !samePath(priorLedger.store_path, runtime.storePath);
      const shortSha = typeof runtime.sha256 === 'string' ? runtime.sha256.slice(0, 12) : '';
      if (runtime.reused) {
        stepDetail(output, `reused verified binary${shortSha ? ` (sha256 ${shortSha}…)` : ''}`);
      } else {
        stepDetail(output, 'downloaded from github.com/scchearn/loam releases');
        if (shortSha) stepDetail(output, `checksum sha256 ${shortSha}…  ✓`);
        stepDetail(output, 'smoke test: state --fast  ✓');
      }
      stepDone(output, `Runtime ready  →  ${tilde(runtime.path)}`);

      stepStart(output, `Staging shared integration (v${discovery.packageVersion})`);
      candidateIntegration = await stageIntegration({
        packageRoot: discovery.packageRoot,
        globalRoot: discovery.globalRoot,
        pluginVersion: discovery.packageVersion,
      });
      const integrationPath = candidateIntegration.path;
      stepDone(output, 'Shared integration staged');

      if (selectedMarketplaceHarnesses.length) stepStart(output, 'Installing marketplace plugins');
      const marketplace = await installMarketplacePlugins({
        selected: selectedMarketplaceHarnesses,
        harnesses: discovery.harnesses,
        refresh,
        cwd: discovery.workspace,
        runner: options.runner,
      });
      const refreshedHarnesses = await detectHarnesses({
        home: discovery.home,
        pluginVersion: discovery.packageVersion,
      });
      for (const id of selectedMarketplaceHarnesses) {
        if (marketplace[id]?.state === 'ready' && !refreshedHarnesses[id]?.marketplaceReady) {
          // Verification failed: fall back to the refreshed detection, whose
          // marketplaceReady/marketplaceRoot reflect what is actually on disk.
          marketplace[id] = { ...refreshedHarnesses[id], state: 'partial', category: 'verification_failed' };
        }
        const st = marketplace[id];
        if (st?.state === 'ready') {
          const verb = st.action === 'existing' ? 'already installed' : st.action === 'updated' ? 'updated' : 'installed';
          stepDone(output, `${harnessLabel(id)} — plugin loam@loam ${verb}`);
        } else if (st?.state === 'partial') {
          stepSkip(output, `${harnessLabel(id)} — plugin verification failed`);
        }
      }
      const effectiveHarnesses = Object.fromEntries(Object.entries(requestedHarnesses).map(([id, harness]) => [
        id,
        marketplace[id]?.state === 'partial' ? marketplace[id] : marketplace[id] ? refreshedHarnesses[id] : harness,
      ]));

      stepStart(output, 'Configuring harnesses');
      harnessInstall = await installHarnesses({
        home: discovery.home,
        globalRoot: discovery.globalRoot,
        pluginVersion: discovery.packageVersion,
        runtimePath: runtime.path,
        integrationPath,
        detected: effectiveHarnesses,
      });
      const harnesses = harnessInstall;
      const integrationFailed = Object.values(harnesses).some((harness) => harness.state === 'partial');
      for (const [id, state] of Object.entries(marketplace)) {
        if (state.state === 'partial' && harnesses[id]?.state !== 'partial') harnesses[id] = state;
      }
      const marketplaceFailed = Object.values(marketplace).some((harness) => harness.state === 'partial');
      if (integrationFailed) {
        errorOutput.write('Harness integration is incomplete.\n');
        return 1;
      }
      for (const id of ['claude', 'codex', 'opencode', 'cursor']) {
        const h = harnesses[id];
        if (h?.state === 'ready') {
          const detail = id === 'opencode' ? `adapter written to ${tilde(h.path)}`
            : id === 'cursor' ? 'session hook registered'
            : 'session hooks ready';
          stepDone(output, `${harnessLabel(id)} — ${detail}`);
          for (const warning of h.warnings || []) {
            if (warning.kind === 'opencode_config_skipped') {
              output.write(openCodeConfigWarning({ path: warning.detail, reason: warning.reason }));
            }
          }
        } else if (h?.state === 'skipped') {
          stepSkip(output, `${harnessLabel(id)} — skipped (plugin not selected)`);
        }
      }
      if (marketplaceFailed) errorOutput.write('Marketplace plugin installation is incomplete.\n');

      shimInstall = await installShim({
        home: discovery.home,
        globalRoot: discovery.globalRoot,
        platform: discovery.platform,
        env: discovery.env || process.env,
        pathRunner: options.pathRunner,
        update: refresh,
        existing: existingMetadata?.shim,
      });

      if (toRemove.length) {
        stepStart(output, 'Removing deselected harnesses');
        const removal = await removeHarnesses({
          ids: toRemove,
          home: discovery.home,
          globalRoot: discovery.globalRoot,
          runner: options.runner,
          cwd: discovery.workspace,
        });
        for (const id of toRemove) stepDone(output, `${harnessLabel(id)} — removed`);
        if (removal.opencode?.config?.action === 'skipped') output.write(openCodeConfigWarning(removal.opencode.config));
      }

      stepStart(output, 'Verifying installation');
      const globalSkills = await verifyGlobalSkills({
        packageRoot: discovery.packageRoot,
        skillsRoot: discovery.skillsRoot,
        cwd: discovery.workspace,
        runner: options.runner,
        agents: skillsAgentsFor(discovery.harnesses),
      });
      if (!globalSkills.ready) {
        errorOutput.write(`Skills verification: ${globalSkills.detail || globalSkills.category}\n`);
        return 1;
      }

      // Schema 2: the runtime_* fields are gone — the config-dir ledger is the
      // runtime authority. install.json carries only the plugin/adapter/skills
      // facts. The ledger write (inside installRuntime) already landed as the
      // first commit; this install.json write is the second.
      const install = {
        schema_version: 2,
        plugin_version: discovery.packageVersion,
        target: discovery.target,
        adapter_root: harnesses.versionRoot,
        integration_path: integrationPath,
        skills_scope: 'global',
        skills_source: 'scchearn/loam',
        shim: shimInstall.record,
        configured_harnesses: Object.entries(harnesses)
          .filter(([, harness]) => harness.state === 'ready')
          .map(([id]) => id),
      };
      const verificationHarnesses = Object.fromEntries(Object.entries(harnesses).map(([id, harness]) => [
        id,
        harness.state === 'partial' && marketplace[id]?.state === 'partial'
          ? { ...harness, state: 'skipped' }
          : harness,
      ]));
      const final = await (options.finalVerify || verifyInstallation)({
        discovery: { ...discovery, harnesses: verificationHarnesses },
        packageRoot: discovery.packageRoot,
        install,
        runner: options.runner,
        runtimeRunner: options.smokeRunner,
        legacy: migratedLegacy,
      });
      if (!final.ready) {
        // #97 fix 1 — name the check(s) that failed so the rollback decision is
        // explained, not silent.
        errorOutput.write(`Final readiness verification failed: ${verifyFailureDetail(final, discovery)}\n`);
        return 1;
      }
      stepDone(output, 'All checks passed');

      // #100/#125 — a runtime version bump must refresh the service definition,
      // which embeds the versioned binary path. On `update` OR an `install` over
      // an existing machine (preserveExisting), and only when a definition already
      // exists (federation was enabled here — a never-enabled or truly fresh
      // machine leaves federation alone), re-render it through the just-committed
      // runtime and preserve the prior active/inert state. #125: gating this on
      // `refresh` alone let an `install` on an enrolled machine skip the re-render
      // and strand the service at the old runtime path. The runtime owns rendering
      // and the manager calls; its rollback joins this transaction. On win32 there
      // is no file-based definition, so this no-ops. win32 is deliberately
      // excluded: its definition lives in Task Scheduler with only a
      // `windows-task.marker` file (federationDefinitionPath mirrors it for the
      // absence verify). Re-rendering a scheduled task against the new runtime is
      // Windows service parity — tracked with #100, out of scope — so the marker
      // must NOT trip this refresh.
      const definition = preserveExisting && discovery.platform !== 'win32'
        ? await federationDefinitionExists({ globalRoot: discovery.globalRoot, platform: discovery.platform })
        : { exists: false };
      if (preserveExisting && definition.exists && runtime?.path) {
        const federation = await stageFederationService({
          runtimePath: runtime.path,
          globalRoot: discovery.globalRoot,
          runner: options.federationRunner,
          timeoutMs: options.federationTimeoutMs,
        });
        if (!federation.ready) {
          errorOutput.write(`Federation service refresh failed: ${federation.detail || federation.category}\n`);
          return 1;
        }
        stepDone(output, 'Service definition refreshed for the new runtime');
        federationRollback = federation.rollback;
      }

      await options.beforeActivate?.({ install, metadataPath, integrationPath });
      await publishJson({ filePath: metadataPath, value: install });
      activated = true;

      // Seal key provisioning runs only after the point of no rollback and
      // outside every rollback path. It delegates to the runtime, never prompts,
      // and a failure (older runtime without `seal`, no capable ssh-keygen) is a
      // skipped step that leaves the exit code untouched.
      if (runtime?.path) {
        const seal = await provisionSealTrust({
          runtimePath: runtime.path,
          cwd: discovery.globalRoot,
          runner: options.sealRunner,
        });
        if (seal.ready) {
          if (seal.created.length) stepDone(output, `Seal key ready — ${seal.principal}`);
        } else {
          stepSkip(output, `Seal key not provisioned (${seal.category}${seal.detail ? `: ${seal.detail}` : ''})`);
        }
      }

      // Optional integrations are enabled only after the core install is
      // committed. Their registrar owns each integration's rollback, while a
      // failure leaves the verified core install available for retry.
      const integrations = await enableSelectedIntegrations(selectedIntegrations, {
        discovery,
        install,
        parsed,
        options,
      });

      // Old-store removal — the LAST commit, best-effort and non-fatal. Both
      // commits (ledger, install.json) are in; now retire only a PRIOR store
      // entry at a different version. A delete that fails (e.g. Windows EBUSY on
      // a running connector binary) leaves a named orphan, never a failed
      // update; the config dir and the current store are never touched.
      if (priorLedger?.store_path && runtime?.storePath && !samePath(priorLedger.store_path, runtime.storePath)) {
        await rm(dirname(dirname(priorLedger.store_path)), { recursive: true, force: true }).catch(() => {});
      }

      const configuredLabels = install.configured_harnesses.map((id) => harnessLabel(id));
      const summary = [
        `Plugin     v${discovery.packageVersion}`,
        `Runtime    v${resolved.target}  (${discovery.target})`,
        `Skills     ${skillCount ?? '?'} · ${tilde(discovery.skillsRoot)}`,
        `Harnesses  ${configuredLabels.length ? configuredLabels.join(', ') : 'none'}`,
        '',
        'Next: open a coding session and say "set up a wiki" or "plan this work".',
      ];
      const integrationSummary = !refresh
        ? optionalIntegrationSummary(integrationCatalog, integrations.enabled, previouslyEnabledIntegrations)
        : '';
      if (integrationSummary) summary.push('', integrationSummary);
      summaryNote(output, 'Installed', summary.join('\n'));
      const ingestNotice = await ingestUpgradeNotice({ earlierInstall, env: setupEnv, home: discovery.home, platform: discovery.platform });
      if (ingestNotice) summaryNote(output, 'Background ingest', ingestNotice);
      const failed = marketplaceFailed || integrations.failed;
      finish(output, failed ? '🌱 Loam core is ready' : '🌱 Loam is ready');
      return failed ? 1 : 0;
    } finally {
      if (!activated) {
        try {
          await shimInstall?.rollback?.();
        } catch {}
        // #97 — the rollback restores ONLY what this run staged, never a prior
        // ledger or store. A hard crash (finally never runs) instead leaves the
        // ledger ahead of install.json, which readiness reports as runtime_stale
        // and a re-run converges — loud, never silent skew.
        // ponytail: if installRuntime throws AFTER moving the binary but BEFORE
        // returning (e.g. commitLedger fails), `runtime` is undefined and this
        // block skips store cleanup, orphaning the new <version> dir. The ledger
        // is unchanged (publishJson is atomic), so state stays safe/convergent —
        // a harmless disk leak, not skew. Reclaim it here only if it ever matters.
        if (ledgerStaged) {
          const file = ledgerPath({ home: discovery.home, platform: discovery.platform, env: discovery.env || process.env });
          try {
            if (priorLedger) await writeFile(file, `${JSON.stringify(priorLedger, null, 2)}\n`, { mode: 0o600 });
            else if (file) await rm(file, { force: true });
          } catch {}
          if (runtime?.storePath && (!priorLedger || !samePath(priorLedger.store_path, runtime.storePath))) {
            // Remove ONLY this run's <version>/<target> dir. Then drop the
            // <version> parent only when it is now empty — a sibling <target>
            // staged by a prior same-machine LOAM_TARGET run is not ours to
            // delete (rmdir throws ENOTEMPTY, which we swallow).
            await rm(dirname(runtime.storePath), { recursive: true, force: true }).catch(() => {});
            await rmdir(dirname(dirname(runtime.storePath))).catch(() => {});
          }
        }
        try {
          await federationRollback?.();
        } finally {
          try {
            await harnessInstall?.rollback?.();
          } finally {
            if (candidateIntegration) await rm(candidateIntegration.root, { recursive: true, force: true });
          }
        }
      }
    }
  });
}
