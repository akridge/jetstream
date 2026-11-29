//! "Map in Explorer": a bucket (or a folder in one) shown as a folder on this computer, the way
//! OneDrive shows its files. Files appear straight away but only download when opened, saved
//! files upload, and downloaded copies are let go of again when the cache passes its limit.
//!
//! The Windows side (`windows`) uses the Cloud Files API, which is built into Windows 10 and 11
//! and needs no driver or admin rights. Everything else lives here and in `remote`/`state`, so it
//! works (and is tested) on any system:
//!
//! - which cloud objects become which local files, and which can't be shown on Windows;
//! - what to change locally when a folder is listed again (`reconcile`);
//! - saving with a generation check, so a file changed in the cloud meanwhile is never
//!   overwritten: the local version is kept beside it as a conflict copy;
//! - which downloaded files to let go of when over the cache limit (`plan_eviction`).

pub mod remote;
pub mod state;
#[cfg(windows)]
pub mod cloudfiles;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::gcs::ObjectInfo;

/// What a mapping's cache keeps by default before letting go of downloaded files.
pub const DEFAULT_CACHE_LIMIT: u64 = 5 * 1024 * 1024 * 1024;
/// The smallest cache limit offered.
pub const MIN_CACHE_LIMIT: u64 = 256 * 1024 * 1024;
const MAPPINGS_FILE: &str = "mapped-buckets.json";

/// One mapped bucket or folder.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Mapping {
    /// Stable id (also names the state database and the Windows sync root).
    pub id: String,
    /// Shown in Explorer ("JetStream – <name>") and used for the local folder's name.
    pub name: String,
    pub bucket: String,
    /// Folder in the bucket ("" for the whole bucket, else ending in "/").
    #[serde(default)]
    pub prefix: String,
    /// The local folder Explorer shows.
    pub path: PathBuf,
    #[serde(default)]
    pub read_only: bool,
    /// Downloaded files kept on this computer, in bytes.
    #[serde(default = "default_cache_limit")]
    pub cache_limit: u64,
    /// The person agreed that deletes are permanent (the bucket doesn't keep deleted files).
    #[serde(default)]
    pub permanent_deletes_ok: bool,
    /// Also shown as this drive letter (Phase 2), e.g. 'Z'.
    #[serde(default)]
    pub drive_letter: Option<char>,
    /// When it was mapped (seconds since the epoch).
    #[serde(default)]
    pub created: i64,
}

fn default_cache_limit() -> u64 {
    DEFAULT_CACHE_LIMIT
}

impl Mapping {
    /// The object name for a path inside the mapped folder (`None` outside it, or for a name
    /// that can't be one). Folders get a trailing "/".
    pub fn object_for(&self, path: &Path, is_dir: bool) -> Option<String> {
        // Windows reports paths with the case they have on disk, which needn't match how the
        // mapping's folder was typed: compare without case.
        let mut base = self.path.components();
        let mut rest = path.components();
        for part in base.by_ref() {
            let other = rest.next()?;
            if part.as_os_str().to_string_lossy().to_lowercase() != other.as_os_str().to_string_lossy().to_lowercase() {
                return None;
            }
        }
        let mut parts = Vec::new();
        for part in rest {
            match part {
                std::path::Component::Normal(p) => parts.push(p.to_str()?.to_string()),
                _ => return None,
            }
        }
        if parts.is_empty() {
            return is_dir.then(|| self.prefix.clone());
        }
        let mut name = format!("{}{}", self.prefix, parts.join("/"));
        if is_dir {
            name.push('/');
        }
        Some(name)
    }

    /// Where an object (or folder prefix ending in "/") is shown locally.
    pub fn path_for(&self, object: &str) -> Option<PathBuf> {
        let rel = object.strip_prefix(&self.prefix)?;
        let mut path = self.path.clone();
        for part in rel.split('/').filter(|p| !p.is_empty()) {
            if !valid_local_name(part) {
                return None;
            }
            path.push(part);
        }
        Some(path)
    }

    /// "gs://bucket/folder/"
    pub fn location(&self) -> String {
        format!("gs://{}/{}", self.bucket, self.prefix)
    }
}

/// The saved mappings, next to the app's other settings.
pub fn load(dir: &Path) -> Vec<Mapping> {
    std::fs::read(dir.join(MAPPINGS_FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn save(dir: &Path, mappings: &[Mapping]) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{MAPPINGS_FILE}.tmp"));
    std::fs::write(&tmp, serde_json::to_vec_pretty(mappings)?)?;
    std::fs::rename(&tmp, dir.join(MAPPINGS_FILE)).context("saving mapped buckets")?;
    Ok(())
}

/// A new mapping's id from its bucket and folder, unique among `existing`.
pub fn new_id(bucket: &str, prefix: &str, existing: &[Mapping]) -> String {
    let base: String = format!("{bucket}-{}", prefix.trim_end_matches('/'))
        .trim_end_matches('-')
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c.to_ascii_lowercase() } else { '-' })
        .collect();
    let base = if base.len() > 60 { base[..60].to_string() } else { base };
    let taken: HashSet<&str> = existing.iter().map(|m| m.id.as_str()).collect();
    (1..).map(|n| if n == 1 { base.clone() } else { format!("{base}-{n}") }).find(|id| !taken.contains(id.as_str())).unwrap()
}

/// The local folder for a new mapping named `name` under `root` ("…\JetStream Cloud"), not
/// clashing with an existing folder or mapping.
pub fn new_path(root: &Path, name: &str, existing: &[Mapping]) -> Result<PathBuf> {
    let clean = clean_folder_name(name);
    if clean.is_empty() {
        bail!("Give the mapping a name");
    }
    for n in 1..100 {
        let candidate = root.join(if n == 1 { clean.clone() } else { format!("{clean} ({n})") });
        if !candidate.exists() && !existing.iter().any(|m| m.path == candidate) {
            return Ok(candidate);
        }
    }
    bail!("Too many folders named {clean}")
}

/// A display name made safe as a Windows folder name.
pub fn clean_folder_name(name: &str) -> String {
    let cleaned: String = name.trim().chars().map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { ' ' } else { c }).collect();
    let mut cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    while cleaned.ends_with('.') {
        cleaned.pop();
    }
    if is_reserved(&cleaned) {
        cleaned.push_str(" files");
    }
    cleaned.chars().take(80).collect::<String>().trim().to_string()
}

const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4",
    "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn is_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end();
    RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem))
}

/// Whether an object name's part can be a file or folder name on Windows exactly as it is.
/// (Names that can't are left out of the mapped folder, rather than shown under another name
/// that would then be saved back differently.)
pub fn valid_local_name(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part.len() <= 255
        && !part.chars().any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
        && !part.ends_with('.')
        && !part.ends_with(' ')
        && !is_reserved(part)
}

/// Files programs make while saving or that Windows keeps for itself: never uploaded, and a
/// rename to one of these names (as Word does with the original when saving) isn't a move.
pub fn is_temporary(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("~$")
        || lower.starts_with(".~lock.")
        || (lower.starts_with('~') && lower.ends_with(".tmp"))
        || lower.ends_with(".tmp")
        || lower.ends_with(".crdownload")
        || lower.ends_with(".partial")
        || lower.ends_with(".part")
        || lower.ends_with(".jetstream-part")
        || lower.ends_with(".swp")
        || lower == "thumbs.db"
        || lower == "desktop.ini"
        || lower == ".ds_store"
}

// ----- status ---------------------------------------------------------------------------------

/// How a mapping is doing, for Settings.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MappingStatus {
    pub id: String,
    /// Connected: Explorer can open and save files.
    pub connected: bool,
    /// Bytes of downloaded files kept on this computer, and how many files.
    pub cache_used: u64,
    pub cached_files: u64,
    /// Files saved here and waiting to upload (or retrying).
    pub pending: u64,
    /// When the last file finished uploading (seconds since the epoch).
    pub last_upload: Option<i64>,
    /// The last thing that went wrong, if it hasn't been put right since.
    pub problem: Option<String>,
}

/// Something worth telling the person about, from a mapping.
#[derive(Debug, Clone, Serialize)]
pub struct MountEvent {
    pub id: String,
    /// "uploaded", "conflict", "problem" or "status".
    pub kind: String,
    /// The file it's about (shown by name), if any.
    pub path: Option<String>,
    pub message: String,
}

// ----- what a folder holds ----------------------------------------------------------------

/// One child of a listed folder, as it's shown locally.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    /// The local file or folder name.
    pub name: String,
    /// The object name (folders end in "/").
    pub object: String,
    pub is_dir: bool,
    pub size: u64,
    /// Modified time shown in Explorer: the original file's when it was recorded.
    pub modified: i64,
    /// The object's generation ("" for folders), which identifies this version of it.
    pub generation: String,
}

/// A folder's children, and how many objects couldn't be shown.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Listing {
    pub entries: Vec<Entry>,
    /// Names that aren't valid on Windows, or clash with another name apart from upper and
    /// lower case.
    pub hidden: Vec<String>,
}

/// The children of folder `dir` (a prefix ending in "/", or "") from its listing.
pub fn entries_from(dir: &str, prefixes: &[String], objects: &[ObjectInfo]) -> Listing {
    let mut listing = Listing::default();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut add = |listing: &mut Listing, entry: Entry| {
        let key = entry.name.to_lowercase();
        if let Some(&at) = seen.get(&key) {
            // A file and a folder of the same name: the folder wins (it holds more).
            if entry.is_dir && !listing.entries[at].is_dir {
                let file = std::mem::replace(&mut listing.entries[at], entry);
                listing.hidden.push(file.object);
            } else {
                listing.hidden.push(entry.object);
            }
            return;
        }
        seen.insert(key, listing.entries.len());
        listing.entries.push(entry);
    };
    for prefix in prefixes {
        let Some(name) = prefix.strip_prefix(dir).map(|n| n.trim_end_matches('/')) else { continue };
        if name.is_empty() || name.contains('/') {
            continue;
        }
        if !valid_local_name(name) {
            listing.hidden.push(prefix.clone());
            continue;
        }
        add(&mut listing, Entry { name: name.to_string(), object: prefix.clone(), is_dir: true, size: 0, modified: 0, generation: String::new() });
    }
    for object in objects {
        let Some(name) = object.name.strip_prefix(dir) else { continue };
        // The folder's own marker object ("dir/"), and markers of subfolders.
        if name.is_empty() || name.ends_with('/') {
            continue;
        }
        if name.contains('/') {
            continue;
        }
        if !valid_local_name(name) {
            listing.hidden.push(object.name.clone());
            continue;
        }
        let modified = object.file_mtime().or_else(|| object.updated.as_deref().and_then(crate::fileops::parse_rfc3339)).unwrap_or(0);
        add(
            &mut listing,
            Entry {
                name: name.to_string(),
                object: object.name.clone(),
                is_dir: false,
                size: object.size,
                modified,
                generation: object.generation.clone().unwrap_or_default(),
            },
        );
    }
    listing.entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    listing
}

// ----- placeholder identity -----------------------------------------------------------------

const BLOB_PREFIX: &str = "jsgen:";

/// What a placeholder carries to identify the cloud version it shows.
pub fn blob_for(generation: &str) -> Vec<u8> {
    format!("{BLOB_PREFIX}{generation}").into_bytes()
}

/// The generation a placeholder shows, if it was made by JetStream.
pub fn generation_in(blob: &[u8]) -> Option<String> {
    std::str::from_utf8(blob).ok()?.strip_prefix(BLOB_PREFIX).filter(|g| !g.is_empty()).map(str::to_string)
}

// ----- keeping a folder current ----------------------------------------------------------------

/// A file or folder as it is locally, for comparing with a fresh listing.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalItem {
    pub name: String,
    pub is_dir: bool,
    /// The cloud generation it shows (None: made on this computer, not uploaded yet).
    pub generation: Option<String>,
    /// Unchanged since it was downloaded or uploaded.
    pub in_sync: bool,
    /// "Always keep on this device".
    pub pinned: bool,
    /// Its data is on this computer (all or part of it).
    pub hydrated: bool,
}

/// What to change locally after listing a folder again.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// New in the cloud: add a placeholder.
    Add(Entry),
    /// Changed in the cloud: update the placeholder and let go of the old data; download the
    /// new version straight away when the file is pinned.
    Update { entry: Entry, download: bool },
    /// Gone from the cloud: remove it locally.
    Remove(String),
    /// Changed in the cloud *and* edited here: keep the local edit (its upload will see the
    /// mismatch and save it as a conflict copy).
    KeepLocal(String),
}

/// Compare a folder's local items with a fresh cloud listing of it.
///
/// Files made or edited here and not yet uploaded are never removed or replaced: their upload
/// is still to come. Folders made here are kept too (they may hold such files).
pub fn reconcile(local: &[LocalItem], remote: &Listing) -> Vec<Change> {
    let by_name: HashMap<String, &LocalItem> = local.iter().map(|l| (l.name.to_lowercase(), l)).collect();
    let hidden: HashSet<String> = remote
        .hidden
        .iter()
        .filter_map(|o| o.trim_end_matches('/').rsplit('/').next())
        .map(str::to_lowercase)
        .collect();
    let mut changes = Vec::new();
    let mut listed = HashSet::new();
    for entry in &remote.entries {
        let key = entry.name.to_lowercase();
        listed.insert(key.clone());
        match by_name.get(&key) {
            None => changes.push(Change::Add(entry.clone())),
            Some(item) if item.is_dir != entry.is_dir => {
                // A file became a folder or the other way around, in the cloud.
                if item.in_sync && item.generation.is_some() {
                    changes.push(Change::Remove(item.name.clone()));
                    changes.push(Change::Add(entry.clone()));
                } else {
                    changes.push(Change::KeepLocal(item.name.clone()));
                }
            }
            Some(item) if entry.is_dir => {
                let _ = item;
            }
            Some(item) => match &item.generation {
                Some(g) if *g == entry.generation => {}
                Some(_) if item.in_sync => changes.push(Change::Update { entry: entry.clone(), download: item.pinned && item.hydrated }),
                // Edited here (or made here with the same name): its upload settles it.
                _ => changes.push(Change::KeepLocal(item.name.clone())),
            },
        }
    }
    for item in local {
        let key = item.name.to_lowercase();
        if listed.contains(&key) || hidden.contains(&key) || is_temporary(&item.name) {
            continue;
        }
        // Only what came from the cloud and wasn't changed here goes when the cloud copy does.
        if item.generation.is_some() && item.in_sync {
            changes.push(Change::Remove(item.name.clone()));
        }
    }
    changes
}

// ----- saving ---------------------------------------------------------------------------------

/// The name a local version is kept under when the cloud copy changed while it was being
/// edited here: "report (conflict OFFICE-PC 2026-11-29).docx".
pub fn conflict_name(object: &str, computer: &str, date: &str, attempt: u32) -> String {
    let (dir, file) = match object.rfind('/') {
        Some(i) => object.split_at(i + 1),
        None => ("", object),
    };
    let (stem, ext) = match file.rfind('.') {
        Some(i) if i > 0 => file.split_at(i),
        _ => (file, ""),
    };
    let computer: String = computer.chars().filter(|c| !"<>:\"/\\|?*()".contains(*c) && !c.is_control()).collect();
    let computer = if computer.trim().is_empty() { "this computer".to_string() } else { computer.trim().to_string() };
    let counter = if attempt > 1 { format!(" {attempt}") } else { String::new() };
    format!("{dir}{stem} (conflict {computer} {date}{counter}){ext}")
}

/// The precondition for saving a local file over `object`: the generation it was last in sync
/// with, or "0" (only if there's no such object yet) for a file made here.
pub fn save_precondition(known_generation: Option<&str>) -> String {
    known_generation.filter(|g| !g.is_empty()).unwrap_or("0").to_string()
}

// ----- cache limit ----------------------------------------------------------------------------

/// A file whose data is on this computer, for the cache limit.
#[derive(Debug, Clone, PartialEq)]
pub struct CachedFile {
    pub path: PathBuf,
    /// Bytes on disk.
    pub size: u64,
    /// Last opened (seconds since the epoch).
    pub last_used: i64,
    /// "Always keep on this device": never let go of.
    pub pinned: bool,
    /// Edited and not uploaded yet: letting go would lose the edit.
    pub in_sync: bool,
}

/// Which files to let go of (oldest use first) to bring the cache under `limit`. Pinned files
/// and unsaved edits are never chosen, and neither is anything used in the last `grace` seconds
/// (it's probably still open).
pub fn plan_eviction(files: &[CachedFile], limit: u64, now: i64, grace: i64) -> Vec<PathBuf> {
    let used: u64 = files.iter().map(|f| f.size).sum();
    if used <= limit {
        return Vec::new();
    }
    let mut candidates: Vec<&CachedFile> = files.iter().filter(|f| !f.pinned && f.in_sync && f.size > 0 && now - f.last_used >= grace).collect();
    candidates.sort_by(|a, b| a.last_used.cmp(&b.last_used).then_with(|| b.size.cmp(&a.size)));
    let mut over = used - limit;
    let mut out = Vec::new();
    for file in candidates {
        if over == 0 {
            break;
        }
        over = over.saturating_sub(file.size);
        out.push(file.path.clone());
    }
    out
}

// ----- drive letters (Phase 2) ------------------------------------------------------------------

/// The drive letter to offer: the last free one from Z: down to D:.
pub fn free_drive_letter(used: &[char]) -> Option<char> {
    let used: HashSet<char> = used.iter().map(|c| c.to_ascii_uppercase()).collect();
    ('D'..='Z').rev().find(|c| !used.contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(name: &str, size: u64, generation: &str) -> ObjectInfo {
        ObjectInfo { name: name.into(), size, generation: Some(generation.into()), updated: Some("2026-11-02T10:00:00Z".into()), ..Default::default() }
    }

    fn mapping() -> Mapping {
        Mapping {
            id: "survey".into(),
            name: "Survey".into(),
            bucket: "noaa-pifsc".into(),
            prefix: "cruises/2026/".into(),
            path: PathBuf::from("/home/me/JetStream Cloud/Survey"),
            read_only: false,
            cache_limit: DEFAULT_CACHE_LIMIT,
            permanent_deletes_ok: false,
            drive_letter: None,
            created: 0,
        }
    }

    #[test]
    fn paths_and_object_names_round_trip() {
        let m = mapping();
        let file = m.path.join("leg 1").join("photo.jpg");
        assert_eq!(m.object_for(&file, false).as_deref(), Some("cruises/2026/leg 1/photo.jpg"));
        assert_eq!(m.object_for(&m.path.join("leg 1"), true).as_deref(), Some("cruises/2026/leg 1/"));
        assert_eq!(m.object_for(&m.path, true).as_deref(), Some("cruises/2026/"));
        assert_eq!(m.object_for(&m.path, false), None);
        assert_eq!(m.object_for(Path::new("/elsewhere/photo.jpg"), false), None);
        assert_eq!(m.object_for(Path::new("/home/me/JetStream Cloud/SURVEY/x.jpg"), false).as_deref(), Some("cruises/2026/x.jpg"), "case of the mapped folder");
        assert_eq!(m.object_for(Path::new("/home/me/JetStream Cloud"), true), None);
        assert_eq!(m.path_for("cruises/2026/leg 1/photo.jpg"), Some(file));
        assert_eq!(m.path_for("cruises/2026/bad:name.jpg"), None);
        assert_eq!(m.path_for("other/photo.jpg"), None);
        assert_eq!(m.location(), "gs://noaa-pifsc/cruises/2026/");
    }

    #[test]
    fn mappings_are_saved_and_loaded() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).is_empty());
        let mut m = mapping();
        m.drive_letter = Some('Z');
        save(dir.path(), std::slice::from_ref(&m)).unwrap();
        assert_eq!(load(dir.path()), vec![m.clone()]);
        // Older files without the newer fields still load.
        std::fs::write(
            dir.path().join(MAPPINGS_FILE),
            r#"[{"id":"a","name":"A","bucket":"b","path":"/x"}]"#,
        )
        .unwrap();
        let loaded = load(dir.path());
        assert_eq!(loaded[0].cache_limit, DEFAULT_CACHE_LIMIT);
        assert_eq!(loaded[0].prefix, "");
        assert!(!loaded[0].read_only);
    }

    #[test]
    fn ids_and_folders_are_unique() {
        let m = mapping();
        assert_eq!(new_id("noaa-pifsc", "cruises/2026/", &[]), "noaa-pifsc-cruises-2026");
        assert_eq!(new_id("noaa-pifsc", "", &[]), "noaa-pifsc");
        let taken = Mapping { id: "noaa-pifsc".into(), ..m.clone() };
        assert_eq!(new_id("noaa-pifsc", "", &[taken]), "noaa-pifsc-2");

        let root = tempfile::tempdir().unwrap();
        let first = new_path(root.path(), "Survey: 2026?", &[]).unwrap();
        assert_eq!(first.file_name().unwrap(), "Survey 2026");
        std::fs::create_dir_all(&first).unwrap();
        assert_eq!(new_path(root.path(), "Survey 2026", &[]).unwrap().file_name().unwrap(), "Survey 2026 (2)");
        assert!(new_path(root.path(), "  ...  ", &[]).is_err());
        assert_eq!(clean_folder_name("con"), "con files");
    }

    #[test]
    fn windows_names() {
        for good in ["photo.jpg", "leg 1", "a.b.c", "CONSOLE.txt", "日本.png", ".hidden"] {
            assert!(valid_local_name(good), "{good}");
        }
        for bad in ["", ".", "..", "a:b", "what?", "trailing.", "trailing ", "CON", "nul.txt", "com1", "tab\there", "a\\b"] {
            assert!(!valid_local_name(bad), "{bad:?}");
        }
        for temp in ["~$report.docx", "~WRL0001.tmp", "a.tmp", ".~lock.sheet.ods#", "Thumbs.db", "desktop.ini", "movie.mp4.crdownload"] {
            assert!(is_temporary(temp), "{temp}");
        }
        for real in ["report.docx", "tmp.csv", "template.dotx", "~notes.txt"] {
            assert!(!is_temporary(real), "{real}");
        }
    }

    #[test]
    fn listings_become_entries() {
        let objects = vec![
            object("cruises/2026/", 0, "1"), // the folder's own marker
            object("cruises/2026/b.jpg", 10, "7"),
            ObjectInfo { metadata: Some([(crate::gcs::FILE_MTIME_KEY.to_string(), "1700000000".to_string())].into()), ..object("cruises/2026/A.tif", 20, "8") },
            object("cruises/2026/bad:name.jpg", 1, "9"),
            object("cruises/2026/a.TIF", 1, "10"), // differs from A.tif only in case
            object("cruises/2026/leg1", 3, "11"),  // a file named like a folder
        ];
        let prefixes = vec!["cruises/2026/leg1/".to_string(), "cruises/2026/what?/".to_string()];
        let listing = entries_from("cruises/2026/", &prefixes, &objects);
        let names: Vec<&str> = listing.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["leg1", "A.tif", "b.jpg"], "folders first, then files by name");
        assert!(listing.entries[0].is_dir);
        assert_eq!(listing.entries[1].modified, 1_700_000_000, "the original modified date");
        assert_eq!(listing.entries[2].modified, 1_793_613_600, "else when it was uploaded");
        assert_eq!(listing.entries[2].generation, "7");
        let mut hidden = listing.hidden.clone();
        hidden.sort();
        assert_eq!(hidden, ["cruises/2026/a.TIF", "cruises/2026/bad:name.jpg", "cruises/2026/leg1", "cruises/2026/what?/"]);
    }

    #[test]
    fn blobs() {
        assert_eq!(generation_in(&blob_for("1700000000123456")).as_deref(), Some("1700000000123456"));
        assert_eq!(generation_in(b"other"), None);
        assert_eq!(generation_in(&blob_for("")), None);
        assert_eq!(generation_in(&[0xff, 0xfe]), None);
    }

    fn item(name: &str, generation: Option<&str>, in_sync: bool) -> LocalItem {
        LocalItem { name: name.into(), is_dir: false, generation: generation.map(str::to_string), in_sync, pinned: false, hydrated: false }
    }

    fn entry(name: &str, generation: &str) -> Entry {
        Entry { name: name.into(), object: format!("p/{name}"), is_dir: false, size: 1, modified: 0, generation: generation.into() }
    }

    #[test]
    fn listing_again_finds_what_changed() {
        let local = vec![
            item("same.jpg", Some("1"), true),
            item("changed.jpg", Some("1"), true),
            LocalItem { pinned: true, hydrated: true, ..item("pinned.jpg", Some("1"), true) },
            item("edited-here.jpg", Some("1"), false),
            item("gone.jpg", Some("1"), true),
            item("gone-but-edited.jpg", Some("1"), false),
            item("new-here.jpg", None, false),
            item("~$open.docx", None, false),
            LocalItem { is_dir: true, ..item("made-here", None, false) },
        ];
        let remote = Listing {
            entries: vec![entry("same.jpg", "1"), entry("changed.jpg", "2"), entry("pinned.jpg", "2"), entry("edited-here.jpg", "2"), entry("added.jpg", "5")],
            hidden: vec![],
        };
        let changes = reconcile(&local, &remote);
        assert_eq!(
            changes,
            vec![
                Change::Update { entry: entry("changed.jpg", "2"), download: false },
                Change::Update { entry: entry("pinned.jpg", "2"), download: true },
                Change::KeepLocal("edited-here.jpg".into()),
                Change::Add(entry("added.jpg", "5")),
                Change::Remove("gone.jpg".into()),
            ]
        );
    }

    #[test]
    fn listing_again_handles_case_and_kind_changes() {
        let local = vec![item("Photo.JPG", Some("1"), true), item("was-file", Some("1"), true)];
        let mut folder = entry("was-file", "");
        folder.is_dir = true;
        let remote = Listing { entries: vec![entry("photo.jpg", "1"), folder.clone()], hidden: vec![] };
        assert_eq!(reconcile(&local, &remote), vec![Change::Remove("was-file".into()), Change::Add(folder)]);
        // A hidden name isn't "gone".
        let remote = Listing { entries: vec![], hidden: vec!["p/Photo.JPG".into(), "p/was-file".into()] };
        assert!(reconcile(&local, &remote).is_empty());
    }

    #[test]
    fn conflict_names() {
        assert_eq!(conflict_name("a/b/report.docx", "OFFICE-PC", "2026-11-29", 1), "a/b/report (conflict OFFICE-PC 2026-11-29).docx");
        assert_eq!(conflict_name("notes", "PC", "2026-11-29", 2), "notes (conflict PC 2026-11-29 2)");
        assert_eq!(conflict_name("dir/.bashrc", "", "2026-11-29", 1), "dir/.bashrc (conflict this computer 2026-11-29)");
        assert_eq!(conflict_name("x.tar.gz", "P:C", "d", 1), "x.tar (conflict PC d).gz");
        assert_eq!(save_precondition(Some("17")), "17");
        assert_eq!(save_precondition(None), "0");
        assert_eq!(save_precondition(Some("")), "0");
    }

    fn cached(name: &str, size: u64, last_used: i64, pinned: bool, in_sync: bool) -> CachedFile {
        CachedFile { path: PathBuf::from(name), size, last_used, pinned, in_sync }
    }

    #[test]
    fn cache_lets_go_of_the_oldest_files_first() {
        let files = vec![
            cached("new", 40, 900, false, true),
            cached("old", 30, 100, false, true),
            cached("pinned-old", 50, 10, true, false),
            cached("edited-old", 50, 20, false, false),
            cached("middle", 30, 500, false, true),
            cached("open-now", 30, 995, false, true),
        ];
        // 230 used, limit 180: 50 to free.
        assert_eq!(plan_eviction(&files, 180, 1000, 60), vec![PathBuf::from("old"), PathBuf::from("middle")]);
        assert!(plan_eviction(&files, 1000, 1000, 60).is_empty());
        // Even at limit 0, pinned files, edits and files in use stay.
        let all = plan_eviction(&files, 0, 1000, 60);
        assert_eq!(all, vec![PathBuf::from("old"), PathBuf::from("middle"), PathBuf::from("new")]);
    }

    #[test]
    fn drive_letters() {
        assert_eq!(free_drive_letter(&['C']), Some('Z'));
        assert_eq!(free_drive_letter(&['c', 'z', 'Y']), Some('X'));
        let all: Vec<char> = ('A'..='Z').collect();
        assert_eq!(free_drive_letter(&all), None);
    }
}
