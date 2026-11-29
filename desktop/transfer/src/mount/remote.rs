//! The cloud side of a mapping: listing a folder, reading part of a file, saving a file
//! without overwriting someone else's newer version, and moving or deleting.

use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{anyhow, bail, Result};

use super::state::State;
use super::{conflict_name, entries_from, save_precondition, Listing};
use crate::fileops::{self, retry, Item, OpProgress};
use crate::gcs::{BucketInfo, GcsClient, GcsError, ObjectInfo, UploadExtras};
use crate::throttle::Throttle;

/// Everything in folder `dir` (a prefix ending in "/", or "" for the top of the bucket).
pub async fn list(client: &GcsClient, bucket: &str, dir: &str) -> Result<Listing> {
    let mut prefixes = Vec::new();
    let mut objects = Vec::new();
    let mut token: Option<String> = None;
    loop {
        let page = client.list_dir(bucket, dir, token.as_deref(), 1000, true).await?;
        prefixes.extend(page.prefixes);
        objects.extend(page.objects);
        match page.next_page_token {
            Some(next) => token = Some(next),
            None => break,
        }
    }
    Ok(entries_from(dir, &prefixes, &objects))
}

/// Bytes `range` of one version of an object (fewer at the end of the file).
pub async fn read(client: &GcsClient, bucket: &str, object: &str, generation: &str, range: Range<u64>) -> Result<Vec<u8>, GcsError> {
    if range.is_empty() {
        return Ok(Vec::new());
    }
    let generation = Some(generation).filter(|g| !g.is_empty());
    retry(|| client.download_range(bucket, object, generation, range.start, range.end - 1)).await
}

/// How a save went.
#[derive(Debug, Clone)]
pub enum Saved {
    /// The cloud copy is now this file.
    Uploaded(ObjectInfo),
    /// The cloud already had exactly this content (a file put back as it was).
    Unchanged(ObjectInfo),
    /// The cloud copy changed since this file was last in sync with it, so this file was saved
    /// beside it under another name (the object's name in `copy`).
    Conflict { copy: ObjectInfo },
}

/// Upload a local file as `object`, replacing only the version it was last in sync with (or
/// only if there's no such object, for a file made here). When the cloud copy has changed
/// meanwhile, nothing is overwritten: the local file goes up as a conflict copy instead.
pub async fn save(client: &GcsClient, bucket: &str, state: &State, path: &Path, object: &str, computer: &str, date: &str) -> Result<Saved> {
    let meta = tokio::fs::metadata(path).await?;
    if !meta.is_file() {
        bail!("not a file");
    }
    let throttle = Throttle::new(0);
    let cancel = AtomicBool::new(false);
    let details = UploadExtras::for_file(&meta, object);
    let precondition = save_precondition(state.generation(object).as_deref());
    let attempt = UploadExtras { if_generation_match: Some(precondition), ..details.clone() };
    match crate::localops::put_file(client, path, bucket, object, &attempt, &throttle, &cancel).await {
        Ok(info) => {
            state.synced(object, info.generation.as_deref().unwrap_or_default(), info.size)?;
            return Ok(Saved::Uploaded(info));
        }
        Err(GcsError::AlreadyExists) => {}
        Err(e) => return Err(anyhow!("{e}")),
    }

    // Changed in the cloud meanwhile (or made there and here at the same time). If it's the
    // same content after all, there's nothing to keep apart.
    if let Some(current) = client.get_object(bucket, object).await.map_err(|e| anyhow!("{e}"))? {
        let owned = path.to_path_buf();
        let local_crc = tokio::task::spawn_blocking(move || crate::localops::file_crc(&owned)).await??;
        if current.size == meta.len() && current.crc32c.as_deref() == Some(crate::gcs::crc32c_b64(local_crc).as_str()) {
            state.synced(object, current.generation.as_deref().unwrap_or_default(), current.size)?;
            return Ok(Saved::Unchanged(current));
        }
    }
    for n in 1..=50 {
        let copy = conflict_name(object, computer, date, n);
        let attempt = UploadExtras { if_generation_match: Some("0".into()), ..UploadExtras::for_file(&meta, &copy) };
        match crate::localops::put_file(client, path, bucket, &copy, &attempt, &throttle, &cancel).await {
            Ok(info) => {
                state.synced(&copy, info.generation.as_deref().unwrap_or_default(), info.size)?;
                return Ok(Saved::Conflict { copy: info });
            }
            Err(GcsError::AlreadyExists) => continue,
            Err(e) => return Err(anyhow!("{e}")),
        }
    }
    bail!("too many conflict copies of {object}")
}

fn parent_and_name(object: &str) -> (&str, &str) {
    let trimmed = object.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(i) => (&object[..=i], &trimmed[i + 1..]),
        None => ("", trimmed),
    }
}

async fn run_plan(client: &GcsClient, bucket: &BucketInfo, plan: &fileops::Plan) -> Result<()> {
    let progress = OpProgress::default();
    let result = fileops::run(client, plan, bucket.soft_delete_seconds > 0, &progress).await;
    if let Some(failure) = result.failures.first() {
        bail!("{}", failure.error);
    }
    if result.failed > 0 {
        bail!("{} items couldn't be changed", result.failed);
    }
    if result.skipped > 0 {
        bail!("something with that name is already there");
    }
    Ok(())
}

/// Move or rename a file or folder (folders end in "/") in the cloud, as Explorer did locally.
pub async fn move_item(client: &GcsClient, bucket: &BucketInfo, state: &State, from: &str, to: &str) -> Result<()> {
    if from == to {
        return Ok(());
    }
    if from.ends_with('/') != to.ends_with('/') {
        bail!("can't turn a file into a folder");
    }
    let (to_parent, to_name) = parent_and_name(to);
    // A folder that exists only on this computer has nothing in the cloud to move.
    if from.ends_with('/') && client.list_raw(&bucket.name, from, None, "name", false).await?.0.is_empty() {
        return Ok(());
    }
    let plan = fileops::plan_transfer(client, bucket, &[Item { path: from.to_string() }], &bucket.name, to_parent, Some(to_name), true).await?;
    run_plan(client, bucket, &plan).await?;
    state.moved(from, to)?;
    Ok(())
}

/// Delete a file or folder (folders end in "/") in the cloud. Buckets that keep deleted files
/// let them be restored from Cloud storage → Recently deleted.
pub async fn delete_item(client: &GcsClient, bucket: &BucketInfo, state: &State, object: &str) -> Result<()> {
    let exists = if object.ends_with('/') {
        !client.list_raw(&bucket.name, object, None, "name", false).await?.0.is_empty()
    } else {
        client.get_object(&bucket.name, object).await.map_err(|e| anyhow!("{e}"))?.is_some()
    };
    if exists {
        let plan = fileops::plan_delete(client, bucket, &[Item { path: object.to_string() }]).await?;
        run_plan(client, bucket, &plan).await?;
    }
    state.forget(object)?;
    Ok(())
}

/// Make an empty folder (prefix ending in "/") in the cloud; fine if it's already there.
pub async fn make_folder(client: &GcsClient, bucket: &BucketInfo, prefix: &str) -> Result<()> {
    if !client.list_raw(&bucket.name, prefix, None, "name", false).await?.0.is_empty() {
        return Ok(());
    }
    let created = if bucket.hierarchical_namespace {
        client.create_folder(&bucket.name, prefix).await
    } else {
        client.upload_multipart(&bucket.name, prefix, Vec::new(), crc32c::crc32c(&[]), true).await.map(|_| ())
    };
    match created {
        Ok(()) | Err(GcsError::AlreadyExists) => Ok(()),
        Err(e) => Err(anyhow!("{e}")),
    }
}

/// Can this account change the bucket? (Read-only mappings are made for those who can't.)
pub async fn can_write(client: &GcsClient, bucket: &str) -> bool {
    let wanted = ["storage.objects.create", "storage.objects.delete"];
    client.test_permissions(bucket, &wanted).await.map(|granted| wanted.iter().all(|p| granted.iter().any(|g| g == p))).unwrap_or(false)
}

/// For stopping long work (re-listing many folders) at exit.
pub fn stopped(flag: &AtomicBool) -> bool {
    flag.load(Ordering::Relaxed)
}
