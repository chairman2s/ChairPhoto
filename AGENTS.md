# ChairPhoto Agent Guide

ChairPhoto is a native photo organizer built with Rust and GPUI.
It is catalog-first, non-destructive, local-first, and optimized for culling large RAW
collections.

## Source Of Truth

Use the narrowest authoritative source for the question:

1. Current code, schema, and tests describe implemented behavior.
2. The matching domain document describes design intent and binding invariants.

To find code, start at `docs/codemap.md`: each feature's files in every crate, and the symbol
to hand to `codegraph explore`.

Read only the documents the task triggers, and in a long doc only the sections it needs
(`grep -n '^#' <doc>` lists them):

| Work area | Read first |
|---|---|
| Storage, catalog roots, import, backup, merge, sidecars, IPTC, identity debt | `docs/storage-and-import.md` (1.5k lines; `docs/codemap.md` names the section per feature) |
| Tags, vocabulary, XMP keywords | `docs/taxonomy.md` |
| Modules and host API | `docs/plugin-system.md` |
| What third-party modules can/cannot do, and why | `docs/module-capabilities.md` |
| Editing and versions | `docs/editing.md` |
| Publications and platform integrations | `docs/publications.md`, then the platform doc |
| AI, Smart Tagging, faces, sharpness | `docs/ai-tagging.md`, `docs/face-tagging.md`, `docs/sharpness-culling.md` |
| Map/geotagging | `docs/map-and-geotagging.md` |
| Collage, slideshow, LocalSend | `docs/collage.md`, `docs/slideshow.md`, `docs/localsend.md` |
| ChairFrame (the house's photo frames) | `docs/chairframe.md` |
| Living-room review (the app's only listener that serves photos) | `docs/living-room-review.md` |
| Find by pointing | `docs/find-by-pointing.md` |
| Marks, undoing marks, search and filters | `docs/marking-and-finding.md` |
| Appearance, smart albums, statistics, tag graph, Obsidian, perf harness | `docs/<feature>.md` of that name |
| A plan in `docs/plans/` | `docs/plans/README.md` first: whether the plan is done, active or only discussed |
| A domain term (home, master, satellite, at risk) | `CONTEXT.md` |

## Binding Invariants

### Privacy and originals

- Nothing leaves the user's machine or home storage by default. Any cloud/network transfer of
  photos requires an explicit, feature-specific opt-in.
- Originals are never modified. Edits, metadata, and interoperability state live in the catalog,
  versions, exports, or merge-safe sidecars.

### Photo identity

- Assign every photo a UUID v4 on first import. The one exception: a non-UUID value that
  already served as a photo's identity is re-minted as `catalog::legacy_photo_identity`, a
  UUID v5 under `LEGACY_IDENTITY_NAMESPACE`, which must never change.
- Store identities lowercase; never store a non-UUID or blank `photos.uuid`.
- Persist the identity in both SQLite and `xmp:Identifier`; never skip the sidecar write
  (a name too long for a sidecar is the one exception, recorded as `name_too_long` debt).
- Catalog merge matches photos by UUID, not path.
- Before changing identity minting, re-minting or sidecar debt, read
  `docs/storage-and-import.md` ("Identity that fails to reach the disk", and "A re-minted
  legacy identity is a UUID v5").

### Paths and storage

- `photos.path` is catalog-root-relative and logical; never store an absolute photo path.
- To read bytes, call `catalog.resolve_photo_path(id)` or `require_photo_path(id)`.
  Never construct a physical path from `photos.path`.
- A photo can have multiple locations. Missing/unmounted storage is a normal state, not
  evidence that the catalog row is invalid.
- The catalog root, library folder, and local catalog-volume base are one concept, stored as
  `settings.catalog_root` and changed through `catalogs::reroot_open_catalog_as`. It defaults to
  `~/Pictures/Raw`; the `.chairphoto` database lives separately under application data.

### XMP safety

- Read-modify-write the existing sidecar. Each writer touches only what it owns:
  IPTC through the `MANAGED` fields the photo owes its sidecar (any other field, empty
  included, is left as the sidecar has it), `write_keywords` through its local set,
  identifier/import/GPS through their named elements, and face regions by Name + Area
  match. Preserve every other element/attribute and foreign namespace.
- An existing row's IPTC changes only through `Catalog::set_iptc`, which records the changed
  fields as owed (`pending_sidecar_iptc`) in the same transaction. Owed fields clear only
  through `settle_iptc_write`'s compare-and-set or the user's Dismiss (`dismiss_owed_iptc`),
  never directly. A save whose sidecar write failed is reported as saved to the catalog with
  the sidecar pending, never as saved to the sidecar. Before changing any IPTC store, write,
  settle or dismiss path, read `docs/storage-and-import.md` ("IPTC that fails to reach the
  disk"): it covers resolving the path first, the write turn (`xmp::lock::WriteOrder`), and
  `set_iptc_carried` for bundles.
- Sidecars are `<original_filename>.xmp`, alongside the original.
- Before ChairPhoto's first in-library write to an existing sidecar, back it up if it lacks
  `chairphoto:LastWrite`. Export-only destination copies are not subject to this rule.
- Face-region writes replace or remove only regions carrying the writing catalog's own
  `chairphoto:FaceId` marker for a face it knows on that photo (or, for pre-marker regions,
  matching its record of what it exported). Every other region is foreign and preserved. An
  existing `AppliedToDimensions` is never rewritten, and an unknown orientation is never
  guessed. Before changing region import or export, read `docs/face-tagging.md` ("XMP face
  regions"): it covers the stored vs. oriented frame, HEIF `irot`/`imir`, and the marker
  format. When uncertain, preserve.

### Background work and ownership

- Commands that perform blocking disk/model/external-process/image work or long SQLite work
  are async or moved to a blocking worker; they must not block the UI thread.
- A newer job start or catalog switch must make older workers abortable and unreachable as
  owners. Job status/progress/terminal mutation is scoped to the current job id.
- Where a subsystem exposes a queryable job-status slot, clear it before the terminal event
  and only if that job still owns it.
- Acquire every lock needed for an ownership transition before the first mutation. Keep a
  documented global lock order; do not repair one side of a start/switch protocol in isolation.
- Event listeners are resources: give each async registration an owner, stop late registrations,
  and release only the listener owned by that attempt.

### Catalog identity

- Every UI-originated write keyed by photo/tag/fence ids captures the catalog's
  `CatalogIdentity` when it reads (`with_catalog_identified`) and writes with
  `with_catalog_as`, which checks and writes under one catalog lock (`crates/core/src/app/`).
  A generation check on the UI thread is not enough: a switch publishes the new catalog
  before `catalog:switched` reaches the UI.
- Dialogs and panels capture the identity when they open and close on a switch. A row's
  action captures that row (ids, uuid, generation) and its catalog when it is drawn, never
  an index looked up at click time.
- Tests swap the catalog for one with colliding ids, with and without delivering
  `catalog:switched`.

### Performance

- Pixels reach the screen through `ImageStore` (`crates/app/src/image_store.rs`) as GPU
  textures, decoded on the image pool, never on the UI thread.
- Navigation loads the requested photo first, then preloads N-1 and N+1. Target display latency
  is under 50 ms when preloaded and under 500 ms cold.
- Scans, indexing, export, and model work expose progress without making progress events a
  substitute for the command's terminal result.

### Plugin isolation

- Core tables live in `catalog/schema.rs`; plugins use prefixed tables such as `faces__*` and
  `smarttags__*` and never alter core tables.
- GPUI modules are compiled in: each implements the `Module` trait in
  `crates/app/src/modules/` and registers in `modules/registry.rs`, behind the same Cargo
  feature as its backend. Module logic that needs no UI goes in `crates/model`; backend bodies
  in `crates/core/src/app/` or `plugins/`.
- Missing optional host capabilities degrade only the cosmetic/optional behavior. A required
  terminal signal must fail closed with an explicit state.

## Architecture

```
crates/core/src/        Rust I/O, catalog, image processing, jobs (`chairphoto-core`, no UI)
crates/app/src/         GPUI front end, the only UI (`chairphoto-app`, bin `chairphoto`)
crates/model/src/       UI logic with no I/O, unit-tested on its own (`chairphoto-model`)
```

The Rust side is a Cargo workspace rooted at the repository root, of the three crates above.
The core crate has no UI dependency, GPUI included; `crates/app` links the core directly and
forwards each of its features to the core's feature of the same name — except `tag-graph` and
`dev-module` (`crates/app/Cargo.toml`), which are app-only and have no matching core feature.

The core owns file access, catalog queries, image decoding, XMP, and external processes.
The GPUI app calls the core directly (`crates/core/src/app/` services, through `AppState`)
and never reads photo files itself; blocking calls run on a worker or the storage `Runner`.
The per-feature map of all three crates is `docs/codemap.md`.

## Working Agreements

### Understand before changing

- Start with `git status`, the relevant domain doc, neighboring code, and the full call path.
- Keep the change scoped to the stated behavior. Record adjacent defects separately unless
  leaving them unfixed would make the requested change incorrect.

### Build and test

Run the full suite for every package touched, not a scoped test that can hide breakage.
`.claude/skills/merge-verify/verify.sh <label> [--root DIR] [--features a,b]` runs all of the
below, counts distinct SKIPPED tests, and prints a summary; use it rather than filtering
cargo output by hand. It puts test temp files under `/home`, because `/tmp` is a
quota-limited tmpfs and one test copies the 8 GB real catalog.

```bash
# from repository root (the Cargo workspace: crates/core, crates/model, crates/app)
cargo test --workspace
cargo check --workspace --all-features --all-targets
cargo check --workspace --no-default-features
```

New tests go next to the code they test or in that area's own test module, grouped under a
section comment. Don't append to the end of a large shared test file: parallel branches that
all add there conflict, and twice in October 2026 the merge dropped a closing brace.

`cargo check --workspace --all-features --all-targets` includes `#[cfg(test)]` code; plain
`cargo check` does not. Keep every feature combination warning-clean.

Tests that cannot run on a given machine — no ONNX Runtime, no `ffmpeg`, no model behind
`SMARTTAGS_TEST_MODEL`, no loopback multicast — skip rather than fail, and announce it as
`SKIPPED: <test_name> — <why>`. `cargo test` captures that line for a *passing* test, so run
`cargo test --workspace -- --nocapture` when you need to know what actually executed. A plain
green run does not distinguish "passed" from "never ran".

### Agent worktrees

Agents launched with `isolation: "worktree"` get a checkout under `.claude/worktrees/` that
starts from the main checkout's HEAD (`worktree.baseRef: "head"` in `.claude/settings.json`).
`.worktreeinclude` copies in the gitignored CodeGraph index and the project skills and
agents. Use `codegraph explore "<symbols or question>"` before grep to find code and its
callers; the copied index is a snapshot from when the worktree was created. The LibRaw
submodule is not copied; initialise it from the local clone before the first build:

```bash
git submodule update --init --reference "$(git rev-parse --git-common-dir)/../crates/core/vendor/LibRaw" crates/core/vendor/LibRaw
```

Delete the worktree's `target/` (40–65 GB) once its branch is merged.

### Verify, then report

Commit messages, reviews, and status reports are part of the engineering record.

- Immediately before reporting a check, confirm `git rev-parse HEAD` is the commit tested and
  `git status --short` is understood. A moving worktree invalidates hash-specific claims.
- Tests prove only the behavior they exercise. For concurrency or lifecycle work, force the
  relevant interleaving or state why the gap remains untested.
- Never explain away a failure because a rerun passes. Capture the failing test/output and
  reproduce or report it unresolved.
- **Cite or qualify.** Attach factual claims to command output or `file:line`. "I observed X"
  and "therefore Y" are different claims; label the second a hypothesis, however convenient.
  Unresolved is more accurate than an untested diagnosis. Scope negative claims to the exact
  paths/searches checked.
- **Open the source before describing it.** Read current behavior from the code, not from a
  design doc, a plan, or the React file a `//!` comment says it was ported from (that file is
  gone). Read parent behavior from the parent, not from the current tree.
- **Attribution requires comparison.** "Introduced here" and "pre-existing" require checking
  the parent or another fixed point.
- **Wrong twice means rewrite from sources.** Do not keep patching a sentence or implementation
  whose premise was wrong.
- **Verify completion by construction.** Re-run the grep, diff, count, or test that proves the
  completion claim; do not report it from memory.

### Git discipline

- Inspect the final diff. `.githooks/pre-commit` refuses whitespace errors
  (`git diff --cached --check`) and commits directly on `main`; enable it once per clone with
  `git config core.hooksPath .githooks`. Fix what it reports rather than bypassing it.
- One logical, verified change per commit. Separate unrelated fixes while the work is in progress,
  not after they become tangled.
- Work on a feature/WIP branch, never directly on the default branch. Commit completed units
  without asking; never push without permission.
- Do not add work on top of unrelated uncommitted changes; surface them first.
- Before committing, confirm repository-local identity and review the staged diff and trailers.
- Working notes — review findings, hand-offs between agents — go in `agent-notes/`, which is
  ignored except for its README. Anything a future reader would need belongs in `docs/`, a
  comment, or a commit message instead.
- `git add -A` stages whatever is lying around. Check `git status --short` before it, and
  `git ls-files <path>` rather than memory when asserting a file is untracked.

### Versioning

Calendar versioning, `YEAR.MONTH.RELEASE`. **Never zero-pad the month** (`2026.08.0` is not
valid semver and Cargo refuses to build). Bumping the version or cutting a release: see
`packaging/README.md` "Cutting a release".

## Runtime Notes

Missing runtime tools degrade only their feature; they must not crash the app:

| Tool | Used for |
|---|---|
| `exiftool`, `exiv2` | Metadata and embedded RAW previews. |
| `ffmpeg` | Video posters and slideshow rendering. |
| ImageMagick with libheif | HEIF/HEIC decoding. |
| darktable / RawTherapee / ART and CLIs | Optional external develop and rendered re-import. |

LibRaw is a link-time dependency for full-resolution decode under the `raw` feature, not a
runtime fallback.

Native code that can kill the process — LibRaw today, a GPU driver if a GPU backend lands —
runs under a crash marker (`crates/core/src/crash_marker.rs`). A subject that took the process
down twice is skipped and the caller takes its fallback. Choose the subject so a change
(decoder version, file size/mtime, driver) earns a fresh chance.

Optional `faces-cuda` accelerates face inference and must fall back to CPU without crashing.
See `docs/face-tagging.md` before changing model execution or `indexing.speed`.
