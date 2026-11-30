// Pure helpers for mapped buckets (testable without the app's state).

/** "a/b" -> "a/b/" ("" stays ""). */
export function folderPrefix(prefix = '') {
  const p = String(prefix || '').replace(/^\/+/, '');
  return !p || p.endsWith('/') ? p : `${p}/`;
}

/** The mapping that shows `bucket`/`prefix`: the same folder, or one it's inside. */
export function mappingFor(mappings, bucket, prefix = '') {
  const path = folderPrefix(prefix);
  return (
    (mappings || [])
      .filter((m) => m.bucket === bucket && path.startsWith(m.prefix || ''))
      .sort((a, b) => (b.prefix || '').length - (a.prefix || '').length)[0] || null
  );
}

/** The local path of `bucket`/`prefix` inside a mapping. */
export function localPathIn(mapping, prefix = '') {
  const rest = folderPrefix(prefix).slice((mapping.prefix || '').length).replace(/\/$/, '');
  const base = mapping.drive_letter ? `${mapping.drive_letter}:` : mapping.path;
  return rest ? `${base}\\${rest.replaceAll('/', '\\')}` : mapping.drive_letter ? `${base}\\` : base;
}

/** One line for a mapping's state in Settings. */
export function mappingSummary(m) {
  const s = m.status || {};
  if (s.problem && !s.connected) return { tone: 'bad', text: s.problem };
  if (!s.connected) return { tone: 'muted', text: 'Connecting…' };
  if (s.pending) return { tone: 'busy', text: `Uploading ${s.pending.toLocaleString()} ${s.pending === 1 ? 'file' : 'files'}…` };
  if (s.problem) return { tone: 'warn', text: s.problem };
  return { tone: 'good', text: m.read_only ? 'Connected (read-only)' : 'Connected: changes upload as you save' };
}
