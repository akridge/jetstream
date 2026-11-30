//! "Map in Explorer" on real Windows (the Cloud Files API), against fake-gcs-server.
//!
//! Runs on Windows when FAKE_GCS_SERVER points to the emulator; skipped otherwise. Renames
//! and deletes are done by another process (cmd), as Explorer would: Windows doesn't call back
//! for the provider's own listings, renames and deletes (which is how it keeps folders current).
#![cfg(windows)]

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jetstream_transfer::auth::TokenProvider;
use jetstream_transfer::gcs::GcsClient;
use jetstream_transfer::mount::cloudfiles::{self, Manager};
use jetstream_transfer::mount::{Mapping, MountEvent};

struct Emulator(Child);

impl Drop for Emulator {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_emulator() -> Option<(Emulator, String)> {
    let binary = std::env::var("FAKE_GCS_SERVER").ok()?;
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let child = Command::new(binary)
        .args(["-scheme", "http", "-host", "127.0.0.1", "-port", &port.to_string()])
        .args(["-public-host", &format!("127.0.0.1:{port}"), "-backend", "memory", "-log-level", "error"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start fake-gcs-server");
    let deadline = Instant::now() + Duration::from_secs(20);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "fake-gcs-server did not start");
        std::thread::sleep(Duration::from_millis(100));
    }
    Some((Emulator(child), format!("http://127.0.0.1:{port}")))
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// A folder's names as another program sees them (listing from this process doesn't make
/// Windows ask the provider for the folder's contents).
fn list(dir: &Path) -> Vec<String> {
    let out = Command::new("cmd").args(["/C", "dir", "/b"]).current_dir(dir).output().unwrap();
    let mut names: Vec<String> = String::from_utf8_lossy(&out.stdout).lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
    names.sort();
    names
}

fn cmd(args: &str, dir: &Path) {
    let status = Command::new("cmd").args(["/C", args]).current_dir(dir).status().unwrap();
    assert!(status.success(), "cmd /C {args}");
}

#[test]
fn map_open_save_rename_delete_conflict_and_free_up_space() {
    let Some((_emulator, base)) = start_emulator() else { return };
    if !cloudfiles::supported() {
        assert!(std::env::var_os("JETSTREAM_REQUIRE_CLOUD_FILES").is_none(), "this Windows has no Cloud Files API");
        eprintln!("this Windows has no Cloud Files API; skipped");
        return;
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _context = rt.enter();
    let http = GcsClient::http_client();
    let client = GcsClient::with_base(http.clone(), &base, Arc::new(TokenProvider::none(http.clone())));
    let put = |name: &str, data: &[u8]| {
        rt.block_on(client.upload_multipart("bucket", name, data.to_vec(), crc32c::crc32c(data), false)).unwrap();
    };
    let get = |name: &str| -> Option<Vec<u8>> {
        let info = rt.block_on(client.get_object("bucket", name)).unwrap()?;
        Some(rt.block_on(client.download_range("bucket", name, info.generation.as_deref(), 0, info.size.max(1) - 1)).unwrap())
    };
    rt.block_on(async { http.post(format!("{base}/storage/v1/b")).json(&serde_json::json!({ "name": "bucket" })).send().await }).unwrap();
    put("data/a.txt", b"hello");
    put("data/sub/b.txt", &vec![7u8; 300_000]);

    // Not under the temp folder: Windows refuses sync roots there.
    let work = std::env::current_dir().unwrap().join("target").join(format!("mount-test-{}", std::process::id()));
    std::fs::create_dir_all(&work).unwrap();
    let root: PathBuf = work.join("Survey");
    let mapping = Mapping {
        id: format!("test-{}", std::process::id()),
        name: "Survey".into(),
        bucket: "bucket".into(),
        prefix: "data/".into(),
        path: root.clone(),
        read_only: false,
        cache_limit: 1 << 30,
        permanent_deletes_ok: true, // the emulator keeps no deleted files
        drive_letter: None,
        created: 0,
    };
    let events: Arc<Mutex<Vec<MountEvent>>> = Arc::default();
    let sink = events.clone();
    let manager = Manager::new(Arc::new(move |e| sink.lock().unwrap().push(e))).unwrap();
    manager.start(&mapping, client.clone(), &work.join("state")).unwrap();

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Listing and opening.
        assert_eq!(list(&root), ["a.txt", "sub"]);
        assert_eq!(std::fs::metadata(root.join("a.txt")).unwrap().len(), 5, "placeholders have the cloud size");
        assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"hello");
        assert_eq!(list(&root.join("sub")), ["b.txt"], "opening a folder lists it");
        assert_eq!(std::fs::read(root.join("sub").join("b.txt")).unwrap().len(), 300_000);

        // Saving a new file and editing one.
        std::fs::write(root.join("new.txt"), b"made here").unwrap();
        wait_for("new.txt uploaded", || get("data/new.txt").as_deref() == Some(b"made here"));
        std::fs::write(root.join("a.txt"), b"edited here").unwrap();
        wait_for("a.txt uploaded", || get("data/a.txt").as_deref() == Some(b"edited here"));

        // New folders, and renames done by another program.
        std::fs::create_dir(root.join("new folder")).unwrap();
        wait_for("folder made", || get("data/new folder/").is_some());
        cmd("ren new.txt renamed.txt", &root);
        wait_for("renamed in the cloud", || get("data/renamed.txt").is_some() && get("data/new.txt").is_none());

        // Changed in the cloud while edited here: kept as a conflict copy.
        std::thread::sleep(Duration::from_secs(3)); // let a.txt be marked in sync
        put("data/a.txt", b"edited elsewhere");
        std::fs::write(root.join("a.txt"), b"edited here again").unwrap();
        wait_for("conflict copy", || {
            let listing = rt.block_on(client.list("bucket", "data/")).unwrap();
            listing.iter().any(|o| o.name.starts_with("data/a (conflict "))
        });
        assert_eq!(get("data/a.txt").as_deref(), Some(&b"edited elsewhere"[..]), "their version untouched");
        assert!(events.lock().unwrap().iter().any(|e| e.kind == "conflict"));

        // Deleting by another program deletes in the cloud.
        cmd("del renamed.txt", &root);
        wait_for("deleted in the cloud", || get("data/renamed.txt").is_none());

        // Free up space lets go of downloaded copies; reading downloads again.
        std::thread::sleep(Duration::from_secs(1));
        let freed = manager.free_up_space(&mapping.id).unwrap();
        assert!(freed >= 300_000, "freed {freed}");
        assert_eq!(std::fs::read(root.join("sub").join("b.txt")).unwrap().len(), 300_000);
    }));

    manager.remove(&mapping).unwrap();
    assert!(!root.exists(), "Unmap removes the local folder");
    let _ = std::fs::remove_dir_all(&work);
    if let Err(panic) = result {
        eprintln!("events: {:#?}", events.lock().unwrap());
        std::panic::resume_unwind(panic);
    }
}
