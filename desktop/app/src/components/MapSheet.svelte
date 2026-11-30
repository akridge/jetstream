<script>
  // "Map in Explorer": show a bucket or folder as a folder in File Explorer (and optionally as
  // a drive letter). Files download when opened and upload when saved.
  import { onMount, untrack } from 'svelte';
  import HardDrive from '@lucide/svelte/icons/hard-drive';
  import ShieldCheck from '@lucide/svelte/icons/shield-check';
  import TriangleAlert from '@lucide/svelte/icons/triangle-alert';
  import Sheet from './Sheet.svelte';
  import { mounts } from '../lib/mounts.svelte.js';
  import { mountCheck } from '../lib/platform.js';
  import { app } from '../lib/state.svelte.js';

  let { target, onclose } = $props();
  const { bucket, prefix } = untrack(() => target);

  const GB = 1024 ** 3;
  const LIMITS = [1, 2, 5, 10, 25, 50, 100];

  let name = $state(untrack(() => target.name));
  let access = $state('write');
  let cacheGb = $state(5);
  let useLetter = $state(false);
  let letter = $state(mounts.info.free_letter || 'Z');
  let allowDeletes = $state(false);
  let openNow = $state(true);
  let check = $state(null);
  let checking = $state(true);
  let checkError = $state('');
  let saving = $state(false);
  let error = $state('');

  let existing = $derived(mounts.mappingFor(bucket, prefix));
  let readOnly = $derived(access === 'read' || check?.can_write === false);
  let permanent = $derived(check && !readOnly && check.soft_delete_days === 0);
  let where = $derived(`${mounts.info.root}\\${name.trim() || '…'}`);

  onMount(async () => {
    try {
      check = await mountCheck(bucket, prefix, name);
      if (!check.can_write) access = 'read';
    } catch (err) {
      checkError = err.message || String(err);
    } finally {
      checking = false;
    }
  });

  async function map() {
    saving = true;
    error = '';
    try {
      await mounts.add({
        bucket,
        prefix,
        name: name.trim(),
        read_only: readOnly,
        cache_limit: cacheGb * GB,
        permanent_deletes_ok: !!(permanent && allowDeletes),
        drive_letter: useLetter ? letter : null,
        open: openNow,
      });
      onclose();
    } catch (err) {
      error = err.message || String(err);
    } finally {
      saving = false;
    }
  }
</script>

<Sheet title="Map in Explorer" subtitle={`gs://${bucket}/${prefix}`} width={520} locked={saving} {onclose}>
  {#snippet icon()}<span class="badge"><HardDrive size={17} /></span>{/snippet}

  {#if existing}
    <p class="lead">
      This is already in Explorer as <strong>{existing.name}</strong>{existing.drive_letter ? ` (drive ${existing.drive_letter}:)` : ''}.
    </p>
  {:else}
    <p class="lead">
      See this {prefix ? 'folder' : 'bucket'} in File Explorer and every program’s Open and Save boxes. Files download when you open them, and
      what you save uploads on its own.
    </p>

    <div class="field">
      <label for="map-name">Name</label>
      <input id="map-name" class="input" bind:value={name} maxlength="80" disabled={saving} />
      <span class="hint">Shown as <strong>JetStream – {name.trim() || '…'}</strong> in Explorer’s sidebar, at <span class="mono">{where}</span></span>
    </div>

    <div class="field">
      <span class="label" id="map-access">Access</span>
      <div class="segmented" role="radiogroup" aria-labelledby="map-access">
        <label class:on={!readOnly} class:disabled={check?.can_write === false}>
          <input type="radio" name="access" value="write" bind:group={access} disabled={check?.can_write === false || saving} /> Open and save
        </label>
        <label class:on={readOnly}>
          <input type="radio" name="access" value="read" bind:group={access} disabled={saving} /> Open only
        </label>
      </div>
      {#if check?.can_write === false}
        <span class="hint">Your account can read this bucket but not change it, so it’s mapped as open only.</span>
      {:else if readOnly}
        <span class="hint">Files can be opened and copied out, but not changed, renamed or deleted.</span>
      {:else}
        <span class="hint">Saving, renaming and deleting here does the same in the bucket. If someone else changes a file while you edit it, your version is kept beside theirs as a conflict copy.</span>
      {/if}
    </div>

    {#if permanent}
      <div class="note warn">
        <TriangleAlert size={16} />
        <div>
          <strong>This bucket doesn’t keep deleted files.</strong> A file deleted in this folder would be gone for good.
          <label class="check"><input type="checkbox" bind:checked={allowDeletes} disabled={saving} /> Allow deleting from Explorer anyway</label>
          {#if !allowDeletes}<span class="hint">Deleting will be refused in Explorer; delete in Cloud storage instead.</span>{/if}
        </div>
      </div>
    {:else if check && !readOnly && check.soft_delete_days > 0}
      <div class="note">
        <ShieldCheck size={16} />
        <div>Deleted files can be restored for {check.soft_delete_days} {check.soft_delete_days === 1 ? 'day' : 'days'} from Cloud storage → Recently deleted.</div>
      </div>
    {/if}

    <div class="field">
      <label for="map-cache">Space on this computer</label>
      <select id="map-cache" class="input" bind:value={cacheGb} disabled={saving}>
        {#each LIMITS as gb (gb)}<option value={gb}>Up to {gb} GB{gb === 5 ? ' (recommended)' : ''}</option>{/each}
      </select>
      <span class="hint">Opened files are kept for next time, up to this. Past it, the ones you haven’t opened for a while are let go (they stay in the cloud). Right-click a file → Always keep on this device to keep it.</span>
    </div>

    <div class="field">
      <label class="check">
        <input type="checkbox" bind:checked={useLetter} disabled={saving || !mounts.info.free_letters?.length} />
        Also show it as a drive
        <select class="input letter" bind:value={letter} disabled={!useLetter || saving} aria-label="Drive letter">
          {#each mounts.info.free_letters || [] as l (l)}<option value={l}>{l}:</option>{/each}
        </select>
      </label>
      <span class="hint">For programs that want a drive letter. It’s the same folder, so it uses the same space.</span>
    </div>

    <label class="check"><input type="checkbox" bind:checked={openNow} disabled={saving} /> Open it in Explorer when it’s ready</label>

    {#if checkError}<p class="error">Couldn’t check the bucket: {checkError}</p>{/if}
    {#if error}<p class="error" role="alert">{error}</p>{/if}
  {/if}

  {#snippet footer()}
    {#if existing}
      <span class="grow"></span>
      <button class="btn ghost" onclick={onclose}>Close</button>
      <button class="btn" onclick={() => { app.view = 'settings'; onclose(); }}>Manage…</button>
      <button class="btn primary" onclick={() => { mounts.open(existing.id); onclose(); }}>Open in Explorer</button>
    {:else}
      <span class="foot hint">{checking ? 'Checking the bucket…' : saving ? 'Connecting the folder…' : 'Nothing is downloaded until you open it.'}</span>
      <button class="btn ghost" disabled={saving} onclick={onclose}>Cancel</button>
      <button class="btn primary" disabled={saving || checking || !name.trim() || !!checkError} onclick={map}>{saving ? 'Mapping…' : 'Map'}</button>
    {/if}
  {/snippet}
</Sheet>

<style>
  .badge {
    width: 32px;
    height: 32px;
    border-radius: 9px;
    display: grid;
    place-items: center;
    background: var(--accent-soft);
    color: var(--accent);
  }
  .lead {
    margin: 0;
    color: var(--text-2);
    font-size: 13.5px;
    line-height: 1.5;
  }
  .segmented {
    display: inline-flex;
    padding: 3px;
    gap: 3px;
    border-radius: 9px;
    background: var(--surface-2);
    align-self: flex-start;
  }
  .segmented label {
    display: inline-flex;
    align-items: center;
    height: 30px;
    padding: 0 14px;
    border-radius: 7px;
    font-size: 13px;
    color: var(--text-2);
    cursor: pointer;
  }
  .segmented input {
    position: absolute;
    opacity: 0;
    pointer-events: none;
  }
  .segmented label.on {
    background: var(--surface);
    color: var(--text);
    font-weight: 600;
    box-shadow: var(--shadow);
  }
  .segmented label.disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }
  .segmented label:has(input:focus-visible) {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }
  .note {
    display: flex;
    gap: 10px;
    padding: 10px 12px;
    border-radius: var(--radius-sm);
    background: var(--success-soft);
    color: var(--text-2);
    font-size: 13px;
    line-height: 1.45;
  }
  .note > :global(svg) {
    flex: none;
    margin-top: 2px;
    color: var(--success);
  }
  .note.warn {
    background: var(--warning-soft);
  }
  .note.warn > :global(svg) {
    color: var(--warning);
  }
  .note .check {
    margin-top: 6px;
  }
  .check {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 13px;
    color: var(--text);
    cursor: pointer;
  }
  .letter {
    width: 74px;
    min-height: 30px;
    padding: 3px 8px;
  }
  .error {
    margin: 0;
    color: var(--danger);
    font-size: 13px;
  }
  .grow {
    flex: 1;
  }
  .foot {
    flex: 1;
  }
</style>
