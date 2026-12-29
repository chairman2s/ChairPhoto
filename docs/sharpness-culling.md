---
title: "Sharpness culling — out-of-focus detection"
description: "Score photos for focus and surface the soft ones for culling."
tags:
  - chairphoto/core
  - chairphoto/insights
aliases:
  - "Sharpness"
  - "Culling"
  - "Focus"
---

# Sharpness culling — out-of-focus detection

ChairPhoto scores every photo for focus and surfaces the result as a filterable facet, a
grid badge, and a sort order, so a soft frame can be culled quickly. It **flags, never
auto-rejects** — an intentional motion-blur pan is a keeper that every focus metric hates.

Everything runs locally: classical pixel math on cached previews, plus face boxes and
exiftool makernotes that the app already has. There is no cloud path and no opt-in dialog.

## Why a global score is not enough

The textbook measure — variance of the Laplacian over the whole image — measures *average*
sharpness. A tack-sharp bird on creamy bokeh scores **lower** than a boring
everything-in-focus snapshot, so a global score flags the best shallow-depth-of-field
keepers as soft. The scorer is therefore region-aware.

## How a photo is scored

Each photo picks the **best available** region source, and records which one it used:

1. **Face boxes** (`method='face'`) — with the `faces` feature compiled in and faces
   detected, sharpness is measured inside the face boxes. The sharpest box wins, so one
   soft face among sharp ones does not sink the score. A soft face on a sharp background
   is exactly the frame worth flagging.
2. **The autofocus point** (`method='afpoint'`) — where the camera recorded where it
   focused, sharpness is measured there: "did the AF land?", without a subject-detection
   model.
3. **Tiled maximum** (`method='tile'`) — the baseline. The grayscale image is cut into an
   **8×8 grid**, the Laplacian variance of each of the 64 tiles is computed
   independently, and the photo's score is the **~90th-percentile tile** — "is anything
   sharp anywhere?". The 90th percentile is deliberately not the maximum, which a single
   specular glint, hot pixel, or JPEG block could dominate.

Each tier only wins when it actually yields a score. An off-image face box or an
out-of-range AF point falls through to the next, so `sharpness_method` is honest about
what was measured. All three tiers use the **same** Laplacian-variance focus measure, so
their scores are directly comparable.

The chain lives in `sharpness_indexer::score_image_regions` (and `score_jpeg_regions`);
the pure region math is `sharpness_regions`, which is feature-independent and takes
already-extracted boxes or an already-parsed point. Without `--features faces`, face
boxes are always empty and the chain degrades to AF/tile with no code change.

### Reading the autofocus point

Sony ARW makernotes record the AF point, extracted with exiftool (already a scan
dependency). The dependable field is **`MakerNotes:FocusLocation`**, four integers —
**`"imgW imgH afX afY"`** — giving the AF point in **unrotated sensor** pixel coordinates
alongside the sensor's own dimensions. A centered AF point reads as exactly `imgW/2
imgH/2` (e.g. `9984 6656 4992 3328`).

Two details matter:

- **Orientation.** `imgW imgH` is always the *unrotated* sensor frame, even for a portrait
  shot with `Orientation = Rotate 90 CW`, while the cached preview is fully oriented. The
  parser normalizes in the sensor frame, then rotates the normalized point by the EXIF
  `Orientation` code to land it on the oriented preview.
- **The `-fast2` interaction.** The main scan's exiftool pass uses `-fast2` for a
  substantial NAS speedup, and that stops *before* the MakerNotes — so it does not return
  `FocusLocation`. A separate targeted pass (`-FocusLocation -Orientation -n`, RAW files
  only, two tags) folds the AF point and orientation into the same `photo_metadata` write,
  leaving the fast bulk pass untouched. See `metadata::enrich_af_points`.

The alternative fields are not usable: `FocalPlaneAFPoint*` are tiny grid coordinates on a
0–640 scale rather than image pixels and are often `n/a` or `0`, and
`AFPointSelected`/`AFPointsUsed` read `n/a`/`(none)`.

## Absolute thresholds versus burst-relative ranking

A foggy landscape is legitimately low-contrast; a macro shot is sharp in a sliver. The
catalog-wide `soft` facet therefore uses a **conservative** threshold, read from the
`sharpness.soft_threshold` setting (`catalog/facets.rs`); false negatives are acceptable,
false positives are not. The facet fires on `photos.sharpness < threshold AND sharpness IS
NOT NULL`.

The sharper signal is **relative ranking inside a burst cluster** — same scene, same
subject. A frame scoring below `cluster_median × 0.60` (the default
`BURST_SOFT_THRESHOLD_DEFAULT`, settable as `sharpness.burst_soft_threshold`) is almost
certainly a missed frame and is flagged `soft-in-burst`; the best frame of the cluster is
flagged `sharpest-of-burst`. Flags are written to `photos.burst_flag` in a single
transaction via `Catalog::set_burst_flags`.

The rule itself is `burst::flag_cluster`, a pure function over one cluster. It returns a
verdict per member **and the numbers behind it** — median, cutoff, sharpest frame, scored
count — because both callers need the derivation: `analyze_burst_sharpness` to persist the
flag, and `explain_photo_signals` to explain it. Keeping one implementation is what stops
a badge and its explanation from disagreeing.

## Explaining a flag

A badge is a verdict with its reasoning discarded. `explain_photo_signals`
(`commands/culling.rs`) puts the reasoning back for one photo, and the inspector's
**Culling signals** section renders it: the cluster with each frame's score, rating and
dHash distance from the subject, the median and the cutoff it implies, this frame's rank
among the scored, and the absolute score against `sharpness.soft_threshold`.

Two properties of that surface are load-bearing rather than cosmetic:

- **It recomputes; it does not read the cluster back.** No cluster is stored — a run
  flags whatever photo set it was handed. `catalog::culling::burst_neighbourhood`
  rebuilds the time run around the photo (walking outward while each step stays inside
  `ai.burst_time_gap_secs`, over the photos the grid lists: present, not stacked), and the
  real `group_into_clusters` splits it on visual similarity again.
- **Disagreement and incompleteness are reported, not smoothed.** When the fresh verdict
  differs from `photos.burst_flag`, both are shown and the badge is marked stale — the
  stored flag came from a run over different neighbours, and that is the useful answer.
  When the run is longer than one lookup can cover, the cluster is marked truncated so its
  size, rank and median read as lower bounds.

The command never writes the fresh verdict back. Repairing a badge as a side effect of
looking at it would hide that the last analysis run is stale, and would make opening an
inspector section a catalog mutation. Re-running burst analysis is the way to refresh a
flag, and it stays an explicit action.

## Collapsing a burst to its keeper

Burst clustering, perceptual hashing and capture time were three separate readings for a
long time. **Auto-stack proposals** (`propose_stacks` / `apply_stack_proposal`,
`commands/culling.rs`) state what they add up to: *these frames are one moment, and this is
the keeper.* Accepting one moves the other frames under the keeper through the stacking
that already exists, so the group collapses to a single grid tile, nothing is deleted, and
the inspector's Stack section unstacks any frame again.

The keeper is `burst::select_representative`'s choice — highest rating, then sharpest —
the same rule the AI dispatch uses to pick which frame to send. The reviewer can pick a
different frame, at which point the stated reason is withdrawn rather than reused: it
explains the engine's choice, not theirs.

Four rules keep the action honest:

- **Proposing never stacks.** The pass is read-only and every group is accepted on its
  own. Collapsing frames out of the grid is exactly the bulk edit that should not happen
  as a side effect of asking a question, and "it is reversible" is what makes accepting
  safe to do quickly, not a reason to accept a list unread.
- **Already-stacked photos are not candidates**, and the count of them is reported. A
  stack child is not in the grid and is already grouped — usually the camera JPEG that
  `pair_raw_jpeg_stacks` paired with its RAW — so re-proposing it would silently move it
  out of the stack its owner put it in.
- **Absorbed stacks are disclosed first.** `set_stack_parent` flattens rather than nests,
  so accepting re-homes anything stacked under a member onto the keeper. The proposal
  carries that count, and a keeper that is itself stacked is refused outright — it would
  build a two-deep stack the one-level Stack section cannot render, hiding frames instead
  of grouping them.
- **Unweighed frames are named.** A group where nothing has been scored says it had
  nothing to choose by, rather than claiming a sharpest frame.

Acceptance runs in one transaction: a half-applied group would leave some frames collapsed
and the rest loose in the grid, which is neither the state asked for nor the one that was
there before.

## Cull session

The signals above are read in the grid and the loupe, both of which are surrounded by
panels. **Cull session** (`components/CullSession.tsx`) is the mode for actually getting
through a shoot: one photo, full viewport, keyboard only, resumable. With two or more photos
selected it goes through those. Otherwise it goes through the whole view, starting at the one
selected photo if there is one: a single photo is selected almost all the time, so it is where
to start, not what to cull. When a session over the view ends, the photo it stopped on is the
one selected in the grid.

The keymap is the app's existing culling keymap, **unchanged**: `0`–`5` rate, `p`/`x`/`u`
pick/reject/clear, `r y g b v` label and `n` clears it, arrows navigate. A session mode
earns its keep through muscle memory, so a second dialect of the same shortcuts would
defeat its purpose. It adds only what a grid cannot have: `space` to move on without
deciding, `h` for the key list, `Esc` to end. Every decision advances, exactly as it does
in the grid; `←` goes back so a mis-hit is corrected in place.

- **The cursor is a photo id in catalog settings**, one per set of photos (`cull.cursors`, the
  50 newest). A set is the hand-picked photos, or the view's scope and filters, so a short
  session elsewhere does not move the place in a long one (`CullSet`). An index would
  point at a different frame next session, because the set differs; `localStorage` would be
  wrong because a photo id means nothing outside the catalog it came from. On opening,
  the session starts at the one selected photo, else resumes at the saved one, else says that
  one is not in this set — never silently starts over. Started at a selected photo while
  another place is saved, it says "You left off at photo 500" and `l` goes there; the saved place
  is overwritten only once this session decides something or `l` was pressed. The single place
  older versions kept for everything (`cull.cursor.photo_id`) is used once, by the first set that
  has its photo.
- **The set is frozen at the start**, as Compare freezes its own. Culling changes the very
  fields the view is usually filtered by, so a live list would delete photos out from under
  the cursor the moment one was rated, skipping frames unseen.
- **Decisions are held in the session and the grid refreshes once, on exit.** The grid's
  own handler re-queries after every keystroke; at six-figure scale that is a full re-query
  per keypress. The HUD reads the session's record of what it applied, so it stays correct
  without one.

Two implementation points that are load-bearing rather than incidental, both because keys
arrive faster than the UI can respond:

- The cursor is authoritative in a **ref**, not in render state. Holding `3` then `x` runs
  both keydowns before either advance has rendered, so a handler reading the rendered index
  would apply both decisions to one photo and step past the next unseen.
- A decision **does not await its write**. Gating navigation on SQLite puts a round-trip
  between the key and the next photo. The write is still watched: a failure takes the
  decision back off the photo and shows the error, because a HUD displaying a rating the
  catalog never received is worse than a visible failure.

The session ends on a summary — reviewed, decided, picked, rejected, rated, labelled, what
remains of the set, elapsed time and seconds per photo. A photo that was looked at and left
alone counts as reviewed but not decided: leaving it alone was the decision.

## Resolution and scheduling

A 256 px thumbnail cannot show micro-blur — a back-focused eye looks fine at that size.
Scoring runs on the ~1024–2048 px cached preview, which makes it an asynchronous
background index job: resumable queue, progress events, abort-safe, the same shape as face
detection and pHash. New imports are scored when their preview is generated. Scoring never
runs on the UI thread.

Three writers exist. The **decode hook** (`app/boot.rs`, `sharpness_indexer::settle_from_decode`)
rides every preview-tier or larger decode on the image pool; it is what scores a new photo.
The **legacy re-measure** (`app/sharpness.rs`, `sharpness_indexer::run_legacy_rescore`, #262)
settles the scores measured on an enlarged preview, below; the GPUI app starts it once a
catalog is open. The **batch backfill** (`sharpness_indexer::run_index`) has had no caller
since the Tauri shell's `index_sharpness` command was removed (#165): an unscored photo is
scored when its preview is next generated, and not before.

### Scores measured on an enlarged preview (#245)

Before #245 the preview tier enlarged a decode smaller than 2048 px to 2048 px, and the batch
indexer scored that preview: interpolated pixels, which read softer than the photo is. Only
the batch indexer's scores were measured that way: the decode hook has always scored the
decode it was handed, at the decode's own size, never the enlarged preview made from it. Which
writer left a legacy score is not recorded, though, so a correct hook-written score is
treated like any other legacy one; at worst it is measured again on the same pixels, which
changes nothing. Those scores are re-measured:

- Every score written now carries `photos.sharpness_basis = 1` (`SHARPNESS_BASIS`). A score
  with `NULL` there is **legacy**: written before the column existed, or by an older build.
  The column is added on open with no backfill, because which path wrote an existing score
  was never recorded.
- Whether a legacy score is stale depends on the size of the decode it came from, which the
  catalog does not hold — for a RAW it is the embedded preview's size, not the sensor's
  `width`/`height`, so a size rule over the catalog's dimensions would misjudge a RAW whose
  largest embedded preview is under 2048 px. So it is decided when that decode is in hand
  (`legacy_score_is_stale`): **under 2048 px on the long edge, the photo is scored again;
  at 2048 px or more, the score is kept and stamped**, since that preview was a plain
  downscale then as now. An unknown size decides nothing: a preview whose size cannot be
  read leaves the row as it is, to be tried again.
- Until then the legacy score stays where it is: the `soft` facet, the badge, the sort and
  burst analysis keep reading it. Clearing it to force a re-score would blank culling
  signals for photos that may never be viewed again.
- The hook and the backfill queue `sharpness IS NULL OR sharpness_basis IS NULL`, the legacy
  re-measure the legacy scores alone, and all three decide the same way: the hook from the
  decoded image, the other two from the new preview's header.

The decode hook settles a legacy score when a photo's preview is next generated, which the
#245 cache bump made the next time it is opened in the loupe (or the cache is built with
previews). That leaves out a photo whose new preview was generated before the stamp existed,
a photo never opened again, and a photo readable only from a copy outside the catalog root
(the hook maps a decoded file to its row by its path under the root). The **legacy
re-measure** job (#262) covers them: once a catalog is open, the GPUI app
(`storage::StorageState`) runs `app::sharpness::rescore_legacy_claimed` on a worker. It
queues `sharpness IS NOT NULL AND sharpness_basis IS NULL` only — unscored photos stay with the
hook — resolves each photo through the catalog's locations, makes (or reads the cached)
preview and settles it by the preview's size as above. A photo that is offline, or whose
preview fails, keeps its legacy score and is tried again on the next open; a catalog with
none left finishes at once. It is an owned job (`JobRegistry::sharpness`): a newer start or a
catalog switch trips it, its events carry its job id, it writes through a secondary connection
to the catalog it read, and its own result is the terminal signal the status line reports.

There is no `SCHEMA_VERSION` bump: an older build ignores the column and, by its own
`sharpness IS NULL` guards, only ever writes unscored rows. Such a write is legacy here and is
settled the same way, so an older build cannot leave a stale score marked current.

**Derived signals.** `photos.burst_flag` is not recomputed when a score changes; re-running
burst analysis is the explicit way to refresh it, as ever, and the inspector's Culling signals
section already marks a stored flag that a fresh verdict no longer agrees with. Auto-stack
proposals and their keeper are computed from the current scores each time they are asked
for, and accepted stacks are the user's decision, so neither stores anything to refresh.

## Storage and surfacing

- `photos.sharpness` (REAL), `photos.sharpness_method` (TEXT) and `photos.burst_flag`
  (TEXT) are core columns, not a plugin table. All are nullable — NULL means "not yet
  scored". Storing the method lets the UI qualify the badge and lets thresholds differ per
  method. `photos.sharpness_basis` (INTEGER) records what the score was measured on; `NULL`
  beside a score marks a legacy one (see "Scores measured on an enlarged preview").
- The `soft` facet appears once at least one photo has been scored; `soft-in-burst` and
  `sharpest-of-burst` appear once at least one burst has been flagged. All three compose
  with the rest of the filter bar.
- The grid shows a subtle tile badge, and the inspector's Culling signals section shows
  what the badge was derived from. Tile and loupe tooltips describe the comparison rather
  than quoting a threshold: the fraction is a setting, so a hardcoded "60%" in a tooltip
  is wrong the moment it is changed.
- Two sort orders are available: `sharpness_asc`, which puts the least sharp — and so most
  suspect — frames up front for culling, and `sharpness_desc`. Unscored photos sort after
  scored ones in both.

## Not included

- **No cloud path.** The computation takes milliseconds; uploading to outsource it would
  be absurd and would break "nothing ever leaves home" for zero benefit.
- **No auto-reject or auto-rating** from the score — facets and badges only.
- **No aesthetic scoring.** This measures focus, nothing else.
- **No blink or gaze verdict** in the signals panel. The face pipeline persists the
  5-point ArcFace template — one centre per eye — from which eye-openness cannot be
  derived at any confidence. That needs its own pinned model; until then an empty row
  promising it would be worse than its absence.
