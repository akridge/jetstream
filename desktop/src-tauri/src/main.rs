// JetStream desktop shell.
//
// Starts the bundled JetStream server (a PyInstaller sidecar) on a private localhost
// port and reports its status to the desktop UI (Svelte, in ../app), which talks to the
// server's HTTP API for jobs and presets. Cloud Storage browsing and file management, and
// local folder analysis, run in-process in the Rust core (../transfer). The original web pages stay
// available in a separate "classic" window. A tray icon keeps uploads running when the
// window is closed.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod mounts;

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jetstream_transfer::audit::{self, AuditProgress, AuditReport};
use jetstream_transfer::auth::TokenProvider;
use jetstream_transfer::browse::{self, FolderTotals, Listing};
use jetstream_transfer::compare::{self, CompareReport};
use jetstream_transfer::catalog;
use jetstream_transfer::details;
use jetstream_transfer::localops;
use jetstream_transfer::receipt;
use jetstream_transfer::manifest::{default_data_dir, Manifest};
use jetstream_transfer::throttle::Throttle;
use jetstream_transfer::thumbs;
use jetstream_transfer::fileops::{self, BucketAccess, DeletedPage, Item, OpProgress, OpResult, Plan, PlanSummary, Undo};
use jetstream_transfer::gcs::GcsClient;
use jetstream_transfer::scan::{self, ScanOptions, ScanProgress, ScanReport};
use serde::{Deserialize, Serialize};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, Url, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_shell::process::{CommandChild, CommandEvent};
use tauri_plugin_shell::ShellExt;

const SERVER_START_TIMEOUT: Duration = Duration::from_secs(120);
const LOG_LINES: usize = 200;

/// Origins the desktop UI is served from (they differ by platform).
const APP_ORIGINS: &str = "tauri://localhost,http://tauri.localhost,https://tauri.localhost,http://localhost:5173";

#[derive(Clone, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Starting,
    Ready,
    Failed,
}

#[derive(Clone, Serialize)]
struct ServerStatus {
    phase: Phase,
    port: Option<u16>,
    message: Option<String>,
}

struct Server {
    child: Mutex<Option<CommandChild>>,
    log: Mutex<VecDeque<String>>,
    status: Mutex<ServerStatus>,
    exited: AtomicBool,
    tray_hint_shown: AtomicBool,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            child: Mutex::new(None),
            log: Mutex::new(VecDeque::new()),
            status: Mutex::new(ServerStatus { phase: Phase::Starting, port: None, message: None }),
            exited: AtomicBool::new(false),
            tray_hint_shown: AtomicBool::new(false),
        }
    }
}

impl Server {
    fn push_log(&self, line: String) {
        let mut log = self.log.lock().unwrap();
        if log.len() >= LOG_LINES {
            log.pop_front();
        }
        log.push_back(line);
    }

    fn log_text(&self) -> String {
        self.log.lock().unwrap().iter().cloned().collect::<Vec<_>>().join("\n")
    }

    fn stop(&self) {
        if let Some(child) = self.child.lock().unwrap().take() {
            let _ = child.kill();
        }
    }

    fn port(&self) -> Option<u16> {
        self.status.lock().unwrap().port
    }
}

fn set_status(app: &AppHandle, phase: Phase, message: Option<String>) {
    let server = app.state::<Server>();
    let status = {
        let mut status = server.status.lock().unwrap();
        status.phase = phase;
        status.message = message;
        status.clone()
    };
    let _ = app.emit("server-status", status);
}

/// Versions of the desktop app and its upload engine, with the CI build number and commit.
#[derive(Serialize)]
struct AppInfo {
    version: String,
    build: String,
    commit: String,
    engine: String,
    portable: bool,
}

#[tauri::command]
fn app_info(app: AppHandle) -> AppInfo {
    AppInfo {
        version: app.package_info().version.to_string(),
        build: jetstream_transfer::BUILD_NUMBER.to_string(),
        commit: jetstream_transfer::COMMIT.to_string(),
        engine: jetstream_transfer::VERSION_TEXT.to_string(),
        portable: portable_data_dir().is_some(),
    }
}

/// A newer JetStream Desktop on GitHub, if there is one (None when up to date, offline, or
/// nothing is published). Never downloads anything.
#[tauri::command]
async fn check_update(app: AppHandle) -> Option<jetstream_transfer::update::UpdateInfo> {
    let current = app.package_info().version.to_string();
    jetstream_transfer::update::check(&current, None).await.ok().flatten()
}

/// Current server status, polled by the UI on load (events cover later changes).
#[tauri::command]
fn server_status(app: AppHandle) -> ServerStatus {
    app.state::<Server>().status.lock().unwrap().clone()
}

/// Last lines of server output, shown when startup fails.
#[tauri::command]
fn server_log(app: AppHandle) -> String {
    app.state::<Server>().log_text()
}

/// Open one of the original web pages (e.g. "static/cloud.html") in the classic window.
#[tauri::command]
fn open_classic(app: AppHandle, path: String) -> Result<(), String> {
    let port = app.state::<Server>().port().ok_or("JetStream is still starting")?;
    let path = path.trim_start_matches('/');
    let url = Url::parse(&format!("http://127.0.0.1:{port}/{path}")).map_err(|e| e.to_string())?;
    if let Some(window) = app.get_webview_window("classic") {
        window.navigate(url).map_err(|e| e.to_string())?;
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        return Ok(());
    }
    WebviewWindowBuilder::new(&app, "classic", WebviewUrl::External(url))
        .title("JetStream — Classic pages")
        .inner_size(1300.0, 900.0)
        .min_inner_size(900.0, 600.0)
        .build()
        .map_err(|e| e.to_string())?;
    Ok(())
}

// ----- Rust core: Cloud Storage browsing and local folder analysis ---------------------------

/// Cloud Storage client and running folder scans, shared by the core commands.
#[derive(Default)]
struct Core {
    client: Mutex<Option<GcsClient>>,
    scans: Mutex<HashMap<String, Arc<ScanProgress>>>,
    audits: Mutex<HashMap<String, Arc<AuditProgress>>>,
    /// Planned (not yet run) file operations, by operation id.
    plans: Mutex<HashMap<String, (Plan, bool)>>,
    /// Planned "Fix file details" runs, by operation id.
    fix_plans: Mutex<HashMap<String, details::FixPlan>>,
    /// Running file operations, for cancelling.
    running: Mutex<HashMap<String, Arc<OpProgress>>>,
    /// How to undo finished operations (with the bucket's soft-delete setting).
    undos: Mutex<HashMap<String, (Undo, bool)>>,
    /// Speed limit for downloads and file uploads run in the app.
    throttle: Arc<Throttle>,
    /// Watches synced folders for changes (see `watch_folders`).
    watcher: Mutex<Option<notify::RecommendedWatcher>>,
    /// Thumbnail cache for the cloud browser (opened on first use).
    thumbs: std::sync::OnceLock<Arc<thumbs::ThumbCache>>,
    /// Thumbnails made at once, whatever the UI asks for.
    thumb_slots: ThumbSlots,
    /// Catalog listings (and their latest grouping) by operation id, newest last; a few are
    /// kept so regrouping and exporting don't list the bucket again.
    catalogs: Mutex<Vec<KeptCatalog>>,
}

/// A catalog's operation id, its listing, and its latest grouping.
type KeptCatalog = (String, Arc<catalog::Listing>, Option<catalog::Catalog>);

struct ThumbSlots(Arc<tokio::sync::Semaphore>);

impl Default for ThumbSlots {
    fn default() -> Self {
        Self(Arc::new(tokio::sync::Semaphore::new(4)))
    }
}

impl Core {
    /// Reuse one client (it caches the access token); recreated after errors so a new
    /// sign-in is picked up.
    fn client(&self) -> Result<GcsClient, String> {
        let mut slot = self.client.lock().unwrap();
        if let Some(client) = slot.as_ref() {
            return Ok(client.clone());
        }
        let http = GcsClient::http_client();
        let auth = TokenProvider::from_environment(http.clone()).map_err(|e| format!("{e:#}"))?;
        let client = GcsClient::new(http, Arc::new(auth));
        *slot = Some(client.clone());
        Ok(client)
    }

    fn reset_client(&self) {
        *self.client.lock().unwrap() = None;
    }
}

#[tauri::command]
async fn list_folder(
    core: tauri::State<'_, Core>,
    bucket: String,
    prefix: String,
    page_token: Option<String>,
    include_folders: Option<bool>,
) -> Result<Listing, String> {
    let client = core.client()?;
    let include_folders = include_folders.unwrap_or(false);
    browse::list_folder(&client, bucket.trim(), &prefix, page_token.as_deref(), 500, include_folders).await.map_err(|e| {
        core.reset_client();
        format!("{e:#}")
    })
}

#[tauri::command]
async fn folder_totals(core: tauri::State<'_, Core>, bucket: String, prefix: String) -> Result<FolderTotals, String> {
    let client = core.client()?;
    browse::folder_totals(&client, bucket.trim(), &prefix, 2_000_000).await.map_err(|e| {
        core.reset_client();
        format!("{e:#}")
    })
}

#[derive(Clone, Serialize)]
struct ScanTick {
    scan_id: String,
    files: u64,
    bytes: u64,
}

/// Analyze a local folder; emits "scan-progress" while running.
#[tauri::command]
async fn scan_folder(app: AppHandle, core: tauri::State<'_, Core>, path: String, scan_id: String) -> Result<ScanReport, String> {
    let progress = Arc::new(ScanProgress::default());
    core.scans.lock().unwrap().insert(scan_id.clone(), progress.clone());

    let done = Arc::new(AtomicBool::new(false));
    let (tick_app, tick_progress, tick_done, tick_id) = (app.clone(), progress.clone(), done.clone(), scan_id.clone());
    std::thread::spawn(move || {
        while !tick_done.load(Ordering::Relaxed) {
            let _ = tick_app.emit(
                "scan-progress",
                ScanTick {
                    scan_id: tick_id.clone(),
                    files: tick_progress.files.load(Ordering::Relaxed),
                    bytes: tick_progress.bytes.load(Ordering::Relaxed),
                },
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    });

    let scan_progress = progress.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        scan::scan_folder(std::path::Path::new(&path), &ScanOptions::default(), &scan_progress)
    })
    .await;
    done.store(true, Ordering::Relaxed);
    core.scans.lock().unwrap().remove(&scan_id);
    result.map_err(|e| e.to_string())?.map_err(|e| format!("{e:#}"))
}

#[tauri::command]
fn cancel_scan(core: tauri::State<'_, Core>, scan_id: String) {
    if let Some(progress) = core.scans.lock().unwrap().get(&scan_id) {
        progress.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Serialize)]
struct AuditTick {
    audit_id: String,
    scanned: u64,
    found: u64,
}

#[tauri::command]
fn default_junk_patterns() -> Vec<String> {
    audit::DEFAULT_PATTERNS.iter().map(|p| p.to_string()).collect()
}

/// Find junk objects under gs://bucket/prefix (read-only); emits "audit-progress".
#[tauri::command]
async fn audit_bucket(
    app: AppHandle,
    core: tauri::State<'_, Core>,
    bucket: String,
    prefix: String,
    patterns: Vec<String>,
    audit_id: String,
) -> Result<AuditReport, String> {
    let client = core.client()?;
    let progress = Arc::new(AuditProgress::default());
    core.audits.lock().unwrap().insert(audit_id.clone(), progress.clone());

    let done = Arc::new(AtomicBool::new(false));
    let (tick_app, tick_progress, tick_done, tick_id) = (app.clone(), progress.clone(), done.clone(), audit_id.clone());
    std::thread::spawn(move || {
        while !tick_done.load(Ordering::Relaxed) {
            let _ = tick_app.emit(
                "audit-progress",
                AuditTick {
                    audit_id: tick_id.clone(),
                    scanned: tick_progress.scanned.load(Ordering::Relaxed),
                    found: tick_progress.found.load(Ordering::Relaxed),
                },
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    });

    let result = audit::audit_bucket(&client, bucket.trim(), &prefix, &patterns, 0, 20_000, &progress).await;
    done.store(true, Ordering::Relaxed);
    core.audits.lock().unwrap().remove(&audit_id);
    result.map_err(|e| {
        core.reset_client();
        format!("{e:#}")
    })
}

#[tauri::command]
fn cancel_audit(core: tauri::State<'_, Core>, audit_id: String) {
    if let Some(progress) = core.audits.lock().unwrap().get(&audit_id) {
        progress.cancel.store(true, Ordering::Relaxed);
    }
}

// ----- Cloud file manager ------------------------------------------------------------------

/// Bucket settings (soft delete, hierarchical namespace, ...) and the user's permissions.
#[tauri::command]
async fn bucket_access(core: tauri::State<'_, Core>, bucket: String) -> Result<BucketAccess, String> {
    Ok(fileops::bucket_access(&core.client()?, bucket.trim()).await)
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
enum OpRequest {
    Copy { bucket: String, paths: Vec<String>, dst_bucket: String, dst_prefix: String },
    Move { bucket: String, paths: Vec<String>, dst_bucket: String, dst_prefix: String },
    Rename { bucket: String, path: String, new_name: String },
    Delete { bucket: String, paths: Vec<String> },
}

#[derive(Serialize)]
struct PlannedOp {
    #[serde(flatten)]
    summary: PlanSummary,
    soft_delete_seconds: u64,
}

fn items(paths: &[String]) -> Vec<Item> {
    paths.iter().map(|p| Item { path: p.clone() }).collect()
}

/// Work out what an operation will do (objects, clashes, fees) without changing anything.
/// Run it with `run_cloud_op` using the same id.
#[tauri::command]
async fn plan_cloud_op(core: tauri::State<'_, Core>, op_id: String, request: OpRequest) -> Result<PlannedOp, String> {
    let client = core.client()?;
    let bucket_name = match &request {
        OpRequest::Copy { bucket, .. } | OpRequest::Move { bucket, .. } | OpRequest::Rename { bucket, .. } | OpRequest::Delete { bucket, .. } => {
            bucket.trim().to_string()
        }
    };
    let source = fileops::bucket_access(&client, &bucket_name).await.bucket;
    let plan = match &request {
        OpRequest::Copy { paths, dst_bucket, dst_prefix, .. } => {
            fileops::plan_transfer(&client, &source, &items(paths), dst_bucket.trim(), dst_prefix, None, false).await
        }
        OpRequest::Move { paths, dst_bucket, dst_prefix, .. } => {
            fileops::plan_transfer(&client, &source, &items(paths), dst_bucket.trim(), dst_prefix, None, true).await
        }
        OpRequest::Rename { path, new_name, .. } => {
            let parent = path.trim_end_matches('/').rsplit_once('/').map(|(p, _)| format!("{p}/")).unwrap_or_default();
            fileops::plan_transfer(&client, &source, &[Item { path: path.clone() }], &bucket_name, &parent, Some(new_name), true).await
        }
        OpRequest::Delete { paths, .. } => fileops::plan_delete(&client, &source, &items(paths)).await,
    }
    .map_err(|e| format!("{e:#}"))?;
    let planned = PlannedOp { summary: plan.summary.clone(), soft_delete_seconds: source.soft_delete_seconds };
    core.plans.lock().unwrap().insert(op_id, (plan, source.soft_delete_seconds > 0));
    Ok(planned)
}

#[derive(Clone, Serialize)]
struct OpTick {
    op_id: String,
    total: u64,
    done: u64,
    skipped: u64,
    failed: u64,
    bytes: u64,
    stage: u64,
}

/// Run an operation with progress ticks ("cloud-op-progress") and cancellation by `op_id`.
async fn track<T, F, Fut>(app: &AppHandle, core: &Core, op_id: &str, work: F) -> Result<T, String>
where
    F: FnOnce(Arc<OpProgress>) -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let progress = Arc::new(OpProgress::default());
    core.running.lock().unwrap().insert(op_id.to_string(), progress.clone());
    let finished = Arc::new(AtomicBool::new(false));
    let (tick_app, tick_progress, tick_done, tick_id) = (app.clone(), progress.clone(), finished.clone(), op_id.to_string());
    std::thread::spawn(move || {
        while !tick_done.load(Ordering::Relaxed) {
            let _ = tick_app.emit(
                "cloud-op-progress",
                OpTick {
                    op_id: tick_id.clone(),
                    total: tick_progress.total.load(Ordering::Relaxed),
                    done: tick_progress.done.load(Ordering::Relaxed),
                    skipped: tick_progress.skipped.load(Ordering::Relaxed),
                    failed: tick_progress.failed.load(Ordering::Relaxed),
                    bytes: tick_progress.bytes.load(Ordering::Relaxed),
                    stage: tick_progress.stage.load(Ordering::Relaxed),
                },
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    });
    let result = work(progress).await;
    finished.store(true, Ordering::Relaxed);
    core.running.lock().unwrap().remove(op_id);
    result
}

async fn run_with_progress(app: &AppHandle, core: &Core, op_id: &str, plan: &Plan, soft_delete: bool) -> Result<OpResult, String> {
    let client = core.client()?;
    let result = track(app, core, op_id, |progress| async move { Ok(fileops::run(&client, plan, soft_delete, &progress).await) }).await?;
    if let Some(undo) = &result.undo {
        core.undos.lock().unwrap().insert(op_id.to_string(), (undo.clone(), soft_delete));
    }
    Ok(result)
}

/// Download files and folders into a folder on this computer (checked; never replaces files).
#[tauri::command]
async fn download_cloud(
    app: AppHandle,
    core: tauri::State<'_, Core>,
    op_id: String,
    bucket: String,
    paths: Vec<String>,
    dest_dir: String,
) -> Result<OpResult, String> {
    let client = core.client()?;
    let throttle = core.throttle.clone();
    track(&app, &core, &op_id, |progress| async move {
        localops::download(&client, bucket.trim(), &items(&paths), std::path::Path::new(&dest_dir), &throttle, &progress)
            .await
            .map_err(|e| format!("{e:#}"))
    })
    .await
}

/// Upload individual files into gs://bucket/prefix/ (existing objects are left alone).
#[tauri::command]
async fn upload_local_files(
    app: AppHandle,
    core: tauri::State<'_, Core>,
    op_id: String,
    bucket: String,
    prefix: String,
    files: Vec<String>,
) -> Result<OpResult, String> {
    let client = core.client()?;
    let throttle = core.throttle.clone();
    let files: Vec<std::path::PathBuf> = files.into_iter().map(std::path::PathBuf::from).collect();
    track(&app, &core, &op_id, |progress| async move {
        localops::upload_files(&client, &files, bucket.trim(), &prefix, &throttle, &progress).await.map_err(|e| format!("{e:#}"))
    })
    .await
}

/// Speed limit for transfers run by the app itself (downloads, file uploads), in Mbit/s.
#[tauri::command]
fn set_transfer_limit(core: tauri::State<'_, Core>, max_mbps: f64) {
    core.throttle.set_rate(jetstream_transfer::throttle::mbps_to_bytes(max_mbps));
}

/// Which dropped paths are folders (uploaded as sync jobs) and which are files.
#[tauri::command]
fn classify_paths(paths: Vec<String>) -> Vec<(String, bool)> {
    paths.into_iter().map(|p| {
        let is_dir = std::path::Path::new(&p).is_dir();
        (p, is_dir)
    }).collect()
}

/// Run a planned operation; emits "cloud-op-progress".
#[tauri::command]
async fn run_cloud_op(app: AppHandle, core: tauri::State<'_, Core>, op_id: String) -> Result<OpResult, String> {
    let (plan, soft_delete) = core.plans.lock().unwrap().remove(&op_id).ok_or("This operation was already run or has expired; plan it again.")?;
    run_with_progress(&app, &core, &op_id, &plan, soft_delete).await
}

/// Reverse a finished operation (as a new operation, `new_op_id`).
#[tauri::command]
async fn undo_cloud_op(app: AppHandle, core: tauri::State<'_, Core>, op_id: String, new_op_id: String) -> Result<OpResult, String> {
    let (undo, soft_delete) = core.undos.lock().unwrap().remove(&op_id).ok_or("Nothing to undo")?;
    run_with_progress(&app, &core, &new_op_id, &fileops::plan_undo(&undo), soft_delete).await
}

#[tauri::command]
fn cancel_cloud_op(core: tauri::State<'_, Core>, op_id: String) {
    core.plans.lock().unwrap().remove(&op_id);
    if let Some(progress) = core.running.lock().unwrap().get(&op_id) {
        progress.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Deserialize)]
struct DeletedObject {
    name: String,
    generation: String,
}

/// Bring back soft-deleted objects; a live object with the same name is never replaced.
#[tauri::command]
async fn restore_objects(
    app: AppHandle,
    core: tauri::State<'_, Core>,
    op_id: String,
    bucket: String,
    objects: Vec<DeletedObject>,
) -> Result<OpResult, String> {
    let pairs: Vec<(String, String)> = objects.into_iter().map(|o| (o.name, o.generation)).collect();
    run_with_progress(&app, &core, &op_id, &fileops::plan_restore(bucket.trim(), &pairs), true).await
}

/// Soft-deleted objects under a folder (recursively).
#[tauri::command]
async fn list_deleted(core: tauri::State<'_, Core>, bucket: String, prefix: String, page_token: Option<String>) -> Result<DeletedPage, String> {
    fileops::list_deleted(&core.client()?, bucket.trim(), &prefix, page_token.as_deref()).await.map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn new_folder(core: tauri::State<'_, Core>, bucket: String, parent: String, name: String) -> Result<String, String> {
    let client = core.client()?;
    let source = fileops::bucket_access(&client, bucket.trim()).await.bucket;
    fileops::new_folder(&client, &source, &parent, &name).await.map_err(|e| format!("{e:#}"))
}

fn data_dir() -> std::path::PathBuf {
    portable_data_dir().unwrap_or_else(default_data_dir)
}

fn receipts_dir(folder_name: &str) -> std::path::PathBuf {
    data_dir().join("receipts").join(receipt::slug(folder_name))
}

#[derive(Serialize)]
struct ReceiptSummary {
    result: String,
    totals: serde_json::Value,
    finished_at: String,
    destination: String,
    csv: String,
    json: String,
    /// The receipt's copy next to the data, when one was saved.
    cloud_copy: Option<String>,
}

/// Check a synced folder file by file against the cloud and save a receipt (CSV + JSON) in the
/// data folder, optionally with a copy at gs://destination/_jetstream/receipts/.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn make_receipt(
    app: AppHandle,
    core: tauri::State<'_, Core>,
    op_id: String,
    folder_name: String,
    path: String,
    destination: String,
    exclude_patterns: Vec<String>,
    exclude_folders: Vec<String>,
    recursive: bool,
    account: Option<String>,
    cloud_copy: bool,
) -> Result<ReceiptSummary, String> {
    let client = core.client()?;
    let excludes = compare::exclude_regexes(&exclude_patterns, &exclude_folders).map_err(|e| format!("{e:#}"))?;
    let manifest = Manifest::open(&data_dir().join("transfer-manifest.db")).ok();
    let mut made = None;
    let target = destination.clone();
    track(&app, &core, &op_id, |progress| {
        let (client, made, destination) = (client.clone(), &mut made, target);
        async move {
            let receipt = receipt::make_receipt(
                &client,
                std::path::Path::new(&path),
                &destination,
                &excludes,
                recursive,
                manifest.as_ref(),
                account.as_deref().unwrap_or("unknown"),
                &progress,
            )
            .await
            .map_err(|e| format!("{e:#}"))?;
            let result = OpResult { total: receipt.totals.local_files, done: receipt.totals.verified, ..Default::default() };
            *made = Some(receipt);
            Ok(result)
        }
    })
    .await?;
    let receipt = made.ok_or("no receipt")?;
    let (csv, json) = receipt::write_receipt(&receipt, &receipts_dir(&folder_name)).map_err(|e| format!("{e:#}"))?;
    let mut copy = None;
    if cloud_copy {
        let (bucket, prefix) = jetstream_transfer::sync::parse_destination(&destination).map_err(|e| format!("{e:#}"))?;
        for file in [&json, &csv] {
            let name = format!("{prefix}{}receipts/{}", receipt::JETSTREAM_PREFIX, file.file_name().unwrap().to_string_lossy());
            let data = std::fs::read(file).map_err(|e| e.to_string())?;
            let crc = crc32c::crc32c(&data);
            client.upload_multipart(&bucket, &name, data, crc, true).await.map_err(|e| format!("saving the receipt in the cloud: {e}"))?;
            copy.get_or_insert(format!("gs://{bucket}/{name}"));
        }
    }
    Ok(ReceiptSummary {
        result: receipt.result.to_string(),
        totals: serde_json::to_value(&receipt.totals).unwrap_or_default(),
        finished_at: receipt.finished_at,
        destination: receipt.destination,
        csv: csv.display().to_string(),
        json: json.display().to_string(),
        cloud_copy: copy,
    })
}

/// A synced folder's saved receipts, newest first (summaries from each JSON file).
#[tauri::command]
fn list_receipts(folder_name: String) -> Vec<serde_json::Value> {
    let dir = receipts_dir(&folder_name);
    let Ok(entries) = std::fs::read_dir(&dir) else { return Vec::new() };
    let mut out: Vec<serde_json::Value> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| {
            let value: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).ok()?).ok()?;
            Some(serde_json::json!({
                "result": value["result"],
                "totals": value["totals"],
                "finished_at": value["finished_at"],
                "account": value["account"],
                "json": p.display().to_string(),
                "csv": p.with_extension("csv").display().to_string(),
                "html": p.with_extension("html").display().to_string(),
            }))
        })
        .collect();
    out.sort_by(|a, b| b["finished_at"].as_str().cmp(&a["finished_at"].as_str()));
    out
}

/// A saved receipt's JSON, if `path` really is one of JetStream's receipts.
fn receipt_json(path: &str) -> Result<(std::path::PathBuf, serde_json::Value), String> {
    let root = data_dir().join("receipts").canonicalize().map_err(|_| "No receipts yet.".to_string())?;
    let file = std::path::Path::new(path).canonicalize().map_err(|_| "That receipt no longer exists.".to_string())?;
    if !file.starts_with(&root) || file.extension().is_none_or(|e| e != "json") {
        return Err("Not a JetStream receipt.".into());
    }
    let value = serde_json::from_slice(&std::fs::read(&file).map_err(|e| e.to_string())?).map_err(|e| format!("The receipt can't be read: {e}"))?;
    Ok((file, value))
}

/// A receipt for the app's receipt sheet: its summary and problems (not the verified files).
#[tauri::command]
async fn read_receipt(json: String) -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let (file, value) = receipt_json(&json)?;
        let mut view = receipt::view(&value, receipt::VIEW_PROBLEMS_PER_KIND);
        view["json"] = file.display().to_string().into();
        view["csv"] = file.with_extension("csv").display().to_string().into();
        Ok(view)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Open the printable receipt (HTML) in the browser, writing it first for receipts made
/// before JetStream wrote them. Returns its path.
#[tauri::command]
async fn receipt_html(app: AppHandle, json: String) -> Result<String, String> {
    let html = tauri::async_runtime::spawn_blocking(move || {
        let (file, value) = receipt_json(&json)?;
        let html = file.with_extension("html");
        if !html.exists() {
            std::fs::write(&html, receipt::to_html(&value)).map_err(|e| e.to_string())?;
        }
        Ok::<_, String>(html)
    })
    .await
    .map_err(|e| e.to_string())??;
    use tauri_plugin_opener::OpenerExt;
    app.opener().open_path(html.display().to_string(), None::<&str>).map_err(|e| format!("Couldn't open the receipt: {e}"))?;
    Ok(html.display().to_string())
}

/// Compare a local folder with its cloud copy (read-only). Uses the upload manifest, when
/// there is one, to confirm matching files by checksum.
#[tauri::command]
async fn compare_folder(
    core: tauri::State<'_, Core>,
    path: String,
    destination: String,
    exclude_patterns: Vec<String>,
    exclude_folders: Vec<String>,
    recursive: bool,
    lists: Option<bool>,
) -> Result<CompareReport, String> {
    let client = core.client()?;
    let excludes = compare::exclude_regexes(&exclude_patterns, &exclude_folders).map_err(|e| format!("{e:#}"))?;
    let data_dir = portable_data_dir().unwrap_or_else(default_data_dir);
    let manifest_path = data_dir.join("transfer-manifest.db");
    let manifest = if manifest_path.exists() { Manifest::open(&manifest_path).ok() } else { None };
    let mut report = compare::compare(&client, std::path::Path::new(&path), &destination, &excludes, recursive, manifest.as_ref())
        .await
        .map_err(|e| format!("{e:#}"))?;
    // Background status checks only need the counts.
    if lists == Some(false) {
        for group in [&mut report.same, &mut report.different, &mut report.local_only, &mut report.cloud_only] {
            group.truncated = group.truncated || !group.list.is_empty();
            group.list.clear();
        }
        report.folders.clear();
    }
    Ok(report)
}

// ----- Fix file details (types and original dates on objects already uploaded) ------------------

/// Plan a fix of gs://destination: content types from file names, and (with `local_path`, the
/// folder synced there) the original files' dates. Read-only; run it with `run_fix_details`.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn plan_fix_details(
    app: AppHandle,
    core: tauri::State<'_, Core>,
    op_id: String,
    destination: String,
    local_path: Option<String>,
    exclude_patterns: Vec<String>,
    exclude_folders: Vec<String>,
    recursive: Option<bool>,
) -> Result<details::FixPlan, String> {
    let client = core.client()?;
    let excludes = compare::exclude_regexes(&exclude_patterns, &exclude_folders).map_err(|e| format!("{e:#}"))?;
    let manifest_path = portable_data_dir().unwrap_or_else(default_data_dir).join("transfer-manifest.db");
    let manifest = if manifest_path.exists() { Manifest::open(&manifest_path).ok() } else { None };
    let local = local_path.as_deref().map(|p| (std::path::Path::new(p), excludes.as_slice(), recursive.unwrap_or(true)));
    let plan = track(&app, &core, &op_id, |progress| async move {
        details::plan_fix(&client, &destination, local, manifest.as_ref(), &progress).await.map_err(|e| format!("{e:#}"))
    })
    .await?;
    core.fix_plans.lock().unwrap().insert(op_id, plan.clone());
    let mut summary = plan;
    summary.items.clear();
    Ok(summary)
}

/// Apply a planned fix; emits "cloud-op-progress".
#[tauri::command]
async fn run_fix_details(app: AppHandle, core: tauri::State<'_, Core>, op_id: String) -> Result<OpResult, String> {
    let plan = core.fix_plans.lock().unwrap().remove(&op_id).ok_or("This fix was already run or has expired; check again.")?;
    let client = core.client()?;
    track(&app, &core, &op_id, |progress| async move { Ok(details::apply_fix(&client, &plan, &progress).await) }).await
}

/// Speed check against gs://destination (and the folder uploaded from, if given); emits
/// "cloud-op-progress" (`done` of 5 steps, `bytes` moved). Stores nothing in the bucket.
#[tauri::command]
async fn speed_check(
    app: AppHandle,
    core: tauri::State<'_, Core>,
    op_id: String,
    destination: String,
    local_path: Option<String>,
) -> Result<jetstream_transfer::speedcheck::SpeedReport, String> {
    let client = core.client()?;
    track(&app, &core, &op_id, |progress| async move {
        jetstream_transfer::speedcheck::speed_check(&client, &destination, local_path.as_deref().map(std::path::Path::new), &progress)
            .await
            .map_err(|e| format!("{e:#}"))
    })
    .await
}

// ----- Catalogs (the Cloud Catalog Tool, native) -----------------------------------------------

/// Listings kept at once (each can hold up to a million files).
const CATALOGS_KEPT: usize = 3;

fn now_iso() -> String {
    catalog::iso_utc(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0))
}

fn catalog_listing(core: &Core, op_id: &str) -> Result<Arc<catalog::Listing>, String> {
    core.catalogs.lock().unwrap().iter().find(|(id, ..)| id == op_id).map(|(_, l, _)| l.clone()).ok_or_else(|| "This catalog's listing has expired; scan again.".to_string())
}

fn catalog_latest(core: &Core, op_id: &str) -> Result<(Arc<catalog::Listing>, catalog::Catalog), String> {
    let catalogs = core.catalogs.lock().unwrap();
    let (_, listing, built) = catalogs.iter().find(|(id, ..)| id == op_id).ok_or("This catalog's listing has expired; scan again.")?;
    Ok((listing.clone(), built.clone().ok_or("Group the catalog first.")?))
}

/// Kinds of files the catalog tool offers: [{ id, label, extensions }].
#[tauri::command]
fn catalog_kinds() -> Vec<serde_json::Value> {
    catalog::KINDS.iter().map(|(id, label, exts)| serde_json::json!({ "id": id, "label": label, "extensions": exts })).collect()
}

/// List gs://prefix with the request's filters and group it; emits "cloud-op-progress"
/// (`done` objects looked at, `skipped` filtered out, `bytes` kept).
#[tauri::command]
async fn catalog_scan(app: AppHandle, core: tauri::State<'_, Core>, op_id: String, request: serde_json::Value) -> Result<catalog::Summary, String> {
    let request: catalog::CatalogRequest = serde_json::from_value(request).map_err(|e| format!("Invalid catalog options: {e}"))?;
    let client = core.client()?;
    let listing = track(&app, &core, &op_id, |progress| async move { catalog::scan(&client, &request, &progress).await.map_err(|e| format!("{e:#}")) }).await?;
    let (built, full) = catalog::build_with_table(&listing, &listing.request.grouping, &now_iso()).map_err(|e| format!("{e:#}"))?;
    let summary = catalog::summary(&listing, &built, full.as_ref());
    let mut catalogs = core.catalogs.lock().unwrap();
    catalogs.retain(|(id, ..)| id != &op_id);
    catalogs.push((op_id, Arc::new(listing), Some(built)));
    let excess = catalogs.len().saturating_sub(CATALOGS_KEPT);
    catalogs.drain(..excess);
    Ok(summary)
}

/// Group a listed catalog again with new options (no listing).
#[tauri::command]
async fn catalog_regroup(core: tauri::State<'_, Core>, op_id: String, grouping: serde_json::Value) -> Result<catalog::Summary, String> {
    let grouping: catalog::Grouping = serde_json::from_value(grouping).map_err(|e| format!("Invalid grouping: {e}"))?;
    let listing = catalog_listing(&core, &op_id)?;
    let (summary, built) = tauri::async_runtime::spawn_blocking(move || {
        let (built, full) = catalog::build_with_table(&listing, &grouping, &now_iso()).map_err(|e| format!("{e:#}"))?;
        Ok::<_, String>((catalog::summary(&listing, &built, full.as_ref()), built))
    })
    .await
    .map_err(|e| e.to_string())??;
    if let Some(slot) = core.catalogs.lock().unwrap().iter_mut().find(|(id, ..)| id == &op_id) {
        slot.2 = Some(built);
    }
    Ok(summary)
}

/// One page of a group's files (all files with `group` null), for the gallery.
#[tauri::command]
fn catalog_group_files(core: tauri::State<'_, Core>, op_id: String, group: Option<String>, offset: usize, limit: usize) -> Result<serde_json::Value, String> {
    let (listing, built) = catalog_latest(&core, &op_id)?;
    let (total, entries) = catalog::group_page(&listing, &built, group.as_deref(), offset, limit.min(1000)).map_err(|e| format!("{e:#}"))?;
    Ok(serde_json::json!({ "total": total, "entries": entries }))
}

/// Write the catalog to `path`: "oasis" (the OASIS JSON, exactly as the classic tool writes
/// it), "detailed-csv" or "detailed-json". With `dataset_sidecar`, an OASIS export also writes
/// the dataset information next to it (<name>.dataset.json); the OASIS file never includes it.
#[tauri::command]
async fn catalog_export(core: tauri::State<'_, Core>, op_id: String, format: String, path: String, dataset: Option<serde_json::Value>, dataset_sidecar: Option<bool>) -> Result<Vec<String>, String> {
    let (listing, built) = catalog_latest(&core, &op_id)?;
    let path = std::path::PathBuf::from(path);
    let text = match format.as_str() {
        "oasis" => catalog::oasis_json(&built),
        "detailed-csv" => catalog::detailed_csv(&listing, &built),
        "detailed-json" => serde_json::to_string_pretty(&catalog::detailed_json(&listing, &built, dataset.as_ref())).map_err(|e| e.to_string())?,
        other => return Err(format!("Unknown export format {other}")),
    };
    std::fs::write(&path, text).map_err(|e| format!("Couldn't write {}: {e}", path.display()))?;
    let mut written = vec![path.display().to_string()];
    if format == "oasis" && dataset_sidecar.unwrap_or(false) {
        if let Some(info) = &dataset {
            let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "catalog".into());
            let sidecar = path.with_file_name(format!("{stem}.dataset.json"));
            std::fs::write(&sidecar, serde_json::to_string_pretty(info).map_err(|e| e.to_string())?).map_err(|e| format!("Couldn't write {}: {e}", sidecar.display()))?;
            written.push(sidecar.display().to_string());
        }
    }
    Ok(written)
}

/// Save the catalog with the JetStream server (listed on the classic catalog page too), with
/// the request (to rebuild it) and dataset information in its metadata.
#[tauri::command]
async fn catalog_save(app: AppHandle, core: tauri::State<'_, Core>, op_id: String, name: Option<String>, dataset: Option<serde_json::Value>) -> Result<serde_json::Value, String> {
    let (listing, mut built) = catalog_latest(&core, &op_id)?;
    let port = app.state::<Server>().port().ok_or("JetStream is still starting")?;
    let mut request = listing.request.clone();
    request.grouping = built.grouping.clone().unwrap_or_else(|| listing.request.grouping.clone());
    built.metadata.jetstream_request = Some(request);
    built.metadata.dataset = dataset;
    catalog::save_to_server(&format!("http://127.0.0.1:{port}"), name.as_deref().filter(|n| !n.trim().is_empty()), &built).await.map_err(|e| format!("{e:#}"))
}

/// Dataset information from NOAA InPort (an item number or page), an ISO 19115 record URL,
/// or an XML file on this computer.
#[tauri::command]
async fn catalog_dataset_info(source: String) -> Result<jetstream_transfer::catalog_meta::DatasetInfo, String> {
    let path = std::path::PathBuf::from(source.trim());
    if path.is_file() {
        return tauri::async_runtime::spawn_blocking(move || jetstream_transfer::catalog_meta::read_file(&path)).await.map_err(|e| e.to_string())?.map_err(|e| format!("{e:#}"));
    }
    jetstream_transfer::catalog_meta::fetch(&source).await.map_err(|e| format!("{e:#}"))
}

/// Forget a catalog's listing (leaving the view).
#[tauri::command]
fn catalog_discard(core: tauri::State<'_, Core>, op_id: String) {
    core.catalogs.lock().unwrap().retain(|(id, ..)| id != &op_id);
}

// ----- Thumbnails for the cloud browser --------------------------------------------------------

/// Default thumbnail cache limit; the app sets the user's choice at start.
const THUMB_CACHE_DEFAULT_MB: u64 = 250;

/// The thumbnail cache: in the OS cache folder, or in JetStreamData for a portable copy (so it
/// leaves nothing behind on the computer).
fn thumb_cache(app: &AppHandle) -> Result<Arc<thumbs::ThumbCache>, String> {
    let core = app.state::<Core>();
    if let Some(cache) = core.thumbs.get() {
        return Ok(cache.clone());
    }
    let dir = match portable_data_dir() {
        Some(data) => data.join("cache").join("thumbnails"),
        None => app.path().app_cache_dir().map_err(|e| e.to_string())?.join("thumbnails"),
    };
    let cache = Arc::new(thumbs::ThumbCache::open(dir, THUMB_CACHE_DEFAULT_MB * 1024 * 1024).map_err(|e| format!("{e:#}"))?);
    Ok(core.thumbs.get_or_init(|| cache).clone())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThumbRequest {
    bucket: String,
    path: String,
    generation: Option<String>,
    size: u64,
    content_type: Option<String>,
    storage_class: Option<String>,
    /// Preview cold-storage objects (the user clicked the tile).
    #[serde(default)]
    allow_cold: bool,
    /// Download cap in MiB (default 20); a click on a too-large tile raises it.
    max_mib: Option<u64>,
    /// Longest side in pixels (256 for tiles; the preview pane asks for 1024).
    edge: Option<u32>,
}

/// A thumbnail: `{ data_url, source }`, or why there isn't one (`{ skip: "too_large", size }`,
/// "cold", "not_image", "unreadable", "error").
#[tauri::command]
async fn thumbnail(app: AppHandle, core: tauri::State<'_, Core>, request: ThumbRequest) -> Result<serde_json::Value, String> {
    use base64::Engine;
    let cache = thumb_cache(&app)?;
    let client = core.client()?;
    let _slot = core.thumb_slots.0.clone().acquire_owned().await.map_err(|e| e.to_string())?;
    let object = thumbs::ObjectRef {
        bucket: request.bucket,
        name: request.path,
        generation: request.generation,
        size: request.size,
        content_type: request.content_type,
        storage_class: request.storage_class,
    };
    let edge = request.edge.unwrap_or(thumbs::EDGE).clamp(64, thumbs::PREVIEW_EDGE);
    let opts = thumbs::ThumbOptions { max_bytes: request.max_mib.unwrap_or(20).max(1) * 1024 * 1024, allow_cold: request.allow_cold, edge };
    Ok(match thumbs::thumbnail(&client, &cache, &object, &opts).await {
        Ok(thumb) => serde_json::json!({
            "data_url": format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(&thumb.jpeg)),
            "source": thumb.source,
        }),
        Err(skip) => serde_json::to_value(&skip).map_err(|e| e.to_string())?,
    })
}

/// An object's details for the preview pane (Cloud Storage's resource: checksums, dates,
/// storage class, custom metadata); null if it no longer exists.
#[tauri::command]
async fn object_details(core: tauri::State<'_, Core>, bucket: String, path: String) -> Result<Option<serde_json::Value>, String> {
    core.client()?.get_object_raw(&bucket, &path).await.map_err(|e| e.to_string())
}

/// The first 64 KB of a text file for the preview pane (`{ kind: "text", text, shown, size,
/// truncated }`, or "binary" / "cold" / "error"). Shares the thumbnails' download slots.
#[tauri::command]
async fn preview_text(
    core: tauri::State<'_, Core>,
    bucket: String,
    path: String,
    generation: Option<String>,
    size: u64,
    storage_class: Option<String>,
    allow_cold: Option<bool>,
) -> Result<jetstream_transfer::preview::TextPreview, String> {
    let client = core.client()?;
    let _slot = core.thumb_slots.0.clone().acquire_owned().await.map_err(|e| e.to_string())?;
    Ok(jetstream_transfer::preview::text(&client, &bucket, &path, generation.as_deref(), size, storage_class.as_deref(), allow_cold.unwrap_or(false)).await)
}

#[tauri::command]
fn thumbnail_cache_info(app: AppHandle) -> Result<thumbs::CacheInfo, String> {
    Ok(thumb_cache(&app)?.info())
}

#[tauri::command]
fn clear_thumbnail_cache(app: AppHandle) -> Result<thumbs::CacheInfo, String> {
    let cache = thumb_cache(&app)?;
    cache.clear().map_err(|e| format!("{e:#}"))?;
    Ok(cache.info())
}

#[tauri::command]
fn set_thumbnail_cache_limit(app: AppHandle, mb: u64) -> Result<thumbs::CacheInfo, String> {
    let cache = thumb_cache(&app)?;
    cache.set_max_bytes(mb.clamp(20, 10_000) * 1024 * 1024);
    Ok(cache.info())
}

/// A synced folder to watch for changes.
#[derive(Deserialize)]
struct WatchFolder {
    id: String,
    path: String,
}

/// Watch synced folders and emit "folder-changed" (the folder's id) when files in one are
/// added, changed or removed, at most every few seconds per folder. Replaces the folders
/// watched before. Returns the ids that couldn't be watched (e.g. a disconnected drive; some
/// network shares): those rely on the app's timed checks.
#[tauri::command]
async fn watch_folders(app: AppHandle, folders: Vec<WatchFolder>) -> Result<Vec<String>, String> {
    // Setting up watches on a big tree takes a while: keep it off the main thread.
    tauri::async_runtime::spawn_blocking(move || watch_folders_blocking(app, folders)).await.map_err(|e| e.to_string())
}

fn watch_folders_blocking(app: AppHandle, folders: Vec<WatchFolder>) -> Vec<String> {
    use notify::{EventKind, RecursiveMode, Watcher};
    let emitter = app.clone();
    let roots: Vec<(String, std::path::PathBuf)> = folders.iter().map(|f| (f.id.clone(), std::path::PathBuf::from(&f.path))).collect();
    let last: Mutex<HashMap<String, Instant>> = Mutex::new(HashMap::new());
    let watched_roots = roots.clone();
    let handler = move |result: notify::Result<notify::Event>| {
        let Ok(event) = result else { return };
        if matches!(event.kind, EventKind::Access(_) | EventKind::Other) {
            return;
        }
        let mut last = last.lock().unwrap();
        for path in &event.paths {
            // The most specific synced folder containing the path.
            let Some((id, _)) = watched_roots.iter().filter(|(_, root)| path.starts_with(root)).max_by_key(|(_, root)| root.as_os_str().len()) else {
                continue;
            };
            let now = Instant::now();
            if last.get(id).is_some_and(|t| now.duration_since(*t) < Duration::from_secs(3)) {
                continue;
            }
            last.insert(id.clone(), now);
            let _ = emitter.emit("folder-changed", id.clone());
        }
    };
    let core = app.state::<Core>();
    let mut slot = core.watcher.lock().unwrap();
    *slot = None; // stop the previous watcher first
    let Ok(mut watcher) = notify::recommended_watcher(handler) else {
        return folders.into_iter().map(|f| f.id).collect();
    };
    let mut failed = Vec::new();
    for (id, root) in &roots {
        if watcher.watch(root, RecursiveMode::Recursive).is_err() {
            failed.push(id.clone());
        }
    }
    *slot = Some(watcher);
    failed
}

/// The folders directly inside `path` (e.g. a network share), for adding several at once.
#[derive(serde::Serialize)]
struct Subfolder {
    name: String,
    path: String,
}

#[tauri::command]
async fn list_subfolders(path: String) -> Result<Vec<Subfolder>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut out: Vec<Subfolder> = std::fs::read_dir(&path)
            .map_err(|e| format!("Can't open {path}: {e}"))?
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .map(|entry| Subfolder { name: entry.file_name().to_string_lossy().into_owned(), path: entry.path().to_string_lossy().into_owned() })
            .filter(|s| !s.name.starts_with('.') && !s.name.starts_with('$') && s.name != "System Volume Information")
            .collect();
        out.sort_by_key(|s| s.name.to_lowercase());
        Ok(out)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Portable mode: a "JetStreamData" folder next to the program keeps the job history,
/// logs and upload manifest with the program (e.g. on a USB drive) instead of the user profile.
fn portable_data_dir() -> Option<std::path::PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.join("JetStreamData");
    dir.is_dir().then_some(dir)
}

fn free_port() -> std::io::Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

/// True once the server answers GET /api/version with 200.
fn server_ready(port: u16) -> bool {
    let addr = format!("127.0.0.1:{port}");
    let Ok(mut stream) = TcpStream::connect_timeout(&addr.parse().unwrap(), Duration::from_millis(500)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let request = format!("GET /api/version HTTP/1.0\r\nHost: {addr}\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 16];
    let n = stream.read(&mut buf).unwrap_or(0);
    let head = String::from_utf8_lossy(&buf[..n]);
    head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200")
}

fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn start_server(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let port = free_port()?;
    let cors = format!("{APP_ORIGINS},http://127.0.0.1:{port}");
    // The portable build ships the server as a folder (server/) next to the program; the
    // installers bundle it as a single sidecar program.
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()));
    let exe = if cfg!(windows) { ".exe" } else { "" };
    let folder_server = exe_dir.as_ref().map(|d| d.join("server").join(format!("jetstream-server{exe}"))).filter(|p| p.is_file());
    let base = match &folder_server {
        Some(path) => {
            app.state::<Server>().push_log(format!("Starting the server from {}", path.display()));
            app.shell().command(path)
        }
        None => app.shell().sidecar("jetstream-server")?,
    };
    let mut command = base
        .args(["--host", "127.0.0.1", "--port", &port.to_string(), "--no-browser"])
        .env("AUTO_OPEN_BROWSER", "false")
        .env("CORS_ALLOW_ORIGINS", cors)
        .env("JETSTREAM_DESKTOP_PARENT_PID", std::process::id().to_string())
        .env("PYTHONUNBUFFERED", "1")
        // Output comes through a pipe: make it UTF-8 rather than the Windows code page.
        .env("PYTHONIOENCODING", "utf-8:replace")
        .env("PYTHONUTF8", "1");
    // The upload engine sits next to this program (the server may be in a subfolder).
    if let Some(engine) = exe_dir.as_ref().map(|d| d.join(format!("jetstream-transfer{exe}"))).filter(|p| p.is_file()) {
        command = command.env("JETSTREAM_TRANSFER_BIN", engine);
    }
    if let Some(dir) = portable_data_dir() {
        app.state::<Server>().push_log(format!("Portable mode: data in {}", dir.display()));
        command = command.env("JETSTREAM_DATA_DIR", dir);
    }
    let (mut events, child) = command.spawn()?;
    {
        let server = app.state::<Server>();
        *server.child.lock().unwrap() = Some(child);
        server.status.lock().unwrap().port = Some(port);
    }

    // Keep the tail of the server output for the startup error screen.
    let log_app = app.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(event) = events.recv().await {
            let server = log_app.state::<Server>();
            match event {
                CommandEvent::Stdout(line) | CommandEvent::Stderr(line) => {
                    server.push_log(String::from_utf8_lossy(&line).trim_end().to_string());
                }
                CommandEvent::Error(err) => server.push_log(format!("error: {err}")),
                CommandEvent::Terminated(payload) => {
                    server.push_log(format!("server exited (code {:?})", payload.code));
                    server.exited.store(true, Ordering::SeqCst);
                    if matches!(server.status.lock().unwrap().phase, Phase::Ready) {
                        set_status(&log_app, Phase::Failed, Some("The JetStream server stopped unexpectedly.".into()));
                    }
                }
                _ => {}
            }
        }
    });

    let wait_app = app.clone();
    std::thread::spawn(move || {
        let started = Instant::now();
        loop {
            if server_ready(port) {
                set_status(&wait_app, Phase::Ready, None);
                return;
            }
            if wait_app.state::<Server>().exited.load(Ordering::SeqCst) {
                set_status(&wait_app, Phase::Failed, Some("The JetStream server stopped while starting.".into()));
                return;
            }
            if started.elapsed() > SERVER_START_TIMEOUT {
                set_status(&wait_app, Phase::Failed, Some("The JetStream server did not respond within two minutes.".into()));
                return;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    });
    Ok(())
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "Open JetStream", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit JetStream (stops uploads)", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &quit])?;

    let mut tray = TrayIconBuilder::with_id("main")
        .tooltip("NOAA JetStream")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main_window(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                show_main_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

fn main() {
    let app = tauri::Builder::default()
        // Must be registered first: a second launch focuses the running app.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_main_window(app)))
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .manage(Server::default())
        .manage(Core::default())
        .manage(mounts::Mounts::default())
        .invoke_handler(tauri::generate_handler![
            server_status,
            server_log,
            open_classic,
            list_folder,
            folder_totals,
            scan_folder,
            cancel_scan,
            default_junk_patterns,
            audit_bucket,
            cancel_audit,
            bucket_access,
            plan_cloud_op,
            run_cloud_op,
            undo_cloud_op,
            cancel_cloud_op,
            restore_objects,
            list_deleted,
            new_folder,
            compare_folder,
            download_cloud,
            upload_local_files,
            set_transfer_limit,
            classify_paths,
            list_subfolders,
            watch_folders,
            app_info,
            check_update,
            catalog_kinds,
            catalog_scan,
            catalog_regroup,
            catalog_group_files,
            catalog_export,
            catalog_save,
            catalog_dataset_info,
            catalog_discard,
            speed_check,
            thumbnail,
            object_details,
            preview_text,
            plan_fix_details,
            run_fix_details,
            thumbnail_cache_info,
            clear_thumbnail_cache,
            set_thumbnail_cache_limit,
            make_receipt,
            list_receipts,
            read_receipt,
            receipt_html,
            mounts::mount_info,
            mounts::mount_check,
            mounts::mount_add,
            mounts::mount_open,
            mounts::mount_free_space,
            mounts::mount_refresh,
            mounts::mount_update,
            mounts::mount_remove
        ])
        .setup(|app| {
            build_tray(app.handle())?;
            if let Err(err) = start_server(app.handle()) {
                app.state::<Server>().push_log(format!("Could not launch server: {err}"));
                set_status(app.handle(), Phase::Failed, Some("The bundled JetStream server could not be launched.".into()));
            }
            mounts::start_all(app.handle());
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the main window keeps JetStream running in the tray so uploads continue.
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    api.prevent_close();
                    let _ = window.hide();
                    let app = window.app_handle();
                    if !app.state::<Server>().tray_hint_shown.swap(true, Ordering::SeqCst) {
                        let _ = app
                            .notification()
                            .builder()
                            .title("JetStream is still running")
                            .body("Uploads continue in the background. Use the tray icon to reopen or quit.")
                            .show();
                    }
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building JetStream");

    app.run(|app, event| {
        if let RunEvent::Exit = event {
            mounts::stop_all(app);
            app.state::<Server>().stop();
        }
    });
}
