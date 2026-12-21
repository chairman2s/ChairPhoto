---
title: "EO1 frame"
description: "Keep albums on an Electric Objects EO1 frame (eo1bian-server) in step, as 9:16 portrait JPEGs."
tags:
  - chairphoto/module
  - chairphoto/render
aliases:
  - "eo1bian"
---

# EO1 frame

> **Being replaced.** This module is to be replaced by ChairFrame publishing (`docs/plans/chairframe.md`). This page describes the code as it is until then.

The `eo1` module keeps folders in an eo1bian-server library in step with chosen ChairPhoto
albums. The server shows each folder as an album on an Electric Objects EO1, a portrait
1080×1920 frame. ChairPhoto writes the files; the server only reads them, and rejects any
picture that is square or landscape after EXIF orientation.

Behind the `eo1` Cargo feature (on by default), in core and app alike. Module id `eo1`.

## What the user sees

**Preferences → EO1 frame**

| Setting | Default | Notes |
|---|---|---|
| EO1 folder | none | The server's library, mounted on this machine (a NAS share). Nothing syncs until it is set. Saving a new folder confirms it as the share (see "The share marker"). |
| Server address | none | Optional, e.g. `http://192.168.1.13:8090`. Only used to ask the server to rescan. |
| Long edge | 3840 | 3840 or 1920. |
| JPEG quality | 90 | 80–95. |

Under the folder, when something stands between it and a sync, the tab says what: the
folder has no marker (is the share mounted?), holds another share, is offline, or was set
before the marker existed. When confirming the folder as it is answers it, **Use this
folder** does that. It acts on the saved folder only, and is off while the field holds
another one: Save confirms a new folder.

Below the settings, the linked albums ("Christmas → Christmas"), each with its last sync
time and result and an **Unlink…** that asks whether to delete the module's files from
that EO1 album or keep them. **Sync now** / **Cancel**. Settings are per catalog (the
`settings` table, `eo1.*` keys, shared by the module and its backend through
`BACKEND_NAMESPACES`).

**More ⋯ → Modules → EO1 frame**

- **Link album to EO1…** Pick an album or smart album and name the EO1 album (by default
  the album's name, made safe for the share). Links it and syncs it once.
- **Sync EO1 albums now.** Every link, as one cancellable job. Progress, then a summary,
  on the status line: `EO1: Christmas — 12 written, 3 removed, 2 need a crop`.
- **Send selection to EO1…** Writes the selection once to an EO1 album the share already
  has, or a new one. Sent files are recorded but belong to no link, so no sync removes
  them. A file a link had written for a sent photo becomes the Send's, rewritten or not.
  A sync re-reads each record just before deleting its file and leaves one that changed
  since its claim (a Send took it over).
- **Set EO1 crop…** The modal described below.

There is no automatic sync: every run is one of these actions.

## Files on the share

`<EO1 folder>/<EO1 album>/<YYYY-MM-DD> <title or original name> [<photo uuid>].jpg`

- The bracket holds the photo's UUID (`photos.uuid`, lowercase), its identity in every
  catalog. Two catalogs holding the same photo (a laptop's and a desktop's) syncing to one
  share give its file the same name, so the second finds the first's file unrecorded and
  skips it rather than putting a duplicate on the frame. Row ids and version ids are per
  catalog and are kept only in the records.

- The EO1 album name is sanitised: `/ \ : * ? " < > |` become `-`, control characters are
  dropped, whitespace is collapsed, leading `.` and `@` are stripped (the server and
  Synology hide those), and the name is cut at 80 characters.
- No capture date gives `undated`. No title gives the original's file stem, else `photo`.
- The chosen version is the photo's cover (the version the library shows); records and
  crops keep its version id, `0` for the original.

**Writing a file.** Render, write `<name>.part`, fsync, record the write as in progress,
rename into place, finish the record. A stop at any point leaves whole JPEGs and `.part`
leftovers only; the in-progress record makes the next sync write that file again.

**What a sync touches.** Only names it has recorded in `eo1__files`:

1. Before anything is written, the EO1 folder must exist, be writable, and hold the share
   marker naming the share this catalog confirmed (next section). An unmounted share's
   empty mount point has no marker, on the first sync as on any other. Otherwise the sync
   stops with nothing written. Before it creates an album folder and before its deletes, a
   run checks again: the folder is still the directory it started on (the same device and
   inode, on Unix), writable, and holds that marker. A share that drops mid-run leaves an
   empty mount point that fails this check: the sync stops there instead of writing onto
   the mount point or dropping the records of files still on the share. Writes into an
   album folder that already exists are not re-checked.
2. A photo whose file is missing or whose render inputs changed is rewritten. The inputs
   are the chosen version and its edit, the user's rotation, the crop, long edge, quality,
   title, caption, capture date and the file name. An edit, rotation, crop or cover-version
   change rewrites the file under the same name. A title or capture-date change gives a new name: the new file is
   written, then the old one deleted.
   Until the new file is written (its original offline, a render failure, a crop still
   needed) the old one stays.
3. A link's files whose photo left the album (or was trashed) are deleted. Membership is
   read from the album itself, not from what the grid lists: a member flagged missing
   (its folder being rescanned, its volume unmounted) is still a member, and keeps its
   file; so does a stacked photo the user put in an explicit album. A smart album leaves
   stacked children out, as the library does. A file already gone counts as deleted only when its
   album folder is there and readable; otherwise the record stays (Unlink alike). An album
   folder is never created just to delete from it.
4. A file the module has no record of is never touched, even at a name it would use: that
   photo is skipped. Nor is a recorded file another catalog wrote since (see "Whose file
   it is").
5. When something was written or removed and a server address is set, the server is asked
   to rescan: `POST <server>/api/ui/rescan`, no body, 5 s timeout. This is the module's
   only network call and carries no photo data. A failed rescan is reported, not fatal:
   the server rescans by itself.

Videos are skipped. A photo whose original is offline is skipped.

## The share marker

A hidden file at the EO1 folder's root, `.chairphoto-eo1`, says "this is the share". It is
JSON: the format version, the share's id (a UUID v4 minted with the marker, never
changed), and the identities (`settings.catalog_uuid`) of the catalogs that confirmed it.
No photo data, no path, no network call. eo1bian-server shows the folders under its
library as albums and hides names that start with `.` (see "Files on the share"), so the
frame never shows it. No decision reads the catalog list; it tells whoever looks at the
share which catalogs write there.

- **Confirming a folder** is how a marker is made: the user saves a new EO1 folder in
  Preferences, or clicks Use this folder. ChairPhoto adopts the marker the folder holds
  (adding its catalog to it), or creates one, and stores the share's id in the catalog
  (`eo1.share`). A marker is written whole beside its name and then linked into place,
  so no one reads a half-written one and a stop part-way leaves none. A marker that cannot
  be read is never replaced (it may be another ChairPhoto's, or not ours): the message says
  to delete the hidden file and click Use this folder. A sync never creates a
  marker. If the catalog cannot store the share, a marker this confirmation created is
  removed again.
- **A lost marker** (deleted by hand, or left behind by a NAS migration that skipped
  dotfiles): Use this folder on the folder the catalog already has recreates the marker
  with the catalog's own share id, so its records there still match its files.
- **An empty folder where this catalog wrote files** is most likely an unmounted share's
  mount point. Use this folder there is refused, saying so, and the tab offers **Use this
  folder anyway** for a folder that really is the share now. A refusal rather than a
  warning before a confirmation: the safe answer is in core, so every caller gets it, and
  the user's second click is the same either way.
- **Saving with the folder unchanged** confirms nothing. A share that is down while the
  user changes the quality leaves an empty mount point, and that is not taken for it.
- **A sync** (and Unlink with Delete files) goes ahead only when the folder's marker
  names the share this catalog confirmed. No marker: "is the share mounted?" Another
  share's marker: the folder holds another share now. Either way nothing is written, and
  Use this folder answers it once the user has checked.
- So a new, empty share is not refused for good (confirming it makes it the share), and
  an unmounted share's mount point is never written to, even on the very first sync.
- **Records belong to a share.** Each record names the share it was written to. A sync
  reads and deletes only the confirmed share's records; another share's wait, untouched,
  until the folder points at that share again (Unlink with Delete files counts them as
  kept). Records written before markers name no share; Use this folder on the folder
  they were written to makes them that share's, and another folder leaves them to none.
- Two catalogs (a laptop's and a desktop's) confirming one folder share its marker. A
  catalog whose folder was set before the marker existed has no share until the user
  clicks Use this folder.

## Whose file it is

Two catalogs holding the same photo name its file alike on a shared EO1 folder. A record
can go stale: catalog A wrote the file, it was deleted on the share (the server's page, or
by hand), and catalog B wrote it again under its own record. A's record still names it.

So every file carries its writer: a JPEG comment segment (COM, after the APP segments)
reading `chairphoto-eo1 catalog=<catalog uuid>`, the writing catalog's
`settings.catalog_uuid`. Before a sync rewrites a recorded file that is there, before it
deletes one, and before Unlink deletes one, it reads that stamp (the file's head only). A
file another catalog wrote is left as it is, and the stale record is dropped (counted as
skipped; Unlink counts it as kept); from then on the name is an unrecorded file, skipped.

- In the file, not beside it: it is renamed into place with the file, copied with it to a
  new NAS, and no second file can drift from it.
- The catalog, not the write: a sync that stopped between recording a write and renaming
  it into place still knows its own file.
- A file with no stamp (written before stamps, or replaced by hand) is decided by the
  record, as before. A copy of a catalog file shares its `catalog_uuid`, so two copies of
  one catalog cannot tell each other's files apart.

## The export format

The server rejects anything that is not exactly 9:16, so every file is:

- exactly 9:16, at most 2160×3840 (or 1080×1920 with long edge 1920), never upscaled.
  Below 1080×1920 the file is still written and counted as *soft on the frame*;
- sRGB with an embedded ICC profile, EXIF Orientation 1 (pixels upright);
- baseline JPEG, 4:2:0, at the set quality;
- carrying the capture date (EXIF `DateTimeOriginal`, `DateTime`), the title (XMP
  `dc:title`) and the caption (EXIF `ImageDescription`, XMP `dc:description`), and the
  writer's stamp (a JPEG comment naming the catalog, see "Whose file it is"), and nothing
  else: no GPS, no maker notes, no other metadata.

The pixels come from the same render as Show-off export (`export::render_export_image`):
the version's edit applied on the EXIF-oriented frame, then turned by the user's rotation
(`photos.user_rotation`, as the loupe and grid draw it), so a photo stored landscape that
the user turned upright is a portrait. They are taken as sRGB.

## The crop

| Frame shape | Default |
|---|---|
| Portrait within 1% of 9:16 | Sent whole (trimmed by a pixel or two to exactly 9:16). |
| Other portrait | A full-height 9:16 slice, centred on the tagged faces, else centred. Sent without asking. |
| Square (aspect ≥ 0.99) or landscape | *Needs a look*: not sent until a crop is confirmed. |

"Tagged faces" are face rows with a person and not ignored; the slice centres on their
union box, mapped through the version's plain crop (a straightened or perspective-corrected
version falls back to centred), then turned by the user's rotation. With the Faces module disabled in this catalog, or `faces`
compiled out, the default is centred.

A confirmed crop is stored per photo version (`eo1__crops`) as a rectangle normalised to
the rendered frame, with the user's rotation it was drawn at, and refit if the frame's
aspect changes. After the user turns the photo, the rectangle turns with the frame and
still shows the same part of the picture: at 180° it does. At 90° or 270° the turned
rectangle is landscape, which a 9:16 crop cannot show, so the photo needs a crop again
(listed by the modal, which opens on the default crop) and the file already written stays until one
is confirmed. `eo1__frames` remembers each
version's rendered size per edit, rotation and render format, so a sync knows a photo needs a look without rendering
it again, and the modal can list it.

**Set EO1 crop…** lists the selection, then every linked album's photos that need a look.
The chosen photo is rendered as the sync renders it, on the storage worker, and shown with
a 9:16 frame over it: drag moves the frame, the wheel or Zoom in / out resizes it (its
aspect is fixed), Reset returns to the default. **Confirm crop** stores it, with the user
rotation the preview was rendered at; the next sync sends the photo. A photo turned while
the modal is open (the pop-out loupe's rotate buttons are outside the main window's dialog)
is refused at Confirm, and nothing is stored: the crop was drawn on the old frame.

## Ownership and lifecycle

- **One sync at a time.** The sync is a job (`JobRegistry::eo1`). A newer sync trips the
  older one, and a global writer lock (`eo1::WRITER`) makes it wait until the older one
  lets go of the share. Cancel trips the job's own abort; the job stops before its next
  render, write or delete. A catalog switch trips it too.
- **Lock order.** `claim_sync`: catalog → the EO1 abort. A run and Unlink: the EO1 writer →
  catalog. Nothing takes the writer while holding the catalog. Confirming the folder takes
  no writer, and does not hold the catalog while it reads or writes the share.
- **Catalog identity.** Every write is bound to the catalog its ids were read from
  (`with_catalog_as`): the claim, the run's record writes, Save, Link, Unlink and Confirm
  crop, and confirming the folder, fail closed after a switch, even before `catalog:switched` reaches the UI. The
  module reads its settings from the catalog the UI has read (`AppModel::catalog_identity`).
  Its dialogs close on a switch.
- **Unlink** trips a running sync. Delete removes only that link's recorded files that this
  catalog wrote, and is refused while the share is offline. Keep leaves the files recorded
  but owned by no link.
- A link whose ChairPhoto album was deleted is reported and skipped; none of its files are
  removed.

## Tables

| Table | Holds |
|---|---|
| `eo1__links` | One row per link: the source (album or smart album, unique), the EO1 album (unique, case-insensitive), last sync time and result. |
| `eo1__files` | One row per file written: the share it went to + EO1 album + file name (unique), photo, version, crop, the link that owns it (NULL = sent or kept), inputs hash (empty = write in progress). |
| `eo1__crops` | Confirmed crops, per photo version. |
| `eo1__frames` | The size each photo version rendered at, per edit. |

## Where the code is

| Part | Where |
|---|---|
| Crop geometry, naming, summary line | `core/eo1/crop.rs`, `naming.rs`, `summary.rs` (pure, ungated) |
| Render, rescan call, tables | `core/eo1/render.rs`, `rescan.rs`, `store.rs` |
| The share marker, the writer's stamp | `core/eo1/share.rs`, `stamp.rs` |
| Service: settings, confirming the folder, link, unlink, sync job, crop modal reads | `core/app/eo1.rs` (`confirm_folder`, `check_share`, `claim_sync`, `Eo1Job::run`, `crop_preview`) |
| Form validation, status lines, crop frame | `model/eo1.rs` |
| Module, preferences, dialogs, crop modal | `app/modules/eo1/` (`Eo1State`, `views.rs`, `crop.rs`) |

## Not tested here

Two checks need the real server and frame, and are the owner's: after a sync with a server
address set, the album shows on the server page within a minute with no rejected files;
and a synced photo looks right on the frame (upright, no blurred edges, sharp as a living
photo).

Out of scope: videos, switching EO1 albums on or off, display time (the server's own page),
and any change to eo1bian-server.
