<script>
  // Settings → Mapped in Explorer: each mapped bucket or folder, how it's doing, the space its
  // downloaded files use, and Open / Free up space / Unmap.
  import { onMount } from 'svelte';
  import HardDrive from '@lucide/svelte/icons/hard-drive';
  import FolderOpen from '@lucide/svelte/icons/folder-open';
  import Eraser from '@lucide/svelte/icons/eraser';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import Unlink from '@lucide/svelte/icons/unlink';
  import Lock from '@lucide/svelte/icons/lock';
  import Sheet from './Sheet.svelte';
  import { mappingSummary, mounts } from '../lib/mounts.svelte.js';
  import { app } from '../lib/state.svelte.js';
  import { bytes } from '../lib/format.js';

  const GB = 1024 ** 3;
  const LIMITS = [1, 2, 5, 10, 25, 50, 100];
  let confirming = $state(null);

  onMount(() => {
    mounts.load();
    const timer = setInterval(() => mounts.load(), 10_000);
    return () => clearInterval(timer);
  });

  function used(m) {
    const s = m.status || {};
    return Math.min(100, Math.round(((s.cache_used || 0) / Math.max(1, m.cache_limit)) * 100));
  }

  function letters(m) {
    return [...new Set([...(m.drive_letter ? [m.drive_letter] : []), ...(mounts.info.free_letters || [])])].sort().reverse();
  }

  async function unmap(m, force = false) {
    const done = await mounts.remove(m.id, force);
    if (done) confirming = null;
  }
</script>

<div class="card panel">
  <div class="head">
    <div>
      <h2>Mapped in Explorer</h2>
      <p class="sub">Buckets and folders shown in File Explorer. Files download when opened and upload when saved.</p>
    </div>
  </div>

  {#if !mounts.mappings.length}
    <div class="empty">
      <HardDrive size={20} />
      <p>
        Nothing mapped yet. Open a bucket or folder in <button class="link" onclick={() => (app.view = 'cloud')}>Cloud storage</button> and choose
        <strong>Map in Explorer</strong>.
      </p>
    </div>
  {:else}
    <ul class="list">
      {#each mounts.mappings as m (m.id)}
        {@const summary = mappingSummary(m)}
        {@const busy = !!mounts.busy[m.id]}
        <li class="mapping">
          <div class="top">
            <span class="glyph"><HardDrive size={18} /></span>
            <div class="who">
              <div class="name">
                {m.name}
                {#if m.drive_letter}<span class="tag">{m.drive_letter}:</span>{/if}
                {#if m.read_only}<span class="tag"><Lock size={11} /> Open only</span>{/if}
              </div>
              <div class="where mono truncate" title={m.path}>gs://{m.bucket}/{m.prefix}</div>
            </div>
            <div class="actions">
              <button class="btn sm" disabled={!m.status?.connected} onclick={() => mounts.open(m.id)}><FolderOpen size={14} /> Open</button>
              <button class="btn ghost sm icon" title="Check for changes in the cloud now" aria-label="Check for changes" disabled={!m.status?.connected} onclick={() => mounts.refresh(m.id)}><RefreshCw size={14} /></button>
            </div>
          </div>

          <p class="status {summary.tone}" role="status"><span class="dot"></span>{summary.text}</p>

          <div class="space">
            <div class="meter" role="meter" aria-label="Space used on this computer" aria-valuemin="0" aria-valuemax="100" aria-valuenow={used(m)}>
              <span style:width="{used(m)}%"></span>
            </div>
            <div class="space-row">
              <span class="muted">
                {bytes(m.status?.cache_used || 0)} of
                <select class="inline" aria-label="Space limit" value={Math.round(m.cache_limit / GB)} disabled={busy} onchange={(e) => mounts.update(m.id, { cacheLimit: Number(e.currentTarget.value) * GB })}>
                  {#each LIMITS.includes(Math.round(m.cache_limit / GB)) ? LIMITS : [...LIMITS, Math.round(m.cache_limit / GB)].sort((a, b) => a - b) as gb (gb)}
                    <option value={gb}>{gb} GB</option>
                  {/each}
                </select>
                on this computer{m.status?.cached_files ? ` · ${m.status.cached_files.toLocaleString()} ${m.status.cached_files === 1 ? 'file' : 'files'}` : ''}
              </span>
              <button class="btn ghost sm" disabled={busy || !m.status?.cache_used} title="Let go of downloaded copies (they stay in the cloud)" onclick={() => mounts.freeUpSpace(m.id)}><Eraser size={14} /> Free up space</button>
            </div>
          </div>

          <div class="foot">
            <label class="muted drive">
              Drive letter
              <select class="inline" value={m.drive_letter || ''} disabled={busy} onchange={(e) => mounts.update(m.id, { driveLetter: e.currentTarget.value })}>
                <option value="">None</option>
                {#each letters(m) as l (l)}<option value={l}>{l}:</option>{/each}
              </select>
            </label>
            <span class="grow"></span>
            {#if confirming === m.id}
              <span class="muted">Remove it from this computer? Nothing changes in the cloud.</span>
              <button class="btn ghost sm" onclick={() => (confirming = null)}>Keep</button>
              <button class="btn sm danger" disabled={busy} onclick={() => unmap(m)}>Unmap</button>
            {:else}
              <button class="btn ghost sm" disabled={busy} onclick={() => (confirming = m.id)}><Unlink size={14} /> Unmap</button>
            {/if}
          </div>
        </li>
      {/each}
    </ul>
  {/if}
</div>

{#if mounts.confirmUnmap}
  {@const { mapping, pending } = mounts.confirmUnmap}
  <Sheet title="Some files haven't uploaded yet" subtitle={mapping?.name} width={480} onclose={() => (mounts.confirmUnmap = null)}>
    <p class="lead">
      {pending.length === 1 ? 'This file was' : `These ${pending.length.toLocaleString()} files were`} saved in the folder but {pending.length === 1 ? "isn't" : "aren't"} in the
      cloud yet. Unmapping now would remove {pending.length === 1 ? 'it' : 'them'} from this computer too.
    </p>
    <ul class="pending mono">
      {#each pending.slice(0, 8) as path (path)}<li class="truncate" title={path}>{path.split(/[\\/]/).pop()}</li>{/each}
      {#if pending.length > 8}<li class="muted">…and {(pending.length - 8).toLocaleString()} more</li>{/if}
    </ul>
    {#snippet footer()}
      <span class="grow"></span>
      <button class="btn" onclick={() => { mounts.open(mapping.id); }}>Show them</button>
      <button class="btn danger" onclick={() => unmap(mapping, true)}>Unmap anyway</button>
      <button class="btn primary" onclick={() => (mounts.confirmUnmap = null)}>Keep it mapped</button>
    {/snippet}
  </Sheet>
{/if}

<style>
  .panel {
    padding: 20px;
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
  h2 {
    font-size: 16px;
  }
  .sub,
  .muted {
    color: var(--muted);
    margin: 3px 0 0;
  }
  .empty {
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 14px 16px;
    border: 1px dashed var(--border-strong);
    border-radius: var(--radius);
    color: var(--muted);
  }
  .empty p {
    margin: 0;
  }
  .link {
    color: var(--accent);
    font-weight: 600;
    padding: 0;
  }
  .list {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .mapping {
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 14px 16px;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .top {
    display: flex;
    align-items: center;
    gap: 12px;
  }
  .glyph {
    width: 36px;
    height: 36px;
    flex: none;
    border-radius: 9px;
    display: grid;
    place-items: center;
    background: var(--accent-soft);
    color: var(--accent);
  }
  .who {
    flex: 1;
    min-width: 0;
  }
  .name {
    font-weight: 600;
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .tag {
    display: inline-flex;
    align-items: center;
    gap: 3px;
    padding: 1px 7px;
    border-radius: 999px;
    background: var(--surface-2);
    color: var(--text-2);
    font-size: 11.5px;
    font-weight: 600;
  }
  .where {
    color: var(--muted);
  }
  .actions {
    display: flex;
    gap: 4px;
  }
  .status {
    margin: 0;
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 13px;
    color: var(--text-2);
  }
  .dot {
    width: 8px;
    height: 8px;
    flex: none;
    border-radius: 50%;
    background: var(--muted);
  }
  .status.good .dot {
    background: var(--success);
  }
  .status.busy .dot {
    background: var(--accent);
    animation: pulse 1.2s ease-in-out infinite;
  }
  .status.warn .dot {
    background: var(--warning);
  }
  .status.bad {
    color: var(--danger);
  }
  .status.bad .dot {
    background: var(--danger);
  }
  @keyframes pulse {
    50% {
      opacity: 0.35;
    }
  }
  .space {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .meter {
    height: 6px;
    border-radius: 999px;
    background: var(--surface-2);
    overflow: hidden;
  }
  .meter span {
    display: block;
    height: 100%;
    border-radius: 999px;
    background: var(--accent);
    transition: width 0.4s ease;
  }
  .space-row,
  .foot {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  .space-row .muted,
  .foot .muted {
    margin: 0;
    font-size: 12.5px;
  }
  .space-row .muted {
    flex: 1;
  }
  .inline {
    border: 1px solid var(--border-strong);
    border-radius: 6px;
    background: var(--surface);
    color: var(--text);
    font-size: 12.5px;
    padding: 1px 4px;
  }
  .drive {
    display: inline-flex;
    align-items: center;
    gap: 6px;
  }
  .grow {
    flex: 1;
  }
  .lead {
    margin: 0;
    color: var(--text-2);
    line-height: 1.5;
  }
  .pending {
    margin: 0;
    padding: 10px 14px;
    list-style: none;
    background: var(--surface-2);
    border-radius: var(--radius-sm);
    display: flex;
    flex-direction: column;
    gap: 3px;
  }
</style>
