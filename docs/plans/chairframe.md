# ChairFrame: publish to the house's photo frames

Status: **done**. Agreed with the owner on 2026-12-21 and built on 2026-12-24; `docs/chairframe.md` describes it as it is.
It replaced the EO1 module, which synced ChairPhoto albums to an SMB share and was not what the owner wanted. The server side's changes were
requested in ChairFrame-Server's `docs/chairphoto.md` (S1–S5 below). S1–S4 are built there (its #19, merged
2026-12-22); its `docs/uploads.md` and `docs/web-api.md` describe the API as it is.

## What the user does

1. Select one or more photos and open **Publish**. **ChairFrame** is a target next to Instagram, Flickr, SmugMug,
   LocalSend and Snapchat (`PublishTarget`, `crates/app/src/modules/mod.rs`).
2. Pick a version (the dialog's existing version picker) and an **album**: the server's albums, plus "New album…".
3. Choose one **shape** per send (the owner, 2026-12-25: with several ticked it was not clear what was sent; the first
   version had checkboxes). Another shape is a second send, and both stay. There is one row per frame shape,
   made from the server's device list each time the dialog opens, for example 9:16 with "Plays on EO1". There is also
   **Whole photo**. A new frame or shape on the server shows up without a ChairPhoto update. 16:9 and 16:10 are always offered (the owner,
   2026-12-25), and the form lists what each frame plays. A square shape is never offered, and Whole
   photo is off for a square photo: the server refuses square pictures.
4. Each shape has its own crop box, which you drag and zoom on a large preview.
   The preview shows how each frame of that shape will show it, and "Plays on: …".
   - Every shape is offered for every photo: a landscape photo can get a 9:16 crop.
   - A crop too small for a frame that will play it gets "soft on <frame>".
5. With several photos, Previous and Next step through them, each with its own shapes and crops. **Send** uploads them
   all as one cancellable job, with progress on the status line.

The dialog opens with the shape the photo already has in that album. For a photo not sent there before, it opens
with the shape chosen last time.

## Rules

- **Crops** are kept per photo, version and shape, and shared by all albums. A module table, `chairframe__crops`.
- **Files**: one sRGB JPEG per shape, rendered through `export::render_export_image` (the Show-off path, edits applied).
  - Long edge 3840 or 1920 (a setting), never upscaled.
  - Named `<title> (<W>x<H>).jpg`, unique in the album. Whole photo has no tag.
  - The title is editable. It defaults to the IPTC title, else the original's file name without its extension. A
    re-export keeps the name it was sent under.
- **Metadata in the JPEG**: always the title and the date taken. The GPS position is sent too, from the catalog, with a
  switch that is on by default (the owner, 2026-12-24: for later versions of ChairFrame). City and
  country have their own switch, also on by default (the owner, 2026-12-24). The people (face names) are sent only behind
  a switch that is off by default. Keywords never. The fields are listed in the
  server spec's S5; the position is EXIF's `GPSLatitude` and `GPSLongitude` with their `Ref`s, which S5 does not have yet.
- **Sending** uses the upload API: `PUT /api/albums/{album}/photos/{name}?shape=…&title=…` with the key.
  - Re-sending replaces the file in place.
  - Before a replace or a delete, ChairPhoto compares the server's `sha256` with the one it sent. A file that changed
    or went is left alone, and the user is told.
  - No rescan call: the server takes an upload at once.
- **Records**: every file in `chairframe__sent` (server address, album, name, version, shape), written before the upload
  starts, and one `publications` row per photo and
  version with platform `chairframe` (`docs/publications.md`), there while any of its files is in any album. "Published to" groups them by album, for example "ChairFrame · Cabin · 9:16, 3:4 · 21 Dec",
  and the filter facet is `published:chairframe`.
  - "Remove from Cabin" deletes that album's files on the server and their records.
  - A shape no frame has any more is marked "no frame of this shape now".
- **One way.** ChairPhoto is the record. Changes on the server are never mirrored back. Later edits change nothing until
  the user publishes again.
- **Offline or not set up**: Send and Remove are refused with the reason. Nothing is queued.
- **Privacy**: this is a network transfer of photos. Turning ChairFrame on with a server address is its feature-specific
  opt-in (AGENTS.md "Privacy and originals"). It talks only to that address.

## Settings (Preferences → ChairFrame)

| Setting | Default | Note |
|---|---|---|
| Server address | none | For example `http://192.168.1.13:8090`. Required |
| Key | none | The server's `NOTIFY_KEY`, kept in the catalog `settings` like the other platforms' secrets |
| Long edge | 3840 | 3840 or 1920 |
| Include GPS position | on | In the file only. The server does not use it yet |
| Include place | on | City and country, in the file only |
| Include people | off | |

## What ChairPhoto needs from ChairFrame-Server

ChairPhoto asks `GET /api/ui/info` (S4) and falls back on an older server. `features` names them: `sizes` (S1),
`shape` (S2), `title` (S3).

| | Request | Without it |
|---|---|---|
| S1 | Every device reports `width`, `height` and `display` | Use `screen`, else the device type's usual size |
| S2 | `shape=WxH` on an upload; such a file plays only on frames of that shape (±2%) | A warning when the album already has another shape that hangs the same way, since each frame would play both |
| S3 | `title=` on an upload, shown instead of the file name. The answer's `own_title` is the one sent; its `title` is what the frames show | The file name, tag included, is the title |
| S4 | `GET /api/ui/info` with the version and feature names | Treat a 404 as "none of S1–S3" |
| S5 | Later: a caption from the JPEG's metadata | Nothing; the metadata waits in the file |

## What happens to the EO1 module

- **Removed**: album links and Sync, Send selection, the SMB share setting, the share marker, writer stamps, the rescan
  call, and their menu actions. Their module tables are no longer read. The owner's real catalog has none of them
  (checked 2026-12-21), so nothing needs converting.
- **Kept and reused**: the crop maths (`crates/core/src/chairframe/crop.rs`: `default_crop`, `fit`, `zoom`, `pan`,
  `pixel_rect`), generalised from 9:16 to any shape, plus the exact-size render and the crop dialog's drag and zoom.
- `docs/eo1.md` became `docs/chairframe.md`, and AGENTS.md's routing row moved with it.

## Order of work

1. Core client for the server (devices, albums, upload, list, delete, info), tested against a mock server. **Built.**
2. Crops per shape, and the render with JPEG metadata. **Built** (`crates/core/src/chairframe/`: `crop`, `store`,
   `render`, `naming`).
3. The Publish target with the preview, shapes and crops, and the preferences. **Built**
   (`crates/core/src/app/chairframe.rs`, `crates/app/src/modules/chairframe/`). It already records every file it sends
   (`chairframe__sent`), since re-sending needs that. Crops drawn in the form are kept when Send is pressed.
4. Records, "Published to", Remove. **Built** (`published` and `remove` in `crates/core/src/app/chairframe.rs`,
   `crates/app/src/modules/chairframe/published.rs`). A file changed on the server stays there on Remove, and ChairPhoto
   stops counting it as its own. A file sent to another address stays recorded until it is removed there or forgotten;
   after a change of address Preferences asks whether it is the same server, moved.
   Files of photos that left the catalog are listed in Preferences → ChairFrame, with Remove.
5. Remove the EO1 module. **Built.** No code drops its tables: the owner's catalog has none (checked again 2026-12-24).

Found in the review of step 1, for the later steps:

- **Offers** (step 3): use `Device::screen`, not `size`. A frame whose reported screen contradicts the orientation set on
  the server plays no file of its own shape, so it is offered none; say so in the dialog.
- **Refusals** (step 3): show the server's reason. It refuses a title or name with a character newer than its Python's
  Unicode (15.0), such as the latest emoji, which ChairPhoto cannot tell beforehand.
- **Sending** (step 3): one upload cannot be cancelled half-way, only between files.
- **Records** (step 4): after an upload that timed out, look in `Client::photos` before calling it unsent. A `waiting`
  file lists no frames there, which does not mean that it plays nowhere.
- **Records** (step 4): a file that is not known to have arrived has no publication, and is listed as "may have arrived".

Each step is a branch through the full suite and a separate review (AGENTS.md "Build and test").
