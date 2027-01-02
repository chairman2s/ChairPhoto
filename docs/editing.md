---
title: "Editing"
description: "Non-destructive crop, tone, film looks and LUTs, saved as named versions."
tags:
  - chairphoto/module
  - chairphoto/render
aliases:
  - "Versions"
  - "Develop"
  - "LUTs"
---

# Editing

A non-destructive editor for crop, tone and film looks. Your original RAW or JPEG is never
modified — that is a binding architecture invariant, not a policy this module chose.

Editing arrives as a full-window **Develop** tab rather than a modal: the **Darkroom**
(docs/plans/darkroom — since its slice 8 the only Develop surface; the classic editor view
is retired). A version bar, the tone strip (the histogram as a control), the proof sheet and
duels, the preset browser, crop with social aspect presets and Free (drag to move, resize
from the corners, live pixel-size readout), composition overlays (none, thirds, phi grid,
golden spiral — remembered in `editor.crop_overlay`), tone sliders for EV, contrast,
highlights, shadows and white balance in Kelvin or relative (double-click any slider to
reset), a filmstrip, the pop-out loupe print, and autosave with history.

A photo can carry **multiple versions** — several crops, or the same frame at different
exposures — each independently editable and exportable.

**Packaging.** The render engine is gated behind the `edit` Cargo feature, while the loupe's
render hook belongs to the bundled Basic Editor module. Disable the module and the loupe falls
back to the original image with the Develop and Edit entry points hidden. The RAW decode —
Develop's working image and every engine-2 render and export — sits behind the `raw`
feature via the vendored LibRaw; without it Develop works on the camera preview.

## Goal & requirements

A simple, non-destructive editor for the social/export workflow:
- **Crop** with predefined **social aspect-ratio presets** (Instagram, TikTok, Snapchat,
  Facebook, etc.) plus free/original.
- **Exposure / tone** control.
- Delivered as a **module** (not core), mirroring AI tagging.
- **NEVER changes the original** RAW/JPEG (binding invariant).
- **Multiple versions per photo** — e.g. several crops, or the same shot at different
  exposures — each independently editable and exportable.

## Non-destructive guarantee (binding)

This is already how chairphoto works and the editor must not break it:
- The scanner and the path **resolver** only ever *read* photo files; nothing writes into
  the user's photo folders (AGENTS.md).
- Edits live as **JSON in the catalog**, never in the photo file. We do **not** write
  crop/exposure into the `.xmp` develop fields — that namespace belongs to darktable/RawTherapee
  and the merge-safe XMP invariant forbids clobbering it.
- Producing an edited image always writes a **new file** (export) or renders to memory
  (preview). The original is input-only.
- A test will assert that creating/rendering versions never opens an original for writing.

## Versions model (core)

Today the edit record is one-per-photo (`photo_edits`, `photo_id PRIMARY KEY`). Multiple
versions need a new **core** table (data only — no processing — so versions survive even if
the editing module is disabled, like `photo_edits` does):

```sql
CREATE TABLE photo_versions (
    id         INTEGER PRIMARY KEY,
    photo_id   INTEGER NOT NULL REFERENCES photos(id) ON DELETE CASCADE,
    name       TEXT NOT NULL,            -- "Instagram square", "Bright", …
    edit_json  TEXT NOT NULL,            -- crop + tone for THIS version (shape below)
    position   INTEGER NOT NULL,         -- display order
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    changed_seq INTEGER NOT NULL DEFAULT 0  -- settings-write order: the automatic face (#252)
);
```

- The **original is the implicit base** (unedited); named versions are derivatives that all
  reference the *same* original file via the resolver and render by applying their `edit_json`.
- CRUD: create / rename / delete / **duplicate** (clone a version to tweak) / reorder.
- The single `photo_edits` record is subsumed by versions.

### UX

- A **"Versions" panel in the inspector** for the selected photo: list, add, rename,
  duplicate, delete, pick the active version to edit/preview.
- The **grid** shows the master thumbnail with a small **"N versions" badge** — no extra
  tiles, no stacks. Versions are chosen at export time.

### History and autosave (the Darkroom)

The Darkroom saves every change to the **active version** as it goes — settings only, never
pixels, never the original or its sidecar (user decision 2026-09-24, replacing the slice-7
sandbox). A photo with no version gets "Version N" on its first change; "Original" on the
shelf shows the unedited file, and changing anything there starts a new version. "+ New
version" copies the current settings into a new version and continues there.

Each settled change (0.6 s of quiet) is a **history step** on that version, named after what
changed ("Exposure +0.50", "Crop 4:5", "Proof: Portra", "Reset"). The same control still
moving within four seconds amends its step rather than adding one, so a keyboard nudge or a
second drag is one step. Step 0, "Before", holds what the version had when its history
began, so the first change is always undoable.

The History panel (under the rail's controls, at a fixed height, so that a new step never moves
the sliders) lists the steps newest first; clicking one — or Ctrl+Z /
Ctrl+Shift+Z / Ctrl+Y — makes it current and saves its settings back into the version. The
steps after it stay until the next change, which **replaces** them (a list, not a tree). At
most 200 steps per version are kept. Pending changes are saved before a step, a version
switch, or leaving the photo.

**Filmstrip.** The Darkroom's bottom strip shows the Library's photos in their current
order and filter, the one being developed centred. Click a frame, or ← / →, to move on
(the arrows are left alone while a slider, field or the proof sheet/duel has them). Moving
on saves first. With the RAW engine on, the next and previous photos are already decoded
in memory (docs/plans/raw-foundation, slice 4), so a step shows the RAW at once.

**Cover (the Library face).** A photo's face in the Library grid, the Bench and the
filmstrip is the look of its **most recently changed version** — the one whose settings were
written last: a settled edit, a proof adopted, a history step (undo/redo included), a new or
duplicated version, the versions a bundle brings with a photo new to the catalog (the last in
bundle order). Opening or renaming a version
is not a change, and neither is a version merged into an existing photo from a bundle or
another catalog: it is set aside (`catalog::edits::set_aside`), like a What-if below
(#252 decision 2). With no versions it is the original (owner decision, #252). A Duel's "What-if"
variant is a side branch, not a change: it is banked beside the version being edited and the
face stays where it was — on another version or on the original — until the variant itself is
edited ("+ New version" does move it, as editing continues there; #252 decision 2026-10-06,
`catalog::NewVersion::Aside`). "☆ Use as cover" on the
Darkroom bar **pins** what is shown as the face — the version being edited, or, with
"Original" chosen on the shelf, the untouched original — and it stays the face whatever is
edited later; "★ Cover" unpins it, and the face follows the latest change again. The bar says
"Face: latest edit" while nothing is pinned, and the shelf stars the pinned chip. Deleting
the face's version falls back to the next most recently changed version, else the original;
a pin on a deleted version is lifted.

The original is untouched: the grid thumbnail is rendered from the version's settings at
512 px on a worker (`plugins/edit/cover.rs`, with the RAW engine when the version uses it) and
cached under `<cache>/chairphoto/cover512v2/`, keyed by file and settings. If that render
fails the plain thumbnail is shown; the original's own thumbnail is still kept as the
offline fallback. The photo row carries a face token, `"<version>:<rev>"` (none for the
original), which the views ask for the thumbnail under; `rev` rises on every change of the
face — it moving to another version, the face version's settings changing, a pin or unpin, a
deletion — so no view shows a cached stale face. Only settled writes count, so a slider drag
renders no faces; the Library's rows (and so the faces) are re-read when Develop is left
and after a pin or a version operation. When the filmstrip steps on from a photo whose
changes were saved, only that photo's face is read again (`ShellState::refresh_face`), not
the whole library. The original's offline fallback thumbnail is refreshed on the face path
as on the plain one, so a rotation change does not leave it stale.

Stored in the core table `photo_cover` (one row per photo): `version_id` is the face itself,
kept current in the transaction of every write that can move it (`catalog::edits`,
`settings_written` / `refresh_face`), `pin` says how it is chosen (0 automatic, 1 the
version, 2 the original), and `rev` counts. Versions order by `photo_versions.changed_seq`,
which each settings write sets one past the photo's highest; only a version above 0 is a
candidate, and a version banked aside goes below every other and below 0, so it never is
until it is written. Covers set before #252 migrate
as pinned. Local to this catalog like the history: catalog merge and bundle export do not
carry it.

**An older build on the same catalog** (review of #252, L1; schema v28). A trigger in the
catalog file keeps `changed_seq` true whichever build changes a version's settings
(`Catalog::ensure_face_trigger`): the version becomes the photo's latest change, and the
face's `rev` rises when its own settings change. A version a build that does not know the
column creates is left at `changed_seq` 0, no candidate (this build never leaves one at 0:
a version that must not be a change — a What-if, a version merged into an existing photo —
is stored below 0, `catalog::edits::set_aside`); when an open finds the catalog
stamped below v28 since this build last opened it (every build stamps its own schema on
open), those versions become their photos' latest changes, in `updated_at` order — after
everything else that build did, whatever the order it did it in. Every open then moves each
face left behind (`Catalog::heal_faces`: an automatic face that is not the latest change, a
version pin whose version is gone). What older builds do with a v28 catalog:

- The packaged **2026.8.0** (schema 19, the Tauri shell) opens it without complaint — it has
  no newer-schema check — and stamps it back to 19. It knows nothing of faces: it never reads
  or writes `photo_cover`, so it shows the original everywhere. Its edits are ordered by the
  trigger, its new, duplicated and merged versions by the next open; its deletion of a face's
  version leaves a NULL face (`ON DELETE SET NULL`). The next open by this build heals the faces. Because of
  the stamp, that open also re-runs the backfills gated on v23, v24 and v26, each of which
  touches only rows not yet migrated.
- A **pre-#252 GPUI build** (schema 26) does the same, and its "Use as cover" writes
  `photo_cover.version_id` without `pin`: on a photo that had no row, or an automatic one,
  that cover reads as automatic and the next open moves it to the latest change. A cover it
  sets on a photo already pinned stays pinned.
- From this build on, a catalog stamped with a **newer** schema than the build knows is
  refused on open (`CatalogError::NewerSchema`), nothing written; a later build that changes
  what an older one would misread bumps `SCHEMA_VERSION`.

Storage: core tables `photo_version_history` and `photo_version_history_head`
(`catalog/schema.rs`), both cascading with their version. They are local to the catalog:
catalog merge and bundle export carry versions but not their history. Every write that
changes a version's settings — a save, a commit, a step — refreshes the photo's monochrome
flag and auto-tag the same way (`commands::editing::write_version_then_refresh_monochrome`).

## Edit record shape (resolution-independent)

```jsonc
{
  "version": 1,         // edit_json schema version — lets the render engine apply the
  // correct interpretation/defaults per record if the tone set is extended.
  // Records are canonical (never baked), so old versions must keep rendering.
  "crop": { "x": 0.10, "y": 0.0, "w": 0.80, "h": 1.0, "aspect": "1:1" },
  // crop is FRACTIONS (0–1) of the original, so one record works on the small preview
  // proxy (live editing) and the full-res source (export) alike.
  "straighten": 1.5,    // degrees; rotate about the centre to level the frame
  "perspective": {      // four-corner keystone correction; absent = geometry untouched
    "tl": [0.098, 0.171], "tr": [0.853, 0.106],   // the SUBJECT's corners, as fractions
    "br": [0.878, 0.900], "bl": [0.083, 0.921],   // of the source (same units as crop)
    "aspect": 0.79      // optional output width/height; absent = mean edge lengths
  },
  "tone": {
    "ev": 0.5,          // exposure in stops
    "contrast": 0.0,    // -1..1
    "highlights": 0.0,  // -1..1 (recover / boost)
    "shadows": 0.0,     // -1..1 (lift / crush)
    "wb": { "temp": 0, "tint": 0 }  // relative offsets, applied post-decode in RGB
  }
}
```

Decided tone set: **EV + contrast + highlights/shadows + white balance**. WB here is a
post-decode RGB temperature/tint adjustment (approximate, not raw-domain WB) — adequate for
a simple editor; true raw-domain WB is a later, RAW-pipeline concern. Crop is axis-aligned;
tilt is `straighten`'s job and off-axis shots are `perspective`'s.

### Geometry, and why its order is fixed

Three stages run before the look, always in this order — `perspective` → `straighten` →
`crop` — because each redefines the frame the next one measures against:

- **`perspective`** maps the named quadrilateral back onto a rectangle, undoing the
  keystone of a picture or document photographed off-axis. It runs first and it changes the
  canvas size, so `straighten`'s centre and `crop`'s fractions refer to the *rectified*
  image, not the original. The engine solves the 8-DOF homography from the output rectangle
  onto the quad and inverse-samples it bilinearly.
- **`straighten`** rotates about the centre. The UI pairs it with an inscribed crop so the
  rotation's black corners stay out of frame.
- **`crop`** is axis-aligned, in fractions of whatever the two stages above produced.

Two guards are load-bearing rather than defensive habit. A degenerate quad — collinear or
coincident corners — has no well-defined rectification, so it leaves the geometry alone
instead of failing the render, the same contract a missing LUT gets. And the output edge is
capped at 4× the source's longest edge: the quad is user-supplied data, and without a cap a
mis-dragged handle could ask for a multi-gigapixel canvas.

`perspective.aspect` is optional because the engine cannot recover the subject's true
ratio on its own — that needs the camera's focal length, and the engine is handed a JPEG,
never EXIF. Absent, it derives the ratio from the quad's mean edge lengths, which is right
for a roughly square-on shot; the UI writes an explicit value when it can do better.

In the UI (Develop → Crop & Rotate → Perspective) the four corners are dragged onto the
subject. While the handles are up the preview renders *without* the warp: the handles are
aimed at the original's corners, so rectifying underneath them would move the target.
Corner auto-detection is not implemented — the handles are placed by hand.

### Film looks

The record grew optional **look** fields for develop presets (monochrome styles, film
simulations). All are serde-defaulted, so older records parse and render bit-identically:

```jsonc
{
  "bw":   { "enabled": true, "r": 0.9, "g": 0.15, "b": -0.05 },  // B&W channel mixer;
  // weights normalized by their sum (red-filter recipe shown). null/absent = colour.
  "split": { "shadow_hue": 35, "shadow_sat": 0.25,               // split toning; sepia/
             "highlight_hue": 45, "highlight_sat": 0.12,          // selenium = same hue
             "balance": 0 },                                      // both ends
  "grain": { "amount": 0.5, "size": 1.2, "seed": 0 },  // deterministic value noise in
  // normalized image space — preview and export show the SAME pattern; never time-seeded
  "fade": 0.2,        // 0..1 lifted matte blacks
  "vignette": -0.3,   // -1..1 (negative darkens corners)
  "lut": { "file": "kodak-2383.cube", "amount": 1 }  // .cube 3D LUT by BARE FILENAME,
  // resolved against <app data dir>/luts/ — portable; a missing file is non-fatal
}
```

Per-pixel processing order (fixed, so preview matches export): tone (EV/WB/regions/
contrast) → saturation/vibrance → **B&W mixer** → **LUT** (trilinear) → **split toning**
→ **fade** → **vignette** → **grain**. Implemented in `plugins/edit/look.rs`; the .cube
parser + mtime cache in `plugins/edit/cube.rs`; LUT files managed via
`list_luts`/`import_lut`/`delete_lut`.

**Develop presets** (`src/modules/presets.ts`): built-in library of parameter recipes
(monochrome filter styles, sepia/selenium, film stocks like Tri-X/Kodak Gold/Portra/
Ektachrome/Kodachrome/Velvia) + user presets saved under the settings key
`basic-editor.presets`. Presets are look-only — never crop/straighten. The Darkroom's preset
browser (`src/components/PresetBrowser.tsx`) shows the current photo rendered per preset, each
card an `edit://` render from the Darkroom's own source and engine; "☆ Save as preset" on
the bar saves the current look (`lookOnly`), and the browser renames and deletes user
presets.

## Aspect-ratio presets (social), as data

A `(label, ratio, platform hint)` list, easy to extend:

| Label | Ratio | Where |
|-------|-------|-------|
| Original / Free | — | any |
| Square | 1:1 | Instagram, Facebook |
| Portrait | 4:5 | Instagram (max portrait), Facebook feed |
| Landscape | 1.91:1 | Instagram / Facebook link |
| Vertical | 9:16 | Reels, Stories, TikTok, Snapchat, Shorts, FB Stories |
| Wide | 16:9 | Facebook, video |
| Wide | 16:10 | Laptop and monitor wallpaper |
| 3:2 / 2:3, 4:3 / 3:4 | — | general |

Aspect ratio only. Optional **per-platform pixel resize** on export (e.g. 1080×1350) is not
implemented — the crop fixes shape, resize would fix pixels.

## Module split (mirrors AI tagging)

- **Core (Rust):** `photo_versions` table + CRUD/commands. No image processing.
- **Module engine (Rust, behind an `edit` Cargo feature so the backend still builds
  `--no-default-features`):** `render_edit(source, edit_json) → JPEG` — applies normalized
  geometry (perspective → straighten → crop) + tone (EV→linear gain, contrast,
  highlights/shadows, WB) using the `image` crate.
- **Module UI (TS):** crop overlay with the aspect presets, the perspective corner handles,
  tone sliders, the Versions panel, live preview, and `registerEditRenderer(...)` so the
  loupe shows the edited result.

## Rendering & export

- **What Develop renders from.** A RAW the bundled decoder supports is developed from the
  RAW itself (engine 2, below) — the default since the swap (docs/plans/raw-foundation,
  slice 8; the `develop.rawEngine` setting is gone). The camera's embedded **preview proxy**
  is what the stage shows for the moment the RAW is being prepared, and what engine 1
  renders from: JPEG-only photos, RAWs the decoder does not support yet (the bar says so and
  names the camera), and versions saved on engine 1.
- **Two caches make the drag cheap.** The proxy JPEG is decoded once (a one-slot cache
  keyed by the bytes' fingerprint), and `render_proxy` keeps the **framed base** — the
  proxy after perspective → straighten → crop → downscale, before the look — keyed by
  (proxy fingerprint, geometry, edge), four entries, least recently used out. A look-only
  slider frame therefore pays the look and the encode and nothing else; a geometry change
  is a miss and re-frames. Both caches are byte-identical to the uncached path (locked by
  tests in `plugins/edit`).
- **Transport — in-process, no encode, no protocol.** Every render — the Darkroom stage, the
  loupe's active version, the Duel's two variants, the Proof sheet and the preset browser —
  is an `EditJob { photo_id, edit_json, max_edge, hi_res, base_only, source, clip,
  catalog }` (`crates/core/src/image_pool.rs`) submitted to the same bounded LIFO image
  pool as thumbnails/previews/zoom, under `JobKey::Edit`: the newest job renders first and
  identical jobs coalesce into one render, which is what makes slider spam safe.
  `media::render_edit_image` runs it and hands GPUI the result directly as a BGRA
  `RenderImage` texture — no JPEG/PNG encode, no URL, no IPC, so there is nothing to cache or
  bust: a regenerated proxy or re-imported LUT is simply a new job. `source` names the working
  image to render from (the camera preview, or a resident RAW by token), `clip: true` asks for
  the sensor-clipping overlay instead of the render, and `base_only: true` renders the
  geometry only (perspective → straighten, no crop, no look). `hi_res: true` renders from the
  native-size zoom tier instead of the 2048 px proxy. Every job carries the `CatalogIdentity`
  its photo id was read from (#251) — the Darkroom's open (`OpenPhoto::from`) for the stage,
  the Duel, the Proof sheet and the loupe print; the shell's rows (`rows_from`) for the
  loupe's active version — so a request from before a catalog switch can never merge into,
  or be handed to, one made after. The worker renders a job only while that catalog is still
  open, checked under the catalog lock together with the photo's read (`with_catalog_as`'s
  check): a switch publishes the new catalog before `catalog:switched` reaches the UI, and a
  job reaching a worker in that window answers `CATALOG_CHANGED` and renders nothing, never
  the new catalog's photo of that id. The front end drops that answer — the stage like a
  cancellation, `EditRenders` as `RenderState::Stale` (nothing drawn, no failure, not asked
  again). An engine-2 render reuses a resident or offline decode only if it is the job's
  catalog's photo (the decodes are keyed by catalog identity and photo id, #259), and checks
  the catalog again after the load: a switch during it answers `CATALOG_CHANGED`. One render path (`media::render_edit_image`) serves every
  caller, engine-1 and engine-2 alike: it branches internally on the record's engine and on
  whether a resident RAW working image exists for the job's source token.
- **Loupe:** shows the active version's render when the module is enabled (`renderForLoupe`):
  an engine-2 version is the RAW through its pipeline at 2560 px, full size to zoom — from
  the Darkroom's own working image while it prints there, else from an offline load — and
  an engine-1 version renders as it always has; otherwise the unedited preview.
- **Which version goes out.** Each photo as the Library shows it: its cover, else its latest
  edit, else the original (`export::Versions::Shown`, on `Catalog::cover_of`, the rule the
  thumbnails follow). A version active in the inspector goes out for its own photo. The Export
  dialog says how many photos have edits and offers the originals instead. LocalSend and
  slideshows follow the same rule, and the version pickers of the publish forms start on it
  when they are opened from the grid.
- **Edited export.** "Show off" (JPEG) renders each version at full resolution: an
  engine-2 version from its working image (below — it *is* the view); an engine-1 version
  from a LibRaw decode tone-matched to the camera preview it was judged on, or from the
  original for JPEG-only photos. Per-version filenames (`<stem> - <version>.jpg`),
  collision-safe. Every JPEG export (Show-off, Instagram, LocalSend, slideshow frames,
  platform uploads, ChairFrame) goes out the way the grid draws the photo (and the loupe its
  unedited tiers): the edit renders on the EXIF-oriented frame, then the user's rotation
  (`photos.user_rotation`, clockwise) turns the pixels (`export::render_export_image`). The
  loupe's own edit renders do not apply the user rotation yet.
- **Unedited RAW export.** The camera's embedded picture when it is as big as the size asked for
  (or as the RAW, to 2 %). Many cameras embed a small one (1616×1080 in a Sony A7C); then the RAW
  is developed at full size as a new edit of it would start: the same engine, and the camera's
  look or exposure match (`develop/new_edit.rs`). Only when that fails does the small picture go
  out, and the result says so (`ExportResult::from_preview`). ChairFrame's pictures are still
  made from the embedded one.
- **Hand-off export (RAW + XMP) stays unedited** — you're giving the RAW to another editor;
  crop/exposure are not written into the sidecar (merge-safe invariant).

### The engines, one record shape (docs/plans/raw-foundation)

Every record carries an **engine id** — absent or `1`: the pipeline above, on the camera's
embedded preview, rendered exactly as it always was; `2`: the scene-linear pipeline on the
RAW **working image** as LibRaw develops it; `3`: that same pipeline on a working image
ChairPhoto develops itself (["Engine 3"](#engine-3-chairphotos-own-raw-development) below —
until there, what is said of engine 2 holds for both). A version means one thing forever: the
Darkroom never reinterprets
an engine-1 record as engine 2 (an EV of +1 on gamma pixels is not the same picture as +1
in linear light), nor one RAW engine's as the other's. New edits of a supported RAW are
engine 3, or engine 2 if Preferences › Darkroom says so (`develop.newEditEngine`; the default
is the one constant `develop_source::DEFAULT_NEW_EDIT_ENGINE`) or engine 3 cannot take the file. A saved engine-1 version keeps
rendering on engine 1 even with the RAW open, and the bar offers **Develop with the new
engine**, which forks "<name> (RAW)" with the framing copied and tone and look reset.

- **Working image.** Opening a photo in the Darkroom claims the `develop` job family and
  decodes the RAW on its own thread (`raw::decode_linear`: 16-bit, gamma 1.0, sRGB/Rec.709
  primaries, as-shot white balance, no auto-brightening, highlights clipped at sensor white,
  the camera's rectangle; see *Frame*) into an f32 image held by `develop::ResidentSet`. A photo
  switch, leaving Develop, or a catalog switch trips the claim and releases it (the switch releases in its detach phase, with the slot); a
  decode that finishes after a newer claim removes only its own image. Each transition trips
  the old claim before it releases, and a worker checks its claim under the resident set's
  lock before inserting, so a tripped worker's decode is never resident, even for an instant
  (#259). Each resident image also records the catalog its photo id came from: a claim, a
  render outside Develop or an export takes only its own catalog's decode of an id, and a
  claim is taken only while the catalog its photo was read from is still open. The resident set's
  lock is a leaf in the `commands::jobs` lock order. Each of those transitions is forced in
  `develop::session::tests` and `commands::jobs::tests`. The event
  `develop:source` carries the state — `preview` (preparing), `raw` with the **token**
  `w:<photo>:<generation>`, `unsupported` with the camera, `failed` with the reason, `jpeg`,
  `nodecoder`.
- **Frame.** An engine-2 record says which rectangle of the decode is its picture, in
  `frame`, and never changes it. `2` is the camera's own rectangle, the one its JPEG shows:
  LibRaw's `raw_inset_crops[0]` minus `left_margin`/`top_margin`, because the inset is in
  raw-readout coordinates and the decoded picture already starts at the margins. Absent or
  `1` is the frame every engine-2 version had before that subtraction: the inset read
  straight in the decoded picture, so shifted right and down by the margins and cut short at
  the picture's edge (5656×3774 instead of 5760×3840 on a 5D Mark III). It is wrong and it is
  kept on purpose: crops, masks and spots are fractions of the frame, so a saved version moved
  to the other frame would be a different picture. A new version, and a *Reset*, take frame 2;
  a copy (**+ New version**), a proof-sheet candidate and a further edit of an old version
  keep its frame. An unknown value refuses to render. Cameras without margins (Sony, Nikon,
  Olympus and others) have one rectangle for both. One decode serves both: the working image
  and the `.rawf` cache keep the area covering the two rectangles, and each record is cut
  from it (`framing.rs`, `WorkingImage::picture`). The lens profile's centre is the centre of
  the record's frame. The camera's exposure and colour matches always measure frame 2, the
  one its JPEG shows. Engine 3 has frame 2 and nothing else, so its records carry no `frame`.
- **Decoder.** LibRaw, vendored as a pinned submodule and compiled in (`raw` feature; LGPL-2.1,
  see `MODULE_LICENSING.md`). Every call runs under the crash marker: a file that took the
  process down twice is skipped and Develop stays on its preview, saying so. A camera
  newer than the decoder is *RAW not supported yet* on the bar, never a silent fallback.
  A picture that could not be made (a burst frame gone, another revision of engine 3, no memory for
  it) gives its reason there instead, and so does a version that cannot be drawn from the RAW.
- **Caches, each bounded.** The `.rawf` **decode cache** keeps each decoded RAW on disk
  (uncompressed, keyed by file size, mtime and decoder version; Preferences › Darkroom sets
  its size, default 20 GB, oldest first out), so a second open is a read. The **resident
  set** holds the open photo and its preloaded neighbours in memory (4 GB budget; the open
  photo is never evicted for a neighbour). One **offline** image (`develop::offline`) serves
  engine-2 renders outside Develop — the Library loupe, cover thumbnails, exports — loaded
  one at a time and kept 60 s. Engine 3's **finished pictures** (`develop::kept`) stay in
  memory after that for 15 minutes from their last use, so that a photo just left, seen large in
  the Library, or picked and made ahead opens at once: at most a quarter of the memory that is
  free and never more than 8 GB (ten 67-megapixel photos), least recently used first out. It is
  looked at every 5 s and shrinks when other programs need the memory, and a catalog switch
  empties it. Its pixels are shared with the resident and the offline image, not copied. What
  an export loads is not kept. The **framed-base cache** keeps four geometry-applied bases,
  linear ones only up to 2560 px. **Cover** thumbnails cache on disk per file and look.
- **Camera match.** When a working image is prepared it is measured against its own camera
  JPEG (`linear::camera_match_ev`), and a new engine-2 record stores that offset as
  `cameraEv`: the extended-low-ISO pull, a body's metering bias, and a global share of DRO
  that one fixed curve cannot carry.
- **Sensor clipping.** *◩ Clipping* on the bar overlays, in magenta, where the RAW itself
  is clipped (`edit://…&k=1`) — the only white no slider can bring back.
- **Source on every render.** `edit://…&s=<token>`, `render_edit_batch` and
  `edit_zone_masses` name the pixels they render from. A token that is no longer resident is
  a 404, never a fallback to the preview; engine 2 refuses a preview source and engine 1
  refuses the working image (`plugins/edit/source.rs`, `RenderSource`).
- **Engine 2's pipeline** (`plugins/edit/linear.rs`): exposure and white balance as
  multiplications of linear light (values above white survive), then one display
  transform (`display`: absent/`"srgb"`, `"soft"` with a highlight shoulder, or
  `"camera"`, the per-channel curve fitted to the camera's own JPEGs, or `"camera.2"`,
  that curve after a fitted camera colour matrix, which new engine-2 records get by
  default; a record keeps the transform it was saved with) with a
  `BASELINE_EV` lift plus the record's `cameraEv` — the offset that matched this photo's
  camera JPEG, measured when the RAW was prepared and stamped on a new engine-2 record —
  so as-shot lands at the camera JPEG's brightness, then the *same*
  display-domain look as engine 1 — zones, region sliders, contrast, saturation, and the
  finish (B&W, LUT, split, fade, vignette, grain) — so presets mean the same on both.
  Geometry (perspective → straighten → crop → downscale) runs on the f32 image; the
  framed-base cache keys on the token instead of the JPEG fingerprint.
- **White balance on engine 2** is a tagged meaning on `tone.wb`: `mode` absent or
  `"relative"` (warmer/cooler than as-shot, the same gentle gains as engine 1) or
  `"kelvin"` — the scene's light, `kelvin` plus `tint` (+100 = one stop less green),
  rendered as a change of balance in the camera's own space
  (`rgb_cam · diag(b / as-shot) · rgb_cam⁻¹`, green held). The balance for a stated light
  comes from the **camera's own white-balance table** where the file has one (LibRaw's
  `WBCT_Coeffs`, interpolated in mireds), else from the decoder's daylight multipliers and
  matrix. The as-shot light is solved the same way, so rendering it is exactly the picture
  as shot, and a blank white balance and "as shot" are the same record. The Darkroom's
  rail shows Kelvin (slider 2000–12000 K, log; double-click = as shot) or the relative
  pair, switched by *K/±*; which one a fresh RAW edit shows is Preferences › Darkroom
  (`develop.wbSlider`, Kelvin by default). The proof sheet's warm/cool cells and the
  duel's warmth round step stated light in mireds on the RAW. A camera with neither table
  nor daylight white refuses Kelvin with a clear error, never a silent relative.
- **Export of an engine-1 version** develops the RAW at full size and matches its tone to
  the camera's preview (`raw::decode_to_image`). It is cut to the camera's rectangle, the one
  the preview it was edited on shows. Exports made before frame 2 existed were cut like
  frame 1, so on a camera with margins they differ from the screen; exporting again corrects it.
- **Export of an engine-2 version** renders the same working image the view does — the
  Develop session's, or one bounded load from the `.rawf` cache or the decoder
  (`develop::offline`) — through the same pipeline at full size; the tone-matching step
  belongs to engine 1 only. At 100 % the export equals the view byte for byte
  (`export_at_full_size_is_the_view_at_full_size`). Every engine-2 export is also checked
  against the view at Fit (`plugins::edit::parity`: the view's 512 px render against the
  export scaled to it, mean |Δ| ≤ 6 levels — above what resampling order alone produces on
  a detailed frame, below any other-source or other-pipeline mismatch) and tallied per
  catalog in `metrics.exportParity`; Preferences › Darkroom shows the count — the product's
  success metric, "0 exports that differ from the view".

### Engine 3: ChairPhoto's own RAW development

`crates/rawdev` (`chairphoto-rawdev`) turns sensor data into a scene-linear picture. It is
pure code — no file access, no dependency but rayon (and wgpu in a build that may use
[the graphics card](#on-the-graphics-card)), the same bytes for any thread count —
and is compiled with the `raw` feature. Everything after the working image (exposure, white
balance, look, geometry, export) is engine 2's pipeline, with one more display transform
(["The camera's look"](#the-cameras-look)); the
same pixels give the same picture
(`an_engine3_record_renders_like_engine2_and_only_from_its_own_image`).

- **Sensor data.** `raw::decode_mosaic` lets LibRaw open and unpack the file and nothing
  more, under its own crash-marker kind (`libraw-unpack`; a file that crashed there is
  skipped by the full decode too, and the reverse). It crops to the camera's picture
  rectangle, subtracts the black level (per filter, plus the repeating pattern some bodies
  have), scales so the clipping point is 1.0, and states the filter pattern after the crop, the
  as-shot white balance and LibRaw's camera matrix. Orientation is applied to the finished
  picture. The rectangle is engine 2's frame 2, by the same rule (`raw::camera_rect`; see
  *Frame* above), so engine 1's exports, new engine-2 versions and engine 3 all show one frame.
  Of two kinds of Sony file LibRaw only opens the file, and the values are unpacked on every core
  (*Unpacking on every core*, below).
  **An engine-2 version on frame 1 does not**, on bodies with margins (Canon and some Fujifilm
  files): its crop, masks and spots must not be carried to an engine-3 version without mapping
  them. Nothing carries them today: a copy of a version keeps its engine and its frame, and
  presets hold no framing.
- **What it refuses**, each with its reason: files that hold no filter mosaic (sRAW, linear
  DNG, lossless-compressed "M"/"S" sizes), sensors that are neither Bayer nor X-Trans in red,
  green and blue, floating-point data, Phase One's own calibration, white balance already
  applied, non-square or diagonal pixels, no known colour matrix.
- **Falling back.** Only a **new** edit falls back: the photo opens on engine 2, the badge says
  *engine 2 (fallback)* with the reason in its tooltip, and what is saved is an engine-2
  record. A saved engine-3 version is drawn by engine 3 or not at all.
- **The record** carries `"engine": 3` and `"raw"`, the settings that decided the pixels
  (`develop_source::RawSettings`): `rev`, the engine's revision, `denoise` when it is not
  1, `sharpen`, the capture sharpening when there is any (below), and `burst`, the frames a
  merged burst was made from. A working image renders only the record with its exact settings. A
  key this build does not know, or a revision it does not draw, is an error with a reason. **Every push that changes the pixels
  engine 3 makes from an unchanged file bumps `chairphoto_rawdev::REVISION`** — the decode
  cache is keyed by it as well, so without a bump an old picture would pass for the new
  engine's. **Revision 10 was the first that new edits used by default, so it and every later
  one stay drawable**: the engine keeps each one's code, chosen by `Options::revision`, which
  the core fills from the record (`engine3::options`); `engine3::check` takes
  `chairphoto_rawdev::OLDEST` to `REVISION`. New edits get `engine3::NEW_REVISION`, the newest.
  `crates/rawdev/tests/revision.rs` holds what each draws (`revision_10.txt`,
  `revision_11.txt`): a new revision adds a file and a test, and changes neither of the old.
  Revisions 1 to 9 were test versions; a version saved with one is refused with the reason.
- **Upgrading a version** (owner decision 2027-01-01). A version is never moved to a newer engine
  by itself, nor in place. "Upgrade to engine 3.11" under the photo, offered on a version made by engine 2
  or an older revision of engine 3 while new edits use engine 3, writes a copy, "<name>
  (engine 3.11)", and leaves the version as it was (`model/darkroom/upgrade.rs`,
  `Darkroom::upgrade_version`).
  - The copy has every setting, the noise reduction and the amount of sharpening included. Only
    the camera's look (or engine 2's camera match) is measured again, because it belongs to the
    engine's own colours. So the Original is shown until its draft is there, changes are refused
    until then, and another version chosen or the photo left gives the upgrade up.
  - A crop or perspective made on engine 2's frame 1 is left out (see *Sensor data* above), and the
    notice says so. Merged bursts are not offered it, nor engine-1 versions, which have "Develop
    with the new engine".
  - "Delete old versions" is a button of its own. It names what it would delete and deletes after
    a yes, all or none. It only offers versions whose copy it finds by name on the newest engine: one
    whose copy was renamed stays, and can be deleted in the inspector.
- **Revision 11** puts right three faults, on Bayer frames only (X-Trans pictures
  are revision 10's, byte for byte), each read off the frame itself:
  - *The two greens* (`rawdev/green.rs`). On some bodies the green photosites beside red read
    brighter than those beside blue (a Canon 7D: 2.3 % at ISO 100), which leaves a weave over
    smooth areas. One number per frame, from blocks that are neither dark nor clipped, taken
    out only when it is at least 0.3 % and most blocks agree on its direction. Frames of a
    burst each get their own.
  - *Violet dots on the edge of something blown* (`rawdev/highlights.rs`, `rebuild_as`). A
    clipped photosite was rebuilt from its unclipped neighbours alone, which on a hard edge are
    the dark side: green stayed at its ceiling between a red and a blue at their higher ones.
    Clipped neighbours now count for the light their ceiling proves. In nine sunlit A7R VI files
    0.4 to 1.4 % of the clipped spots were violet, and 0.05 to 0.8 % are now.
  - *Colour fringes towards the corners* (`rawdev/fringe.rs`). A lens draws red and blue at
    slightly other sizes than green. How far is measured per tile and fitted as one law of the
    radius; red is then moved onto green before the demosaic. A tile's colour is first
    brought to green's contrast, and its shift is what it then shows more than green over
    the mean of the two slopes, so a subject with more contrast in red than in green reads
    the same; a tile where the two show different things (correlation under 0.5) does not
    count. Slopes and values are read through the same small smoothing (1 4 1 across the
    difference, and both ways for the values): a plain difference over two pixels beside
    point values read every shift a fifth too far (1.14 to 1.23 times shifts given to five
    photos' own green; 0.95 to 1.06 times now), and a Canon 7D frame moved by that reading
    ended on green's other side. **Blue is moved by half of its reading,
    and only where red is moved**: the frame reads blue one to four times as far out as the
    developed picture shows it (its outline is softer than green's, which is not a mere
    displacement), and red moved alone turns a soft purple seam into a harder blue one.
    How much is done falls off instead of switching: in full where the tiles scatter by
    0.21 px round the law, nothing from 0.33 px (photos mostly out of focus, few
    edges), both 0.2 px wider for each pixel that the law's typical shift is beyond one (a
    28-200 mm zoom at 200 mm drew red 2 to 4 px outside green; 1300 tiles read it to
    0.47 px); in full with 200 tiles of detail and 40 of them in the outer part, nothing with
    100 and 20; in full up to a noise of 0.004 (green's standard deviation at a tenth of white),
    nothing from 0.008, because the denoiser draws a noisy frame's colours together where it
    finds detail (the same scene read 0.94 px at ISO 100 and 0.42 px at ISO 25600). Nothing
    is done where the law moves nothing by 0.5 px (a phone's lens, moved by its reading,
    got thin cyan edges) or anything further than 0.3 % of the way from the centre to a
    corner, at clipped photosites or values that are no numbers, or within the radius where
    the shift is under 0.1 px. **Single frames only**: a merged burst reads its colours from
    the frames again and is not corrected. The frame's centre is taken for the lens's, so a
    strongly decentred crop or a shifted lens is corrected less well or not at all.
    **No place is moved further than its own tile reads** (`fringe::Caps`): the law is one
    curve about the frame's centre and a lens is not that regular. In one corner of an
    A7R VI frame (APS-C crop) the law said 0.73 px where the tiles read 0.2, and dense
    ripples lying on each other came out teal and reddish that revision 10 drew grey. The
    move round a tile with detail is held to its reading plus half the tiles' scatter round
    the law, and is nothing where the tile reads the other way; between the tiles' middles
    the limit runs evenly, and a tile without detail holds nothing back. The law, and so
    whether a frame is corrected at all, is as before. The camera's table (below) is still
    reduced by one share for the frame, so with the *Lens* switch on a place held back here
    keeps what the engine left of its fringe.
    It costs some 5 % of a develop on one thread (24 MP: 0.4 s beside 9 s): photosites are
    worked out eight at a time where their sources lie side by side (`fringe::runs`, AVX2,
    bit for bit the one-by-one path's values, which `runs_of_photosites_come_out_as_one_by_one`
    holds).
  - *The camera's own table.* The develop says what it moved (`rawdev::develop_told`,
    `fringe::Moved`: each colour's law and the share of its way it is taken to have gone),
    and `engine3::told` takes that share out of the camera's red and blue scales in the lens
    tables that travel with the picture (`LensCorrection::already_on_green`), so the *Lens*
    switch does not correct the same fringe a second time. The tables go where the picture
    goes: the decode cache, the stage and an export. A draft and a merged burst are not
    moved and keep the camera's tables as they are.
    `export::lens_once` takes a real RAW named in `CHAIRPHOTO_LENS_RAW` through the export's
    own path in revisions 10 and 11 with the switch off and on, and reads red against green
    in each picture (an A7C frame at 200 mm: 4.91 left alone, 0.94 by the camera's table,
    -0.28 by the engine, -0.63 with both; corrected twice it would read near -4).
  No lens or camera table is used by the engine, and nothing is read from maker notes.
- **What the decoder gets wrong** (`raw/known.rs`, from revision 11; `raw::decode_mosaic` takes
  the revision it reads for, so a version of revision 10 is still read as LibRaw states it):
  - *Sony's lossy ARW 6* ("Compressed RAW 2": Compressed and Compressed HQ of the A7R VI, the A7 V
    and later). LibRaw states white as 39002, the end of its decoding curve; Compressed clips at
    32766. So blown highlights were not recognised as clipped, and were left magenta: in a
    full-frame test photo 82 % of the clipped spots, against 3 % in the lossless file of the
    same scene; with the right level 5 %. Compressed HQ records up to about 0.25 stops more
    than the other modes, but where it clips differs across the frame, so what lies above the
    common level is rebuilt like the rest.
  - *The A7R VI's colour matrix.* Our LibRaw has no row for `ILCE-7RM6` and matches by the
    beginning of the name, which gives the A7R's of 2013. It reads the camera's own 2500 to
    8500 K presets as 2211 to 5566 K. The A7 V's row is used instead. LibRaw snapshot 202611
    has a row for the body; measured on 18 photos it was further from the camera's JPEGs than
    the A7 V's (mean CIEDE2000 2.79 and 2.39 with the general look, 2.89 for the old row). A
    learned look absorbs most of any of them: with one, all three came within 0.05 of each other.
  - **A look belongs to the matrix it was learned with**: one learned for such a body before is
    not handed out (`raw::look_fits`); the next learning replaces it.
  Engine 2 still draws from what LibRaw states, because its saved versions carry no revision.
- **Not clipped.** Colours outside sRGB have negative channels and rebuilt highlights are above
  1; exposure, white balance and geometry keep them, and the display transform brings them into
  range. So a value of 1 does not mean the sensor clipped: *◩ Clipping* reads a one-bit map
  made from the sensor data (`edit::ClipMap`).
- **Cache.** Half floats of the unsharpened picture, the clip map and what sharpening needs, in a directory of their own beside engine 2's
  (`rawfe1-…`; `develop::cache`), under the same size limit. A fresh develop is rounded to the
  same half floats (`half::pack_and_round`, in one pass with making them), so it equals the cache
  hit after it.
  Settings that only say how much to sharpen are not part of the key.
- **Which image a photo opens with** (`develop::Want`): the shown version's engine and settings;
  for the Original or an engine-1 version, what new edits use; for a preloaded neighbour, its
  Library face. Switching to a version of the other RAW engine (or stepping to it in history)
  prepares its image; until it is there the stage has no RAW, as when a photo opens
  (`Darkroom::follow_engine`). A photo opens before its versions are read
  (`editing::Shown::Unread`), so for its Library face, which is what its preload was made for; if
  the shown version then needs another picture, the develop under way is dropped, not waited for
  (`develop_source::opens_alike`). One that differs only in its sharpening is waited for, and the
  right amount is then made from the cache (with the cache off that is a second develop).
- **Time.** A first develop can take a minute or more, nearly all of it in the denoiser. The
  Darkroom shows the camera's preview at once and its badge says it is preparing. Opening another
  photo stops the running develop between two blocks (`chairphoto_rawdev::develop_unless`), and a
  neighbour is prepared ahead only if it is in the cache or the last develop took at most
  4 seconds, 10 when a graphics card did the heavy part (`engine3::worth_ahead`).
  A version seen elsewhere (Library loupe, Duel, export) is developed on its own
  (`develop/offline.rs`), gives way to the Darkroom's photo, and does not hold up other pictures
  (`image_pool::while_waiting`). A thumbnail never starts a develop: the grid shows the camera's
  until the version was opened or exported on this computer.
- **Reserved.** A neural stage has its place described in `develop/engine3.rs`. It adds a field
  to `RawSettings`, so it is stamped on the version and versions saved before it stay as they are.

#### On the graphics card

With the Cargo feature `raw-gpu` (off by default) engine 3 can develop on a graphics card, through
Vulkan (`rawdev/gpu/`, `develop/card.rs`). **The processor's picture stays the measure of what a
version looks like**; a card only gets to it sooner.

- **What runs there**: the denoiser as a whole (the scale where noise is even, look-alike patches,
  the network, brightness and colour held to the sensor's) and the demosaic net, with the weights
  the processor uses. The frame goes there once and comes back once clean, because red and blue are
  moved onto green on the processor (it goes there again only where they were); from the demosaic
  only the two colours each photosite lacks come back, straight into the finished picture. The
  rest, sharpening included, stays on the processor, and so do merged bursts.
- **Look-alike patches in turns.** Whether a patch needs a group depends on what the ones before it
  cover, so the card searches the patches of the first turn, the processor sees which others are
  still needed (`Turns` in `denoise/patches.rs`), and only those are searched. 32 bands of the
  picture are one part, and up to four parts are under way at once: the processor chooses on a
  thread of its own, and between two runs that make groups whatever part can go on does so.
- **Making the groups** is what takes the card longest. There are three ways to do it (`gpu::WAYS`),
  which differ only in where a group's numbers lie meanwhile and in what is asked before a noise
  filter's next direction; they give the same picture within the limits below. `Way::default()` is
  taken; `raw_gpu` below times all three, since which is the soonest depends on the card.
- **Memory serves again** within a picture (`device.rs`, `Spares`): what one step lets go the next
  one gets, but only for work begun after everything that used it was handed over. Before a step
  that needs much of another size it goes back to the system (`Work::rest`).
- **Few whole pictures at once.** A step that makes one picture out of another writes some rows
  beside it, which then take their place in it (`scene.rs`, `Behind`). The sums of the patches, and the
  network's means, sums and weights, are kept of the rows at hand only.
- **Side by side**: pictures of 4 MB and more cross in blocks, one filled or emptied while the card
  copies another; the picture's memory is made ready while the card denoises; the blur is measured
  while the test photo below is drawn. The card begins the demosaic while the processor still reads
  from the frame whether red and blue are to move, and begins anew only where they are; its strips
  come back while it works on the next ones.
- **Every revision** is drawn there, as `Options::revision` says. What revision 11 added (the two
  greens evened, blown edges, red and blue moved onto green) runs on the processor before, between and
  after the card's stages, by the same code. Red and blue are moved by what the frame reads after the
  card's denoiser, so that reading differs in its last digits, and what is told of it
  (`fringe::Moved`) is always of the picture that is given: the camera's lens table is reduced by it
  as for a picture of the processor's.
  The shift reads green along the flatter of two directions (`fringe::green_everywhere`). Where both
  are equally flat the last digit decides, so a few single values in a photo come out several levels
  apart, either as right as the other.
- **Not the same bytes.** A card adds in another order, and two makes of card round differently. So
  who wants the picture decides who draws it (`develop::For`):
  - `For::Screen` (Darkroom, loupe, thumbnails) may be given a card's picture;
  - `For::File` (exports and every other file that leaves) is always drawn by the processor, and never
    takes a card's picture from memory or from the cache. An export of a photo that only a card has
    drawn therefore develops it once more.

  In the decode cache a card's picture has a key of its own (`|card` and `gpu::REVISION`); a
  screen that finds both takes the processor's. The *look* that a new edit starts with is written into
  its record, so both pictures are rendered by the same one.
- **Trust** (`Gpu::prove`). Before a card is used it develops a small made-up photo by
  each revision, and after every picture that revision's again. More than 1 level of 255 off
  anywhere, or 0.01 in the mean, is a fault.
- **Bayer only.** X-Trans frames stay on the processor (`card::develop`). The first real card asked,
  an RTX 3080, drew the Bayer test photo right by both revisions but the X-Trans one up to 5 levels
  off (0.092 in the mean); why is not known, and lavapipe does not show it.
- **Faults.** Any error, a lost device, no answer in 20 seconds, a value that is
  no number, a failed proof: the photo at hand is developed on the processor from the start, and
  only the log says so. After the first fault the card is opened anew, after the second it
  is left alone until the app starts again.
- **Crashes.** A driver can end the process. Looking for a card and every use of one run under the
  crash marker `raw-gpu`; its subject is the card, its driver and `gpu::REVISION`, so a new driver
  or new programs get a fresh chance.
- **The desktop stays usable**: work is handed over in pieces meant to take about 12 ms, two ahead at
  most, or more small ones that are no more work than two; their size follows the time the last
  ones took.
- **Opening it** begins when the app has started, if new edits are engine 3's, else at the first
  develop; on a thread of its own. After an update of ChairPhoto or the driver it takes seconds,
  otherwise about half a one. A develop waits at most 2 seconds for it and then goes to the
  processor.
- **Memory** grows with the photo; `raw_gpu` below prints the most of each stage, as we count it and
  as the allocator has it from the system. A 67 MP photo takes 1.26 GB counted and 1.30 GB reserved
  (lavapipe, its limit on buffer sizes lifted); the driver's own share comes on top.
- **Too little memory is no fault** (`rawdev/gpu/memory.rs`), since the desktop and other programs
  use the same. All that is spare goes back and the photo is tried once more in smaller parts, with
  what is not needed at the moment in the main memory (1.03 GB for the same photo). If there is no
  room for that either, the processor makes this one photo. From then on every photo first asks for
  all it will need at once and gives it back: where that is refused nothing is begun, so no photo
  is made in vain before the processor makes it, and the first one there is room for is the
  card's again. None of it counts towards leaving the card alone. Only if the driver loses the
  device for want of memory, or there is none left to open it, does the app wait a minute
  (`card.rs`, `PAUSE`) before it asks anew. One photo is on the card at a time. A card without
  buffers of 8 bytes per pixel in one piece leaves such a photo to the processor.
- `CHAIRPHOTO_RAW_GPU=off` in the environment never asks for a card. There is no setting for it yet.
- **Changing the programs**: bump `gpu::REVISION` when a card draws other pixels. Whatever changes on
  the processor changes in the WGSL too; `rawdev/gpu/*`'s tests compare each stage with it.

**Trying a computer's card**: this prints the time of each stage, the memory, how far the picture
lies from the processor's, and *IT WORKS* or *IT DOES NOT WORK* with the reason. It also shows where
the time goes (`rawdev/gpu/look.rs`), from one develop more that is not among the timed ones: the
processor's steps, its copies and waits, each program's time by the card's own clock, and the times
in which the card had nothing to do. Last it times the ways to make the groups:

```bash
cargo run --release -p chairphoto-core --features raw-gpu --example raw_gpu -- PHOTO.ARW
```

It draws with the newest revision, as a new edit does; `--revision 10` with that one.

Tests need no card: Mesa's lavapipe plays one (they are `SKIPPED` without it). It shows that the
picture is right and nothing about speed. The one real card measured so far, an RTX 3080 beside a
12-core processor, at `gpu::REVISION` 2: 2.6 s for a 67 MP photo at ISO 12800 (6.9 s on the
processor) and 1.8 to 2.4 s at ISO 100 (3.5 to 5.1 s). At revision 3: 1.7 to 1.8 s at ISO 12800 and 1.2
to 1.5 s at ISO 100, with at most 2.9 GB reserved. Revision 4, which needs less memory, has not been
timed on it yet.

#### Merging a burst

*Merge burst* makes one picture with less noise out of 2 or more RAWs of one moment
(`rawdev/burst/`). The result is a **new version of the reference photo**, the frame the engine
finds best; no file is written beside the originals and none is changed. It is offered only while
new edits use engine 3: for the selection (grid menu, bench, More menu) and for a group in
*Stack bursts*.

- **The job** (`app::burst_merge`) is a job family of its own: progress per frame read, *Cancel
  merge*, and a second start is refused while one runs. It is bound to the catalog the photos were
  picked in. Before the frames are read it checks the memory a merge of that size takes against
  what is free (`develop::burst::room_for`) and refuses with both figures.
- **What was used** is said in a sentence: "3 of 4 frames merged, without X (reason)". When no other
  frame could be used, or the engine finds that merging gains nothing, nothing is saved, and the
  sentence says that.
- **The record** names every frame the picture depends on in `raw.burst`, reference first: the
  photo's UUID, the file's SHA-256 and its name (for messages only). It is part of the settings, so
  a merged image is never taken for the single photo's or for another merge's, and a new edit beside
  it starts from the one photo. *Reset* keeps it: the frames are what the version is, not an
  adjustment. Rejected frames are left out and may be deleted, except when
  they had a say in the burst's black level (`Developed::needed`).
- **Opening it again** reads the cache, else merges the same frames again, to the same bytes
  (`a_burst_is_made_again_from_the_frames_it_needed`). A frame that cannot be found, or whose file
  has changed, is an error that names it; the version is never drawn from fewer frames. So **deleting
  a used frame ends the version once its picture leaves the cache**; export it first. So does
  removing it from the catalog, which is where its file is looked up. Both confirmations name the
  number of merged versions of other photos that need what goes (`catalog/merged.rs`). Moving a
  frame to the trash ends nothing, and its status line says how many versions still need it. The same
  goes for a `.chairphoto` bundle that carries only the reference photo.
- A merge is never started ahead of time for a neighbour, and its duration does not count for
  `engine3::worth_ahead`.

#### Capture sharpening

The engine can take back the blur that lens, filter stack, pixels and demosaic put into every
photo (`rawdev/sharpen.rs`). New engine-3 edits, merged bursts included, start with it;
`develop` itself never sharpens.

- **A step of its own.** `develop_measured` and a burst's `Developed::capture` return a
  `sharpen::Capture` with the unsharpened picture; `sharpen::run(picture, capture, amount)`
  sharpens a copy later. Amount 0 changes no byte.
- **What a caller passes in**: the photo's f-number and pixel pitch (`sharpen::Optics`), or `None`
  when either is unknown (manual lens, no EXIF); bursts take it for every
  frame through `develop_burst_measured`, and the reference's counts.
  The pitch is that of the RAW file's pixels, so larger than the sensor's in a reduced-size RAW.
  Both only ever raise the radius, because diffraction sets the least blur there can be. Values
  no camera has count as unknown.
- **What a caller keeps** beside a cached picture is the `Capture`: 13 `f32` (blur radius, three
  for the noise by brightness, nine for clipping). It cannot be measured again from the picture
  alone. Without one, use `Capture::NONE`, which leaves the picture as it is.
- **It runs before any other change**: `Capture` describes the picture as developed, at full
  size, before white balance, exposure or scaling.
- X-Trans pictures get `Capture::NONE`.

**On the record**: `"sharpen": {"amount": 100, "method": 1}` in `raw`
(`develop_source::Sharpen`). `amount` is percent of the automatic amount. **No `sharpen` means
off**, so versions saved before there was sharpening stay as they are; turning it off removes
the key. `method` names what makes the picture from an amount, the measuring of the radius
and the reading of the pitch included: **a change to any of them, once released, needs a new
number** with the old code kept. A
number this build does not have is refused with the reason.
`crates/rawdev/tests/sharpening.rs` holds what method 1 measures and draws.

**In the working image** (`engine3::image_from`): the cached picture is unpacked, sharpened in
place at full size, then turned. So another amount costs a read of the cache and the
sharpening, not the denoiser, and a merged burst's needs none of its frames. Exports, thumbnails
and Library renders take the same way. A cache file from before (`CPRAWFE1`) has no `Capture`:
it serves versions without sharpening, and one with it develops the photo again. With the
decode cache set to 0 GB, or a directory that cannot be written, **every** change of the amount
develops again. The f-number and the pitch come from the file alone (`raw/optics.rs`), so a develop
repeated later measures the same; the pitch counts only where two things
the file says agree (of an Olympus or a Nikon file one is enough).

**The slider** (Darkroom, *Detail* → *Sharpening*, 0 = off to 100 = automatic):

- It is there for engine-3 versions, and for a new edit that will be one; not for engine 1 or 2.
  Where the picture has `Capture::NONE` a sentence takes its place.
- Moving it keeps the picture shown. 300 ms after the last movement the photo is asked for with
  the new amount; until that image is there no frame is rendered and the badge reads
  *updating sharpening*. (`Resharpen` in `darkroom/session.rs`: the stage is held, because its
  image has another amount than the record. An answer to an earlier ask is dropped by its
  `DevelopTicket`.) While a photo's first image is made, a change waits for it.
- A double-click and *Reset* go back to 100, also on a version saved without sharpening. *Reset*
  leaves the version on engine 3 while the image there is the version's own but for the sharpening,
  whatever new edits are made with; otherwise (its image is not there, or this build refuses the
  record) it gives a new edit. A merged burst always stays one. Undo,
  history and *+ New version* carry the amount as they carry the other engine settings. A preset
  leaves it as it is, as does a cell adopted from the Proof sheet.

#### The camera's look

Engine 3's new edits start from how the camera that took the photo renders its own JPEGs, in
place of engine 2's one `camera.2` transform and its exposure match. `rawdev/colour.rs` holds
the model (a colour matrix that follows the light, one tone curve, a smooth colour shift that
leaves greys alone) and the fit.

- **On the record**: `"display": "camera.3"` and `"cameraLook"`, the whole look packed in about
  4 KB of text (`develop::look::pack`), so the version needs nothing else to be drawn. Learning
  again never changes it, and a merge, a `.chairphoto` bundle, a copy of the version and an
  export carry it as they carry any settings. A missing or unreadable look is an error, never
  another rendering. Presets leave it out: it belongs to the photo. Its prefix names the layout
  and the maths that paint from it; changing either needs a new prefix with the old code kept.
- **Where it comes from**: the camera's learned look, or `CameraLook::general()` for a body not
  learned yet, refined by this photo's own JPEG (`look::of_photo`), which also settles the
  exposure. Measured once per photo, on its draft ("The first picture" below), and used
  unchanged for the picture; a merged burst and a frame too small for a draft are measured on
  the picture itself, as before.
- **Learning** (`app::camera_looks`): a background job at catalog open and when engine 3 is
  chosen, only while new edits use engine 3. For each body with at least 4 RAWs it reads up to 36
  that match their JPEG, spread over the body's dates, compares them at a small size without a
  demosaic (`ingest::reduced`), and stores one look per body in the catalog
  (`cameralook__looks`). A body is learned again after an engine revision, or when its library
  has doubled and fewer than 36 ordinary photos taught it. The job stops before the next photo on a newer start or
  a catalog switch, and waits while the Darkroom prepares a photo. It writes to no photo and
  sends nothing anywhere. **Ordinary JPEGs teach** (`metadata::style`): none with a tone
  mapping the photographer chose, and none in a creative or black-and-white style. Tone mapping
  the camera sets by itself (Sony's DRO Auto, Canon's Auto Lighting Optimizer at Standard,
  Nikon's Active D-Lighting Auto: some bodies' defaults) is second choice: those photos teach
  only when a body has fewer than 4 usable ordinary ones, and then they fill up to the 36. On 22
  photos of an A7C, all with DRO Auto, a look taught by its other shoots came within 2.3 levels
  (of 255) of the camera's JPEG, the general look within 3.8. A body with neither kind keeps the
  general look, refined per photo as above.
- **Highlights** above display white roll off along the look's own curve, which ends 4 stops
  above it; pulling exposure down brings rebuilt highlights back. Strongly coloured
  light beyond white fades to white by a smooth law (`colour_kept`), so it has no hard edge.
- Not learned per picture style: photos in another style than most lose their weight in the
  fit, and the refinement by the photo's own JPEG takes in what differs.

#### The first picture

Developing a RAW takes seconds. So that the Darkroom shows the RAW itself at once, the develop
session first makes its **draft** (`develop::draft`, `rawdev/draft.rs`): the same sensor data
developed at screen size (at most 1400 px on the long side, an eighth to a half of the frame),
with the white balance, the lens data and the look the picture will have.

- **Where it comes from** (`session::first_picture`): the sensor data is unpacked once, outside
  the develop's turn, and serves the draft and then the develop. The camera's JPEG the look is
  measured against is decoded meanwhile. The draft and its look are kept beside the decode in
  the RAW cache (`cache::write_draft_in`, about 9 MB a photo, `CPRAWFD1`, under the same
  budget), so the next open, a cache hit and a photo prepared as a neighbour show it without
  unpacking or measuring anything. A missing or damaged file is a miss and is written again.
  A look is kept only when it was measured against the camera's JPEG: with none to read (no
  `exiv2` or `exiftool`, a file without one) the draft is shown with the camera's look as it
  is and kept without a look, so the next open measures. What the drafts add to the cache is
  trimmed to the budget after a first picture that wrote one and once after a pass of drafts
  made ahead (`session::trim`).
- **Nobody's image**: a draft is a `MadeBy::Draft` under a `SourceToken::Draft` (`d:…`), and a
  token and an image of different kinds are refused by the resident set. `Want::fits` is never
  true of it. Only the stage's own stand-in render draws it (`media::render_edit` →
  `render_proxy`); the export, the full render, the clipping layer, thumbnails, covers and
  library renders answer `DRAFT_REFUSED`. Nothing is stamped or saved as made from it.
- **In the Darkroom** (`darkroom/session.rs`, "The first picture"): the stage draws the draft
  under the record as it will be stamped, so tone, white balance and colour are live and mean
  what they will mean on the picture. The badge reads "RAW · first look · preparing full
  quality"; the autosave, the Sharpening slider of a new edit, the clipping display, the
  settled masses, auto tone, proofs, duels and the loupe print wait for the picture. When it
  lands the stage moves to it starting from the draft's frame, and the record, zoom, pan and
  overlays stay. Zoomed beyond its size the draft is enlarged until then. The stage is never
  empty in between and never back on the camera's preview: a draft's stage whose first frame
  is still on its way keeps drawing as the picture's stand-in (`OpenPhoto::standin`), and when
  the RAW is asked for again under the draft (the engine of new edits changed, a version made
  by another develop was picked) the stage is held on the draft's frame until the answer
  (`OpenPhoto::parked`); if that open fails, the failure is taken as one and the stage is
  drawn again. Before a stage has any frame it shows the photo's thumbnail from the filmstrip
  in the frame's place (`dk-placeholder`). Leaving meanwhile
  saves a changed record stamped for the picture (its engine, settings and look are decided by
  then); the record holds nothing of the draft. A draft serves every record of its develop
  whatever their sharpening, so a new edit started on one is stamped with the automatic
  amount, not with the amount of the version the draft was made for (`OpenPhoto::stamp`); a
  record that names its RAW settings keeps them.
- **Ahead of what is running** (`ImagePool::submit_ahead`, `DarkroomStage::request`): a frame
  of an image in memory, the draft or the picture, does not wait for a pool worker. The
  stage's first two frames are of the camera's preview, and on a photo without a cached
  preview both workers make it from the file for seconds; nobody can interrupt them. A batch
  submitted ahead that finds no worker free gets one more, which ends when nothing is left
  waiting (two at most). Frames of the camera's preview take their turn as before.
- **Ownership**: the draft is made and published under the open's claim like the image
  (`preload_insert`: a tripped claim publishes nothing), is announced as a `DevelopSource::Raw`
  with `draft: true`, the open's ticket and the settings the open asks for
  (`session::draft_source`), and is taken back when no image follows: a develop that fails,
  or a picture over the memory budget. The
  Darkroom drops a draft that arrives after its picture, and an open's own "preparing" that
  arrives after its draft. Drafts stay resident until the next claim, so a frame in flight
  still finds its source.
- **Ahead of time**: once the open photo's picture is there, the worker makes the two
  neighbours' drafts (`preload_drafts`, resident under the same claim), then their pictures,
  one that is in the RAW cache before one that must be developed (`cached_first`), and only
  then the draft and look of the next seven photos in the direction the person is stepping
  and of one more behind (`session::drafts_ahead`; the Darkroom names them,
  `filmstrip::around`). The further ones only fill the RAW cache, under its budget (with a
  cache of 0 GB no photo is read): nothing is
  resident or announced, and the worker gives up at the claim's trip, so a step is never kept
  waiting. Stepping through a shoot then finds each first picture in the cache. Nothing is
  made beside the open photo's develop: one neighbour's draft made meanwhile cost that
  develop 8 % (9.6 s to 10.4 s, three runs each way, 24 MP on three threads).
- **Picks made ahead** (`develop::picks`): a photo marked as a pick is one the person means to
  edit, so it is developed into the RAW cache before it is opened, draft first. Only picks, never
  everything that was not rejected (the owner's choice: a 67-megapixel photo takes 400 MB).
  - It starts 1.5 s after the last key, click, scroll or drag in the window (`shell/active.rs`),
    and the next one stops it; the photo is begun again at the next pause. It gives way in the
    same way to the Darkroom's worker and to renders and exports that develop (`offline::Spare`).
  - Where a develop is not quick (the rule of `engine3::worth_ahead`, or no develop yet and no
    graphics card ready) and on battery, only the draft is made.
  - Picks not opened yet may fill three quarters of the cache, about 37 such photos of the
    default 20 GB. The ones after that get their draft only, so that a long cull does not push
    its own first picks out.
  - The first ones are also finished and wait in memory, as long as nothing else has to go for
    them (`engine3::bring`); not on battery.
  - The queue is the running app's: picks made before it started are not looked up. Off in
    Preferences, Darkroom ("Prepare the photos you pick, while you pause",
    `develop.preparePicks`).
- **What it does not do**: no sharpening and nothing measured at full size. A merged burst has
  no draft (its picture is no single frame's), nor has an engine-1 or engine-2 version, nor a
  frame so small that it develops as quickly (`rawdev::draft::LEAST`): for those the camera's
  preview stands in as before. When the develop fails after a draft was shown, the draft is
  taken back and the open ends as it did before there were drafts.

Measured on three threads with the unoptimized core (December 2026, `develop:` log lines;
load 2 to 3, no preview cached):

| | draft resident after | of which | the picture |
|---|---|---|---|
| 24 MP Sony, first open | 0.32 to 0.36 s | unpack 0.08 s, draft 0.07 to 0.12 s, look 0.15 to 0.17 s | 4.3 s |
| 18 MP Canon 7D, first open | 0.80 to 0.96 s | unpack 0.51 to 0.55 s, draft 0.13 to 0.18 s, look 0.15 to 0.23 s | 10.4 s |
| 20 MP Canon 6D, first open | 0.73 to 0.96 s | unpack 0.52 to 0.58 s, draft 0.08 to 0.22 s, look 0.12 to 0.16 s | 5.6 s |
| cache hit, or made ahead | 4 to 17 ms | read 2.5 to 3.6 ms, draft 1.7 to 14 ms, look kept 0.1 ms | 0.27 to 0.45 s from the cache |

The camera's JPEG the look is measured against is read beside the unpack and no longer
decides the wait (`thumbnails::camera_picture`, 0.03 to 0.04 s for the Sony, 0.26 to 0.51 s
for the Canons, whose embedded JPEG is the full frame). It is the cached 2048 px preview when
there is one. When there is none the preview is not made on the way, as it was: in a dev
build that took 1.8 s for a Canon (0.9 s shrinking the 18 MP JPEG, 0.3 s converting and
encoding, 0.4 s shrinking the full frame again for the 512 px tier) and 0.36 s for a Sony
(most of it the Adobe RGB conversion of its 1616 px JPEG), all of it core's own per-pixel
loops, which a dev build does not optimize. The embedded JPEG is instead decoded, made as
small as the preview by the same averaging and converted the same way in `rawdev`, and
nothing is written. A look measured so paints within 0.09 to 0.50 levels of 255 on average
(3 at most) of the one measured against the cached preview, with the exposure 0 to 0.008 EV
apart, on six test photos; a photo that has its preview gets the same look as before.

The unpack alone, on a quiet core and one thread: Sony ARW 24 MP 0.11 s (LibRaw
0.05 s), Canon 7D 0.39 to 0.43 s (LibRaw 0.35 s), Canon 6D 0.42 to 0.45 s (LibRaw 0.39 to
0.42 s), Nikon Z 6 0.34 s in LibRaw. The Canons and the Nikon are Huffman coded,
which LibRaw decodes at about 20 ms a megapixel on one thread whatever the compiler flags
(`-march=native` and `x86-64-v3` measured: no faster) and whether it reads the file or a
buffer in memory. `normalize` takes 51 ms for 24 MP on one thread and 19 ms on three
(`rawdev`'s `ingest_speed` example).

**Unpacking on every core** (`raw/own.rs`, `rawdev/unpack/`). LibRaw decodes a file on one
core, and for a 67 MP A7R VI file that was nearly all of `decode_mosaic`: 1.4 to 2.1 s of 1.5 to
2.3 s, beside 0.07 to 0.12 s in `normalize` and a few milliseconds each for opening, the
orientation and the lens tables. Two kinds of Sony file are made of parts that do not need each
other, and are unpacked here: **lossless compressed** (`lossless.rs`, tiles of lossless JPEG) and
the lossy **ARW 6** (`arw6.rs`, *Compressed* and *Compressed HQ*, records of a wavelet). LibRaw
still opens the file under the crash marker, names the decoder it would take, and gives the sizes,
black level, white and colours. Only if the file's own tags say the same, and every part of its
data is as the decoder knows it, do the values come from here; anything else, damage included,
goes to LibRaw as before. So a new kind of file costs time, never a wrong picture. ARW 6 tiles
whose height is a whole number of 16 rows are coded another way, which no test file has, and are
LibRaw's. `unpack_speed` (an example of the core) times both on any file and compares them; on
four threads of a busy machine, three rounds (January 2027):

| A7R VI file | LibRaw | now |
|---|---|---|
| 67 MP, ARW 6 | 1.55 to 2.6 s | 0.27 to 0.44 s |
| 67 MP, lossless | 1.4 to 1.6 s | 0.29 to 0.40 s |
| 29 MP (APS-C), ARW 6 | 0.75 to 1.1 s | 0.08 to 0.20 s |
| 29 MP (APS-C), lossless | 0.59 to 0.76 s | 0.09 to 0.17 s |

With `CHAIRPHOTO_RAW_CORPUS` the tests of `raw/own.rs` compare every file with what LibRaw makes of
it, to the bit, and then damaged copies of it.

In the app (a dev build drawing with a software GPU) the first frame of a stage costs more
than the draft: a cold Sony's draft is on screen 1.4 s after the click and its picture after
6.4 s. A cold Canon 6D's draft was resident after 2.0 s and on screen only after 5.5 s:
timestamps in the pool showed its two frames waiting 3.2 s for the two workers, each of
which was making the photo's 2048 px preview for a frame of the camera's preview asked for
at the click. With `submit_ahead` the draft is on screen 0.8 to 1.5 s after it is resident
(screenshots 0.65 s apart, on a machine at load 12 from other work, where the draft itself
took 3.7 to 4.3 s; the same with the core optimized, which does not change the unpack), and
the thumbnail stands on the stage from the first screenshot, 0.6 to 0.8 s after the click.

Making a preview: one caller makes a file's tier at a time and a second waits for it
(`thumbnails::making`); the shrink shares its rows out over the cores and Adobe RGB is
converted by `rawdev`'s function under the `raw` feature, both to the same bytes as before.
The 512 px tier is still shrunk from the decode and not from the 2048 px tier, which would
take 0.2 s for 0.9 s in a dev build: it is another picture (3.1 and 0.5 levels of 255 off on
average on two Canon JPEGs, up to 51 and 39 in fine texture), because `image`'s block bounds
for a 5472 px frame at 2048 px are not whole blocks, and thumbnails made before would stay
as they are beside new ones.

The look is measured on the draft as it is (`look::of_photo`, `colour::match_photo_rgb8`): on
a quiet core 83 to 100 ms for the match and 97 to 122 ms for the fit, half of what they took,
with the same look to the byte from the same input on five test photos. Handing the fit the
draft instead of a 1024 px copy of it moves the painted look by 0.008 to 0.104 levels of 255
on average (99 % of pixels by at most 1, the worst by 2) and its exposure by less than
0.0001 EV. Against the look measured on the whole picture the draft's paints within 2 levels
(mean 0.12), and the picture from the cache is ready about 0.6 s sooner because it no longer
measures one.

`crates/core/tests/engine_golden.rs` holds hashes of engine-1 and engine-2 renders written by
the code before engine 3 existed; it must keep passing without regenerating them.

### Measuring the render path

Every stage of a render can be timed without a profiler: `CHAIRPHOTO_EDIT_TIMING=1` makes
the backend print one `[edit-timing]` line per render (stages, total, and the build profile —
a debug `cargo run` without `--release` runs the engine unoptimized, so its numbers are not
release numbers), and the Darkroom's Preferences toggle "Log render timings to the console"
adds the GPUI half: submit-to-paint and drag cadence per frame, summarized every 2 s and
persisted under `editor.renderTiming.lastSummary`. The ignored bench
`plugins::edit::bench::render_stage_timings` gives the same stages in isolation; see
`docs/performance-harness.md` § Edit render bench.

