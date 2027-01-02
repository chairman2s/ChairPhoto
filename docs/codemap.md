# Code map

Where each feature's code lives across the four crates, and the symbol to start from. Use it
to find the file and the entry point; then let `codegraph explore "<symbol>"` (or the MCP
`codegraph_explore`) return the source and callers. Each file opens with a `//!` comment that
says what it owns. Read that before you read the file body.

Paths are relative to `crates/`. `app/` = `crates/app/src/` (GPUI views), `model/` =
`crates/model/src/` (pure UI logic), `core/` = `crates/core/src/`, and `core/app/` = the
service bodies the UI calls through `AppState`. `rawdev/` = `crates/rawdev/src/`, the RAW engine
(sensor data to linear picture, no I/O).

**Historical names in comments.** Many `//!` comments cite a React/TypeScript source
(`PhotoInspector.tsx`, `App.tsx`, `src/modules/...`). That is port provenance only: the
React front end and the Tauri shell were removed at the cutover (#165), and no `.ts`/`.tsx`
file exists in the tree. Plans written before the cutover name `src/` and `src-tauri/` paths
in the same way (see `docs/plans/README.md`).

## Request path

```
GPUI view (app/)  ──reads/writes──▶  core/app/<feature>.rs (blocking: run on a worker or storage Runner)
   │                                      │ with_catalog_identified / with_catalog_as   (core/app/mod.rs)
   │ pure logic                           ▼
   └──▶ model/<feature>            core/catalog/*  (SQLite)   core/xmp/*  (sidecars)
                                   core/thumbnails, media, image_pool  (pixels)
core events ──CoreEvent (core/app/events.rs)──▶ app/events.rs bridge ──▶ GPUI entities
pixels ──core/media.rs on ImagePool──▶ app/image_store.rs (ImageStore, GPU textures)
```

## Cross-cutting entry points

| Concern | Start at |
|---|---|
| App startup | `app/lib.rs` `run`, `core/app/boot.rs` `boot_with` |
| Services / app state | `core/app/mod.rs` `AppState`, `with_catalog_identified`, `with_catalog_as` |
| Catalog open, switch, re-root | `core/app/catalogs.rs` (`reroot_open_catalog_as`, recent-catalog registry) |
| Catalog handle, schema | `core/catalog/mod.rs` `Catalog::open`; tables in `core/catalog/schema.rs` |
| Photo path → bytes | `core/catalog/locations.rs` `resolve_photo_path`, `require_photo_path` |
| Library query | `core/catalog/query.rs` `PhotoQuery`/`PhotoPage`; `core/catalog/visibility.rs` |
| Background jobs | `core/app/jobs.rs` `JobRegistry`, `JobFamily`, `JobSlot`, `JobClaim`, `AbortGeneration` |
| Events core → UI | `core/app/events.rs` `CoreEvent`; `app/events.rs` |
| App-wide UI state | `app/model.rs` `AppModel`; `app/shell/state.rs` `ShellState`; `app/view.rs` (root view) |
| Keys and actions | `app/keymap.rs`, `app/shell/actions.rs` |
| Pixels on screen | `app/image_store.rs` `ImageStore`; `app/storage/returned.rs` (storage that comes back); `core/media.rs`; `core/image_pool.rs` `ImagePool` |
| Thumbnails / preview cache | `core/thumbnails/mod.rs` |
| Native-crash guard | `core/crash_marker.rs` |
| Per-machine prefs | `app/machine_prefs.rs` `MachinePrefs`, `app/shell/layout_prefs.rs` |
| Theme | `model/theme/` (tokens, Standard, Omarchy), `app/theme/mod.rs`, `core/appearance/` |
| Second launch, `chairphoto://` | `app/single_instance.rs`, `app/launch.rs`, `app/desktop.rs`, `model/deep_link.rs` |

## Features

Layers are listed UI → model → service → domain. A "—" means the feature has no code in that
layer.

| Feature | UI (`app/`) | Model (`model/`) | Service (`core/app/`) | Domain (`core/`) | Doc |
|---|---|---|---|---|---|
| Library grid, selection | `library/` (`grid.rs` `LibraryView`, `layout.rs`) | `library/session.rs` `LibrarySession`, `library/query.rs` `LibraryQuery` | `mod.rs` | `catalog/query.rs` | — |
| Marks and their undo | `shell/state.rs` (`apply_mark`, `undo_marks`, `marking`), `shell/mark_history.rs` | — | — | `catalog/marks.rs` (`mark_photos`, `restore_marks`) | `marking-and-finding.md` |
| Search box, stars and date filters, filter chips | `shell/find.rs`, `shell/command_pill.rs` | `library/session.rs` (`LibraryScope`) | — | `catalog/search.rs`, `catalog/dates.rs`, `catalog/query.rs` | `marking-and-finding.md` |
| Shell chrome (title bar, command pill, bench, sidebar) | `shell/` | `shell_timing.rs` | — | — | `appearance.md` |
| Inspector, culling signals | `inspector/`, `shell/inspector.rs` | — | `iptc.rs` | `photo_signals.rs`, `catalog/culling.rs` | — |
| Loupe, compare, cull, duel, proof sheet | `loupe/` | `compare_duel.rs`, `darkroom/spreads.rs` | — | `media.rs` | — |
| Darkroom (Develop) | `darkroom/` (`session.rs` `Darkroom`, `view.rs`, `stage.rs`) | `darkroom/`, `editing.rs`, `presets.rs` | `editing.rs` | `plugins/edit/` (render engine), `framing.rs`, `develop/`, `raw/`, `lens/`, `catalog/edits.rs` | `editing.md` |
| RAW engine 3 | `darkroom/session.rs` (`follow_engine`), `preferences/editors.rs` (`set_engine`) | `editing.rs` (`RawStamp`), `darkroom/develop_source.rs` | `editing.rs` (`develop_open`) | `raw/mosaic.rs` (`decode_mosaic`), `raw/own.rs` (Sony files unpacked on every core; `core/examples/unpack_speed.rs`), `raw/known.rs` (what LibRaw states wrongly), `develop/engine3.rs`, `develop/turn.rs` (turned for display), `develop/kept.rs` (finished pictures kept in memory), `develop/mod.rs` (`Want`), `develop/cache.rs`, `develop_source.rs` (`RawSettings`); `rawdev/lib.rs` (`develop`, `Options::revision`), `rawdev/unpack/` (`arw6.rs`, `lossless.rs`), `rawdev/ingest.rs` (`normalize`, `clip_bits`), `rawdev/half.rs`, `rawdev/green.rs`, `rawdev/fringe.rs` (revision 11) | `editing.md` ("Engine 3") |
| RAW engine 3 on the graphics card (`raw-gpu`) | — | — | — | `develop/card.rs` (`develop`), `develop/mod.rs` (`For`), `develop/cache.rs` (`on_card`), `core/examples/raw_gpu.rs` (tries a card); `rawdev/lib.rs` (`develop_told_on`), `rawdev/gpu/`: `device.rs` (`Gpu`, `Work`), `memory.rs` (`within`, too little memory), `look.rs` (`Look`, where the time goes), `scene.rs` (`denoise`), `patches.rs`, `network.rs`, `demosaic.rs`, `proof.rs` (`prove`), the `.wgsl` beside them | `editing.md` ("On the graphics card") |
| First picture (engine 3's draft) | `darkroom/session.rs` (`on_draft`, `stage_token`, `restage`, `standin`, `parked`, `stamp`, `open_session`), `darkroom/stage.rs` (`request`: frames go ahead in the pool), `darkroom/view.rs` (`dk-placeholder`), tests `darkroom/tests/first_picture.rs` | `darkroom/develop_source.rs` (`draft_token`, `is_preparing`), `darkroom/filmstrip.rs` (`around`) | — | `develop/draft.rs`, `develop/session.rs` (`first_picture`, `drafted`, `draft_source`, `preload_drafts`, `cached_first`, `drafts_ahead`, `trim`), `image_pool.rs` (`submit_ahead`), `app/editing.rs` (`Around`), `develop/look.rs` (`of_photo`), `thumbnails/teacher.rs` (`camera_picture`), `develop/cache.rs` (`write_draft_in`), `plugins/edit/source.rs` (`SourceToken::Draft`, `MadeBy::Draft`), `plugins/edit/mod.rs` (`DRAFT_REFUSED`), `media.rs` (`render_edit`); `rawdev/draft.rs`, `rawdev/colour.rs` (`match_photo_rgb8`, `shrink_rgb8`, `adobe_rgb8_to_srgb`), `rawdev/ingest.rs` (`Readout::normalize`), `rawdev/examples/look_speed.rs`, `ingest_speed.rs` | `editing.md` ("The first picture") |
| Picks made ahead | `shell/active.rs` (`keys`, `pointer`), `shell/state.rs` (`tell_picks`), `preferences/editors.rs` (`set_picks`), tests `shell/mark_tests.rs` | — | `editing.rs` (`picks_changed`, `person_active`) | `develop/picks.rs` (`Queue`, `step`, `make`), `develop/offline.rs` (`Spare`), `develop/engine3.rs` (`fill`, `bring`, `worth_picking`) | `editing.md` ("Picks made ahead") |
| Upgrading a version, deleting old ones | `darkroom/session/rails.rs` (`upgrade_version`, `finish_upgrade`, `delete_old_versions`), `darkroom/view/rails.rs` (`dk-upgrade`, `dk-delete-old`), `darkroom/view.rs` (`render_delete_old`), tests `darkroom/tests/upgrade.rs` | `darkroom/upgrade.rs` | — | `develop_source.rs` (`newest_revision`), `catalog/edits.rs` (`delete_versions`) | `editing.md` |
| Sharpening (engine 3) | `darkroom/session.rs` (`Resharpen`, `set_sharpening`), `darkroom/stage.rs` (`hold`), `darkroom/view.rs` (`render_detail`) | `editing.rs` (`sharpening`, `with_sharpening`) | — | `develop_source.rs` (`Sharpen`), `develop/engine3.rs` (`image_from`), `develop/cache.rs`, `raw/optics.rs` (f-number, pitch); `rawdev/sharpen.rs`, pinned by `rawdev/tests/sharpening.rs` | `editing.md` ("Capture sharpening") |
| Merge burst | `storage/state.rs` (`merge_burst`), `shell/state.rs` (`burst_targets`), `library/grid_menu.rs`, `library/stacks.rs` (`MergeGroup`) | — | `burst_merge.rs` (`merge_claimed`) | `develop/burst.rs`, `develop_source.rs` (`BurstFrame`), `catalog/merged.rs` (which versions need a photo); `rawdev/burst/`, `rawdev/lib.rs` (`develop_burst_unless`) | `editing.md` ("Merging a burst") |
| Camera look (engine 3) | `storage/state.rs` (`start_camera_looks`), `preferences/editors.rs` | `editing.rs` (`RawStamp::with_display`) | `camera_looks.rs` (`learn_claimed`) | `develop/look.rs`; `rawdev/colour.rs` (`fit`, `photo_look`, `paint`), `rawdev/ingest.rs` (`reduced`) | `editing.md` ("The camera's look") |
| External editors, RapidRAW | `preferences/editors.rs` | — | — | `external_edit.rs`, `rapidraw.rs` | `editing.md` |
| Tags, tag maintenance | `tags/` | `tag_tree.rs`, `tag_paste.rs` | `tags.rs` | `catalog/` (`tag_path.rs`, `terms.rs`, `groups.rs`, `autotags.rs`, `tag_maintenance.rs`), `xmp/keywords.rs` | `taxonomy.md` |
| Albums, smart albums | `albums/` | — | — | `catalog/albums.rs`, `catalog/smart_albums.rs` | `smart-albums.md` |
| Import (folder, card), scan | `storage/import_panel.rs`, `storage/open.rs` | — | `scans.rs` | `scanner/` (`same_photo.rs`, `free_name.rs`, `sidecars.rs`), `metadata/`, `companions.rs`, `catalog/batches.rs` | `storage-and-import.md` § Import |
| Storage lifecycle (backup, offload, reconcile, volumes) | `storage/` (`state.rs` `StorageState`, `runner.rs` `Runner`, `volumes.rs`), `preferences/storage.rs` | `storage_outcome.rs` | `storage.rs` | `catalog/lifecycle.rs`, `catalog/locations.rs`, `catalog/reconcile.rs`, `catalog/safety.rs`, `catalog/working_files.rs`, `volume_health.rs` | `storage-and-import.md` § Storage lifecycle (Pattern C) |
| Trash | `storage/trash.rs` | — | `storage.rs` | `catalog/trash.rs` | `storage-and-import.md` § Trash and delete |
| Photo identity, identity debt | `storage/identity_debt.rs` | — | `identity.rs`, `iptc_owed.rs` | `catalog/identity.rs`, `xmp/identity.rs`, `xmp/repair.rs` | `storage-and-import.md` § Identity that fails to reach the disk |
| IPTC authoring | `inspector/` | — | `iptc.rs`, `iptc_owed.rs` | `catalog/iptc_owed.rs`, `xmp/iptc.rs` (`MANAGED`), `xmp/lock.rs` (`WriteOrder`) | `storage-and-import.md` § IPTC that fails to reach the disk |
| XMP sidecars (all writers) | — | — | — | `xmp/` (`document.rs` transaction, `parse.rs`, `emit.rs`, `dom.rs`, `compare.rs`) | `storage-and-import.md` § How a sidecar is written, and when it is refused |
| Catalog switch, bundles, merge | `storage/catalog_switcher.rs`, `storage/bundle_import.rs`, `export/bundle.rs` | — | `catalogs.rs`, `bundles.rs` | `bundle/` (`writer.rs`, `importer.rs`), `catalog/merge.rs` | `storage-and-import.md` § Catalog topology & merge, § Catalog switching |
| Export | `export/` | — | `exports.rs` | `export/mod.rs` | `storage-and-import.md` § Export (one-way) |
| Bursts, stacks, phash | `library/stacks.rs` | — | — | `burst.rs`, `burst_analysis.rs`, `stack_proposals.rs`, `phash.rs`, `phash_indexer.rs` | `sharpness-culling.md` |
| Sharpness culling | `inspector/signals.rs` | — | `sharpness.rs` | `sharpness.rs`, `sharpness_regions.rs`, `sharpness_indexer.rs` | `sharpness-culling.md` |
| Preferences | `preferences/` | — | — | — | — |
| Module system | `modules/mod.rs` (`Module`), `modules/registry.rs` (`ModuleRegistry`), `modules/panel.rs` | — | — | `plugins/mod.rs`, `plugins/indexing.rs`, `plugins/onnx.rs` | `plugin-system.md`, `module-capabilities.md` |
| Faces | `modules/faces/` | — | `faces.rs`, `faces/` | `plugins/faces/` (`engine.rs`, `matcher.rs`, `indexer.rs`, `store.rs`, `regions.rs`), `xmp/regions/` | `face-tagging.md` |
| AI tagging | `modules/ai_tagging/` | — | `ai.rs` | `plugins/ai/` | `ai-tagging.md` |
| Smart Tagging (CLIP) | `modules/smart_tagging/` | — | `smarttags.rs` | `plugins/smarttags/` | `ai-tagging.md` |
| Find by pointing | `modules/find/` (`Finder`, `view.rs` `FindView`), `/` in `view.rs` `find_by_pointing` | `find.rs` (`Session`, `Job`) | `find.rs` (`load`, `Library`) | `find/` (`rounds.rs` `Pool`, `search.rs` `Belief`, `Odds`, `facts.rs`, `vectors.rs`), `examples/find_rounds.rs` | `find-by-pointing.md` |
| Map, geotagging | `modules/map/` | — | — | `plugins/map/` (`geocode.rs`, `cluster.rs`, `tiles/`), `xmp/gps.rs` | `map-and-geotagging.md` |
| Statistics | `modules/statistics/` | `statistics.rs` | — | `catalog/stats.rs` | `statistics.md` |
| Tag graph | `modules/tag_graph/` | `tag_graph/` | — | — | `tag-graph.md` |
| Obsidian notes | `modules/obsidian/` | `obsidian.rs` | — | — | `obsidian.md` |
| Collage | `modules/collage/`, `modules/dialog.rs` | `collage.rs` | `collage.rs` | `collage/` | `collage.md` |
| Slideshow | `modules/slideshow/`, `modules/dialog.rs` | `slideshow.rs` | `slideshow.rs` | `slideshow/` | `slideshow.md` |
| Publishing (shared flow, OAuth) | `modules/publishing/` | `publishing.rs` | `uploads.rs`, `oauth.rs`, `publications.rs` | `publishing.rs`, `oauth1.rs`, `upload_sweep.rs`, `catalog/publications.rs` | `publications.md` |
| Flickr / SmugMug / Instagram | `modules/flickr/`, `modules/smugmug/`, `modules/instagram/` | — | `flickr.rs`, `smugmug.rs`, `instagram.rs` | `flickr/`, `smugmug/`, `instagram/` | `flickr.md`, `smugmug.md`, `instagram.md` |
| LocalSend / Snapchat | `modules/localsend/` | `publishing.rs` | `localsend.rs` | `localsend/` | `localsend.md`, `adr/0001-*` |
| ChairFrame publishing | `modules/chairframe/` (`Sender`, `form.rs` `SendForm`, `settings.rs`, `published.rs` the inspector's block) | `chairframe.rs` | `chairframe.rs` (`open`, `picture`, `claim_send`, `SendJob::run`, `published`, `remove`, `forget`, `leftovers`, `server_moved`) | `chairframe/` (`shape.rs`, `crop.rs`, `client.rs` `Client`, `render.rs`, `naming.rs`, `store.rs`, `test_server.rs`) | `chairframe.md` |
| Living-room review | `modules/living_room/` (`ReviewHost`, `view.rs` `Console`) | `review.rs` | `review.rs` (`start`, `past`, `offer`, `settle`, `discard`) | `review/` (`state.rs` `Review`, `server.rs` `Room`, `rules.rs`, `http.rs`, `net.rs`, `copies.rs`, `qr.rs`, `store.rs`, `pages/`) | `living-room-review.md` |
| Performance harness | `crates/app/examples/*_bench.rs` | — | — | `catalog/performance_harness.rs`, `thumbnails/bench.rs`, `plugins/edit/bench.rs` | `performance-harness.md` |

## Tests

| Kind | Where |
|---|---|
| Core unit tests | `#[cfg(test)] mod tests` in the file, or a sibling `tests.rs` / `*_tests.rs` (`core/xmp/tests.rs`, `core/xmp/regions/tests.rs`, `core/app/faces/tests.rs`, `core/scanner/card_scan_tests.rs`) |
| Core integration | `core/tests/` (`catalog_integration.rs`, `pipeline_real_files.rs`, `tag_privacy.rs`, ...); shared helpers in `core/tests/common/`, fixtures in `core/tests/fixtures/` |
| Core test helpers | `core/test_support.rs`, `core/test_home.rs`, `core/xmp/test_xml.rs`, `core/xmp/test_fixtures.rs` |
| App (GPUI) tests | `app/<area>_tests.rs` at the crate root (`storage_tests.rs`, `faces_tests.rs`, `map_tests.rs`, ...) or `app/<area>/tests.rs` |
| App integration | `crates/app/tests/` (`no_ui_thread_catalog.rs`, `signals.rs`) |
| Benches | `crates/app/examples/*_bench.rs` (`cargo run --release -p chairphoto-app --example <name>`) |

## Other references

- `CONTEXT.md`: glossary (home, master, satellite, at risk, ...).
- `docs/plans/README.md`: which plans are done, active, or only discussed.
- `docs/adr/`: recorded architecture decisions.
