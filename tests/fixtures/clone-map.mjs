// Writes a `<configRoot>/hubs/code-clones.json` in the schema-"1" spelling the native
// runtime writes (cli/src/hub_sync/clones.rs), for background-writer skip tests.
import { mkdir, writeFile } from 'node:fs/promises';
import { join } from 'node:path';

export function cloneRecord(path, state, collection = 'acme-eng') {
  return {
    state,
    key: { host: 'github.com', path: 'acme/app' },
    path,
    collection,
    remote_name: 'origin',
    match: 'exact',
    bound_by: state === 'bound' ? 'add' : '',
    bound_at: state === 'bound' ? '2026-12-07T10:00:00+00:00' : '',
    released_note_shown: false,
  };
}

// `records` is a list of [path, state]; `text` overrides the whole file.
export async function writeCloneMap(configDir, { records = [], text } = {}) {
  const dir = join(configDir, 'hubs');
  await mkdir(dir, { recursive: true });
  const body = text ?? `${JSON.stringify({
    schema: '1',
    updated_at: '2026-12-07T10:00:00+00:00',
    hubs: { 'acme-eng': { listed: [{ key: { host: 'github.com', path: 'acme/app' }, url: 'https://github.com/acme/app', shape: 'path' }], legacy_notes_shown: [] } },
    records: records.map(([path, state]) => cloneRecord(path, state)),
    notes_shown: [],
  }, null, 2)}\n`;
  await writeFile(join(dir, 'code-clones.json'), body);
}
