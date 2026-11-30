// "Map in Explorer": buckets and folders shown as folders on this computer (Windows), their
// status, and what they report (uploads, conflict copies, problems).

import { app } from './state.svelte.js';
import { folderPrefix, mappingFor } from './mountpaths.js';
export { folderPrefix, localPathIn, mappingFor, mappingSummary } from './mountpaths.js';
import { mountAdd, mountFreeSpace, mountInfo, mountOpen, mountRefresh, mountRemove, mountUpdate, onMountEvent } from './platform.js';

class Mounts {
  info = $state({ supported: false, root: '', mappings: [], free_letter: null });
  loaded = $state(false);
  /** The Map sheet: { bucket, prefix, name } while open. */
  dialog = $state(null);
  /** Unmap confirmation when files haven't uploaded yet: { mapping, pending }. */
  confirmUnmap = $state(null);
  busy = $state({});

  #started = false;
  #lastProblem = new Map();

  get supported() {
    return this.info.supported;
  }

  get mappings() {
    return this.info.mappings;
  }

  async start() {
    if (this.#started) return;
    this.#started = true;
    await this.load();
    onMountEvent((event) => this.#onEvent(event));
  }

  async load() {
    try {
      this.info = await mountInfo();
    } catch {
      // Not available (older app, browser): leave it off.
    }
    this.loaded = true;
  }

  find(id) {
    return this.mappings.find((m) => m.id === id) || null;
  }

  mappingFor(bucket, prefix = '') {
    return mappingFor(this.mappings, bucket, prefix);
  }

  /** Open the Map sheet for a bucket or folder. */
  ask(bucket, prefix = '') {
    const parts = folderPrefix(prefix).split('/').filter(Boolean);
    this.dialog = { bucket, prefix: folderPrefix(prefix), name: parts.at(-1) || bucket };
  }

  async add(request) {
    const view = await mountAdd(request);
    await this.load();
    app.toast(`${view.name} is in Explorer${view.drive_letter ? ` (drive ${view.drive_letter}:)` : ''}. Files download when you open them.`, 'success', {
      action: request.open ? null : { label: 'Open', run: () => this.open(view.id) },
      timeout: 8000,
    });
    return view;
  }

  /** Open a mapping (or the folder `prefix` inside it) in Explorer. */
  async open(id, prefix = null) {
    try {
      await mountOpen(id, prefix);
    } catch (err) {
      app.toast(`Couldn't open it: ${err.message || err}`, 'error');
    }
  }

  async #run(id, fn) {
    this.busy = { ...this.busy, [id]: true };
    try {
      return await fn();
    } finally {
      const { [id]: _, ...rest } = this.busy;
      this.busy = rest;
    }
  }

  async freeUpSpace(id) {
    return this.#run(id, async () => {
      try {
        const freed = await mountFreeSpace(id);
        app.toast(freed ? `Freed ${(freed / 1e6).toFixed(freed > 1e8 ? 0 : 1)} MB. Files download again when you open them.` : 'Nothing to free: what’s left is pinned, edited or open.', 'success', { timeout: 6000 });
      } catch (err) {
        app.toast(`Couldn't free up space: ${err.message || err}`, 'error');
      }
      await this.load();
    });
  }

  async refresh(id) {
    await mountRefresh(id).catch(() => {});
    setTimeout(() => this.load(), 1500);
  }

  async update(id, { cacheLimit = null, driveLetter = null } = {}) {
    return this.#run(id, async () => {
      try {
        await mountUpdate(id, cacheLimit, driveLetter);
      } catch (err) {
        app.toast(`Couldn't change it: ${err.message || err}`, 'error');
      }
      await this.load();
    });
  }

  /** Unmap; asks first when files saved there haven't uploaded yet. */
  async remove(id, force = false) {
    const mapping = this.find(id);
    return this.#run(id, async () => {
      try {
        const result = await mountRemove(id, force);
        if (!result.removed) {
          this.confirmUnmap = { mapping, pending: result.pending };
          return false;
        }
        this.confirmUnmap = null;
        app.toast(`${mapping?.name || 'The mapping'} was removed from this computer. Nothing changed in the cloud.`, 'info', { timeout: 6000 });
        await this.load();
        return true;
      } catch (err) {
        app.toast(`Couldn't unmap it: ${err.message || err}`, 'error');
        return false;
      }
    });
  }

  #onEvent(event) {
    const mapping = this.find(event.id);
    const name = mapping?.name || 'Mapped folder';
    const file = event.path ? event.path.split(/[\\/]/).pop() : '';
    if (event.kind === 'conflict') {
      app.toast(`${name}: ${event.message}`, 'warning', { timeout: 15000, action: { label: 'Show', run: () => this.open(event.id) } });
      app.notifyUser(`${name}: kept both versions`, event.message, { problem: true });
    } else if (event.kind === 'problem') {
      // The same problem over and over (offline) is said once a minute at most.
      const last = this.#lastProblem.get(event.id);
      const now = Date.now();
      if (!last || last.message !== event.message || now - last.at > 60_000) {
        this.#lastProblem.set(event.id, { message: event.message, at: now });
        app.toast(`${name}${file ? ` · ${file}` : ''}: ${event.message}`, 'error', { timeout: 10000 });
      }
    }
    // Status (cache use, pending uploads) is read again shortly after anything happens.
    clearTimeout(this.#reload);
    this.#reload = setTimeout(() => this.load(), 1200);
  }

  #reload = null;
}

export const mounts = new Mounts();
