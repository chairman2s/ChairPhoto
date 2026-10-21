# Piles: how to build it (implementation research)

**Status: research, not scheduled.** Claude for the owner, 2026-10-21. No code was changed.
The owner picked Concept B, **Piles**, from `docs/plans/tagging-concepts.md` § 4: "Open a shoot
and find it already sorted into visual piles; name a pile and every photo in it is tagged;
flick out the ones that don't belong; split a pile to name its parts." This note works out how
to build it in ChairPhoto as it is today.

**How to read the claims.**
- `file:line` points at this branch's tree (base `d37158aa`).
- **Measured** means a command was run for this note. The commands are in § 10.
- **Inference** marks reasoning that no run or source line confirms.
- The owner's catalog was only read: SQLite `mode=ro`, aggregates printed, nothing written.

## 0. Summary

- **Input.** Use the 512-d CLIP vectors that Smart Tagging already stores, through a new
  read-only accessor that Smart Tagging owns. Piles never runs its own SQL against
  `smarttags__*`. In the owner's catalog, 164,877 of 167,745 photos (98%) are already embedded.
  A fresh import has no vectors until the Smart Tagging index runs, because nothing starts it
  automatically.
- **Algorithm.** Agglomerative clustering with **average linkage on cosine distance**, plus a
  small capture-time term, cut by a slider.
  - The cuts are nested, so moving the slider only merges or splits piles and never reshuffles
    them.
  - Split is "descend the dendrogram", so it costs nothing extra.
  - Runtime, measured: 0.4 s at 5,000 photos, 1.8 s at 10,000.
  - Above about 8,000 photos, a k-means pre-pass to roughly 400 centroids takes over.
  - Hand-write it (about 300 lines) or use `kodama` 0.3.0 (MIT).
- **Quality probe on the owner's own tags (measured).** On random sets of photos carrying one
  content tag, piles at k = number of tags were 72–80% pure at 340–1,000 photos, against
  20–25% for random grouping.
  - The owner's existing tags are mostly Events, Places and People, which follow time rather
    than looks.
  - So Piles is for the *content* tags the catalog lacks, and time alone already groups
    events.
- **Writes.** Add one new core verb, `app::piles::name_pile`. It runs `create_tag` and
  `assign_tags` inside one transaction under `with_catalog_as`, and records exactly which
  `photo_tags` rows it added or pruned, so "Undo" can reverse precisely that.
  - No sidecar is touched. Keywords reach XMP only on export (`crates/core/src/export/mod.rs:319`
    is the only caller).
- **Plan.**
  1. An offline spike (contact sheets per pile from the real index, with no app code).
  2. A core clusterer and accessor.
  3. A read-only GPUI wall.
  4. Naming with undo.
  5. Exclusions and split.
  6. Resumable sessions and scopes.

## 1. Inputs

### 1.1 What Smart Tagging stores

| Fact | Value | Source |
|---|---|---|
| Table | `smarttags__embeddings(photo_id INTEGER PRIMARY KEY, vector BLOB NOT NULL, indexed_at INTEGER NOT NULL, FK photo_id → photos(id) ON DELETE CASCADE)` | `crates/core/src/plugins/smarttags/store.rs:38-43` |
| Key | local `photos.id`, not the UUID | same |
| Model | Xenova CLIP ViT-B/32 vision tower, `clip_vit_b32_vision.onnx`, sha256-pinned, 351,685,709 bytes | `plugins/smarttags/models.rs:33-40` |
| Dimension | 512 (`[1,512]` output); not enforced: whatever output 0 has is stored | `embed.rs:183-184`, `embed.rs:422-428`, `store.rs:25-26` |
| Encoding | raw f32 little-endian, no header; 2,048 bytes per photo (also measured in the owner's catalog) | `store.rs:90-112` |
| Normalisation | L2-normalised before storage, so cosine is a dot product | `embed.rs:197-201`, `embed.rs:225-232`, `suggest.rs:399-404` |
| Preprocessing | squash to 224×224 (Triangle filter, no centre crop), OpenAI CLIP mean/std, NCHW, batch 1 | `embed.rs:34-41`, `embed.rs:207-222`, `embed.rs:413` |
| Image source | the cached 2048 px preview (`thumbnails::preview_bytes`); a cache miss decodes the original and fills the cache | `crates/core/src/app/smarttags.rs:179`, `crates/core/src/thumbnails/mod.rs:539-541`, `:633-657` |
| Model column | **none**. No model id, version or dimension is stored per row; a model change needs `delete_index`, which drops all `smarttags__*` tables | `store.rs:12-13`, `store.rs:53-62`, `plugins/smarttags/mod.rs:48-58` |
| Execution | CPU, or CUDA in a `smarttags-cuda` build with CPU fallback; pool size from `indexing.speed` (background: 2 workers × 2 threads; full: 2 × cpus/2) | `embed.rs:377-401`, `plugins/indexing.rs:59-105` |

### 1.2 When embeddings exist

- **Only after the user presses Index in Smart Tagging.**
  - The button calls `core_st::start_index` (`crates/app/src/modules/smart_tagging/state.rs:449-468`,
    then `crates/core/src/app/smarttags.rs:88-102`).
  - Nothing calls it after an import (grep by the sub-agent, scope `crates/`).
  - If the model is not downloaded, it refuses with `MODEL_MISSING` (`app/smarttags.rs:94-96`).
- **The queue is implicit.** It is every photo with no row, by id (`store.rs:53-69`), so the
  job resumes on its own.
- **The job is a proper family.**
  - `JobRegistry.smarttags` (`crates/core/src/app/jobs.rs:510-512`).
  - `smarttags:progress {done,total,job}` events.
  - The slot is cleared before `smarttags:index_done` (`app/smarttags.rs:169-199`).
  - The abort is checked per chunk and before each write (`indexer.rs:115-119`, `:182-208`).
  - A new start or a catalog switch trips it (`app/smarttags.rs:83`).
- **So a shoot opened right after import has no vectors.** Piles must offer "Index these N
  photos first", and that index must go through Smart Tagging's job, not a copy of it.

### 1.3 How long embedding takes on this machine

The repo records no timing figures (sub-agent search of docs, comments and tests;
`docs/performance-harness.md` has no CLIP bench).

**From the owner's catalog (measured).** `indexed_at` has second resolution.
- The 7 busiest minutes stored 1,339–2,901 rows each, 2,552 on average, which is about
  **42 photos/s**.
- Across all minutes with any rows, the average is about 180/minute, over 912 distinct minutes
  between 2026-07-22 17:30 and 07-23 08:41.
- Inference: the fast minutes had previews already cached and the slow ones paid for preview
  generation. Whether CUDA was on is not recorded.

| Scope | Previews cached (≈42/s) | Cold (unmeasured) |
|---|---|---|
| 340 photos | ≈ 8 s | bound by preview generation from RAW: measure with `thumbnails::bench::cold_preview_stage_timings` (`docs/performance-harness.md` § Cold preview stages) |
| 5,000 photos | ≈ 2 min | same |

- The import dialog's "Cache previews on import" (`crates/core/src/app/cache.rs:6`) moves that
  cost to import time.
- Inference: chaining the Smart Tagging index after that warm-up would make piles ready when
  the shoot is first opened. This is open decision D3.

### 1.4 Fallback when `smarttags` is off or vectors are missing

| Signal | Coverage in the owner's catalog (measured) | Use |
|---|---|---|
| `photos.capture_time` (ISO text, indexed) | 164,666 / 167,745 (98%) | time-only piles: split at the k−1 largest gaps |
| `photos.phash`, a 64-bit dHash (`crates/core/src/phash.rs:26-70`) | **673 / 167,745 (0.4%)** | written only when a preview decode runs through the analyzer hook (`crates/core/src/app/boot.rs:142-185`); no caller of `phash_indexer::run_index` was found (sub-agent inference) |
| Burst tiers, `burst::group_into_clusters` (time gap 15 s, then Hamming 10) | as above | `crates/core/src/burst.rs:108-175`; groups bursts, which is too fine for piles |
| EXIF (camera, lens, focal length) | in `photos` | weak secondary hints only |

- Conclusion (inference): without CLIP, Piles degrades to **time piles**.
- The probe in § 2.6 shows that time piles already match how the owner tags *events*, so they
  are still useful.
- dHash is too sparse here to rely on until pHash backfill is wired in.

### 1.5 Crossing the plugin boundary

- No plugin reads another plugin's tables today.
  - `crates/core/src/plugins/mod.rs:1-25` only declares modules.
  - The one place core composes plugin state is tag merge (`crates/core/src/app/tags.rs:91-110`),
    which calls each plugin's own public function.
- `docs/plugin-system.md:131-136` says each plugin reaches its tables "through its own
  accessor".
- `docs/ai-tagging.md:206-207` calls the embedding index "reusable infrastructure".

**Proposed interface.** Smart Tagging owns it, Piles calls it, and Piles never touches the SQL.

```rust
// crates/core/src/plugins/smarttags/store.rs  (new, read-only)
pub struct EmbeddingSet {
    pub model: &'static str,   // "clip-vit-b32" or "custom" (no per-row model today)
    pub dim: usize,            // 512 for the default; every row checked against it
    pub ids: Vec<i64>,         // photo ids that HAVE a vector, in the order asked
    pub missing: Vec<i64>,     // asked-for ids with no row
    pub data: Vec<f32>,        // ids.len() * dim, row-major, unit length
}
pub fn load_embeddings(conn: &Connection, ids: &[i64]) -> Result<EmbeddingSet, String>;
```

- `load_embeddings` chunks the id list by 999 the way `culling::stack_candidates` does
  (`crates/core/src/culling.rs:238`).
- It refuses a set with mixed lengths. Today nothing detects mixed models (§ 8, risk R6).
- Core service: `crates/core/src/app/smarttags.rs` gains `embeddings_for(c: &Catalog, ids)`,
  which Piles calls under the catalog lock or on a secondary connection.
- Cargo: core `piles = ["smarttags"]` and app `piles = ["chairphoto-core/piles"]`.
  - A `cfg(not(feature = "smarttags"))` time-only path would need a `piles` feature that does not
    imply `smarttags`.
  - Recommended default: imply it, and keep the time-only path as the "no vectors yet" mode
    rather than a separate build (D1).

## 2. Clustering

### 2.1 What the job needs

- Hundreds to about 10k photos per scope, 512-d unit vectors.
- A "fewer ↔ more" slider that answers in under 100 ms and keeps piles stable as it moves.
- A Loose bucket.
- Split, a tightness dot, and "least alike" ordering.
- Deterministic output: the same scope and data give the same piles.

### 2.2 Candidates

| Method | Slider maps to | Stable as slider moves | Deterministic | Loose bucket | Cost at n | Fit |
|---|---|---|---|---|---|---|
| k-means / k-means++ | k | **No**: each k re-optimises, so piles reshuffle | only with a fixed seed | needs a distance cut | O(n·k·d·iters) | poor as the main method; good as a pre-pass |
| **Agglomerative, average linkage (UPGMA)** | number of piles or a height cut on one dendrogram | **Yes**: cuts are nested, so piles only merge or split | yes, for a fixed input order | small piles after the cut | O(n²) memory, about O(n²) time (Müllner) | **best** |
| Agglomerative, Ward | same | yes | yes | same | same | Ward assumes Euclidean variance; on unit vectors it works (‖a−b‖² = 2−2cos) but favours equal-size piles (inference) |
| HDBSCAN | `min_cluster_size` | partly (the condensed tree is stable; the selection jumps) | yes | **native** (noise = −1) | O(n log n)–O(n²) | Rust crate has no cosine metric (see 2.5); noise often 30–50% on CLIP vectors (inference, unmeasured) |
| Leader / threshold (as Faces does, `crates/core/src/plugins/faces/matcher.rs:666-746`) | threshold | no: order-dependent, a new threshold regroups | for a fixed order | sizes under a minimum | O(n·k·d) | fine for incremental faces, wrong for a slider |
| Spectral | k | no | eigensolver-dependent | no | O(n³) eigen, or Lanczos | too heavy, no gain shown |

**Recommendation: average linkage on cosine distance, with a time term, cut by the slider.**
- Average linkage is the textbook choice for cosine data.
- One dendrogram serves every slider position and every Split.
- It is deterministic, and the measured cost (§ 2.4) fits the 5k scope with headroom.

### 2.3 Time-aware distance

`d(i,j) = (1 − cos(v_i, v_j)) + w · min(1, |t_i − t_j| / T)`

The proposed defaults are `w = 0.15` and `T = 1 h`.

- **Why add it.** It keeps a scene together, and it is the signal that matches how the owner
  tags events (§ 2.6). It is still a metric-like dissimilarity, which is enough for UPGMA.
- **Measured effect** (probe 1, § 2.6): neutral to slightly positive. 2012-06-09: 0.76 → 0.83;
  2016-08-07: 0.20 → 0.30; elsewhere ±0.01.
- **Photos with no capture time** get a time term of 0, so the visual distance decides alone.
- The weight is a setting, `piles.time_weight`, and open decision D4.

### 2.4 Runtime and memory (measured, this machine, 24 threads)

- The benchmark is `pilebench` (§ 10): synthetic 512-d unit vectors, `kodama 0.3.0` average
  linkage, and a naive rayon distance matrix (scalar dot, no SIMD or GEMM).
- The machine was shared with other agents during the run.

| n | distance matrix (naive) | condensed f32 | average linkage | total |
|---|---|---|---|---|
| 340 | 1.6 ms | 0.2 MB | 0.4 ms | ≈ 2 ms |
| 1,000 | 11 ms | 2 MB | 3 ms | ≈ 14 ms |
| 5,000 | 239 ms | 49 MB | 141 ms | ≈ 0.4 s |
| 10,000 | 1.1 s | 199 MB | 659 ms | ≈ 1.8 s |
| 20,000 | 6.1 s | 799 MB | 3.0 s | ≈ 9 s, too much memory |
| 20,000 two-stage (k-means k=300, 20 iterations, then linkage over centroids) | — | — | 2.9 s + 0.3 ms | ≈ 3 s |
| 50,000 two-stage | — | — | 7.2 s + 0.3 ms | ≈ 7 s |

- scipy's `linkage(method="average")` on the owner's real vectors: 0.01 s at 1,000 and 0.12 s
  at 3,000 (probe 2).
- Inference: a blocked f32 GEMM (faer, or chunked `matrixmultiply`) would cut the matrix time
  several-fold. It is not needed below 10k.

**Proposed caps** (inference from the table):
- Direct linkage up to `n ≤ 8,000` (≈ 128 MB condensed, about 1 s).
- Above that, two-stage: k-means++ with a fixed seed to `min(n/20, 500)` centroids, then
  linkage over the centroids, with each photo inheriting its centroid's pile.
- Hard refusal above 50,000, with the hint "narrow the scope".

**Stability.**
- The same input in the same order gives the same dendrogram.
- Order inputs by `(capture_time, photos.uuid)`, which is stable across catalogs, not by
  `photos.id`.
- Adding photos changes the dendrogram, so pile identity across runs is handled by matching
  (§ 3.3), not by hoping clusters stay put.

### 2.5 Crates

The first column gives the latest version on crates.io, checked through the crates.io API on
2026-10-21.

| Crate | Latest, updated, licence | What it gives | Verdict |
|---|---|---|---|
| [`kodama`](https://docs.rs/kodama/0.3.0/kodama/) | 0.3.0, 2023-01-04, MIT | Müllner's fastcluster port: `linkage(&mut condensed, n, Method::Average)` → `Dendrogram` of `n−1` steps; single, average, median and others; no parallelism; no runtime deps | **Usable as is.** MIT is in `about.toml`. Unmaintained since 2023 but small and complete. Pull it in, or hand-write NN-chain average linkage (about 150 lines, testable against kodama in dev-deps) |
| [`linfa-clustering`](https://docs.rs/linfa-clustering/0.8.1/linfa_clustering/) | 0.8.1, 2025-12-23, MIT OR Apache-2.0 | KMeans (`KMeansInit::{Random, KMeansPlusPlus, KMeansPara, Precomputed}`), DBSCAN, GMM, OPTICS | Heavy: `ndarray ^0.16` (core gets 0.17.2 through `ort`, so two copies), `ndarray-rand`, `linfa-nn`, `space`. Not worth it for one k-means pre-pass |
| [`hdbscan`](https://docs.rs/hdbscan/0.12.0/hdbscan/) | 0.12.0, 2025-11-24, MIT OR Apache-2.0 | HDBSCAN; `DistanceMetric` = Chebyshev, Cylindrical, Euclidean, Haversine, Manhattan, Precalculated | No cosine. Euclidean on unit vectors is monotone in cosine, so it would work. Kept as the alternative if Loose quality disappoints |
| [`petal-clustering`](https://github.com/petabi/petal-clustering) | 0.14.0, 2026-09-29, Apache-2.0 | HDBSCAN, OPTICS, DBSCAN on ndarray 0.17 | Maintained, but the same reason applies |
| [`faer`](https://codeberg.org/sarah-quinones/faer) | 0.24.4, 2026-06-24, MIT | fast dense linear algebra and GEMM | only if the matrix step needs speed beyond 10k |
| [`rayon`](https://github.com/rayon-rs/rayon) | 1.12.0, MIT OR Apache-2.0 | data parallelism | already a core dependency (`crates/core/Cargo.toml:187`) |
| `ndarray` | 0.17.2 | arrays | only transitive today (through `ort`); not needed: a flat `Vec<f32>` is enough |

**Licences.** `about.toml` accepts MIT, Apache-2.0, BSD-2/3, ISC, Zlib, Unicode-3.0, MPL-2.0,
CC0, 0BSD, bzip2 and CDLA-Permissive-2.0, so every crate above passes. The repo has no
`deny.toml`.

**Recommendation.**
- Write the k-means++ pre-pass, the distance matrix (rayon) and the cut, tightness and medoid
  logic by hand.
- Either `kodama` for the linkage, or a hand-written NN-chain checked against
  kodama in tests.
- Faces set the precedent of hand-rolling (no clustering crate in the workspace; sub-agent grep).

### 2.6 Does it group the way the owner tags? (measured, owner's catalog, read-only)

**Probe 1: per shoot day.**
- Scope: 18 days of 250–3,000 photos that are at least 90% tagged.
- Average linkage, k = n/25 (the concept's 14 piles for 340).
- Metric: the share of photos whose pile, named by its best tag, would be right.
- Tags covering at least 90% of the day are excluded, since they are trivially right.

Results:
- Most days scored 0.00–0.10 for every method, because the day's tags are day-wide.
  - The owner's tag uses are Events 40,808, Places 20,751 and People 11,179, against
    Transportation 2,599 and Objects 1,968; 1.9 tags per tagged photo.
- Where discriminative tags exist, CLIP clearly beat random but did not beat time-only:
  - 2012-06-09: CLIP 0.76, CLIP plus time 0.83, time-only 0.93, random 0.54.
  - 2017-08-04: CLIP 0.29, CLIP plus time 0.33, time-only 0.35, random 0.16.
  - 2016-06-18: CLIP 0.24, CLIP plus time 0.23, time-only 0.20, random 0.09.

**Probe 2: content tags.**
- 10,817 embedded photos that carry exactly one tag outside Events, Places, People and the
  organisational roots, over 84 tags with at least 20 such photos.
- Random subsets, purity against that tag, 3 repetitions each.

| n | tags | random | k = tags/2 | k = tags | k = 2·tags |
|---|---|---|---|---|---|
| 340 | 62–65 | 0.24–0.26 | 0.57–0.66 | **0.73–0.80** | 0.86–0.89 |
| 1,000 | 81–83 | 0.18–0.20 | 0.56–0.58 | **0.71–0.73** | 0.79–0.81 |
| 3,000 | 84 | 0.13–0.14 | 0.48–0.49 | **0.62–0.63** | 0.73–0.75 |

- Only 31–56% of photos sat in piles of at least 5 that were at least 80% one tag.

**Reading.** These are inferences, and the samples are not real shoots.
- CLIP piles track the owner's *content* concepts about 3× better than chance.
- They do not track *events*; time does that.
- The 80% "name this sheet" bar from the concept note is met for some piles, not all. Exclusions
  and Split carry the rest.
- The phase-0 spike (§ 7) must judge real shoots by eye.

### 2.7 How the user-facing pieces map onto the dendrogram

All of these are pure functions over `(Dendrogram, vectors, times)` in `crates/model`.

- **Slider.**
  - Position p ∈ [0, 1] maps to the pile count `k = round(k_min · (k_max/k_min)^p)`, a log scale.
  - `k_min = max(3, n/100)` and `k_max = min(60, n/8)`.
  - The default is k = n/25, which gives the concept's 14 for 340 photos.
  - The cut takes the top `k−1` merges (`fcluster maxclust` equivalent).
  - Each slider step is O(n) over a precomputed sorted merge list, so it needs no re-clustering.
- **Loose.**
  - After the cut, piles smaller than `min_pile = max(3, ⌈n/200⌉)` go to Loose.
  - So does any photo whose distance to its pile's medoid is above the pile's Q3 + 1.5·IQR, the
    outlier fence.
  - Loose is a pseudo-pile you can name too, or split.
- **Pile identity across slider moves.** A pile's key is its dendrogram node, and its "anchor"
  is the medoid's UUID. Moving the slider merges or splits nodes, so a named pile stays where
  it is: named piles are frozen (§ 3.2).
- **Tightness.**
  - The mean cosine similarity of members to the pile centroid (the normalised mean vector).
  - Green ≥ 0.85, amber 0.75–0.85, red < 0.75.
  - These thresholds are placeholders, to be calibrated in the spike against probe-2 purity
    (inference: CLIP ViT-B/32 same-subject photos usually score 0.8–0.9).
  - The alternative, the node's merge height, is the same idea in the dendrogram's own units.
- **Fan and order.**
  - The fan shows the 4 members closest to the centroid.
  - The strip sorts by similarity to the centroid, descending.
  - "Least alike" is the bottom ⌈10%⌉, or everything below the pile's own outlier fence.
- **Split.**
  - Take the pile's subtree and cut it into `s` parts, using the subtree's top `s−1` merges.
  - Default `s = 3`, capped at the subtree's size.
  - Small parts go to the parent's Loose.
  - This is instant and nested: splitting again descends further, and "un-split" is the parent
    node.
- **Merge with…** is a user-made union.
  - It is stored as a merge record, because it may not exist in the tree.
  - It does not re-cluster.

## 3. Learning from the user

### 3.1 What the faces analogue does, and what to copy

- Faces rebuilds clusters from scratch on every run: `DELETE FROM faces__clusters`
  (`crates/core/src/plugins/faces/matcher.rs:681`). Cluster ids are never reused
  (`crates/app/src/modules/faces/people.rs:252-253`).
- **Naming is the only durable state.**
  - Merge means "name several clusters as one person".
  - Split means "name or ignore some faces".
  - Source: `docs/face-tagging.md` § Interface; `crates/core/src/app/faces/people.rs:225-263`.
- Every matcher write re-checks the face is still undecided, so user decisions win
  (`matcher.rs:767-810`).
- Faces has a face-to-person must-not-link (`faces__rejections`), but no face-to-face one
  (sub-agent inference from `matcher.rs`).

**Copy:** naming as the durable act, "rebuild, then apply decisions", and verbs bound to what
the user saw.

**Do better:** pile identity that survives a rerun, and exclusions that are remembered.

### 3.2 Proposed schema

These tables are created lazily by `plugins::piles::store::ensure_schema`. That follows
`docs/plugin-system.md:131-136`, and no core table is altered.

```sql
-- One working session over one scope. Resumable; deleting it forgets only Piles' own state.
CREATE TABLE IF NOT EXISTS piles__sessions (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_json   TEXT    NOT NULL,          -- {"kind":"batch","id":12} | album | smart_album | folder | dates | selection
    params_json  TEXT    NOT NULL,          -- slider k, time_weight, min_pile, model, dim
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
);

-- A pile the user acted on (named, split, merged, or had photos excluded from).
-- Untouched piles are NOT stored: they are recomputed from the vectors on open.
CREATE TABLE IF NOT EXISTS piles__piles (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id   INTEGER NOT NULL REFERENCES piles__sessions(id) ON DELETE CASCADE,
    parent_id    INTEGER REFERENCES piles__piles(id) ON DELETE CASCADE,  -- a Split's parent
    anchor_photo INTEGER REFERENCES photos(id) ON DELETE SET NULL,      -- the medoid when frozen
    tag_id       INTEGER REFERENCES tags(id) ON DELETE SET NULL,         -- set once named
    state        TEXT NOT NULL CHECK (state IN ('frozen','named','merged_into')),
    merged_into  INTEGER REFERENCES piles__piles(id) ON DELETE SET NULL,
    created_at   INTEGER NOT NULL
);

-- Membership of frozen/named piles only (the user's verdict, not the algorithm's guess).
CREATE TABLE IF NOT EXISTS piles__members (
    pile_id   INTEGER NOT NULL REFERENCES piles__piles(id) ON DELETE CASCADE,
    photo_id  INTEGER NOT NULL REFERENCES photos(id)       ON DELETE CASCADE,
    PRIMARY KEY (pile_id, photo_id)
);

-- "Not this pile": a must-not-link between a photo and a pile (and, once named, its tag).
CREATE TABLE IF NOT EXISTS piles__exclusions (
    pile_id    INTEGER NOT NULL REFERENCES piles__piles(id) ON DELETE CASCADE,
    photo_id   INTEGER NOT NULL REFERENCES photos(id)       ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (pile_id, photo_id)
);

-- Undo log: exactly the photo_tags rows one naming added or pruned.
CREATE TABLE IF NOT EXISTS piles__writes (
    action_id  INTEGER NOT NULL,             -- one per Name/Unname gesture
    pile_id    INTEGER REFERENCES piles__piles(id) ON DELETE SET NULL,
    photo_id   INTEGER NOT NULL REFERENCES photos(id) ON DELETE CASCADE,
    tag_id     INTEGER NOT NULL REFERENCES tags(id)   ON DELETE CASCADE,
    op         TEXT NOT NULL CHECK (op IN ('added','pruned')),
    created_at INTEGER NOT NULL,
    PRIMARY KEY (action_id, photo_id, tag_id)
);
CREATE INDEX IF NOT EXISTS piles__writes_pile ON piles__writes(pile_id);
```

**Why the keys are `photos.id` with cascade, and not the UUID.**
- It matches `smarttags__embeddings` and `faces__faces` (`store.rs:42`;
  `crates/core/src/plugins/faces/store.rs:117-130`).
- Deleting a photo cascades its Piles state away.
- Catalog merge does not carry any plugin table (`crates/core/src/catalog/merge.rs`, no
  reference to `faces__`, `smarttags__`, `ai__` or `map__`; bundle manifest
  `crates/core/src/bundle/mod.rs:72-90`).
- Piles sessions are local working state. What crosses catalogs is the **tag** on the photo,
  merged by photo UUID and tag UUID (`merge.rs:392-500`).
- So the AGENTS.md rule "merge matches photos by UUID" holds by construction.
- A re-import that mints a new `photos.id` loses only its exclusions. That is acceptable
  (inference), and recorded as D6.

### 3.3 How a rerun respects user decisions

The order runs on every open and every rerun:

1. **Load the scope and its vectors.**
2. **Remove** photos that already carry a frozen or named pile's tag, *or* are members of a
   frozen pile. Those piles are drawn from `piles__members`, not recomputed.
3. **Cluster the rest** (§ 2) and cut at the slider.
4. **Apply exclusions as must-not-link.**
   - An excluded photo that lands in the pile it was excluded from goes to the nearest other
     pile it is not excluded from, or to Loose.
   - For an unnamed frozen pile, the check is identity by anchor: the new pile whose members
     contain the anchor, or else whose centroid is nearest the frozen centroid with cosine
     ≥ 0.8.
   - Constrained linkage (inflating `d(i,j)` for excluded pairs) was rejected. An exclusion
     names a pile, not a photo pair, and inflating distances breaks the nested cuts the slider
     relies on (inference).
5. **Re-identify piles across runs** by greedy maximum overlap (Jaccard ≥ 0.5) between the new
   cut and the stored frozen piles. That gives a stable key for the UI and keeps names on the
   right cards.

New photos in the scope simply appear in unfrozen piles or in Loose. A named pile is shown with
a badge, "+6 new that look like this", computed as unfrozen photos whose nearest frozen centroid
is that pile above its tightness. Adding them takes one click and is never automatic.

### 3.4 Named piles and Smart Tagging's classifiers

- **Positives come free.** Classifier positives are every embedded photo carrying the tag in
  `photo_tags` (`crates/core/src/plugins/smarttags/classifier.rs:454-472`). Naming 37 gulls
  gives `Animals/Birds/Gull` 37 positives at the next training, above the minimum of 10
  (`classifier.rs:320-323`).
- **Gap 1: staleness ignores new tags.**
  - Training runs only on the user's "Train classifiers" (`app/smarttags.rs:304-366`).
  - A tag counts as stale only if it has no row, or if an accepted or rejected suggestion is
    newer than `trained_at` (`classifier.rs:403-427`).
  - So naming a pile for a tag that already has a classifier never makes it stale (sub-agent
    inference).
  - Proposed small Smart Tagging fix: also call it stale when the current positive count
    differs from `sample_count`.
- **Gap 2: exclusions are wasted as negatives.**
  - Negatives are "embedded photos without the tag", `LIMIT 3×positives` by id
    (`classifier.rs:483-511`).
  - An exclusion from a *named* pile is a hard negative: "this looked like a gull and is not".
  - Proposed Smart Tagging accessor: `record_rejection(conn, photo_id, path)`, writing a
    `rejected` row in `smarttags__suggestions`.
    - That stops Smart Tagging ever suggesting it (`suggest.rs`, rejected paths are skipped).
    - It also marks the classifier stale.
  - Having training use rejections as negatives is a further, optional Smart Tagging change.
  - Both are Smart Tagging changes behind its own API, not Piles writing its tables.

## 4. Writing tags

### 4.1 The current API (verified)

- `Catalog::assign_tags(&self, photo_ids: &[i64], tag_ids: &[i64]) -> Result<TagBatchOutcome>`
  is at `crates/core/src/catalog/autotags.rs:244`. Its body, `write_tags`, is at `:253-275`.
  - It deduplicates tags and skips auto-tags into `skipped`.
  - Then it calls `assign_tag` once per pair.
  - **No transaction of its own** (`:259-274`).
- `assign_tag` is at `crates/core/src/catalog/mod.rs:2345-2363`. It runs `refuse_auto_tag`,
  then `INSERT OR IGNORE INTO photo_tags`, then `UPDATE tags SET last_used_at`, then
  **`prune_redundant_tags(photo_id)`**. The prune deletes ancestors already implied by a
  descendant (`mod.rs:2369-2385`).
  - **It does not report whether a row was inserted.**
- `create_tag(&self, path)` is at `mod.rs:1881-1928`. It is idempotent, creates missing
  ancestors, and opens no transaction.
  - Path normalisation (`crates/core/src/catalog/tag_path.rs:41-60`) accepts `/` and `|`, trims
    and collapses whitespace, and refuses `.` and `..`.
  - Uniqueness ignores case and spacing.
  - Synonyms are not consulted (`mod.rs:1891-1897`).
- The Faces precedent is `app::faces::people::name_faces` (`crates/core/src/app/faces/people.rs:225-248`):
  1. `unchecked_transaction`
  2. `create_tag`
  3. its own updates
  4. `assign_tag` per photo
  5. commit.
  It is called under `with_catalog_as(app, from, …)` (`crates/app/src/modules/faces/people.rs:424-428`).
- The tags panel instead runs `create_tag` and `assign_tags` as two autocommit steps
  (`crates/app/src/tags/state.rs:272-291`).

### 4.2 Proposed verb

```rust
// crates/core/src/app/piles.rs
pub fn name_pile(c: &Catalog, req: &NameRequest) -> Result<NameOutcome, String>;
pub struct NameRequest { session: i64, pile: PileRef, path: String, photos: Vec<i64>, action_id: i64 }
pub struct NameOutcome { tag_id: i64, added: usize, already: usize, skipped_auto: Option<String>, action_id: i64 }
```

Inside one `unchecked_transaction`:

1. `create_tag(path)`.
2. Snapshot `photo_tags` for `photos` restricted to that tag's ancestor chain.
3. `assign_tags(photos, [tag])`.
4. Diff the snapshot to record `added` and `pruned` rows in `piles__writes`.
5. Upsert `piles__piles` (state `named`, `tag_id`) and `piles__members`.
6. Commit.

The UI calls it through `with_catalog_as(state, session.identity, …)`, with the identity the
Piles view captured when it read the scope (`crates/core/src/app/mod.rs:316-338`).

**Members, not the visible slice.** `photos` is the frozen pile's member list minus exclusions,
taken from what the view drew. It is never re-derived at click time (AGENTS.md § Catalog
identity).

**Transaction size.**
- 1,000 photos means about 4 statements each (insert, `last_used_at`, prune select and delete),
  so about 4,000 statements in one transaction.
- Inference: tens of milliseconds on NVMe with WAL. Autocommit would cost one WAL commit per
  statement, which is why the transaction matters.
- Do it on a background executor, as `TagsState::run_on` does (`crates/app/src/tags/state.rs:391-419`).
- No chunking is needed below the 50k scope cap.

### 4.3 Hierarchy from Split

**Example: "Transportation/Watercraft" on the parent, "Ferry" on a child.**
1. Name the parent: `create_tag("Transportation/Watercraft")`, assigned to every member of the
   parent pile.
2. Name the child under the parent: `create_tag("Transportation/Watercraft/Ferry")`, assigned to
   the child's members.
3. `prune_redundant_tags` then removes the now-implied `Watercraft` row from those photos.
   The undo log records that as `pruned`.
4. Export still emits the ancestors (`Catalog::export_labels_with_ancestors`; `docs/taxonomy.md`
   § Stable identity and export expansion).

**The is-a rule.** Nesting must be is-a (`docs/ai-tagging.md:101-106`).
- The Split panel's toggle "Name children under <parent>" defaults **on** only when the parent
  is named.
- The field shows the full resulting path before Enter.
- A child can always be given an unrelated path instead.

**Auto-tags.** `assign_tags` refuses them into `skipped` (`autotags.rs:259-274`), and the panel
says so, as `TagsState` does (`state.rs:337-355`).

### 4.4 Undo

ChairPhoto has no undo for tag writes. The only real history is Darkroom's version history
(`crates/core/src/catalog/edits.rs:216-338`) (sub-agent grep of `undo` across the three crates).

**Proposed: Piles-local undo**, `undo_naming(c, action_id)`. In one transaction:
1. Delete the `added` rows still present.
2. Re-insert the `pruned` rows still absent.
3. Clear the pile's `tag_id`.
4. Delete the action's log.

It never removes a tag the user added some other way, because it touches only rows this action
created. That is the "remove only where the span added them" rule from the concept note § 3.

UI: a toast, "Tagged 37 photos: Gull · Undo", plus "Unname" on a named pile's menu.

**A shared undo for all tag writes** (Slate and Tag Table need one) could later generalise
`piles__writes` into a core `tag_write_log`. That is a core-schema change and a separate
decision (D7). Piles should not block on it.

### 4.5 XMP keywords

- Verified: `xmp::write_keywords` has exactly one non-test caller, the export destination
  (`crates/core/src/export/mod.rs:319`).
- Its doc warns to add the foreign-backup logic back before any in-library use
  (`crates/core/src/xmp/keywords.rs:13-16`).
- `docs/taxonomy.md:72-73` says the same.
- **For Piles:**
  - Naming writes only `photo_tags` and touches no sidecar.
  - None of the XMP rules (write order, backup-before-first-write, owed fields) apply.
  - The tags reach XMP when the photos are exported, as any tag does.
  - Other apps reading the in-library sidecars will not see Piles' tags. Neither do they see
    any other ChairPhoto tag today.

## 5. Jobs and UI architecture

### 5.1 Core

| Piece | Where | Notes |
|---|---|---|
| Backend | `crates/core/src/plugins/piles/{mod.rs, store.rs, cluster.rs}` behind `piles` | `cluster.rs` is pure: vectors, times → `Dendrogram` plus medoids; no SQL |
| Service | `crates/core/src/app/piles.rs` | `start_run(state, expected: CatalogIdentity, scope, params) -> job id`, `name_pile`, `undo_naming`, `exclude`, `freeze`, `merge`, `open_session` |
| Job family | `JobRegistry.piles: JobFamily<PilesJobStatus>`, `#[cfg(feature = "piles")]` in `crates/core/src/app/jobs.rs` | declared in `JobRegistry` (`jobs.rs:490`: "never directly on `AppState`"), so it is part of `lock_for_detach`/`lock_for_publish`, whose exhaustive destructuring forces that (`jobs.rs:488-490`); add it to the documented order after Smart Tagging (`jobs.rs:29-35`) |
| Start | `JobFamily::begin_as(catalog, expected, …)` (`jobs.rs:412-437`) | catalog → piles abort → piles slot; trips the older run |
| Worker | `spawn_blocking`, its own secondary connection, as the Smart Tagging index does (`app/smarttags.rs:100,139`) | phases: load ids, load vectors, matrix (rayon), linkage, medoids, apply decisions; abort checked between phases and every matrix row block |
| Events | `piles:progress {job, phase, done, total}` (throttled), terminal `piles:done {job, ok, aborted, result?, error?}` | slot cleared before `piles:done`, only by the owning job (`JobSlot::clear`, `jobs.rs:306-317`) |
| Result | not over events: the run writes nothing; the view fetches `run_result(job)` held in the slot's sibling `Arc<Mutex<Option<PilesResult>>>` keyed by job id | the dendrogram is about 16·n bytes plus medoids; the slider then runs entirely in `crates/model` |
| Missing vectors | the run reports `missing: N` | the view offers "Index N photos" by calling Smart Tagging's `start_index` — not a Piles copy — so there is one owner of `smarttags__embeddings` writes |

**A slot or no slot?** Clustering 5k takes about 0.4 s, so a slot looks like overkill. But the
Piles view is a main view that can be left and re-entered mid-run, the same reason the identity
repair family has one: "the debt panel is a modal that remounts" (`jobs.rs`, doc of
`JobRegistry::identity`). Recommend the slot.

### 5.2 App module

- **`crates/app/src/modules/piles/`.**
  - `mod.rs`: `PilesModule`, `meta()` with `.backend_feature("piles")` and `.requires("smarttags")`.
    The registry enables Smart Tagging first (`docs/plugin-system.md` § Module dependencies).
  - `state.rs`: `PilesState`, which holds the session, the captured `CatalogIdentity`, the job
    id, and the `PilesModel` from `crates/model`.
  - `wall.rs`: the pile grid view.
  - `detail.rs`: the strip, naming field, Split and Merge.
- **Contributions.** One `MainView` on the icon rail ("Piles"), the same as People
  (`crates/app/src/modules/faces/mod.rs:79-103`). Add a settings panel for the time weight and
  defaults.
- **Registry.** Add `#[cfg(feature = "piles")] modules.push(Rc::new(piles::PilesModule));` in
  `bundled()` (`crates/app/src/modules/mod.rs:459-491`), after Smart Tagging.
- **Feature.** In `crates/app/Cargo.toml`, `piles = ["smarttags", "chairphoto-core/piles"]`.
  Not in default until phase 5 (D2).
- **Settings namespace.** `piles.*` through `ModuleSettings` (`docs/plugin-system.md:113-124`).
- **Catalog switch.**
  - Subscribe to `CoreEvent::CatalogSwitched`, as People does (`people.rs:136, 224-236`).
  - Bump a generation and drop the session, result, naming field and Split panel.
  - Late results are dropped by generation.
  - Every write uses `with_catalog_as(…, session.identity, …)`.

### 5.3 Model crate (pure, unit-tested)

`crates/model/src/piles/`:
- `cut.rs`: the sorted merge list, then `cut(k) -> Vec<PileId per photo>`, nested by
  construction.
- `slider.rs`: p ↔ k (log scale, `k_min`/`k_max`).
- `loose.rs`: the minimum pile size and the outlier fence.
- `tightness.rs`: the centroid, mean cosine, and the green/amber/red band.
- `order.rs`: the strip order, the "least alike" boundary, and the fan's 4.
- `split.rs`: a subtree cut into `s` parts.
- `identity.rs`: re-matching new piles to frozen ones (Jaccard plus anchor).
- `session.rs`: `PilesModel` (frozen, named and merged piles, exclusions, Loose) and the pure
  transitions `exclude`, `send_to`, `merge`, `freeze`, `name_applied`, `undone`.

The vectors needed for tightness and order are a flat `Vec<f32>` handed over from core once per
run. At 5k that is 10 MB.

### 5.4 Thumbnails

- Every image goes through `ImageStore` claims, never a decode on the UI thread (AGENTS.md
  § Performance).
- Mirror the People wall (`crates/app/src/modules/faces/people_view.rs:92-211`):
  - one `ClaimId` per view (`image_store.rs:771`, `new_claim`)
  - a virtualised `uniform_list` of pile rows
  - an `on_visible(range)` that claims `ImageKind::Thumb` for the visible cards' fan photos
    (4 each) plus overscan, then calls `request_batch` (`image_store.rs:684`)
  - `drop_claim` on release (`people_view.rs:127-131, 158-165`).
- The detail strip uses its own claim for the visible strip rows.
- Drag-out is a click target (✕) plus a "send to pile ▸" menu.
- Catalog-switch filtering uses `foreign(loaded, from)` (`image_store.rs:577`), as
  `avatar_source` does (`people_view.rs:221-234`).

### 5.5 Scopes

| Scope | Photo ids from | Source |
|---|---|---|
| Import batch | `PhotoQuery { batch_id }` → `p.import_batch_id = ?` | `crates/core/src/catalog/query.rs:36-61, 285-319` |
| Album | `PhotoQuery { album_id }` | same |
| Smart album | `PhotoQuery { smart_album_id }` → `smart_albums::rule_to_sql` | `crates/core/src/catalog/smart_albums.rs:174` |
| Date range | a smart-album `capture_time between` rule; `PhotoQuery` has no date field | `smart_albums.rs:344-369` |
| Folder | `Catalog::photo_ids_under(folder)` | `crates/core/src/catalog/locations.rs:301` |
| Selection / current Library scope | the shell's `LibraryScope::query()` | `crates/model/src/library/session.rs:90-112, 172` |
| "Untagged in scope" | a filter on any of the above: no non-auto `photo_tags` row | new, in `plugins::piles::store` |

- `build_query` always hides stack members (`p.stack_parent_id IS NULL`, `query.rs:278-405`), so
  Piles clusters stack tops.
- Whether naming also tags the hidden members of each stack is D5. The recommended default is
  yes, because a stack is one scene.
- There is no ids-only query today (sub-agent inference). Add `photo_ids(&PhotoQuery)` beside
  `list_photos` (`query.rs:200`), rather than mapping full `Photo` rows for 10k photos.

## 6. Testing plan

| Layer | Tests |
|---|---|
| **model** (`crates/model/src/piles/*`, unit) | the cut is nested for every k; the slider is monotone and hits `k_min`/`k_max`; Loose takes undersized piles and fence outliers; tightness bands at the edges; order is stable under ties (uuid tiebreak); split of a 3-node subtree; Jaccard re-identification keeps a frozen pile through added photos; exclude, send-to, merge and undo transitions |
| **core cluster** (`plugins/piles/cluster.rs`) | synthetic vectors with known clusters (the `pilebench` generator: k unit centres plus noise σ=0.035) recover ≥ 95% purity at the true k; deterministic: two runs give the same output; input-order independence when sorted by `(time, uuid)`; time term: two identical-looking sets an hour apart separate at w=0.15; hand-written linkage equals `kodama` (dev-dep) on 500 random points; the two-stage path engages above the cap |
| **core service** (`app/piles.rs`) | `name_pile` is one transaction (inject a failure after `create_tag` and check no tag and no rows remain); the undo log matches the `photo_tags` diff including `pruned`; `undo_naming` leaves user-added rows alone; auto-tag refused and reported; exclusions survive a rerun; a newer `start_run` trips the older one; a catalog switch trips the run and clears the slot before `piles:done` (pattern: `crates/core/src/app/faces.rs:186, 245, 316`); `with_catalog_as` refuses after a switch |
| **app headless** (`crates/app/src/piles_tests.rs`, TestAppContext) | open on a batch and see piles; slider changes the count without a job; name a pile and see tags in the catalog; Undo; ✕ moves a photo to "Not this"; Split shows sub-piles; **catalog swap with colliding ids** (`colliding_catalog`, `core_switch`, `deliver_switch` in `crates/app/src/tests.rs:141-160`), both with and without delivering `catalog:switched`: naming fails with `CATALOG_CHANGED`, nothing is written to the new catalog, the view drops its session (template: `naming_is_bound_to_the_catalog_it_was_opened_on`, `crates/app/src/faces_tests.rs:1685-1713`); a late `piles:done` from the old job is ignored |
| **quality** (ignored test or dev example over a copy of the real catalog) | probes 1–2 of § 2.6 as a repeatable report: purity against single-content-tag photos at k = tags/2, tags and 2·tags; per-shoot "nameable" share; CLIP versus CLIP plus time versus time-only; the owner's eyeball verdict per contact sheet (≥ 80% "I would name this sheet") |
| **performance** | a bench in `docs/performance-harness.md` style: run time at 340, 5k and 10k (target: ≤ 0.5 s at 5k, ≤ 2 s at 10k, measured above); slider step ≤ 16 ms at 10k in model; wall frame time with 60 cards (the grid frame bench pattern, `docs/performance-harness.md` § Grid frame bench); thumbnails meet the AGENTS.md targets (no UI-thread decode; < 500 ms cold) |

Skips follow AGENTS.md: a test needing the real catalog or the CLIP model prints
`SKIPPED: <name> — <why>`.

## 7. Phased plan

Each step merges on its own and keeps every feature combination building.

| # | Step | Proves | Size |
|---|---|---|---|
| 0 | **Offline spike**: a dev example (`crates/core/examples/piles_sheets.rs`, or the § 10 Python) that reads a scope's vectors from a *copy* of the catalog, clusters at 3 slider positions, and writes HTML contact sheets per pile using cached thumbnails | the owner judges real shoots (Bergen, a sports day, a family day): is "name this sheet" right ≥ 80% of the time, and what time weight feels right? Calibrates tightness thresholds | S |
| 1 | Smart Tagging read accessor `load_embeddings` / `embeddings_for` plus the staleness fix (§ 3.4); `photo_ids(&PhotoQuery)` | Piles can read vectors without touching `smarttags__*` SQL; classifiers retrain after bulk tagging | S |
| 2 | Core `plugins/piles/cluster.rs` (pure) plus model `piles::{cut, slider, loose, tightness, order, split}` with unit tests; `kodama` or hand-written linkage | the algorithm, determinism and speed in isolation | M |
| 3 | `piles` feature, job family, `start_run`, events, slot; a read-only GPUI main view: wall, slider, detail strip, thumbnails via claims; switch handling and colliding-id tests | the end-to-end loop with no writes; UI-thread safety | M |
| 4 | Naming: `name_pile` (one transaction), the `piles__writes` undo log, the Undo toast, Unname; tag-path field using `tag_tree::search` | the core value: name to tag N photos, safely reversible | M |
| 5 | Exclusions (✕, the "Not this" tray, send-to), Split (subtree cut) with the hierarchy toggle, Merge with…; `record_rejection` to Smart Tagging | correction gestures; hard negatives | M |
| 6 | Sessions: `piles__sessions`, `piles__piles`, `piles__members`, resume, re-identification across reruns, "+N new that look like this", scope picker (batch, album, smart album, folder, date range, untagged-only), two-stage path above 8k | archive use: big scopes, coming back tomorrow | M–L |
| 7 | Optional: "Index, then pile" chained after import's preview warm-up (D3); time-only mode without vectors | ready-on-open; graceful degrade | S–M |

**Headline:** spike (S), then read path (S), then algorithm (M), then a read-only wall (M), then
naming with undo (M). That is the usable minimum. Corrections (M) and sessions and scopes (M–L)
follow.

## 8. Risks

| # | Risk | Evidence | Mitigation |
|---|---|---|---|
| R1 | CLIP groups by look, not by the photographer's "scene" or event | probe 1: time-only beats CLIP on the owner's event and place tags; probe 2: CLIP 0.62–0.80 purity on content tags | the time term; Split and Merge; position Piles for *content* tags; the spike decides |
| R2 | No vectors on a fresh import | the index is user-triggered only (§ 1.2) | "Index N photos" in the view; D3 chaining; time-only mode |
| R3 | Very large scopes | 20k direct = 800 MB, 9 s (measured) | cap 8k direct, two-stage to 50k, refuse beyond |
| R4 | Unstable piles confuse users | k-means and leader methods reshuffle | nested dendrogram cuts; frozen piles; Jaccard re-identification; order by `(time, uuid)` |
| R5 | A wrong name tags many photos | no tag undo exists today | a transactional `name_pile` plus the exact undo log; the "least alike" strip is shown before Name |
| R6 | Mixed or changed CLIP model | no model column (`store.rs`); a custom model of another dimension is stored without a check (`embed.rs:422-428`) | `load_embeddings` refuses mixed lengths; propose a `smarttags__meta(model_sha256, dim)` row as part of step 1 |
| R7 | Hierarchy mis-nesting from Split | the is-a rule (`docs/ai-tagging.md:101-106`) | toggle default and full-path preview (§ 4.3) |
| R8 | Licences | all candidate crates MIT or Apache-2.0 (§ 2.5) | cargo-about run in step 2 |
| R9 | Smart Tagging rejections leak into Piles' behaviour | `record_rejection` writes Smart Tagging state | only through Smart Tagging's API; on only for named piles |
| R10 | Probe validity | the probes used single-content-tag samples and day-wide tags; not real shoots | step 0 on real, untagged shoots with the owner judging |

## 9. Open decisions (recommended default in bold)

| # | Decision | Default |
|---|---|---|
| D1 | Does the `piles` feature imply `smarttags`? | **Yes**; time-only is a runtime mode, not a build |
| D2 | Ship `piles` in the default feature set | **No until step 5**, then yes |
| D3 | Run the Smart Tagging index automatically after import (when the model is present) | **Offer it as a setting, off by default**; Piles shows "Index N photos" |
| D4 | Time weight `w` and horizon `T` | **w = 0.15, T = 1 h**, tuned in step 0 |
| D5 | Does naming tag hidden stack members? | **Yes** (a stack is one scene) |
| D6 | Key Piles state by `photos.id` (cascade) or by UUID | **`photos.id`**; sessions are local working state |
| D7 | Piles-local undo or a shared core tag-write log | **Piles-local now**; generalise when Slate or Tag Table needs it |
| D8 | `kodama` dependency or hand-written linkage | **Hand-written NN-chain, tested against `kodama` as a dev-dep** (no new runtime dependency, kodama unmaintained since 2023) |
| D9 | Should exclusions from named piles feed Smart Tagging as rejections? | **Yes**, through a Smart Tagging accessor |
| D10 | Default pile count | **n/25** (14 at 340), slider on a log scale |

## 10. How the measurements were made

- **Benchmark.** A throwaway crate outside the repo (`pilebench`, in the session scratchpad):
  - synthetic 512-d unit vectors, `kodama = "0.3.0"`, `rayon`
  - a naive parallel condensed cosine matrix, `kodama::linkage(.., Method::Average)`
  - a seeded k-means++ with 20 Lloyd iterations
  - built with `cargo build --release` and run once. The output is in § 2.4.
- **Coverage and throughput.** `sqlite3 "file:…/default.chairphoto?mode=ro"`:
  - counts of `photos`, `smarttags__embeddings`, `photo_tags`, `phash IS NOT NULL` and
    `capture_time IS NOT NULL`
  - rows per minute of `indexed_at`.
- **Probes 1 and 2.** Python with numpy 2.5.4 and scipy 1.18.1, `-I`, over the same read-only
  connection.
  - `scipy.cluster.hierarchy.linkage(method="average")` on `1 − X·Xᵀ`, then `fcluster(maxclust)`.
  - Only aggregates were printed. No photo, path or tag name left the machine.
