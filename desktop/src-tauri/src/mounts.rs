//! "Map in Explorer" commands: map a bucket or folder as a folder in Explorer (Windows), list
//! mappings with their status, free up space, and unmap. The work is in
//! `jetstream_transfer::mount`; mappings reconnect each time the app starts.
//!
//! On other systems the commands exist (so the UI can ask) but report it isn't available.

use std::path::PathBuf;

use jetstream_transfer::mount::{self, Mapping, MappingStatus};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager as _};

use crate::{data_dir, Core};

/// Where mapped folders go: "JetStream Cloud" in the person's profile, next to OneDrive.
fn cloud_root() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join("JetStream Cloud")
}

fn state_dir() -> PathBuf {
    data_dir().join("mapped-buckets")
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// The app's mappings, connected while it runs.
#[derive(Default)]
pub struct Mounts {
    /// Serializes changes to the saved list.
    edit: std::sync::Mutex<()>,
    #[cfg(windows)]
    manager: std::sync::OnceLock<mount::cloudfiles::Manager>,
    /// Why a mapping couldn't connect, by id (cleared once it does).
    failed: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

#[derive(Serialize)]
pub struct MappingView {
    #[serde(flatten)]
    mapping: Mapping,
    status: MappingStatus,
}

#[derive(Serialize)]
pub struct MountInfo {
    /// This system can map buckets (Windows 10 1709 or later).
    supported: bool,
    /// Where new mappings go.
    root: String,
    mappings: Vec<MappingView>,
    /// A free drive letter to suggest, and all the free ones (Z: first).
    free_letter: Option<char>,
    free_letters: Vec<char>,
}

/// What the Map sheet needs to know about a bucket before mapping it.
#[derive(Serialize)]
pub struct MountCheck {
    can_write: bool,
    /// Days deleted files are kept (0: deletes are permanent).
    soft_delete_days: u64,
    /// Where it would go.
    path: String,
    /// Already mapped (that mapping's id).
    existing: Option<String>,
}

#[derive(Deserialize)]
pub struct MapRequest {
    bucket: String,
    #[serde(default)]
    prefix: String,
    name: String,
    #[serde(default)]
    read_only: bool,
    cache_limit: Option<u64>,
    #[serde(default)]
    permanent_deletes_ok: bool,
    drive_letter: Option<char>,
    #[serde(default)]
    open: bool,
}

#[derive(Serialize)]
pub struct UnmapResult {
    removed: bool,
    /// Files saved here that haven't uploaded yet (Unmap was not done: ask first).
    pending: Vec<String>,
}

#[cfg(windows)]
fn manager(app: &AppHandle) -> Result<&mount::cloudfiles::Manager, String> {
    let mounts = app.state::<Mounts>().inner();
    if let Some(m) = mounts.manager.get() {
        return Ok(m);
    }
    let emitter = app.clone();
    let events: mount::cloudfiles::EventSink = std::sync::Arc::new(move |event| {
        use tauri::Emitter;
        let _ = emitter.emit("mount-event", event);
    });
    let created = mount::cloudfiles::Manager::new(events).map_err(|e| format!("{e:#}"))?;
    let _ = mounts.manager.set(created);
    Ok(mounts.manager.get().unwrap())
}

fn supported() -> bool {
    #[cfg(windows)]
    {
        mount::cloudfiles::supported()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

const NOT_HERE: &str = "Mapping buckets into Explorer is only available on Windows.";

fn status_of(app: &AppHandle, mapping: &Mapping) -> MappingStatus {
    #[cfg(windows)]
    if let Ok(m) = manager(app) {
        let status = m.status(mapping);
        if status.connected {
            return status;
        }
    }
    let problem = app.state::<Mounts>().failed.lock().unwrap().get(&mapping.id).cloned();
    MappingStatus { id: mapping.id.clone(), problem, ..Default::default() }
}

fn view(app: &AppHandle, mapping: Mapping) -> MappingView {
    let status = status_of(app, &mapping);
    MappingView { mapping, status }
}

fn find(id: &str) -> Result<Mapping, String> {
    mount::load(&data_dir()).into_iter().find(|m| m.id == id).ok_or_else(|| "That mapping no longer exists.".to_string())
}

fn used_letters() -> Vec<char> {
    #[cfg(windows)]
    {
        mount::cloudfiles::used_drive_letters()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn mount_info(app: AppHandle) -> Result<MountInfo, String> {
    blocking(move || {
        let mappings: Vec<MappingView> = mount::load(&data_dir()).into_iter().map(|m| view(&app, m)).collect();
        let mut used = used_letters();
        used.extend(mappings.iter().filter_map(|m| m.mapping.drive_letter));
        let free_letters: Vec<char> = ('D'..='Z').rev().filter(|c| !used.contains(c)).collect();
        Ok(MountInfo { supported: supported(), root: cloud_root().display().to_string(), mappings, free_letter: mount::free_drive_letter(&used), free_letters })
    })
    .await
}

#[tauri::command]
pub async fn mount_check(core: tauri::State<'_, Core>, bucket: String, prefix: String, name: String) -> Result<MountCheck, String> {
    let client = core.client()?;
    let bucket = bucket.trim().to_string();
    let prefix = jetstream_transfer::browse::folder_prefix(&prefix);
    let info = client.get_bucket(&bucket).await.map_err(|e| format!("{e:#}"))?;
    let can_write = mount::remote::can_write(&client, &bucket).await;
    let existing_list = mount::load(&data_dir());
    let existing = existing_list.iter().find(|m| m.bucket == bucket && m.prefix == prefix).map(|m| m.id.clone());
    let path = mount::new_path(&cloud_root(), &name, &existing_list).map(|p| p.display().to_string()).unwrap_or_default();
    Ok(MountCheck { can_write, soft_delete_days: info.soft_delete_seconds / 86_400, path, existing })
}

#[tauri::command]
pub async fn mount_add(app: AppHandle, request: MapRequest) -> Result<MappingView, String> {
    if !supported() {
        return Err(NOT_HERE.into());
    }
    let client = app.state::<Core>().client()?;
    blocking(move || {
        let mounts = app.state::<Mounts>();
        let _edit = mounts.edit.lock().unwrap();
        let mut list = mount::load(&data_dir());
        let prefix = jetstream_transfer::browse::folder_prefix(&request.prefix);
        if list.iter().any(|m| m.bucket == request.bucket && m.prefix == prefix) {
            return Err("That's already mapped.".into());
        }
        let name = mount::clean_folder_name(&request.name);
        let path = mount::new_path(&cloud_root(), &name, &list).map_err(|e| format!("{e:#}"))?;
        let mapping = Mapping {
            id: mount::new_id(&request.bucket, &prefix, &list),
            name,
            bucket: request.bucket.trim().to_string(),
            prefix,
            path,
            read_only: request.read_only,
            cache_limit: request.cache_limit.unwrap_or(mount::DEFAULT_CACHE_LIMIT).max(mount::MIN_CACHE_LIMIT),
            permanent_deletes_ok: request.permanent_deletes_ok,
            drive_letter: request.drive_letter.map(|c| c.to_ascii_uppercase()),
            created: now(),
        };
        #[cfg(windows)]
        manager(&app)?.start(&mapping, client, &state_dir()).map_err(|e| format!("{e:#}"))?;
        #[cfg(not(windows))]
        let _ = client;
        list.push(mapping.clone());
        mount::save(&data_dir(), &list).map_err(|e| format!("{e:#}"))?;
        if request.open {
            open_folder(&app, &mapping);
        }
        Ok(view(&app, mapping))
    })
    .await
}

fn open_folder(app: &AppHandle, mapping: &Mapping) {
    use tauri_plugin_opener::OpenerExt;
    let target = match mapping.drive_letter {
        Some(letter) => format!("{letter}:\\"),
        None => mapping.path.display().to_string(),
    };
    let _ = app.opener().open_path(target, None::<&str>);
}

/// Open a mapping in Explorer, or with `prefix`, that folder inside it.
#[tauri::command]
pub async fn mount_open(app: AppHandle, id: String, prefix: Option<String>) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let mapping = find(&id)?;
    let inner = prefix.map(|p| jetstream_transfer::browse::folder_prefix(&p)).filter(|p| p != &mapping.prefix).and_then(|p| mapping.path_for(&p));
    match inner {
        Some(path) if path.is_dir() => app.opener().open_path(path.display().to_string(), None::<&str>).map_err(|e| e.to_string()),
        _ => {
            open_folder(&app, &mapping);
            Ok(())
        }
    }
}

#[tauri::command]
pub async fn mount_free_space(app: AppHandle, id: String) -> Result<u64, String> {
    blocking(move || {
        #[cfg(windows)]
        {
            manager(&app)?.free_up_space(&id).map_err(|e| format!("{e:#}"))
        }
        #[cfg(not(windows))]
        {
            let _ = (app, id);
            Err(NOT_HERE.to_string())
        }
    })
    .await
}

#[tauri::command]
pub async fn mount_refresh(app: AppHandle, id: String) -> Result<(), String> {
    blocking(move || {
        #[cfg(windows)]
        {
            let m = manager(&app)?;
            m.refresh(&id);
            m.measure(&id);
        }
        let _ = (&app, &id);
        Ok(())
    })
    .await
}

/// Change a mapping's cache limit or drive letter (`drive_letter: ""` removes it).
#[tauri::command]
pub async fn mount_update(app: AppHandle, id: String, cache_limit: Option<u64>, drive_letter: Option<String>) -> Result<MappingView, String> {
    let client = app.state::<Core>().client()?;
    blocking(move || {
        let mounts = app.state::<Mounts>();
        let _edit = mounts.edit.lock().unwrap();
        let mut list = mount::load(&data_dir());
        let at = list.iter().position(|m| m.id == id).ok_or("That mapping no longer exists.")?;
        if let Some(limit) = cache_limit {
            list[at].cache_limit = limit.max(mount::MIN_CACHE_LIMIT);
        }
        if let Some(letter) = drive_letter {
            let letter = letter.trim().chars().next().map(|c| c.to_ascii_uppercase());
            if letter.is_some() && list.iter().any(|m| m.id != id && m.drive_letter == letter) {
                return Err("Another mapping uses that drive letter.".into());
            }
            list[at].drive_letter = letter;
        }
        let mapping = list[at].clone();
        #[cfg(windows)]
        {
            // Reconnect with the new settings (stopping removes the old drive letter).
            manager(&app)?.start(&mapping, client, &state_dir()).map_err(|e| format!("{e:#}"))?;
        }
        #[cfg(not(windows))]
        let _ = client;
        mount::save(&data_dir(), &list).map_err(|e| format!("{e:#}"))?;
        Ok(view(&app, mapping))
    })
    .await
}

/// Unmap: the folder and its downloaded copies leave this computer; the cloud is unchanged.
/// Without `force`, files saved here and not uploaded yet stop it (and are listed).
#[tauri::command]
pub async fn mount_remove(app: AppHandle, id: String, force: bool) -> Result<UnmapResult, String> {
    blocking(move || {
        let mapping = find(&id)?;
        #[cfg(windows)]
        {
            let m = manager(&app)?;
            if !force {
                let pending: Vec<String> = m.local_changes(&id).iter().map(|p| p.display().to_string()).collect();
                if !pending.is_empty() {
                    return Ok(UnmapResult { removed: false, pending });
                }
            }
            m.remove(&mapping).map_err(|e| format!("{e:#}"))?;
        }
        let _ = force;
        let mounts = app.state::<Mounts>();
        let _edit = mounts.edit.lock().unwrap();
        let list: Vec<Mapping> = mount::load(&data_dir()).into_iter().filter(|m| m.id != id).collect();
        mount::save(&data_dir(), &list).map_err(|e| format!("{e:#}"))?;
        let _ = std::fs::remove_file(state_dir().join(format!("{}.db", mapping.id)));
        Ok(UnmapResult { removed: true, pending: Vec::new() })
    })
    .await
}

/// Connect the saved mappings (at start). A mapping that can't connect yet (offline, signed
/// out) is tried again every minute.
pub fn start_all(app: &AppHandle) {
    if !supported() {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        #[cfg(windows)]
        {
            let mut waiting: Vec<Mapping> = mount::load(&data_dir());
            while !waiting.is_empty() {
                let Ok(m) = manager(&app) else { return };
                let mounts = app.state::<Mounts>();
                waiting.retain(|mapping| {
                    let result = app.state::<Core>().client().and_then(|client| m.start(mapping, client, &state_dir()).map_err(|e| format!("{e:#}")));
                    let mut failed = mounts.failed.lock().unwrap();
                    match result {
                        Ok(()) => {
                            failed.remove(&mapping.id);
                            false
                        }
                        Err(why) => {
                            failed.insert(mapping.id.clone(), format!("Not connected: {why}. Trying again every minute."));
                            true
                        }
                    }
                });
                if !waiting.is_empty() {
                    std::thread::sleep(std::time::Duration::from_secs(60));
                    // Skip mappings removed meanwhile.
                    let saved: Vec<String> = mount::load(&data_dir()).into_iter().map(|m| m.id).collect();
                    waiting.retain(|m| saved.contains(&m.id));
                }
            }
        }
        let _ = app;
    });
}

/// Disconnect everything at exit (and remove drive letters).
pub fn stop_all(app: &AppHandle) {
    #[cfg(windows)]
    if let Some(m) = app.state::<Mounts>().manager.get() {
        m.stop_all();
    }
    let _ = app;
}
