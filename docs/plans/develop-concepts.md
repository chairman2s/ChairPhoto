# Develop: three new concepts (research)

**Status: research, not scheduled.** Claude for the owner, 2026-10-21. Nothing here is built.
The owner asked for "3 totally new concepts for develop mode … some innovation on how to
develop a photo". This note proposes three interaction models, checks each against what
ChairPhoto already has and against prior art, and recommends one to prototype first.

Claims about other products and papers are cited. Where a source was only a search summary or
a vendor's own marketing, it says so. Statements about how a concept would perform or feel are
inference until a prototype measures them.

## 1. What Develop already is

Read before inventing, so the concepts are new to ChairPhoto and not a re-description of it.
Sources: `docs/editing.md`, `docs/plans/darkroom/01-product.md` and `00-status.md`,
`crates/model/src/darkroom/`, `crates/app/src/darkroom/`, `crates/core/src/plugins/edit/`.

| Already there | Where |
|---|---|
| Tone sliders: EV, contrast, highlights, shadows, whites, blacks, vibrance, saturation, WB (Kelvin or relative) | `crates/model/src/editing.rs` (`Tone`), `crates/model/src/darkroom/kelvin.rs` |
| **Tone strip**: the histogram as a control, 8 gamma-luma zones, drag a zone ±2 EV | `crates/model/src/darkroom/tone_strip.rs`, engine `crates/core/src/plugins/edit/zones.rs` (cosine-feathered per-luma gain LUT) |
| **Proof sheet**: 12 real renders (as shot, auto-tone, films, B&W, looks), click to adopt | `crates/model/src/darkroom/spreads.rs` (`ProofCandidate`, `PROOF_CELLS`) |
| **Duels**: pairwise A/B rounds over four numeric dims (EV → warmth → contrast → shadows), step halves per revisit; "What-if" forks a side version | `spreads.rs` (`DuelDim`, `DUEL_DIMS`), `crates/core/src/catalog/edits.rs` (set-aside versions) |
| Film looks: B&W mixer, split toning, grain, fade, vignette, `.cube` LUTs; presets | `docs/editing.md` § Film looks, `crates/model/src/presets.rs` |
| Geometry: perspective → straighten → crop, social aspects, lens corrections | `crates/model/src/darkroom/geometry.rs`, `lens_rail.rs` |
| Versions, per-version history with undo, autosave, cover/face | `crates/model/src/darkroom/history.rs`, `docs/editing.md` § History and autosave |
| Engine 2: scene-linear on the LibRaw working image, camera-matched display transform, sensor-clipping overlay | `crates/core/src/plugins/edit/linear.rs`, `crates/core/src/develop/` |
| Classical auto-tone (percentile heuristics) for the proof sheet's Auto cells | `crates/core/src/plugins/edit/auto.rs` |
| Filmstrip with preloaded neighbours; pop-out loupe as "the print" | `crates/model/src/darkroom/filmstrip.rs`, `docs/editing.md` |
| External editors (darktable, RawTherapee, ART, RapidRAW) | `crates/core/src/external_edit.rs`, `rapidraw.rs` |

What it does **not** have (checked in the files above; `00-status.md` lists the first two as
deferred v2 pillars): local adjustments or masks of any kind, a tone curve or HSL mixer, any
way to carry or reconcile a develop across many photos (a search of `crates/app/src` for
copy/paste/sync of edits found only tag copy/paste), and any memory of the user's preferences
beyond presets. The duel's losing options are not stored as preference data: the catalog only
keeps the adopted record and the What-if versions (`catalog/edits.rs`).

Local ingredients the concepts can reuse: an ONNX runtime with CUDA fallback
(`crates/core/src/plugins/onnx.rs`; CUDA gated by `faces-cuda` / `smarttags-cuda`), per-photo CLIP embeddings
(`smarttags__embeddings`, `crates/core/src/plugins/smarttags/store.rs`), burst clustering by
capture time and pHash (`crates/core/src/burst.rs`), capture time on every photo
(`photos.capture_time`, `catalog/schema.rs`), the rendered stage frame and its zone masses
(`crates/app/src/darkroom/stage.rs`, `frame_masses`), and the record's `extra` map, which keeps
unknown top-level keys verbatim through every edit (`crates/model/src/editing.rs`,
`VersionEdit::extra`), so a new field survives an older build.

The proof sheet and duels already cover "choose, don't type numbers" for one photo. So a
fourth gallery-style chooser would not be new here. The three concepts below go in other
directions: **on the image**, **across a shoot in time**, and **across your history**.

## 2. Prior art in brief

| Product / work | Interaction idea | Source |
|---|---|---|
| Lightroom Targeted Adjustment Tool | Drag up/down on the image to move the tone curve (or HSL) at the tone under the cursor. Relative nudge, global effect. | [Lightroom Queen](https://www.lightroomqueen.com/use-the-tat-tool/), [Julieanne Kost](https://jkost.com/blog/2024/08/the-tone-curve-panel-in-lightroom-classic-2.html) |
| darktable tone equalizer | Hover the image: a cursor shows the guided mask's EV at that pixel; the mouse wheel brightens/darkens "the areas of your image that match the mask intensity level at that point". | [darktable manual](https://docs.darktable.org/usermanual/development/en/module-reference/processing-modules/tone-equalizer/) |
| darktable zone system (deprecated since 3.4) | Ansel Adams zones on a bar; drag zone boundaries; preview shows which areas fall in a zone. Replaced by the tone equalizer. | [darktable manual](https://docs.darktable.org/usermanual/development/en/module-reference/processing-modules/zone-system/) |
| Nik Viveza U Point | Drop a control point on an object; edits affect "areas with similar pixel information" within a radius. Similarity math not published. | [Shutterbug review](https://www.shutterbug.com/node/376006), [Photography Blog](https://www.photographyblog.com/reviews_nik_viveza.php) |
| Lischinski et al., SIGGRAPH 2006 | A few strokes + sliders; edge-aware optimisation propagates tonal adjustments as constraints. | [project page](https://www.cs.huji.ac.il/~danix/itm/), [paper](https://pages.cs.huji.ac.il/danix/itm/itm.pdf) |
| Zone System (Adams/Archer) | Spot-meter a surface, *place* it on a zone, see where the rest *falls*; development moves the fall. | [Wikipedia](https://en.wikipedia.org/wiki/Zone_System); practice summary from [Photrio forum](https://www.photrio.com/forum/threads/the-zone-system.56481/) (forum, not authoritative) |
| Lightroom Classic masking | Automatic Subject / Sky / Background / People / Landscape / Objects masks, plus brush, gradient, range. | [Adobe help](https://helpx.adobe.com/lightroom-classic/desktop/process-and-develop-photos/masking.html) |
| LRTimelapse | Edit a few keyframes of a sequence; settings for the rest are interpolated; "visual deflicker" pulls a measured luminance curve toward a smoothed target. | [LRTimelapse](https://lrtimelapse.com/?p=23611), [forum](https://forum.lrtimelapse.com/Thread-visual-deflicker-has-no-effect) (no official algorithm description found) |
| Lightroom Classic Match Total Exposures / Auto Sync | Match: adjust Exposure so slider + camera exposure is equal to the first-selected photo (pixel analysis unclear). Sync: copy identical settings. | [Julieanne Kost](https://jkost.com/blog/2024/09/quickly-applying-settings-to-multiple-images-in-lightroom-classic.html), [Lightroom Killer Tips](https://lightroomkillertips.com/automatically-matching-exposure-across-multiple-images/) |
| Capture One Match Look (16.5) | One or more reference images; per target, a weighted blend by similarity to each reference, written as ordinary Capture One adjustments (normalize, light & contrast, colour). | [Capture One support](https://support.captureone.com/hc/en-us/articles/22188770298269-Match-Look-Tool) |
| Koyama et al., Sequential Line Search (SIGGRAPH 2017) / Sequential Gallery (SIGGRAPH 2020) | Bayesian optimisation over many parameters driven by a slider or a 2D grid choice per round. Closest academic relative of ChairPhoto's duels. | [Sequential Gallery](https://koyama.xyz/project/sequential_gallery), [SLS](https://koyama.xyz/project/sequential_line_search/) |
| Kang, Kapoor, Lischinski, CVPR 2010 | Learn a user's enhancement preferences from a small training set; users differ in what they call good. | [MSR page / PDF](https://www.microsoft.com/en-us/research/wp-content/uploads/2016/12/PersonalizedEnhancement-CVPR2010.pdf) |
| Bychkovsky et al., CVPR 2011 (MIT-Adobe FiveK) | 5,000 RAWs × 5 retouchers; learn global tonal adjustment; "difference learning" for personalisation. | [project](https://people.csail.mit.edu/vladb/photoadjust), [dataset](https://data.csail.mit.edu/graphics/fivek) |
| Imagen AI / Aftershoot | A personal profile learned from thousands of your past Lightroom edits, applied to new galleries. Imagen processes in the cloud; Aftershoot is said to run locally (stated by Imagen's comparison, **not verified** against Aftershoot). | [Imagen's comparison](https://imagen-ai.com/post/aftershoot-vs-imagen/) (vendor marketing) |
| MobileSAM | Light Segment Anything: ~8 ms encoder + ~4 ms decoder per image on a GPU (paper); README reports ~3 s on a Mac i5 CPU (unclear whether encoder only). ONNX export supported. | [arXiv 2306.14289](https://arxiv.org/abs/2306.14289v2), [Ultralytics docs](https://docs.ultralytics.com/de/models/mobile-sam) |

## 3. Concept A — Spot Meter: place and hold on the print

**Pitch.** Develop the way a zone-system photographer meters a scene: click a spot on the
photo, say what zone it should print at, pin it, and let the tone curve solve itself around
your pins.

**Scenario.** A backlit portrait RAW from a hike. You press **M** (meter) and hover: a loupe
reads "face: Zone IV, 0.3 EV below mid-grey". You click the cheek and choose **VI** (Caucasian
skin by the classic rule; any zone is allowed). The print brightens and the strip shows the
sky now *falls* at Zone X: the meter ring on the sky turns magenta. You click the sky and
choose **Hold VIII**. The solver now has two constraints; it lifts the mids and rolls the
highlights so both are true, and tells you "both pins met". You add a third pin on the dark
jacket at III; the solver says it can only reach III½ without crossing the face pin (the curve
must stay monotone) and shows the pin as half-met. You drag that pin's target down a notch and
accept. Every pin is a point on the photo with a target, saved in the version.

**What is new, and what is borrowed.**
- Borrowed: the zone vocabulary and "place / fall" from the Zone System; on-image metering and
  hover readout from darktable's tone equalizer cursor; on-image tone dragging from Lightroom's
  TAT; constraint-based tonal editing from Lischinski et al. 2006.
- New (as far as the sources above show): those tools are *relative nudges* — each drag or
  scroll changes the tone under the cursor by some amount, and a later nudge elsewhere can
  silently undo it. Here each pin is an **absolute, persistent constraint** ("this spot prints
  at Zone VI") and all pins are solved together, so adding a pin never moves an earlier one,
  and an impossible set is reported, not half-applied. The darktable zone system showed where
  areas fall but you dragged zone boundaries on a bar, not targets on the picture. I found no
  product that stores tonal pins as image-anchored targets and re-solves the curve from them;
  that negative is scoped to the products and searches in § 2.

**How it fits ChairPhoto.**
- *Builds on the tone strip.* The first version needs no new engine stage: solve the existing
  8 `zones` offsets plus `tone.ev` so each pin's luma maps to its target, with a smoothness
  penalty between neighbouring zones and a monotonicity constraint. The engine already turns
  `zones` into a cosine-feathered gain LUT (`crates/core/src/plugins/edit/zones.rs`,
  `zone_gain_lut`) and clamps them to ±2 EV (`tone_strip.rs`, `MAX_ZONE_EV`). The solver is pure
  maths and belongs in `crates/model/src/darkroom/` next to `tone_strip.rs`, unit-tested.
- *Metering reads the current frame.* The stage already holds the rendered BGRA frame and
  computes masses from it (`crates/app/src/darkroom/stage.rs`, `frame_masses`). A pin's reading
  is that frame's luma averaged over a small disc around the pin, mapped back to the zone
  axis. On engine 2 a more faithful reading is scene-linear EV from the working image
  (`crates/core/src/develop/`), which would let the meter talk in real stops like a spot meter;
  that needs a small core call on the resident image, off the UI thread.
- *Record and non-destruction.* Pins are parameters: `"meter": [{ "x": 0.41, "y": 0.33,
  "r": 0.01, "target": 6, "hold": true }]` in fractions of the source frame, like `crop`. The
  solved `zones`/`ev` are written alongside, so a build that does not know `meter` still renders
  the same picture and keeps the pins verbatim through `VersionEdit::extra`. A geometry change
  (crop, perspective) maps pins with the same transform the crop handles use
  (`crates/model/src/darkroom/geometry.rs`). Each pin add/move is one history step
  ("Pin face → VI").
- *Local, CPU.* A least-squares solve over ~9 unknowns per mouse move is microseconds;
  rendering is the existing look path (~3 ms look at 720 px release, `00-status.md`). No model,
  no network.
- *Culling fit.* Pins are image-anchored, so they do not transfer to another frame as-is. Two
  useful bridges: within a burst (`crates/core/src/burst.rs`) frames are near-identical and a
  pin's position can be reused; and Concept B can carry pins' *targets* (not positions) across
  a shoot. Otherwise this is a single-photo tool for keepers.
- *Phase 2 (local pins).* A pin with a radius becomes a **local** constraint — dodge/burn by
  target rather than by brushing — propagated edge-aware (guided filter or the Lischinski
  formulation) on the CPU. That is the deferred "local adjustments" pillar (`00-status.md`)
  reached through metering instead of masks. Optional semantic snapping (click the sky, the
  pin covers the sky) could use a local segmentation model such as MobileSAM through the
  existing ONNX runtime; its CPU cost here is unmeasured (§ 2 gives only a GPU figure and a
  rough Mac i5 report), so it must be optional and cached per photo.

**Risks and open questions.**
- 8 zones are coarse: two pins in the same zone with different targets cannot both be met by
  the strip. Either report it honestly (half-met) or grow a finer curve (a real tone curve,
  also a deferred pillar). The prototype should find out how often it bites.
- Global pins on a backlit scene will often conflict; whether "half-met, here's why" feels
  helpful or frustrating is the main UX question, and only a prototype answers it.
- The zone numbering (0–X, V = mid-grey) is display-referred in the first version, not
  scene-referred stops; photographers who know the system may expect one stop per zone.
  Engine 2's linear image allows the real thing; engine 1 does not.
- Interaction with the existing tone-strip drag: pins own the zones while any exist; a manual
  strip drag either clears pins or becomes an extra soft constraint. Needs a decision.

**Size: S** for global pins on the zone strip; **M** for scene-referred metering on engine 2;
**L** for local pins with edge-aware propagation.

**Smallest prototype.** A pure `solve_zones(pins, masses) -> (zones, ev, met)` in
`crates/model` with tests, and a Darkroom key that turns clicks on the stage into pins with a
popup zone picker (0–X). No new engine code, no schema change (pins in `extra`). Try it on ten
backlit and ten flat RAWs and time how long a finished look takes compared with the sliders.

```
 ┌──────────────────────────── print ─────────────────────────────┐
 │                         ◎ VIII hold   (sky)                    │
 │                                                                 │
 │            ◎ VI  ✓  (face)                                      │
 │                                  ◎ III  ½  (jacket: reaches III½)│
 └─────────────────────────────────────────────────────────────────┘
  zones  0  I  II  III  IV  V  VI  VII  VIII  IX  X
  pins            ▲              ▲          ▲
  strip ▁▂▃▅▆▇▆▅▃▂▁▁    [M] meter   [H] hold   Esc done   "2 of 3 met"
```

## 4. Concept B — The Light Ribbon: develop the shoot as a timeline

**Pitch.** Stop developing photos one by one: develop a *shoot* as a ribbon over capture time,
with a few keyframe photos you finish by hand and everything between them following the light.

**Scenario.** A wedding afternoon, 640 keepers from 15:00 to 21:30, sun going down. You open
the Ribbon: the shoot's photos in capture order along a strip, and above them a measured
curve of each photo's brightness and colour temperature as shot (pink), plus the ribbon's
target (green). You finish three photos the normal way in the Darkroom — one at the ceremony,
one in golden hour, one under tungsten at the dinner — and pin each as a keyframe. Every photo
between them gets a develop interpolated from its neighbours in time, then *normalised*: a
frame shot 1 EV under its neighbours is lifted to match them. Scrolling the strip shows the
day changing smoothly instead of jumping. Two flash shots stand out as outliers on the curve;
you mark them "exception" and they leave the ribbon. Later you change the golden-hour keyframe
warmer and the 120 photos around it follow.

**What is new, and what is borrowed.**
- Borrowed: keyframes, interpolation and "visual deflicker" toward a smoothed target from
  LRTimelapse; Match Total Exposures and Auto Sync from Lightroom; reference-weighted blending
  from Capture One Match Look.
- New (inference from those sources): LRTimelapse applies this to timelapse sequences, where
  every frame is the same composition. Lightroom's Sync copies identical numbers, and Match
  Total Exposures and Capture One's Match Look match *to a reference*, with no notion of time.
  The Ribbon treats an ordinary stills shoot — different subjects and framings — as a
  continuous function of capture time with keyframes, and keeps the link live: changing a
  keyframe re-derives its neighbours, and the outlier view says which frames disagree with the
  light around them. I found no stills DAM that does keyframed develop over capture time; the
  negative is scoped to § 2.

**How it fits ChairPhoto.**
- *Data it already has.* `photos.capture_time` with an index and an mtime fallback
  (`catalog/schema.rs`); burst clusters (`crates/core/src/burst.rs`) as natural segments;
  the Library's current order and filter feeding the filmstrip
  (`crates/model/src/darkroom/filmstrip.rs`); zone masses per render and auto-tone's
  percentile analysis (`crates/core/src/plugins/edit/auto.rs`) for the measured curve; and
  on engine 2 the as-shot white balance in Kelvin (`kelvin.rs`, `linear.rs`) and the
  per-photo `cameraEv` camera match.
- *What it needs.* (1) A measuring pass: one cheap luminance + as-shot-Kelvin reading per
  photo, run as a background job with progress and a terminal result (AGENTS.md background
  work), cached in a plugin table (for example `ribbon__measures`). The 512 px cover/thumbnail
  is enough for luminance; Kelvin comes from metadata where the camera records it. (2) A
  ribbon record — keyframes (photo UUID + version id), interpolation mode, exceptions — in a
  prefixed plugin table (`ribbon__ribbons`), never in core tables. (3) A pure interpolator in
  `crates/model`: for each photo, blend the two nearest keyframes' tone/WB/look by time, then
  add the normalising EV/Kelvin offset that pulls its measured value onto the smoothed target.
- *Non-destructive.* Each ribbon member gets an ordinary version, "Ribbon", whose `edit_json`
  is the derived record, plus a `"ribbon": { "id": …, "derived": true }` key kept by `extra`.
  Editing that version by hand turns it into an exception (its link says `derived: false`),
  never silently overwritten later. The original and the hand-made versions are untouched;
  deleting the ribbon deletes only its derived versions. Geometry (crop, straighten,
  perspective) is never interpolated — framing is per photo, as in `spreads.rs`
  (`geometry_of`).
- *Engine rules.* A version means one thing forever (`docs/editing.md` § Two engines): the
  ribbon must refuse to blend an engine-1 keyframe into an engine-2 photo or vice versa, or
  fork as "Develop with the new engine" does. White balance blends in mireds, as the proof and
  duel warmth steps already do (`kelvin.rs`, `PROOF_WARMTH_MIREDS`).
- *Performance.* Deriving 640 records is arithmetic. Rendering their covers is the existing
  512 px cover job per photo on the image pool (`plugins/edit/cover.rs`), which on engine 2
  needs a RAW decode per photo (`.rawf` cache, `develop::offline`). A first ribbon over a cold
  shoot is therefore a long background job; it must show progress and be cancellable, and a
  newer ribbon edit supersedes older cover work. CPU-only is fine; no model.
- *Culling fit.* This is the concept built for culling: it acts on exactly the keepers the
  Library filter shows, and it turns "finish 640 photos" into "finish 3 and fix the outliers".

**Risks and open questions.**
- Luminance normalisation can fight intent: a silhouette or a deliberately dark frame is an
  outlier by measurement. The outlier list and per-photo exceptions are the escape hatch;
  whether the default should normalise at all, or only interpolate, is open. LRTimelapse users
  ask for the same exclusion (the forum thread in § 2 about light pulsing).
- Mixed light within one minute (flash vs ambient) breaks time continuity. Segmenting by burst
  cluster or by flash-fired EXIF may be needed.
- How a Ribbon version relates to the cover rules (`docs/editing.md` § Cover): a derived
  version is a settings write and would move every member's face. Probably right, but it is
  640 face changes and 640 cover renders; needs the owner's call.
- Catalog switch and job ownership: the ribbon job must capture `CatalogIdentity` and abort
  on switch like other jobs (AGENTS.md § Catalog identity).

**Size: M** for keyframes + interpolation + normalise on tone and WB; **L** with the outlier
view, exceptions and live re-derivation.

**Smallest prototype.** No UI ribbon yet: a pure interpolator in `crates/model` with tests,
plus a command "Interpolate selection between its first and last edited photos" in the
Library that writes "Ribbon" versions for the photos between them. Run it on one real
sunset shoot and flip through the result in the filmstrip. If it looks continuous, build the
strip UI.

```
 Ribbon · Wedding 2026-09-12 · 640 photos                       [Normalise ✓]
 EV   ─╮        ╭──────╮                         ╭────────
 (as shot ┄┄) ┄┄╰┄┄┄┄┄┄╯┄┄┄┄┄┄┄╲┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄╯┄┄┄┄┄┄┄┄
 K    5600 ───────────────────╲____________ 3400 ──────────
 time 15:00      16:00      17:30 golden   19:00      21:30 dinner
 ▣▣▣◆▣▣▣▣▣▣▣▣▣▣▣▣▣▣▣▣▣▣◆▣▣▣▣▣▣✕▣▣▣▣▣▣▣▣▣▣▣▣▣▣▣▣▣▣▣◆▣▣▣▣▣
    ◆ keyframe (finished by hand)   ✕ exception (flash)   ▣ derived
```

## 5. Concept C — Second Eye: your own develop, learned locally, corrected not built

**Pitch.** Every keeper opens already developed the way *you* would probably develop it,
predicted from your own past edits and duel choices, with the reason shown; you correct
instead of starting from flat.

**Scenario.** You import a beach set. Before you open Develop, each keeper's thumbnail can
show a "Second Eye" ghost version. Open one: the print shows the predicted develop, and a
small card says "like these 4 of yours" with the four past photos it leaned on (same light,
similar scene) and what it took from them (+0.4 EV, 6100 K, your Portra preset at 60 %). You
nudge warmth down; that correction is remembered as a lesson. A duel you run on the next
photo is also a lesson: each pick says "this over that". After a month the predictions need
fewer corrections, and the card shows how many recent predictions you accepted unchanged.

**What is new, and what is borrowed.**
- Borrowed: personal enhancement learning (Kang et al. 2010; Bychkovsky et al. 2011's
  difference learning); commercial personal profiles (Imagen, Aftershoot); preference-driven
  optimisation (Koyama's sequential line search / gallery, which ChairPhoto's duels already
  resemble); Capture One's similarity-weighted reference blend.
- New, specific to ChairPhoto: (1) **Preference pairs as training data.** Commercial profiles
  are described as learning from finished catalogs (thousands of edits, per Imagen's own
  posts); ChairPhoto's duels produce explicit "A over B" judgements per round that no other
  tool in § 2 collects, so it can learn from tens of photos, not thousands (inference — the
  amount needed is unmeasured). (2) **Explained by example.** The prediction is a
  nearest-neighbour blend over your own photos and shows them, so you can see *why* and remove
  a bad example; the commercial tools are described as black-box profiles (from their
  marketing; not verified in the products). (3) **Fully local and small**: it predicts
  parameters of the existing record, never pixels, so there is no generative model and nothing
  leaves the machine. Imagen is cloud-processed by its own description.

**How it fits ChairPhoto.**
- *Features it already has.* A CLIP embedding per photo (`smarttags__embeddings`) for scene
  similarity; capture EXIF (ISO, aperture, shutter, focal length) on `photos`
  (`catalog/schema.rs`; other tags as key/value rows in `photo_metadata`); zone masses and auto-tone
  percentiles for the photo's light (`plugins/edit/zones.rs`, `auto.rs`); as-shot Kelvin on
  engine 2. Labels: every version's settled `edit_json` and its history steps
  (`photo_version_history`), which say what the user changed from what.
- *What it needs.* (1) A preference log in a plugin table (`secondeye__lessons`): for each
  duel round the two records and which won; for each manual correction of a prediction, the
  predicted and the corrected record. Today those pairs are not stored (§ 1). (2) A predictor
  in core behind a Cargo feature, as a plugin: start with k-nearest-neighbours over
  [CLIP embedding, light features], blending neighbours' tone/WB/look parameters weighted by
  similarity, then a small per-parameter correction model fitted to the lessons (for example
  ridge regression or a Bradley-Terry fit on the duel pairs). Runs on CPU in milliseconds per
  photo; no ONNX needed beyond the existing CLIP embedding. (3) A proof-sheet cell "Second
  Eye" (`spreads.rs`, `ProofGroup`) and an optional batch "predict for selection" that writes
  a set-aside version (`catalog::edits::set_aside`, like a What-if) so the cover does not move
  until the user accepts it.
- *Non-destructive.* Predictions are versions with ordinary records plus an `extra` key
  naming the neighbours and model revision. Accepting is a normal settings write; rejecting
  deletes a set-aside version. Lessons are local to the catalog, like history.
- *Privacy.* Everything runs locally. If a future version wanted a large pretrained
  enhancement model, it must be local or an explicit, feature-specific opt-in (AGENTS.md
  § Privacy); the concept does not need one.
- *Culling fit.* Strong: after culling, "predict for all keepers" gives every keeper a
  plausible start in the background; the user opens only the ones the prediction got wrong.
  It also improves the proof sheet, whose Auto cells are classical today and were planned to
  become learned (`auto.rs` header comment, `00-status.md`).

**Risks and open questions.**
- Cold start: with no history it predicts nothing useful. Fall back to today's auto-tone and
  say so on the card; measure how many lessons it takes to beat auto-tone.
- Engine mixing: lessons from engine-1 records mean different numbers than engine-2 ones
  (`docs/editing.md` § Two engines). Learn per engine, or only from engine 2.
- Taste drift and context: you may develop weddings and street differently. The
  nearest-neighbour design handles some of this by itself; whether it is enough is untested.
- Duel pairs are relative and the duel steps are small and fixed (`spreads.rs`,
  `base_step`); they constrain the model only near where the user already was. Fine for
  refinement, weak for a first guess.
- Trust: a prediction that is confidently wrong on a whole import is worse than none.
  Showing the neighbours and an accept rate is the mitigation; it needs real use to judge.

**Size: M** for kNN + explanation + proof-sheet cell; **L** with the lesson log, the learned
correction and batch prediction.

**Smallest prototype.** Offline first: a test binary in core that, for an existing catalog
with edited versions, does leave-one-out prediction by kNN over CLIP embeddings and reports
the mean parameter error against the user's real edits, and against today's auto-tone. If kNN
does not beat auto-tone on the owner's own catalog, stop there. If it does, add the proof
sheet cell.

```
 ┌──────────────────────── print (predicted) ────────────────────────┐
 │                                                                   │
 └───────────────────────────────────────────────────────────────────┘
 ┌ Second Eye ───────────────────────────────────────────────────────┐
 │ like these 4 of yours:  [▣ Sep 3] [▣ Aug 12] [▣ Aug 12] [▣ Jul 30] ✕ │
 │ took: EV +0.4 · 6100 K · Portra 60 % · shadows +0.2                │
 │ accepted unchanged: 31 of the last 50          [Accept] [Correct ↓] │
 └───────────────────────────────────────────────────────────────────┘
```

## 6. Comparison

| | A. Spot Meter | B. Light Ribbon | C. Second Eye |
|---|---|---|---|
| Mental model | Zone-system metering on the print | A shoot is a timeline of light | An assistant that learned your taste |
| Scope | One photo | One shoot (tens to hundreds) | Every photo, across your history |
| Main new thing | Absolute, persistent tonal pins solved together | Keyframed develop over capture time for stills, with outliers | Learns from duel pairs and corrections, explained by your own examples |
| Closest prior art | darktable tone equalizer cursor, Lightroom TAT, Lischinski 2006 | LRTimelapse, Lightroom Match/Sync, Capture One Match Look | Imagen/Aftershoot profiles, Kang 2010, FiveK, Koyama |
| Builds on | Tone strip `zones`, stage frame, geometry mapping | `capture_time`, burst clusters, covers, Kelvin | CLIP embeddings, versions/history, proof sheet, duels |
| New storage | None for v1 (`extra` key) | Plugin tables `ribbon__*` + derived versions | Plugin table `secondeye__lessons` + set-aside versions |
| Compute | Microseconds solve, existing render; CPU | Background job; RAW decodes for covers; CPU | Milliseconds per prediction; CPU; uses existing CLIP index |
| Local only | Yes (optional segmentation model would also be local) | Yes | Yes |
| Culling fit | Weak alone (burst reuse only) | Strong | Strong |
| Size | S (global) → L (local pins) | M → L | M → L |
| Biggest risk | 8 zones too coarse; conflicts feel frustrating | Normalising fights intent; mixed light | Cold start; confidently wrong at scale |
| Cheapest test | `solve_zones` + click-to-pin on the stage | Interpolate a selection between two edited ends | Leave-one-out kNN error vs auto-tone on the owner's catalog |

## 7. Recommendation

**Prototype A, Spot Meter, first.** It is the only one of the three whose smallest test is
also a usable feature: a pure solver over the tone strip's existing 8 zones, a click handler
on the stage, and no new engine code, schema or background job. It answers the question that
matters most for an "innovative develop" — whether developing by stating targets on the
picture feels better than nudging controls — in days, on the owner's own RAWs. If pins feel
right, they also give the other two concepts a vocabulary: the Ribbon can carry pin *targets*
across a shoot, and Second Eye can learn targets ("faces at VI") instead of raw slider values,
which generalise better across scenes (inference, untested).

Run C's offline leave-one-out test in parallel: it costs no UI work and tells, with numbers on
the owner's catalog, whether the learned path is worth building at all. Build B after one
of them, because it has the most moving parts (a background job, catalog identity, covers at
scale, new plugin tables) and benefits from both — pins as transferable targets and learned
predictions as smarter in-betweens.
