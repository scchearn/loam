import { copyFile, readFile, rm } from 'node:fs/promises';
import { randomUUID } from 'node:crypto';
import { resolve } from 'node:path';

import { writeAtomicFile } from './atomic.mjs';

export class ConfigError extends Error {
  constructor(message) {
    super(message);
    this.name = 'ConfigError';
  }
}

export function dedupe(values, key = (value) => value) {
  const seen = new Set();
  return values.filter((value) => {
    const identity = key(value);
    if (seen.has(identity)) return false;
    seen.add(identity);
    return true;
  });
}

function dedupeJson(value) {
  if (Array.isArray(value)) {
    const nested = value.map(dedupeJson);
    return dedupe(nested, (entry) => {
      if (entry && typeof entry === 'object') return entry.command || JSON.stringify(entry);
      return entry;
    });
  }
  if (value && typeof value === 'object') {
    return Object.fromEntries(Object.entries(value).map(([key, entry]) => [key, dedupeJson(entry)]));
  }
  return value;
}

function isPolicyOwned(config) {
  return config.managed === true || config.policyOwned === true || typeof config.managedBy === 'string';
}

// `dedupe: false` writes `update`'s result verbatim. Hook configs rely on the
// default; a user-owned config that setup only filters (opencode.json) must not
// have unrelated arrays (e.g. an MCP `command` with repeated flags) rewritten.
export async function mergeJsonConfig({ filePath, update, policyOwned = false, dedupe: shouldDedupe = true } = {}) {
  const destination = resolve(filePath);
  let current = {};
  let existed = false;
  try {
    current = JSON.parse(await readFile(destination, 'utf8'));
    existed = true;
  } catch (error) {
    if (error?.code !== 'ENOENT') throw new ConfigError(`malformed JSON: ${destination}`);
  }
  if (!current || Array.isArray(current) || typeof current !== 'object') {
    throw new ConfigError(`malformed JSON: ${destination}`);
  }
  if (policyOwned || isPolicyOwned(current)) throw new ConfigError(`policy-owned config: ${destination}`);
  const merged = typeof update === 'function' ? update(current) : { ...current, ...update };
  const next = shouldDedupe ? dedupeJson(merged) : merged;
  let backupPath = null;
  if (existed) {
    backupPath = `${destination}.backup-${randomUUID()}`;
    try {
      await copyFile(destination, backupPath);
    } catch (error) {
      // An unwritable config directory is a refusal callers can report, never a crash.
      await rm(backupPath, { force: true }).catch(() => {});
      throw new ConfigError(`config backup failed: ${error instanceof Error ? error.message : String(error)}`);
    }
  }
  try {
    await writeAtomicFile(destination, `${JSON.stringify(next, null, 2)}\n`);
  } catch (error) {
    // The original is untouched, so the backup this call made is orphaned: remove it.
    if (backupPath) await rm(backupPath, { force: true }).catch(() => {});
    throw new ConfigError(`config write failed: ${error instanceof Error ? error.message : String(error)}`);
  }
  return { config: next, backupPath };
}
