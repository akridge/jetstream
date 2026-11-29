//! The cloud side of "Map in Explorer", against fake-gcs-server (set FAKE_GCS_SERVER to the
//! binary; skipped otherwise). The Windows side is tested on Windows in CI.

use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use jetstream_transfer::auth::TokenProvider;
use jetstream_transfer::gcs::GcsClient;
use jetstream_transfer::mount::remote::{self, Saved};
use jetstream_transfer::mount::state::State;

struct Emulator(Child);

impl Drop for Emulator {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn setup() -> Option<(Emulator, GcsClient, tempfile::TempDir)> {
    let binary = std::env::var("FAKE_GCS_SERVER").ok()?;
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let child = Command::new(binary)
        .args(["-scheme", "http", "-host", "127.0.0.1", "-port", &port.to_string()])
        .args(["-public-host", &format!("127.0.0.1:{port}"), "-backend", "memory", "-log-level", "error"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start fake-gcs-server");
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "fake-gcs-server did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
    let base = format!("http://127.0.0.1:{port}");
    let http = GcsClient::http_client();
    let client = GcsClient::with_base(http.clone(), &base, Arc::new(TokenProvider::none(http.clone())));
    http.post(format!("{base}/storage/v1/b")).json(&serde_json::json!({ "name": "bucket" })).send().await.unwrap().error_for_status().unwrap();
    Some((Emulator(child), client, tempfile::tempdir().unwrap()))
}

async fn put(client: &GcsClient, name: &str, data: &[u8]) -> String {
    let info = client.upload_multipart("bucket", name, data.to_vec(), crc32c::crc32c(data), false).await.unwrap();
    info.generation.unwrap()
}

#[tokio::test]
async fn lists_reads_and_saves_without_overwriting() {
    let Some((_emulator, client, dir)) = setup().await else { return };
    let state = State::in_memory().unwrap();
    let gen = put(&client, "data/photo.jpg", b"0123456789").await;
    put(&client, "data/leg1/a.txt", b"a").await;
    put(&client, "data/bad:name.txt", b"x").await;

    let listing = remote::list(&client, "bucket", "data/").await.unwrap();
    let names: Vec<(&str, bool)> = listing.entries.iter().map(|e| (e.name.as_str(), e.is_dir)).collect();
    assert_eq!(names, [("leg1", true), ("photo.jpg", false)]);
    assert_eq!(listing.hidden, ["data/bad:name.txt"]);
    assert_eq!(listing.entries[1].generation, gen);
    assert_eq!(listing.entries[1].size, 10);

    // Opening part of a file.
    assert_eq!(remote::read(&client, "bucket", "data/photo.jpg", &gen, 2..6).await.unwrap(), b"2345");
    assert_eq!(remote::read(&client, "bucket", "data/photo.jpg", &gen, 8..4096).await.unwrap(), b"89");

    // Saving a file made here: only if nothing has that name.
    let local = dir.path().join("new.csv");
    std::fs::write(&local, b"x,y\n1,2\n").unwrap();
    let Saved::Uploaded(info) = remote::save(&client, "bucket", &state, &local, "data/new.csv", "PC", "2026-11-29").await.unwrap() else { panic!() };
    assert_eq!(info.content_type.as_deref(), Some("text/csv"));
    assert_eq!(state.generation("data/new.csv"), info.generation);

    // Saving over the version this computer had.
    state.synced("data/photo.jpg", &gen, 10).unwrap();
    std::fs::write(&local, b"edited here").unwrap();
    let Saved::Uploaded(edited) = remote::save(&client, "bucket", &state, &local, "data/photo.jpg", "PC", "2026-11-29").await.unwrap() else { panic!() };
    assert_ne!(edited.generation.as_deref(), Some(gen.as_str()));

    // Someone else changes it in the cloud; the next save from here becomes a conflict copy.
    let theirs = put(&client, "data/photo.jpg", b"edited elsewhere").await;
    std::fs::write(&local, b"edited here again").unwrap();
    let saved = remote::save(&client, "bucket", &state, &local, "data/photo.jpg", "OFFICE-PC", "2026-11-29").await.unwrap();
    let Saved::Conflict { copy } = saved else { panic!("{saved:?}") };
    assert_eq!(copy.name, "data/photo (conflict OFFICE-PC 2026-11-29).jpg");
    let current = client.get_object("bucket", "data/photo.jpg").await.unwrap().unwrap();
    assert_eq!(current.generation.as_deref(), Some(theirs.as_str()), "their version is untouched");
    // A second conflict on the same day gets its own name.
    let Saved::Conflict { copy } = remote::save(&client, "bucket", &state, &local, "data/photo.jpg", "OFFICE-PC", "2026-11-29").await.unwrap() else { panic!() };
    assert_eq!(copy.name, "data/photo (conflict OFFICE-PC 2026-11-29 2).jpg");

    // A file made here with the same content as what's there isn't a conflict.
    std::fs::write(&local, b"edited elsewhere").unwrap();
    let Saved::Unchanged(same) = remote::save(&client, "bucket", &state, &local, "data/photo.jpg", "PC", "2026-11-29").await.unwrap() else { panic!() };
    assert_eq!(same.generation.as_deref(), Some(theirs.as_str()));
    assert_eq!(state.generation("data/photo.jpg").as_deref(), Some(theirs.as_str()));
}

#[tokio::test]
async fn moves_deletes_and_makes_folders() {
    let Some((_emulator, client, _dir)) = setup().await else { return };
    let bucket = client.get_bucket("bucket").await.unwrap();
    let state = State::in_memory().unwrap();
    let gen = put(&client, "data/a.txt", b"a").await;
    put(&client, "data/sub/b.txt", b"b").await;
    put(&client, "data/sub/deeper/c.txt", b"c").await;
    state.synced("data/a.txt", &gen, 1).unwrap();
    state.synced("data/sub/b.txt", "1", 1).unwrap();

    remote::move_item(&client, &bucket, &state, "data/a.txt", "data/renamed.txt").await.unwrap();
    assert!(client.get_object("bucket", "data/a.txt").await.unwrap().is_none());
    assert!(client.get_object("bucket", "data/renamed.txt").await.unwrap().is_some());
    assert!(state.generation("data/renamed.txt").is_some());

    remote::move_item(&client, &bucket, &state, "data/sub/", "data/moved/").await.unwrap();
    let names: Vec<String> = client.list("bucket", "data/").await.unwrap().into_iter().map(|o| o.name).collect();
    assert_eq!(names, ["data/moved/b.txt", "data/moved/deeper/c.txt", "data/renamed.txt"]);
    assert_eq!(state.generation("data/moved/b.txt").as_deref(), Some("1"));

    // A folder made here and not in the cloud yet: nothing to move.
    remote::move_item(&client, &bucket, &state, "data/local-only/", "data/still-local/").await.unwrap();

    // Moving onto something that's there fails, leaving both.
    put(&client, "data/other.txt", b"o").await;
    assert!(remote::move_item(&client, &bucket, &state, "data/renamed.txt", "data/other.txt").await.is_err());
    assert!(client.get_object("bucket", "data/renamed.txt").await.unwrap().is_some());

    remote::make_folder(&client, &bucket, "data/empty/").await.unwrap();
    remote::make_folder(&client, &bucket, "data/empty/").await.unwrap();
    let listing = remote::list(&client, "bucket", "data/").await.unwrap();
    assert!(listing.entries.iter().any(|e| e.name == "empty" && e.is_dir), "{listing:?}");

    remote::delete_item(&client, &bucket, &state, "data/moved/").await.unwrap();
    remote::delete_item(&client, &bucket, &state, "data/renamed.txt").await.unwrap();
    remote::delete_item(&client, &bucket, &state, "data/never-was.txt").await.unwrap();
    let names: Vec<String> = client.list("bucket", "data/").await.unwrap().into_iter().map(|o| o.name).collect();
    assert_eq!(names, ["data/empty/", "data/other.txt"]);
    assert_eq!(state.generation("data/moved/b.txt"), None);
}
