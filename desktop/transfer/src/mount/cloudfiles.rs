//! The Windows side of "Map in Explorer", on the Cloud Files API (the one OneDrive uses).
//!
//! Each mapping is a registered "sync root": a folder in the person's profile that Explorer
//! shows in its sidebar with cloud and check-mark status icons. Windows calls back into this
//! provider when a folder is first opened (list it), when a file is opened (download it), and
//! before a placeholder is renamed or deleted (do the same in the cloud first, or refuse).
//! Saved files are noticed by a directory watcher and uploaded after a quiet moment.
//!
//! Callbacks arrive on Windows' threads and wait on this module's own tokio runtime, so the
//! public functions here must be called from ordinary (blocking) threads.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use cloud_filter::error::{CResult, CloudErrorKind};
use cloud_filter::filter::{info, ticket, Request, StateWatchEvent, SyncFilter};
use cloud_filter::metadata::Metadata;
use cloud_filter::placeholder::{ConvertOptions, PinState, Placeholder, PlaceholderInfo, UpdateOptions};
use cloud_filter::placeholder_create_info::PlaceholderCreateInfo;
use cloud_filter::root::{Connection, HydrationType, PopulationType, ProtectionMode, SecurityId, Session, SyncRootId, SyncRootIdBuilder, SyncRootInfo};
use cloud_filter::utility::WriteAt;
use nt_time::FileTime;

use super::remote::{self, Saved};
use super::state::State;
use super::{blob_for, generation_in, is_temporary, plan_eviction, reconcile, CachedFile, Change, Entry, LocalItem, Mapping, MappingStatus, MountEvent};
use crate::gcs::{BucketInfo, GcsClient};

const PROVIDER: &str = "JetStream";
/// Downloads go to Windows in pieces this big (a multiple of the 4 KiB it requires).
const CHUNK: u64 = 4 * 1024 * 1024;
/// A saved file uploads once it has been left alone this long.
const QUIET: Duration = Duration::from_secs(2);
/// Open folders are listed again this often.
const REFRESH: Duration = Duration::from_secs(180);
/// Files opened in the last two minutes are left on this computer whatever the cache limit.
const IN_USE_GRACE: i64 = 120;

pub type EventSink = Arc<dyn Fn(MountEvent) + Send + Sync>;

/// Whether this Windows has the Cloud Files API (Windows 10 1709 and later).
pub fn supported() -> bool {
    cloud_filter::root::is_supported().unwrap_or(false)
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn file_time(secs: i64) -> FileTime {
    FileTime::from_unix_time_secs(secs.max(0)).unwrap_or(FileTime::NT_TIME_EPOCH)
}

fn today() -> String {
    // YYYY-MM-DD from the clock, without a date library (UTC is fine for a file name).
    let days = now() / 86_400;
    let (z, era) = (days + 719_468, (days + 719_468).div_euclid(146_097));
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

fn computer_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

fn sync_root_id(mapping: &Mapping) -> Result<SyncRootId> {
    Ok(SyncRootIdBuilder::new(PROVIDER).user_security_id(SecurityId::current_user()?).account_name(&mapping.id).build())
}

/// The placeholder Explorer shows for a cloud file or folder.
fn placeholder_for(entry: &Entry, read_only: bool) -> PlaceholderCreateInfo {
    let time = file_time(entry.modified);
    if entry.is_dir {
        return PlaceholderCreateInfo::new(&entry.name).metadata(Metadata::directory().written(time).changed(time).created(time)).blob(blob_for("folder")).mark_in_sync();
    }
    let mut metadata = Metadata::file().size(entry.size).written(time).changed(time).created(time).accessed(time);
    if read_only {
        metadata = metadata.attributes(::windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_READONLY.0);
    }
    PlaceholderCreateInfo::new(&entry.name).metadata(metadata).blob(blob_for(&entry.generation)).mark_in_sync().has_no_children()
}

fn placeholder_info(path: &Path) -> Option<PlaceholderInfo> {
    Placeholder::open(path).ok()?.info().ok().flatten()
}

struct Shared {
    mapping: Mapping,
    client: GcsClient,
    bucket: BucketInfo,
    state: State,
    rt: tokio::runtime::Handle,
    events: EventSink,
    changed: Mutex<mpsc::Sender<PathBuf>>,
    status: Mutex<MappingStatus>,
    stop: AtomicBool,
    /// A file was downloaded, so the cache may be over its limit.
    cache_dirty: AtomicBool,
}

impl Shared {
    fn event(&self, kind: &str, path: Option<&Path>, message: impl Into<String>) {
        let message = message.into();
        if kind == "problem" {
            self.status.lock().unwrap().problem = Some(message.clone());
        }
        (self.events)(MountEvent { id: self.mapping.id.clone(), kind: kind.into(), path: path.map(|p| p.display().to_string()), message });
    }

    fn ok(&self) {
        self.status.lock().unwrap().problem = None;
    }

    fn queue(&self, path: PathBuf) {
        let _ = self.changed.lock().unwrap().send(path);
    }

    fn from_this_app(request: &Request) -> bool {
        request.process().map(|p| p.id()) == Some(std::process::id())
    }

    /// Deleting is allowed unless the mapping is read-only, or the bucket doesn't keep deleted
    /// files and the person didn't agree that deletes are permanent.
    fn may_delete(&self) -> Result<(), &'static str> {
        if self.mapping.read_only {
            return Err("This mapping is read-only.");
        }
        if self.bucket.soft_delete_seconds == 0 && !self.mapping.permanent_deletes_ok {
            return Err("This bucket doesn't keep deleted files, so deleting here is turned off. Delete in Cloud storage instead.");
        }
        Ok(())
    }

    fn delete_in_cloud(&self, path: &Path, is_dir: bool) -> CResult<()> {
        if let Err(why) = self.may_delete() {
            self.event("problem", Some(path), why);
            return Err(CloudErrorKind::AccessDenied);
        }
        let Some(object) = self.mapping.object_for(path, is_dir) else { return Ok(()) };
        match self.rt.block_on(remote::delete_item(&self.client, &self.bucket, &self.state, &object)) {
            Ok(()) => {
                self.ok();
                Ok(())
            }
            Err(e) => {
                self.event("problem", Some(path), format!("Couldn't delete it in the cloud: {e}"));
                Err(CloudErrorKind::Unsuccessful)
            }
        }
    }

    // ----- saved files -------------------------------------------------------------------

    /// Upload a file or folder made or changed here. `Err` means try again later.
    fn settle(&self, path: &Path) -> Result<(), Duration> {
        if self.stop.load(Ordering::Relaxed) || self.mapping.read_only {
            return Ok(());
        }
        let Some(rel) = path.strip_prefix(&self.mapping.path).ok().or_else(|| self.mapping.object_for(path, false).map(|_| Path::new(""))) else { return Ok(()) };
        if rel.components().any(|c| is_temporary(&c.as_os_str().to_string_lossy())) || path.file_name().map(|n| is_temporary(&n.to_string_lossy())).unwrap_or(true) {
            return Ok(());
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else { return Ok(()) }; // gone again
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        let existing = placeholder_info(path);
        if meta.is_dir() {
            if existing.is_some() {
                return Ok(()); // came from the cloud
            }
            let Some(prefix) = self.mapping.object_for(path, true) else { return Ok(()) };
            if let Err(e) = self.rt.block_on(remote::make_folder(&self.client, &self.bucket, &prefix)) {
                self.event("problem", Some(path), format!("Couldn't make the folder in the cloud: {e}"));
                return Err(Duration::from_secs(30));
            }
            match Placeholder::options().write_access().exclusive().open(path) {
                Ok(mut ph) => {
                    if let Err(e) = ph.convert_to_placeholder(ConvertOptions::default().mark_in_sync().blob(blob_for("folder")), None) {
                        self.event("status", Some(path), format!("Couldn't mark the folder as in sync ({e})"));
                    }
                }
                Err(e) => self.event("status", Some(path), format!("Couldn't open the folder to mark it ({e})")),
            }
            let _ = self.state.listed(&prefix, now());
            // A folder moved or copied in brings its contents.
            if let Ok(children) = std::fs::read_dir(path) {
                for child in children.flatten() {
                    self.queue(child.path());
                }
            }
            return Ok(());
        }
        if existing.as_ref().is_some_and(|i| i.is_in_sync()) {
            return Ok(());
        }
        let Some(object) = self.mapping.object_for(path, false) else { return Ok(()) };
        let before = (meta.len(), meta.modified().ok());
        if before.1.and_then(|t| t.elapsed().ok()).is_some_and(|age| age < QUIET) {
            return Err(QUIET); // still being written
        }
        let saved = self.rt.block_on(remote::save(&self.client, &self.bucket.name, &self.state, path, &object, &computer_name(), &today()));
        let saved = match saved {
            Ok(saved) => saved,
            Err(e) => {
                self.event("problem", Some(path), format!("Couldn't upload it: {e}"));
                return Err(Duration::from_secs(30));
            }
        };
        let after = std::fs::metadata(path).ok().map(|m| (m.len(), m.modified().ok()));
        if after != Some(before) {
            return Err(QUIET); // changed while uploading: upload the newer version
        }
        match saved {
            Saved::Uploaded(info) | Saved::Unchanged(info) => {
                if let Err(e) = self.mark_in_sync(path, info.generation.as_deref().unwrap_or_default(), existing.is_some()) {
                    // Usually still open in a program: marked next time (the upload is a no-op then).
                    self.event("status", Some(path), format!("Uploaded; will mark it as in sync once it's closed ({e:#})"));
                    return Err(QUIET);
                }
                self.status.lock().unwrap().last_upload = Some(now());
                self.ok();
                self.event("uploaded", Some(path), "Uploaded");
            }
            Saved::Conflict { copy } => {
                // Keep this version under the conflict name, and show the cloud's version under
                // the original name again.
                let name = copy.name.rsplit('/').next().unwrap_or(&copy.name).to_string();
                let copy_path = path.with_file_name(&name);
                if std::fs::rename(path, &copy_path).is_ok() {
                    let _ = self.mark_in_sync(&copy_path, copy.generation.as_deref().unwrap_or_default(), existing.is_some());
                }
                if let Ok(Some(current)) = self.rt.block_on(self.client.get_object(&self.bucket.name, &object)) {
                    let parent = path.parent().unwrap_or(&self.mapping.path);
                    let dir = object.rsplit_once('/').map(|(d, _)| format!("{d}/")).unwrap_or_default();
                    if let Some(entry) = super::entries_from(&dir, &[], std::slice::from_ref(&current)).entries.into_iter().next() {
                        let _ = placeholder_for(&entry, false).create(parent);
                        let _ = self.state.synced(&object, &entry.generation, entry.size);
                    }
                }
                self.event("conflict", Some(&copy_path), format!("It changed in the cloud while you were editing, so your version was kept as \"{name}\"."));
            }
        }
        Ok(())
    }

    fn mark_in_sync(&self, path: &Path, generation: &str, is_placeholder: bool) -> Result<()> {
        let blob = blob_for(generation);
        // Converting and marking need the file to themselves.
        let mut ph = Placeholder::options().write_access().exclusive().open(path).context("open")?;
        if is_placeholder {
            ph.update(UpdateOptions::default().mark_in_sync().blob(&blob), None)?;
        } else {
            ph.convert_to_placeholder(ConvertOptions::default().mark_in_sync().blob(blob.clone()), None)?;
        }
        Ok(())
    }

    // ----- keeping folders current ----------------------------------------------------------------

    fn refresh_all(&self) {
        for prefix in self.state.folders() {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            if let Err(e) = self.refresh_folder(&prefix) {
                self.event("problem", None, format!("Couldn't check for changes: {e}"));
                return; // probably offline; try again next round
            }
        }
        self.ok();
    }

    fn refresh_folder(&self, prefix: &str) -> Result<()> {
        let Some(dir) = self.mapping.path_for(prefix) else { return Ok(()) };
        if !dir.is_dir() {
            self.state.forget(prefix)?;
            return Ok(());
        }
        let listing = self.rt.block_on(remote::list(&self.client, &self.bucket.name, prefix))?;
        let mut local = Vec::new();
        for child in std::fs::read_dir(&dir)?.flatten() {
            let name = child.file_name().to_string_lossy().to_string();
            let is_dir = child.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let info = placeholder_info(&child.path());
            local.push(LocalItem {
                name,
                is_dir,
                generation: info.as_ref().and_then(|i| generation_in(i.blob())),
                in_sync: info.as_ref().is_some_and(|i| i.is_in_sync()),
                pinned: info.as_ref().is_some_and(|i| i.pin_state() == PinState::Pinned),
                hydrated: info.as_ref().is_some_and(|i| i.on_disk_data_size() > 0),
            });
        }
        for change in reconcile(&local, &listing) {
            match change {
                Change::Add(entry) => {
                    if placeholder_for(&entry, self.mapping.read_only).create(&dir).is_ok() && !entry.is_dir {
                        self.state.synced(&entry.object, &entry.generation, entry.size)?;
                    }
                }
                Change::Update { entry, download } => {
                    let path = dir.join(&entry.name);
                    let time = file_time(entry.modified);
                    let blob = blob_for(&entry.generation);
                    let updated = Placeholder::options().write_access().exclusive().open(&path).and_then(|mut ph| {
                        ph.update(
                            UpdateOptions::default()
                                .metadata(Metadata::file().size(entry.size).written(time).changed(time))
                                .blob(&blob)
                                .dehydrate()
                                .update_if_in_sync()
                                .mark_in_sync(),
                            None,
                        )?;
                        if download {
                            ph.hydrate(..)?;
                        }
                        Ok(())
                    });
                    if updated.is_ok() {
                        self.state.synced(&entry.object, &entry.generation, entry.size)?;
                    }
                }
                Change::Remove(name) => {
                    let path = dir.join(&name);
                    if path.is_dir() {
                        if self.has_local_changes(&path) {
                            self.queue(path);
                            continue;
                        }
                        let _ = std::fs::remove_dir_all(&path);
                        self.state.forget(&format!("{prefix}{name}/"))?;
                    } else {
                        let _ = std::fs::remove_file(&path);
                        self.state.forget(&format!("{prefix}{name}"))?;
                    }
                }
                Change::KeepLocal(name) => self.queue(dir.join(name)),
            }
        }
        self.state.listed(prefix, now())?;
        Ok(())
    }

    /// Does this folder hold anything made or changed here and not uploaded yet?
    fn has_local_changes(&self, dir: &Path) -> bool {
        walkdir::WalkDir::new(dir).into_iter().flatten().filter(|e| e.file_type().is_file()).any(|e| {
            let name = e.file_name().to_string_lossy();
            !is_temporary(&name) && !placeholder_info(e.path()).is_some_and(|i| i.is_in_sync())
        })
    }

    /// Files made or changed here and not uploaded (or marked in sync) yet.
    fn local_changes(&self) -> Vec<PathBuf> {
        walkdir::WalkDir::new(&self.mapping.path)
            .into_iter()
            .flatten()
            .filter(|e| !is_temporary(&e.file_name().to_string_lossy()))
            .filter(|e| e.file_type().is_file() || (e.file_type().is_dir() && e.depth() > 0))
            .filter(|e| !placeholder_info(e.path()).is_some_and(|i| i.is_in_sync()))
            .map(|e| e.into_path())
            .collect()
    }

    // ----- cache limit -----------------------------------------------------------------------

    fn cached(&self) -> Vec<CachedFile> {
        let mut out = Vec::new();
        for entry in walkdir::WalkDir::new(&self.mapping.path).into_iter().flatten() {
            if !entry.file_type().is_file() {
                continue;
            }
            let Some(info) = placeholder_info(entry.path()) else { continue };
            let size = info.on_disk_data_size().max(0) as u64;
            if size == 0 {
                continue;
            }
            let last_used = self
                .mapping
                .object_for(entry.path(), false)
                .map(|o| self.state.last_used(&o))
                .filter(|t| *t > 0)
                .or_else(|| entry.metadata().ok()?.accessed().ok()?.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs() as i64))
                .unwrap_or(0);
            out.push(CachedFile { path: entry.into_path(), size, last_used, pinned: info.pin_state() == PinState::Pinned, in_sync: info.is_in_sync() });
        }
        out
    }

    /// Let go of downloaded files until the cache is under `limit`; returns the bytes freed.
    fn sweep(&self, limit: u64, grace: i64) -> u64 {
        let files = self.cached();
        let sizes: HashMap<&Path, u64> = files.iter().map(|f| (f.path.as_path(), f.size)).collect();
        let (mut freed, mut released) = (0, 0u64);
        for path in plan_eviction(&files, limit, now(), grace) {
            let done = Placeholder::options()
                .exclusive()
                .write_access()
                .open(&path)
                .and_then(|mut ph| ph.update(UpdateOptions::default().dehydrate().update_if_in_sync(), None).map(|_| ()));
            if done.is_ok() {
                freed += sizes.get(path.as_path()).copied().unwrap_or(0);
                released += 1;
            }
        }
        let used: u64 = files.iter().map(|f| f.size).sum::<u64>().saturating_sub(freed);
        let mut status = self.status.lock().unwrap();
        status.cache_used = used;
        status.cached_files = (files.len() as u64).saturating_sub(released);
        freed
    }
}

struct Filter(Arc<Shared>);

impl SyncFilter for Filter {
    fn fetch_placeholders(&self, request: Request, ticket: ticket::FetchPlaceholders, _info: info::FetchPlaceholders) -> CResult<()> {
        let s = &self.0;
        let dir = request.path();
        let Some(prefix) = s.mapping.object_for(&dir, true) else {
            s.event("problem", Some(&dir), "Windows asked for a folder outside the mapped folder.");
            return Err(CloudErrorKind::NotUnderSyncRoot);
        };
        let listing = match s.rt.block_on(remote::list(&s.client, &s.bucket.name, &prefix)) {
            Ok(listing) => listing,
            Err(e) => {
                s.event("problem", Some(&dir), format!("Couldn't list the folder: {e}"));
                return Err(CloudErrorKind::NetworkUnavailable);
            }
        };
        s.ok();
        let _ = s.state.listed(&prefix, now());
        // Anything already here (made on this computer before the folder was listed) stays.
        let here: HashSet<String> = std::fs::read_dir(&dir).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().to_lowercase()).collect()).unwrap_or_default();
        let mut placeholders: Vec<PlaceholderCreateInfo> = listing
            .entries
            .iter()
            .filter(|e| !here.contains(&e.name.to_lowercase()))
            .inspect(|e| {
                if !e.is_dir {
                    let _ = s.state.synced(&e.object, &e.generation, e.size);
                }
            })
            .map(|e| placeholder_for(e, s.mapping.read_only))
            .collect();
        let count = placeholders.len();
        for batch in placeholders.chunks_mut(500) {
            if let Err(e) = ticket.pass_with_placeholders(batch) {
                s.event("problem", Some(&dir), format!("Couldn't show the folder's contents ({e})."));
                return Err(CloudErrorKind::Unsuccessful);
            }
        }
        s.event("status", Some(&dir), format!("Listed {count} items"));
        Ok(())
    }

    fn fetch_data(&self, request: Request, ticket: ticket::FetchData, info: info::FetchData) -> CResult<()> {
        let s = &self.0;
        let path = request.path();
        let Some(object) = s.mapping.object_for(&path, false) else {
            s.event("problem", Some(&path), "Windows asked for a file outside the mapped folder.");
            return Err(CloudErrorKind::NotUnderSyncRoot);
        };
        let generation = generation_in(request.file_blob()).unwrap_or_default();
        let size = request.file_size();
        let (required, optional) = (info.required_file_range(), info.optional_file_range());
        let start = required.start - required.start % 4096;
        let end = required.end.max(optional.end).min(size);
        let mut offset = start;
        while offset < end {
            let len = CHUNK.min(end - offset);
            let data = match s.rt.block_on(remote::read(&s.client, &s.bucket.name, &object, &generation, offset..offset + len)) {
                Ok(data) => data,
                Err(e) => {
                    s.event("problem", Some(&path), format!("Couldn't download it: {e}"));
                    return Err(CloudErrorKind::NetworkUnavailable);
                }
            };
            if data.is_empty() {
                break;
            }
            if let Err(e) = ticket.write_at(&data, offset) {
                s.event("problem", Some(&path), format!("Couldn't hand the download to Windows ({e})."));
                return Err(CloudErrorKind::Unsuccessful);
            }
            offset += data.len() as u64;
            let _ = ticket.report_progress(size, offset);
        }
        if offset < required.end.min(size) {
            // Shorter than it should be: it changed in the cloud. Show the new version.
            s.event("problem", Some(&path), "It changed in the cloud; open it again in a moment.");
            if let Some(parent) = path.parent().and_then(|p| s.mapping.object_for(p, true)) {
                let _ = s.refresh_folder(&parent);
            }
            return Err(CloudErrorKind::Unsuccessful);
        }
        let _ = s.state.used(&object, now());
        s.cache_dirty.store(true, Ordering::Relaxed);
        s.ok();
        Ok(())
    }

    fn dehydrate(&self, _request: Request, ticket: ticket::Dehydrate, _info: info::Dehydrate) -> CResult<()> {
        ticket.pass().map_err(|_| CloudErrorKind::Unsuccessful)
    }

    fn opened(&self, request: Request, _info: info::Opened) {
        if let Some(object) = self.0.mapping.object_for(&request.path(), false) {
            let _ = self.0.state.used(&object, now());
        }
    }

    fn delete(&self, request: Request, ticket: ticket::Delete, info: info::Delete) -> CResult<()> {
        let s = &self.0;
        let path = request.path();
        let temporary = path.file_name().map(|n| is_temporary(&n.to_string_lossy())).unwrap_or(false);
        if !Shared::from_this_app(&request) && !info.is_undelete() && !temporary {
            s.delete_in_cloud(&path, info.is_directory())?;
        }
        ticket.pass().map_err(|_| CloudErrorKind::Unsuccessful)
    }

    fn rename(&self, request: Request, ticket: ticket::Rename, info: info::Rename) -> CResult<()> {
        let s = &self.0;
        let pass = || ticket.pass().map_err(|_| CloudErrorKind::Unsuccessful);
        if Shared::from_this_app(&request) || !info.source_in_scope() {
            return pass(); // coming in from outside: uploaded once it's here
        }
        let (from, to, is_dir) = (request.path(), info.target_path(), info.is_directory());
        if s.mapping.read_only {
            s.event("problem", Some(&from), "This mapping is read-only.");
            return Err(CloudErrorKind::AccessDenied);
        }
        if !info.target_in_scope() {
            // Moved out of the mapped folder (or to the Recycle Bin): gone from the cloud.
            s.delete_in_cloud(&from, is_dir)?;
            return pass();
        }
        let temporary = |p: &Path| p.file_name().map(|n| is_temporary(&n.to_string_lossy())).unwrap_or(false);
        if !is_dir && (temporary(&from) || temporary(&to)) {
            // Programs saving safely (Word, Excel…) rename the original out of the way first;
            // the cloud copy stays until the new version replaces it.
            return pass();
        }
        let (Some(src), Some(dst)) = (s.mapping.object_for(&from, is_dir), s.mapping.object_for(&to, is_dir)) else {
            s.event("problem", Some(&to), "That name can't be used in the cloud.");
            return Err(CloudErrorKind::InvalidRequest);
        };
        match s.rt.block_on(remote::move_item(&s.client, &s.bucket, &s.state, &src, &dst)) {
            Ok(()) => {
                s.ok();
                pass()
            }
            Err(e) => {
                s.event("problem", Some(&from), format!("Couldn't rename it in the cloud: {e}"));
                Err(CloudErrorKind::Unsuccessful)
            }
        }
    }

    fn state_changed(&self, event: StateWatchEvent) {
        match event {
            StateWatchEvent::Changed(paths) => paths.into_iter().for_each(|p| self.0.queue(p)),
            StateWatchEvent::Stopped(e) => self.0.event("problem", None, format!("Stopped noticing saved files ({e}); restart JetStream to fix it.")),
        }
    }
}

/// Uploads saved files once they've been left alone for a moment, retrying ones that are busy.
fn upload_worker(shared: Arc<Shared>, rx: mpsc::Receiver<PathBuf>) {
    let mut due: HashMap<PathBuf, Instant> = HashMap::new();
    while !shared.stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(path) => {
                due.insert(path, Instant::now() + QUIET);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        while let Ok(path) = rx.try_recv() {
            due.insert(path, Instant::now() + QUIET);
        }
        let ready: Vec<PathBuf> = due.iter().filter(|(_, at)| **at <= Instant::now()).map(|(p, _)| p.clone()).collect();
        for path in ready {
            due.remove(&path);
            if let Err(wait) = shared.settle(&path) {
                due.insert(path, Instant::now() + wait);
            }
        }
        shared.status.lock().unwrap().pending = due.len() as u64;
    }
}

/// Lists open folders again now and then, and keeps the cache under its limit.
fn refresh_worker(shared: Arc<Shared>, poke: mpsc::Receiver<()>) {
    let mut last_refresh = Instant::now();
    let mut last_sweep = Instant::now() - Duration::from_secs(3600);
    while !shared.stop.load(Ordering::Relaxed) {
        let poked = matches!(poke.recv_timeout(Duration::from_secs(5)), Ok(()));
        if poked || last_refresh.elapsed() >= REFRESH {
            shared.refresh_all();
            last_refresh = Instant::now();
        }
        if shared.cache_dirty.swap(false, Ordering::Relaxed) || last_sweep.elapsed() >= Duration::from_secs(600) {
            shared.sweep(shared.mapping.cache_limit, IN_USE_GRACE);
            last_sweep = Instant::now();
        }
    }
}

/// A connected mapping.
pub struct Mounted {
    shared: Arc<Shared>,
    poke: mpsc::Sender<()>,
    connection: Option<Connection<Filter>>,
}

impl Drop for Mounted {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.connection.take(); // disconnects
    }
}

/// All of this app's mappings, connected while it runs.
pub struct Manager {
    rt: tokio::runtime::Runtime,
    events: EventSink,
    mounts: Mutex<HashMap<String, Mounted>>,
}

impl Manager {
    pub fn new(events: EventSink) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).thread_name("jetstream-mount").enable_all().build()?;
        Ok(Self { rt, events, mounts: Mutex::new(HashMap::new()) })
    }

    /// Register (the first time) and connect a mapping, so Explorer can use it.
    pub fn start(&self, mapping: &Mapping, client: GcsClient, state_dir: &Path) -> Result<()> {
        self.stop(&mapping.id);
        let bucket = self.rt.block_on(client.get_bucket(&mapping.bucket)).with_context(|| format!("can't reach gs://{}", mapping.bucket))?;
        std::fs::create_dir_all(&mapping.path).with_context(|| format!("can't make {}", mapping.path.display()))?;
        let id = sync_root_id(mapping)?;
        if !id.is_registered()? {
            let icon = std::env::current_exe().map(|p| format!("{},0", p.display())).unwrap_or_else(|_| "%SystemRoot%\\system32\\imageres.dll,-1043".into());
            let info = SyncRootInfo::default()
                .with_display_name(format!("JetStream – {}", mapping.name))
                .with_icon(icon)
                .with_version(env!("CARGO_PKG_VERSION"))
                .with_hydration_type(HydrationType::Full)
                .with_population_type(PopulationType::Full)
                .with_protection_mode(ProtectionMode::Personal)
                .with_allow_pinning(true)
                .with_path(&mapping.path)?;
            id.register(info).context("Windows didn't accept the folder")?;
        }
        let (tx, rx) = mpsc::channel();
        let (poke, poked) = mpsc::channel();
        let shared = Arc::new(Shared {
            mapping: mapping.clone(),
            client,
            bucket,
            state: State::open(&state_dir.join(format!("{}.db", mapping.id)))?,
            rt: self.rt.handle().clone(),
            events: self.events.clone(),
            changed: Mutex::new(tx),
            status: Mutex::new(MappingStatus { id: mapping.id.clone(), ..Default::default() }),
            stop: AtomicBool::new(false),
            cache_dirty: AtomicBool::new(true),
        });
        let connection = Session::new().connect(&mapping.path, Filter(shared.clone())).context("couldn't connect the folder")?;
        // The top folder is an ordinary folder, not a placeholder, so Windows never asks for
        // its contents: list it now (folders inside it are listed when opened).
        if let Err(e) = shared.refresh_folder(&mapping.prefix) {
            shared.event("problem", None, format!("Couldn't list the folder: {e}"));
        }
        shared.status.lock().unwrap().connected = true;
        {
            let shared = shared.clone();
            std::thread::Builder::new().name("jetstream-mount-upload".into()).spawn(move || upload_worker(shared, rx))?;
        }
        {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("jetstream-mount-refresh".into())
                .spawn(move || {
                    // Catch up on anything saved while JetStream wasn't running.
                    for path in shared.local_changes() {
                        shared.queue(path);
                    }
                    refresh_worker(shared, poked)
                })?;
        }
        if let Some(letter) = mapping.drive_letter {
            if let Err(e) = map_drive(letter, &mapping.path) {
                shared.event("problem", None, format!("Couldn't show it as drive {letter}: ({e})"));
            }
        }
        self.mounts.lock().unwrap().insert(mapping.id.clone(), Mounted { shared, poke, connection: Some(connection) });
        Ok(())
    }

    /// Disconnect a mapping (files already downloaded still open; others don't until it's
    /// connected again).
    pub fn stop(&self, id: &str) {
        if let Some(mounted) = self.mounts.lock().unwrap().remove(id) {
            if let Some(letter) = mounted.shared.mapping.drive_letter {
                let _ = unmap_drive(letter, &mounted.shared.mapping.path);
            }
        }
    }

    pub fn stop_all(&self) {
        let ids: Vec<String> = self.mounts.lock().unwrap().keys().cloned().collect();
        for id in ids {
            self.stop(&id);
        }
    }

    pub fn status(&self, mapping: &Mapping) -> MappingStatus {
        match self.mounts.lock().unwrap().get(&mapping.id) {
            Some(m) => m.shared.status.lock().unwrap().clone(),
            None => MappingStatus { id: mapping.id.clone(), ..Default::default() },
        }
    }

    /// Look for changes in the cloud now.
    pub fn refresh(&self, id: &str) {
        if let Some(m) = self.mounts.lock().unwrap().get(id) {
            let _ = m.poke.send(());
        }
    }

    /// Let go of every downloaded file that isn't pinned, edited or open; returns bytes freed.
    pub fn free_up_space(&self, id: &str) -> Result<u64> {
        let shared = self.mounts.lock().unwrap().get(id).map(|m| m.shared.clone()).ok_or_else(|| anyhow!("not connected"))?;
        Ok(shared.sweep(0, 0))
    }

    /// Work out how much the cache holds now (it's otherwise updated every few minutes).
    pub fn measure(&self, id: &str) {
        let shared = self.mounts.lock().unwrap().get(id).map(|m| m.shared.clone());
        if let Some(shared) = shared {
            shared.sweep(u64::MAX, IN_USE_GRACE);
        }
    }

    /// Files saved here that haven't reached the cloud yet (Unmap would lose them).
    pub fn local_changes(&self, id: &str) -> Vec<PathBuf> {
        self.mounts.lock().unwrap().get(id).map(|m| m.shared.local_changes()).unwrap_or_default()
    }

    /// Unmap: remove the folder and its downloaded copies from this computer (nothing in the
    /// cloud changes), then unregister it from Explorer.
    pub fn remove(&self, mapping: &Mapping) -> Result<()> {
        // Removing the files while still connected: our own deletes don't touch the cloud.
        if self.mounts.lock().unwrap().contains_key(&mapping.id) && mapping.path.exists() {
            remove_contents(&mapping.path);
        }
        self.stop(&mapping.id);
        let id = sync_root_id(mapping)?;
        if id.is_registered().unwrap_or(false) {
            id.unregister().context("Windows didn't let go of the folder")?;
        }
        if mapping.path.exists() {
            std::fs::remove_dir_all(&mapping.path).with_context(|| format!("couldn't remove {}", mapping.path.display()))?;
        }
        Ok(())
    }
}

fn remove_contents(dir: &Path) {
    if let Ok(children) = std::fs::read_dir(dir) {
        for child in children.flatten() {
            let path = child.path();
            let _ = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
        }
    }
}

// ----- drive letters ------------------------------------------------------------------------

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Drive letters in use now.
pub fn used_drive_letters() -> Vec<char> {
    let mask = unsafe { ::windows::Win32::Storage::FileSystem::GetLogicalDrives() };
    (0..26).filter(|i| mask & (1 << i) != 0).map(|i| (b'A' + i as u8) as char).collect()
}

/// Show `path` as drive `letter` (like `subst`; no admin rights needed). Lasts until sign-out,
/// so it's done again each time JetStream starts.
pub fn map_drive(letter: char, path: &Path) -> Result<()> {
    use ::windows::core::PCWSTR;
    use ::windows::Win32::Storage::FileSystem::{DefineDosDeviceW, DEFINE_DOS_DEVICE_FLAGS};
    let letter = letter.to_ascii_uppercase();
    if !letter.is_ascii_uppercase() {
        bail!("not a drive letter");
    }
    let device = wide(&format!("{letter}:"));
    let target = wide(&path.display().to_string());
    if used_drive_letters().contains(&letter) {
        // Ours from an earlier run is fine; anything else isn't.
        let mut buf = vec![0u16; 1024];
        let n = unsafe { ::windows::Win32::Storage::FileSystem::QueryDosDeviceW(PCWSTR(device.as_ptr()), Some(&mut buf)) };
        let current = String::from_utf16_lossy(&buf[..(n as usize).min(buf.len())]);
        let current = current.trim_end_matches('\0').trim_start_matches("\\??\\").to_lowercase();
        if current.split('\0').next() == Some(path.display().to_string().to_lowercase().as_str()) {
            return Ok(());
        }
        bail!("drive {letter}: is already in use");
    }
    unsafe { DefineDosDeviceW(DEFINE_DOS_DEVICE_FLAGS(0), PCWSTR(device.as_ptr()), PCWSTR(target.as_ptr())) }?;
    Ok(())
}

pub fn unmap_drive(letter: char, path: &Path) -> Result<()> {
    use ::windows::core::PCWSTR;
    use ::windows::Win32::Storage::FileSystem::{DefineDosDeviceW, DDD_EXACT_MATCH_ON_REMOVE, DDD_REMOVE_DEFINITION};
    let device = wide(&format!("{}:", letter.to_ascii_uppercase()));
    let target = wide(&path.display().to_string());
    unsafe { DefineDosDeviceW(DDD_REMOVE_DEFINITION | DDD_EXACT_MATCH_ON_REMOVE, PCWSTR(device.as_ptr()), PCWSTR(target.as_ptr())) }?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates_for_conflict_names() {
        let d = super::today();
        assert_eq!(d.len(), 10);
        assert!(d.starts_with("20"));
    }
}
