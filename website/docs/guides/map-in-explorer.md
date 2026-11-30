# Map in Explorer

Show a bucket, or a folder in one, as a folder in **File Explorer** on Windows. It works the way OneDrive does:

- everything in the bucket appears at once, but nothing downloads until you open it;
- what you save there uploads by itself;
- downloaded copies are let go of when they pass a space limit you set, so the bucket can't fill your C: drive.

It works in Explorer and in every program's **Open** and **Save** boxes (Word, Excel, ArcGIS, image viewers…), and can also be shown as a drive letter such as **Z:**. It needs no extra programs and no administrator rights, so it works in the portable build too. It's built on the Windows feature OneDrive uses (Windows 10 version 1709 or later, and Windows 11).

![The Map in Explorer sheet](../assets/screens/map-sheet.webp){ .screen }

## Mapping a bucket or folder

1. In **Cloud storage**, open the bucket or folder.
2. Choose **Map in Explorer…** in the toolbar (or right-click a folder → **Map in Explorer…**).
3. Choose:
    - **Name:** it appears as **JetStream – *name*** in Explorer's sidebar, in `C:\Users\you\JetStream Cloud\name`.
    - **Access:** **Open and save**, or **Open only**. If your account can only read the bucket, it's open only.
    - **Space on this computer:** how much downloaded data is kept (5 GB by default).
    - **Also show it as a drive:** optional, for programs that want a drive letter.
4. Choose **Map**. Explorer opens it.

Once a folder is mapped, Cloud storage shows **Open in Explorer** for it and for every folder inside it.

## Using it

| You do this in Explorer | What happens |
| --- | --- |
| Open a folder | Its contents are listed from the bucket the first time (a cloud icon means *not downloaded yet*). |
| Open a file | It downloads, then opens. It stays on this computer for next time (a check mark). |
| Save, or copy files in | They upload a couple of seconds after you finish, with their type and original dates. |
| Make a folder | It's made in the bucket too. |
| Rename or move | Renamed or moved in the bucket (nothing is downloaded or uploaded again). |
| Delete | Deleted in the bucket (see [Deleting](#deleting)). |
| Right-click → **Always keep on this device** | Downloads it and keeps it, whatever the space limit. |
| Right-click → **Free up space** | Lets go of the downloaded copy; it stays in the cloud. |

Changes made in the bucket by other people or programs appear within a few minutes in folders you've opened. **Settings → Mapped in Explorer → ↻** checks straight away.

### When someone else changed the file too

If the copy in the cloud changed while you were editing yours, nothing is overwritten. Your version is kept beside theirs as

`report (conflict YOUR-PC 2026-11-29).docx`

and JetStream tells you. Compare the two and keep what you need.

### Deleting

If the bucket keeps deleted files (soft delete), deleted files can be restored for as long as the bucket keeps them, from **Cloud storage → Recently deleted**.

If the bucket doesn't keep deleted files, a delete would be permanent. So deleting in Explorer is **turned off** unless you tick **Allow deleting from Explorer anyway** when mapping. You can always delete in Cloud storage instead, where JetStream shows what will go first.

## Space on this computer

![Settings: Mapped in Explorer](../assets/screens/mapped-settings.webp){ .screen }

**Settings → Mapped in Explorer** shows each mapping, whether it's connected, how much space its downloaded files use, and lets you:

- change the space limit or drive letter;
- **Free up space:** let go of every downloaded copy that isn't pinned, edited or open;
- **Open** it in Explorer;
- **Unmap** it: the folder and its downloaded copies leave this computer, and **nothing changes in the cloud**. If some files you saved haven't uploaded yet, JetStream lists them and asks first.

When the limit is passed, the files you haven't opened for the longest are let go of first. Files pinned with **Always keep on this device**, files you've changed that haven't uploaded, and files opened in the last two minutes are never let go of.

## Good to know

- **JetStream needs to be running** (it keeps running in the tray when you close its window). While it isn't, files already downloaded still open, but others don't, and saved files upload when it starts again.
- **Offline:** downloaded files open; saving works, and uploads wait until you're back online.
- **Names Windows can't use** (with `:`, `?`, `*`, `"`, `<`, `>`, `|`, `\`, or ending in a dot or space) and names that differ only in upper and lower case aren't shown in the mapped folder. Use Cloud storage for those.
- **Very large folders** (tens of thousands of files in one folder) take a while to list the first time, as with any cloud folder.
- **Search and antivirus:** Windows Search and Microsoft Defender don't download cloud files to scan or index them. Other tools that read every file on a drive can. Point them elsewhere, or use **Open only** and a small space limit.
- The drive letter is set up again each time JetStream starts (Windows forgets it at sign-out).
