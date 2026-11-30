# JetStream Desktop changes

The desktop app has its own version, separate from the `jetstream` Python package.
Each release's notes come from its section here (`## 0.2.0`, ...).

## 0.2.0

The first release of the new desktop app: synced folders, a cloud file manager and a faster
upload engine, in one window.

### Uploads
- **Large files upload in parallel parts** and are joined in the cloud, checked by checksum. Turn it off in Settings if a bucket needs MD5 checksums.
- **Pause and stop take effect at once.** Resuming picks up where it left off, including partly uploaded files.
- **Speed check:** finds out what limits uploads (the disk or share, the network, or per-file overhead) without storing anything in the bucket.
- **Faster on network shares:** folders are listed many at a time.
- **Internet drops are waited out.** Uploads pause while the connection is down and continue when it's back, without failing files.
- **Preview, then upload.** A preview can go straight on to the upload, reusing what it already worked out.
- **Uploads keep file details:** a proper file type (images open in the browser, not as downloads) and the original modified and created dates.
- **Verification receipts** prove that every file reached the cloud intact. They run quietly after each sync and open as a receipt in the app: what's verified, what isn't and how to fix it, earlier receipts, and a printable copy.
- Speed limit, download to this computer, and drop files onto the window to upload them.

### Folders
- **Many folders, easy to manage:** a summary of what's backed up and what needs you, search, filters with counts, tags, hiding finished projects, sorting with problems first, a compact list view and keyboard shortcuts.
- **Search or do anything (Ctrl+K):** jump to any view or run any action on any folder by typing.
- **Upload complete:** a finished sync says what it uploaded, how much and how fast.
- **A friendly start:** three steps to a first verified upload, ticked off as they happen; milestones along the way (1,000 files, 1 TB, …).
- **Activity by day:** "Today · 3 syncs · 1,240 files uploaded · 8.4 GB".
- **Folders always show what's new** and can upload new files on their own after a quiet period.
- **Folders are watched:** new files are noticed within seconds.
- **Add several folders at once**, choose subfolders, and upload all of them from one bar.
- **Compare** a folder with its cloud copy, with live progress.
- Scheduled syncs, and a choice to create a folder named after the source in the destination.

### Cloud storage
- A file manager for buckets: rename, move, copy, delete and restore.
- **Catalogs:** the catalog tool, rebuilt in the app. Images by default and any other kind of file as an option, grouping that updates as you change it, group thumbnails and a gallery, and no 50,000-file limit. The OASIS JSON is identical to the classic tool's; detailed CSV/JSON exports and NOAA InPort / ISO 19115 dataset information are new.
- **Thumbnails** for images (optional), with a size-limited cache.
- **Preview pane:** a larger image, the start of CSV and text files, and every detail of the selected file (original dates, checksums, storage class, custom metadata). Reads only the first 64 KB of big files.
- **Fix file details** adds file types and original dates to files uploaded by older versions, without uploading them again. It shows live progress, before and after for each file, and a summary when it's done.
- **Starred locations** in the sidebar, one click away.
- Folder insights and cloud cleanup.

### Windows
- **Map in Explorer:** show a bucket or folder as a folder in File Explorer (and optionally a drive letter), OneDrive-style. Files download when opened and upload when saved; renames, moves and deletes happen in the bucket; edits that clash with someone else's are kept as conflict copies; downloaded copies stay under a space limit you set. No extra programs or admin rights.
- **Portable build:** unzip and run, no install. Settings and history stay next to the app.
- The app checks for new versions and says when one is available (turn this off in Settings), and shows what's new after an update.
- **Notifications your way:** for every finished job, only for problems, or off, with quiet hours.
