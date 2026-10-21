# Tagging: three new concepts (research)

**Status: research, not scheduled.** Claude for the owner, 2026-10-21. Nothing here is built.
The owner asked for "a research for 3 totally new concepts for tagging photos". This note
proposes three new *ways of tagging* — changes to the interaction and the mental model, not a
better model — checks each against what ChairPhoto already has and against prior art, describes
each one's screens closely enough to draw, and recommends one to prototype first.

Claims about other products and papers are cited. Where a source was only a search summary, a
vendor page or a third-party tutorial, it says so. Statements about how a concept would perform
or feel are inference until a prototype measures them.

## 1. What tagging already is

Read before inventing, so the concepts are new to ChairPhoto and not a re-description of it.
Sources: `AGENTS.md`, `docs/taxonomy.md`, `docs/ai-tagging.md`, `docs/face-tagging.md`,
`docs/tag-graph.md`, `docs/smart-albums.md`, `docs/map-and-geotagging.md`, the EmbeddingGemma 2
note (commit `a688e790`, branch `docs/embeddinggemma-2-research`, not on this branch), issues
#232–#238, and the code below.

| Already there | Where |
|---|---|
| Controlled vocabulary: hierarchical paths, synonyms, translations, descriptions, export flag, private flag, stable tag UUIDs | `docs/taxonomy.md`; `crates/core/src/catalog/schema.rs` (`tags`, `photo_tags`) |
| Tag panel: tree, search, drag-to-reparent, context menu, filter the Library by a tag | `crates/app/src/tags/panel.rs`, `crates/model/src/tag_tree.rs` |
| Tag editor and maintenance: merge, split, move, orphans, near-duplicates, with the dry-run preview | `crates/app/src/tags/{editor,merge,split,move_tag}.rs`, `crates/core/src/catalog/tag_maintenance.rs` |
| Per-photo tagging block: chips, copy/paste tags across a selection, add-tag autocomplete, "from nearby photos" (± 30 s – 10 min), quick-tag groups and "Recently used" | `crates/app/src/tags/photo_tags.rs`, `crates/app/src/tags/groups.rs`, `TagsState::clipboard` in `crates/app/src/tags/state.rs` |
| Pasting an indented list to create tags | `crates/model/src/tag_paste.rs`, `crates/app/src/tags/create.rs` |
| Auto-tags (rule-derived: monochrome, long exposure, panorama), refused by hand | `crates/core/src/catalog/autotags.rs` |
| Facets (has-GPS, mobile, drone) — never exported | `crates/core/src/catalog/facets.rs` |
| Smart albums: saved rules incl. `tag under`, evaluated live | `crates/core/src/catalog/smart_albums.rs` |
| AI Tagging: a vision-language model (local Ollama by default) suggests existing and new tags; burst-representative dispatch with reviewable propagation | `crates/core/src/plugins/ai/`, `crates/app/src/modules/ai_tagging/` |
| Smart Tagging: local CLIP ViT-B/32 image embeddings, kNN over tagged photos + per-tag logistic classifiers, suggestions accepted/rejected per photo | `crates/core/src/plugins/smarttags/` (`embed.rs`, `suggest.rs`, `classifier.rs`), `crates/app/src/modules/smart_tagging/` |
| Faces: detection, embeddings, incremental clustering, name-a-cluster, suggestion queue, MWG regions | `crates/core/src/plugins/faces/`, `crates/app/src/modules/faces/people_view.rs` |
| Geofences tag photos inside drawn areas | `docs/map-and-geotagging.md` (`map__fences`) |
| Tag graph: radial edge-bundled co-occurrence view of the vocabulary | `crates/model/src/tag_graph/`, `crates/app/src/modules/tag_graph/` |
| Burst grouping (time gap, then dHash Hamming split) and "Stack bursts" proposals | `crates/core/src/burst.rs` (`group_into_clusters`), `crates/core/src/stack_proposals.rs`, `crates/app/src/library/stacks.rs` |
| Cull session: full screen, keyboard only (0–5, p/x/u, r y g b v, n, arrows, space, Esc), frozen list, resumable | `crates/app/src/loupe/cull.rs` |
| Planned, not built: OpenJev yes/no-per-tag engine (#232–#238); EmbeddingGemma 2 zero-shot / text search module (research note) | GitHub issues; commit `a688e790` |

How a tag reaches the catalog and XMP today: every write is a `photo_tags` row through
`Catalog::assign_tags` / `remove_tags` (`crates/core/src/catalog/autotags.rs:244`, `:249`),
which skip and report auto-tags. Keywords reach XMP **only on export**: `xmp::write_keywords`
has one non-test caller, the export destination (`crates/core/src/export/mod.rs:319`), fed by
`assemble_export_keywords` (`docs/taxonomy.md` § Stable identity and export expansion). In-library
sidecars do not carry keywords today. All three concepts below write tags through the same two
calls, so they inherit this path unchanged and never touch a sidecar themselves.

**What it lacks** (checked in the files above, plus a search of `crates/app/src/keymap.rs`,
`crates/app/src/loupe/cull.rs` and `crates/core/src/catalog/` for tag keys, undo and text
search):

1. **No way to tag while culling.** The cull session's keys are rating, pick/reject and colour
   label only; tagging means leaving the session for the inspector.
2. **No tag that persists across a sequence.** Every tagging gesture targets the current
   selection. "From nearby photos" reuses tags already on neighbours; it cannot start one.
3. **No naming of content groups.** Faces can name a cluster; nothing else can. AI Tagging's
   bursts are time + dHash groups used to save model calls, and the model, not the user, picks
   the tags. Smart Tagging works one photo at a time and needs tagged photos first.
4. **No spatial or set view you can edit.** The tag graph shows tag-to-tag co-occurrence, not
   photos, and is read-only for membership. Nothing shows "these photos have A and B but not C"
   as something you can drag.
5. **No tag keyboard shortcuts** (`keymap.rs` binds only the tag graph's Escape) and **no undo**
   for a tag write (no hit for undo in `crates/app/src/tags/`).
6. **No text search** over image content (Smart Tagging ships only CLIP's image tower; the
   EmbeddingGemma note proposes text search as future work).

## 2. Prior art in brief

- **Lightroom Classic** — Keywording panel, keyword sets applied with Alt/Option + 1–9, and the
  Painter (spray-can) tool that "paints" one keyword onto scattered photos in the grid
  (third-party tutorials: [jkost.com](https://jkost.com/blog/2020/03/working-with-keywords-in-lightroom-classic.html);
  [Adobe help](https://helpx.adobe.com/lightroom-classic/desktop/organize-photos-in-lightroom-classic/keywords.html)
  covers sets, not the Painter). **Lightroom (desktop)** added natural-language search that
  finds untagged photos ([Adobe Learn](https://www.adobe.com/learn/lightroom-cc/web/find-photos-natural-language-search);
  [Photoshop Café, Apr 2026](https://photoshopcafe.com/big-lightroom-update-april-2026-new-features/), third party).
- **Photo Mechanic** — code replacements: short codes like `=gb11=` typed in any IPTC field
  expand to full text; variables such as `{iso}` pull EXIF; an IPTC template (formerly
  "Stationery Pad") is applied at ingest
  ([Camera Bits glossary](https://docs.camerabits.com/support/solutions/articles/48001206190-glossary-of-terms);
  [code-replacement intro, legacy](https://docs.camerabits.com/support/solutions/articles/48001252568--legacy-introduction-to-code-replacements-in-photo-mechanic)).
- **digiKam** — a keyboard shortcut per tag, toggling it on the selection
  ([KDE UserBase](https://UserBase.KDE.org/Digikam/Assign_Keyboard_Shortcuts_to_Tags_in_digiKam)).
- **Capture One** — community threads show AI keywording as a long-standing request, not a
  shipped feature ([forum](https://support.captureone.com/hc/de/community/posts/360009401077-Auto-Keywording); unverified against
  current release notes).
- **Excire Foto** — automatic keywording from a fixed model, similar-photo and prompt search,
  local ([vendor](https://excire.com/en/excire-foto/); [Shotkit review](https://shotkit.com/excire-foto-review/)).
- **Mylio Photos** — on-device SmartTags (objects, activities, blur/eyes-closed for culling),
  faces confirmed by the user ([vendor](https://mylio.com/features/ai-photo-search/)).
- **Immich** — CLIP embeddings for text search with no visible labels at all
  ([docs](https://v1.128.0.archive.immich.app/docs/features/searching)). **PhotoPrism** — offline
  TensorFlow labels at 224 px ([docs](https://docs.photoprism.app/user-guide/ai/)).
- **Google / Apple Photos** — automatic trips, events and Memories; Ask Photos conversational
  search (cloud) ([Engadget](https://www.engadget.com/google-photos-ai-update-2021-edit-memories-184654311.html);
  [GSMArena](https://m.gsmarena.com/google_photos_gets_improved_search_and_geminipowered_ask_photos-amp-64433.php)).
- **Eagle** — auto-tagging every file added to a folder, smart folders, batch-created tags
  ([Eagle blog](https://eagle.cool/blog/post/streamline-file-management-how-eagle-tags-boost-design-assets-organization); vendor).
- **Research.**
  - Shneiderman & Kang, *Direct Annotation: a drag-and-drop strategy for labeling photos*, IEEE
    IV 2000 — drag a name from a list onto a photo ([UMD](https://drum.lib.umd.edu/handle/1903/6471)).
  - Cui et al., *EasyAlbum*, CHI 2007 — cluster faces or similar photos so one action labels a
    group, then re-rank ([PDF](https://mmlab.ie.cuhk.edu.hk/archive/2007/CHI07_album.pdf)).
  - Graham, Garcia-Molina, Paepcke & Winograd, *Time as essence for photo browsing*, JCDL 2002
    — related photos come in bursts; time structures a collection ([DOI via unpaywall](https://unpaywall.org/10.1007%2F3-540-36222-3_7); full text not read).
  - Rodden & Wood, *How do people manage their digital photographs?*, CHI 2003 — advanced
    features including voice annotation were rarely used ([citation](https://www.springerprofessional.de/doi/10.1145/642611.642682); abstract only).
  - Kirk et al., *Understanding photowork*, CHI 2006 — the work between capture and use is
    mostly browsing, not search ([PDF](https://www.microsoft.com/en-us/research/wp-content/uploads/2006/04/paper_chi06_photowork.pdf)).
  - Fails & Olsen, *Interactive machine learning*, IUI 2003 (Crayons: paint, see the
    classifier, correct) ([listing](https://experts.boisestate.edu/en/publications/interactive-machine-learning/));
    Amershi et al., CueFlik ([PDF](https://www.microsoft.com/en-us/research/wp-content/uploads/2016/09/amershiAAAI2011.pdf)).
  - Settles, *Active Learning Literature Survey*, 2009/2010 — query the examples the model is
    least sure of ([TR1648](https://research.cs.wisc.edu/techreports/2009/TR1648.pdf)).
  - Yi et al., *Dust & Magnet*, Information Visualization 2005 — attributes as magnets that
    pull data points ([PDF](https://faculty.cc.gatech.edu/~stasko/papers/iv05-dnm.pdf)).
  - Collins, Penn & Carpendale, *Bubble Sets*, TVCG 2009 — draw set membership as contours over
    an existing layout; later work notes it struggles when an item is in many sets
    ([project](https://innovis.cpsc.ucalgary.ca/Research/BubbleSets)); Alsallakh et al., *The
    State-of-the-Art of Set Visualization* ([EG](https://diglib.eg.org/handle/10.1111/cgf12722)).

**The gap these point at.** Products split into two camps: hand tagging of a selection (panels,
sets, painters, shortcuts, codes) and machine tagging per photo (Excire, Mylio, PhotoPrism,
ChairPhoto's own two engines). Three things are missing from both camps, and each concept takes
one: naming *groups* the machine found, for arbitrary content and not only faces (EasyAlbum did
it for faces in 2007; no shipping DAM found in this search does it for scenes); tagging the
*sequence* while doing the pass the photographer already does (Photo Mechanic tags at ingest, not
during the cull; Rodden & Wood suggest extra annotation work does not get done); and tags as an
editable *space* rather than a list (set visualisation exists for reading, not for assigning).

## 3. Concept A — Slate: tag the shoot as scenes while you cull

**Pitch.** A film slate for stills: while you cull, the current scene's tags ride along with the
cursor and land on every frame of the scene; you only speak up when the scene changes.

### Scenario

Saturday–Sunday in Bergen, 812 RAWs from an A7R VI. The owner opens the cull session on the
import batch, as today. At frame 1 he presses `t`, types `bry` and Enter; the slate reads
**Place/Norway/Bergen/Bryggen**. He culls 0–5 / p / x as usual. Frames 1–64 carry the slate. At
frame 65 the capture-time gap is 11 minutes and the dHash jumps: the slate turns amber, "New
scene?" He presses `t`, types `gul`, Enter — **Animals/Birds/Gull** is added and Bryggen is kept
(the slate is a stack: `t` adds, `T` replaces). At frame 140 (Fløyen funicular) he presses `T`
and types `fløy`. At the end of 812 frames, 23 scene boundaries were proposed, he retitled 9,
and every one of the 812 photos holds 1–3 place/subject tags, with no separate tagging pass.

### What is new, what it borrows

- **New:** tags as *state over a span* of the time-ordered shoot, set during the cull, with
  boundaries proposed from data ChairPhoto already computes. Lightroom's Painter and digiKam's
  shortcuts apply a tag per click to a selection; Photo Mechanic's template applies one set to a
  whole ingest. None found carries a tag forward frame to frame and asks only at a scene change.
- **Borrows:** Photo Mechanic's short codes (typed prefixes expanding to a full path); the
  JCDL 2002 observation that related photos arrive in time bursts; ChairPhoto's own burst tiers
  (`burst::group_into_clusters`, time gap then dHash) as the boundary detector.

### Fit to ChairPhoto

- **Builds on:** `crates/app/src/loupe/cull.rs` (frozen list, keyboard, background write queue,
  resumable cursor); `crates/core/src/burst.rs` for boundaries; `tag_tree::search` for the code
  lookup; `Catalog::assign_tags` for the writes; the quick-tag "Recently used" list for defaults.
- **Data:** a plugin table `slate__spans(id, catalog_batch_or_scope, first_photo_id,
  last_photo_id, tag_ids_json, created_at)` and `slate__codes(code, tag_id)` for user codes
  (default code: the shortest unique prefix of the leaf). Core tables are untouched; the spans
  are only a record of what was applied, so the cull can be resumed and a span edited later.
- **Local:** no model. Boundaries need capture time and the existing dHash (`index_phashes`).
- **Writes:** each frame's tags are written when the cursor *leaves* it, through the cull
  session's existing write queue bound to the session's catalog (`with_catalog_as`), as
  `assign_tags` on the frozen list's photo id. Auto-tags are refused by the core and the slate
  says so. XMP keywords follow on export as for any tag.
- **Rejects:** a setting decides whether `x`-rejected frames take the slate (default: yes —
  cheap, and a reject un-rejected later is still tagged).
- **Scale:** the cost is one batched insert per frame; the cull is the bottleneck. Boundary
  detection over a 30 000-frame scope is the same linear pass `group_into_clusters` already does.

### Risks and open questions

- Key budget in the cull: `t` and `T` are free today (help card in `cull.rs`); `/` might read
  better. Needs a typing mode that cannot swallow a rating key.
- A wrong slate silently tags 60 frames. Mitigation: the strip shows the span count live, and a
  span can be retitled afterwards (re-applies to exactly that span's ids). This needs undo that
  ChairPhoto lacks today; the span record makes it possible (remove the span's tags only from
  photos where the span added them — needs the span to record which rows it created).
- Going back (`←`) inside a span: does editing the slate there split the span? Proposed: yes, at
  the cursor.
- Unordered or multi-camera shoots: capture-time order is assumed; clock skew between bodies
  would scramble scenes.
- **Size: S–M.** **Smallest prototype:** in `cull.rs` only — `t` opens an input, the typed path
  persists, each advance calls `assign_tags`; boundaries from time gap only. One evening on a
  real card answers "does carrying a tag forward feel natural, or do I fight it?".

### Screen description (for mockups)

The cull session as today — full-screen photo on a dark stage — plus two new regions.

1. **Stage** (centre, ~85% height): the photo, unchanged. Top-left, the existing "frame 65 of
   812" counter.
2. **Slate** (top-centre, a pill floating 16 px below the window top, ~520 px wide): the scene's
   tags as chips with full path on hover — at frame 65, `Bryggen` — and a small counter at
   right, **"64 frames"** (frames the slate has tagged so far). Left end: a clapperboard glyph
   and the scene number **"Scene 1"**.
   - *Steady state:* neutral pill, chips white on charcoal.
   - *Proposed boundary* (frame 65): the pill border and the scene number turn amber and a line
     appears under it: **"New scene? 11 min later · different view — t add · T replace · ⏎ same"**.
     Any rating/pick key also means "same" and the amber clears.
   - *Typing* (after `t`): the pill widens into an input with a caret after the typed code
     `gul`, and a dropdown of up to 5 matches below: **Animals/Birds/Gull** (highlighted, code
     `gul`), Animals/Birds/Gull/Herring Gull, Place/Norway/Gullfaks. Enter adds; Esc cancels.
   - *After Enter:* the pill turns neutral again and reads **"Scene 2 · [Bryggen] [Gull] ·
     1 frame"**; the strip below starts a new segment at frame 65.
3. **Scene strip** (bottom edge, 56 px tall, full width): the whole frozen list as a horizontal
   ribbon of tiny ticks in time order, grouped into coloured segments per scene, each segment
   labelled with its first tag: `Bryggen 1–64` (teal) · `Gull 65–139` (amber) · `Fløyen
   140–212` (violet) · grey for frames not reached yet. Proposed-but-unconfirmed boundaries are
   dashed lines; confirmed ones solid. The cursor is a white caret over frame 65. Rejected
   frames are drawn as hollow ticks.
4. **Help card** (`?`): the existing key list plus three rows: `t` add to slate · `T` replace
   slate · `\` clear slate.

```
┌──────────────────────────────────────────────────────────────────────────────┐
│ 65 / 812          ┌ 🎬 Scene 1  [Bryggen]                        64 frames ┐ │
│                   │ New scene? 11 min later · different view               │ │
│                   │ t add · T replace · ⏎ same                             │ │
│                   └────────────────────────────────────────────────────────┘ │
│                                                                              │
│                           ┌──────────────────────┐                           │
│                           │                      │                           │
│                           │      the photo       │                           │
│                           │                      │                           │
│                           └──────────────────────┘                           │
│                                                                              │
├──────────────────────────────────────────────────────────────────────────────┤
│ |||||||||Bryggen 1–64|||||||┆▲|||Gull 65–139||||||┆||Fløyen 140–212|·········· │
└──────────────────────────────────────────────────────────────────────────────┘
   teal                       amber (▲ = cursor)      violet            not yet
```

## 4. Concept B — Piles: the machine sorts, you name the piles

**Pitch.** Open a shoot and find it already sorted into visual piles; name a pile and every photo
in it is tagged; flick out the ones that don't belong; split a pile to name its parts.

### Scenario

Same 812 Bergen RAWs, already culled to 340 keepers, nothing tagged yet. The owner opens
**Piles** on the batch. The CLIP index (Smart Tagging's) is there, so in about a second the
screen shows 14 piles, each a fanned stack of its 4 most central photos with a count: 61 boats,
48 street, 37 gulls, 33 wooden façades, 29 food, … He clicks the gulls pile, types `gul`, Enter:
37 photos get **Animals/Birds/Gull**. Two of them are actually pigeons, sitting at the end of the
pile's strip (sorted by distance from the pile centre) — he drags them out to "Not this". The
boats pile he splits: it opens into sub-piles "ferries 22", "sailboats 18", "harbour 21"; he
names the parent **Transportation/Watercraft** and the first child **Ferry**, creating
`Transportation/Watercraft/Ferry` in one gesture. After 12 minutes 300 of 340 are tagged; the
remaining 40 sit in a "Loose" pile.

### What is new, what it borrows

- **New:** naming machine-found *content* groups as the primary tagging act, for any subject, with
  pile splits that map onto the tag hierarchy. ChairPhoto's faces do this for people only
  (`people_view.rs` Clusters tab). AI Tagging clusters by time + dHash to *save model calls* and
  lets the model choose the words; Smart Tagging suggests per photo and needs prior tags; the
  planned EmbeddingGemma zero-shot ranks existing tags per photo. Piles needs no vocabulary and
  no prior tags: the user brings the words, the machine brings the grouping.
- **Borrows:** EasyAlbum's cluster-then-label-in-one-action, extended from faces to scenes;
  Crayons/CueFlik's "show the model's grouping, let the user correct it"; active learning's
  idea of showing the least certain items (the far end of a pile's strip) first for correction.

### Fit to ChairPhoto

- **Builds on:** `smarttags__embeddings` (512-d CLIP, `crates/core/src/plugins/smarttags/store.rs`)
  — read-only; the indexer job if the scope is not indexed yet; faces' cluster/name/split UI
  patterns (`crates/app/src/modules/faces/people_view.rs`); `Catalog::create_tag` +
  `assign_tags`; `tag_tree::search` for the naming field.
- **Data:** a module `piles` behind its own Cargo feature that depends on `smarttags`. Tables
  `piles__sessions(id, scope_json, created_at)`, `piles__members(session_id, photo_id, pile_key,
  distance)` and `piles__exclusions(session_id, pile_key, photo_id)`, so a session over a big
  scope can be closed and resumed without reclustering, and an exclusion is remembered. No core
  table altered.
- **Local:** clustering on CPU. Agglomerative (average linkage on cosine) for a scope up to a few
  thousand; above that, k-means to ~200 centroids first, then agglomerate the centroids
  (inference: an 800-photo pairwise matrix is 2.5 MB and trivial; 5 000 is 100 MB — the cap
  where the two-stage path takes over). A light time term (photos minutes apart are slightly
  closer) keeps a scene together; its weight is an open question. Embedding a not-yet-indexed
  scope uses the existing CLIP indexer, CUDA on the RTX 3080 with CPU fallback.
- **Writes:** naming a pile calls `assign_tags(pile members − exclusions, [tag])` through
  `with_catalog_as` with the session's captured identity. Optionally also records the accepted
  pile as Smart Tagging training data — it already learns from `photo_tags`, so nothing extra is
  needed: tagging 37 gulls by pile gives Smart Tagging's classifier for Gull its 10+ samples for
  free. XMP keywords on export as for any tag.
- **Scale:** Piles is scoped — a batch, a selection, an album, or "untagged in this folder" —
  never the whole 100k library at once. For a large scope, the pile wall is virtualised like the
  People view. Brute-force kNN in Smart Tagging is documented as comfortable to ~50 k
  (`docs/ai-tagging.md`); clustering is bounded by the scope cap above.

### Risks and open questions

- CLIP ViT-B/32 groups by look, not by meaning: "Bryggen" may split across "wooden façades" and
  "street at night". The user's split/merge gestures absorb this, but whether 14 piles feel
  right for 340 photos is untested — needs a cut slider ("fewer / more piles").
- Hierarchy mapping: a split creating a parent-child path assumes the sub-piles are kinds of the
  parent. Nesting must follow the is-a rule (`docs/ai-tagging.md` § New tags nest by is-a); the
  dialog should let the child be a sibling tag instead.
- Depends on `smarttags` being compiled and indexed. Without it, a time + dHash fallback (burst
  clusters) still gives piles, just coarser.
- **Size: M.** **Smallest prototype:** a Python script over exported CLIP vectors of a test set
  the owner approves, printing contact sheets per cluster at 3 cut levels; the owner judges
  whether "name this sheet" would be right ≥ 80% of the time. Then a GPUI wall with name-only
  (no split) on the real index.

### Screen description (for mockups)

A main view on the icon rail, "Piles", for one scope.

1. **Header bar** (top, 48 px): scope chip **"Batch · Bergen 12–13 Oct · 340 photos"**, a
   slider **"Piles: fewer ——●—— more"** (now 14), a progress line **"300 of 340 tagged · 40
   loose"**, and a toggle **"Hide named"**.
2. **Pile wall** (centre, ~70% width): a grid of pile cards, 4 per row at 1440 px. Each card
   (~260 × 220 px) shows 4 photos fanned like a hand of cards, the count badge top-right
   (**37**), and under it either an italic placeholder *"name this pile…"* or, once named,
   the tag chip **Gull** with a check mark and a muted path `Animals/Birds/Gull`.
   - *Hover:* the fan spreads a little; a tooltip "37 photos · tight" (a tightness dot:
     green/amber/red from the pile's mean distance).
   - *Named:* card dims to 60% with "Hide named" off, or disappears with it on.
   - *Last card:* **Loose · 40**, the photos no pile claimed.
3. **Pile detail** (right, ~30% width, opens on click): the pile as a vertical strip of
   thumbnails sorted from the centre outwards, the farthest at the bottom under a divider
   **"least alike"**; a naming field at top with autocomplete (`gul` → Animals/Birds/Gull,
   code shown greyed); buttons **Name**, **Split**, **Merge with…**. Each thumbnail has a ✕
   on hover: "not this pile".
   - *Before naming:* field focused, strip shows 37.
   - *After a drag-out:* the two pigeon photos sit in a small tray at the bottom of the panel,
     **"Not this · 2"**, each with a "send to pile ▸" menu; the count reads 35.
   - *Split:* the panel's strip is replaced by 3 sub-pile rows with their own fans and naming
     fields — **"ferries 22"**, **"sailboats 18"**, **"harbour 21"** — and a toggle above them,
     **"Name children under: Transportation/Watercraft"** (on) vs "as separate tags".

```
┌ Batch · Bergen 12–13 Oct · 340 ┐ Piles: fewer ──●── more (14)   300/340 tagged  ☐ Hide named
├────────────────────────────────┴───────────────────────────┬──────────────────────────────┤
│ ┌────────┐  ┌────────┐  ┌────────┐  ┌────────┐             │ [ gul▏            ] Name     │
│ │▞▞▞▞  61│  │▞▞▞▞  48│  │▞▞▞▞  37│  │▞▞▞▞  33│             │  ▸ Animals/Birds/Gull  gul   │
│ │name…   │  │Street ✓│  │ (open) │  │name…   │             │ ┌──┐┌──┐┌──┐┌──┐┌──┐┌──┐    │
│ └────────┘  └────────┘  └────────┘  └────────┘             │ └──┘└──┘└──┘└──┘└──┘└──┘    │
│ ┌────────┐  ┌────────┐  ┌────────┐  ┌────────┐             │ ┌──┐┌──┐┌──┐┌──┐ … 37       │
│ │▞▞▞▞  29│  │▞▞▞▞  22│  │▞▞▞▞  19│  │▞▞▞▞  40│             │ ── least alike ──────────    │
│ │Food ✓  │  │name…   │  │name…   │  │ Loose  │             │ ┌──┐✕┌──┐✕                   │
│ └────────┘  └────────┘  └────────┘  └────────┘             │ Not this · 2   [Split][Merge]│
└────────────────────────────────────────────────────────────┴──────────────────────────────┘
```

## 5. Concept C — Tag Table: tags as places on a table, photos as cards you move

**Pitch.** Lay three to six tags on a table as overlapping circles; a photo's position *is* its
tags — drop it where "Bergen" and "Rain" overlap and it has both; move it out and the tag goes.

### Scenario

The owner wants the weekend's keepers sorted by place and condition for a photo-book. He opens a
Tag Table with **Bergen**, **Fløyen**, **Rain** and **Golden hour** as circles; Fløyen sits
inside Bergen because it is its child. The 340 keepers start in the **tray** along the bottom;
the 52 photos already tagged Bergen are already inside the Bergen circle. He drags a run of 12
rainy harbour shots (shift-click in the tray) into the Bergen ∩ Rain lens: 12 photos, 2 tags
each, one gesture. A sunset from the mountain goes to Fløyen ∩ Golden hour. When he notices a
photo in Rain that is actually fog, he drags it out to the table's empty space and Rain is
removed from it (Bergen stays, because it is still inside Bergen). The region counts update
live: Bergen 96, Rain 31, Bergen ∩ Rain 24.

### What is new, what it borrows

- **New:** an Euler diagram used as an **editor**, not a visualisation: membership is position,
  intersections are first-class targets, and a photo already tagged is shown where its tags put
  it, so the table is a live view and a tool at once. Shneiderman & Kang dragged a label onto a
  photo; here the photo goes to the label, and to several labels in one drop. Bubble Sets and
  Dust & Magnet *show* set membership or attribute pull; neither assigns it.
- **Borrows:** Dust & Magnet's tags-as-magnets (an optional "hint" mode where tray photos drift
  slightly toward the circle Smart Tagging's classifier scores highest — a nudge, never a
  write); the set-visualisation finding that diagrams stop reading well with many overlapping
  sets (LineSets/Bubble Sets follow-ups; Alsallakh et al.), hence the cap of six circles.

### Fit to ChairPhoto

- **Builds on:** the tag tree (`crates/model/src/tag_tree.rs`) to place children inside parents;
  `Catalog::assign_tags` / `remove_tags`; the in-app tag clipboard pattern and catalog-identity
  capture of `TagsState`; `ImageStore` thumbnails with claims (the People view's virtualised
  avatar pattern for cards on screen); optionally Smart Tagging classifier scores
  (`smarttags__classifiers`) for hint mode.
- **Data:** module `tagtable`, tables `tagtable__tables(id, name, scope_json, created_at)` and
  `tagtable__circles(table_id, tag_id, x, y, r)`. Card positions are *derived* (a deterministic
  layout inside the region the photo's tags define), never stored, so the table can never
  disagree with `photo_tags`. No core table altered.
- **Local:** layout is pure geometry in `crates/model` (unit-testable without UI); hint mode
  reads stored classifier weights, a dot product per photo per circle.
- **Writes:** a drop computes the set difference between the region left and the region entered
  and issues one `assign_tags` and/or one `remove_tags` for the dragged photos, under
  `with_catalog_as` with the table's captured identity. Dropping into a child (Fløyen) inside a
  parent (Bergen) adds only the child; ancestors still export through
  `export_labels_with_ancestors`. An auto-tag cannot be a circle (the core would refuse its
  writes). XMP keywords on export as for any tag.
- **Scale:** the table shows the *scope* (a batch, album or selection), drawing at most a few
  hundred cards per region and collapsing the rest into a "+412" stack that opens as a grid; the
  counts come from SQL (`COUNT` per intersection over `photo_tags`), not from drawing.

### Risks and open questions

- Removal by moving is powerful and easy to do by accident. Needs undo (which ChairPhoto lacks)
  or a "removes Rain from 1 photo" toast with Undo before the write commits.
- Six circles give up to 63 regions; most will be empty or unreadable. Euler layouts with
  circles cannot draw every combination of 4+ sets; regions that cannot be drawn need a
  fallback (a chip row "Rain + Golden hour, not Bergen: 3").
- A photo with tags outside the table: those are unaffected and shown as a small "+2" badge on
  the card.
- Is this faster than the existing selection + paste, or only nicer? Unknown until timed.
- **Size: L** (new canvas view, layout engine, drag-and-drop with multi-select, undo).
  **Smallest prototype:** two fixed, overlapping tag circles (the overlap is the point) over a
  100-photo scope, no hint mode, no removal — only "drop to add".
  Time it against select + paste on the same task.

### Screen description (for mockups)

A main view on the icon rail, "Table".

1. **Left rail** (220 px): **Tables** list (`Bergen book`, `Contest 2026`, `+ New table`); under
   it, **Circles on this table** with colour swatches and live counts: Bergen 96 (teal),
   Fløyen 18 (teal, indented), Rain 31 (blue), Golden hour 14 (orange); `+ Add tag…` with
   autocomplete. A toggle **"Hint: drift toward likely tags"** (off).
2. **Table** (centre, the canvas): translucent filled circles with labels on their rims —
   Bergen large left, Fløyen a smaller circle inside it near its top, Rain overlapping Bergen's
   right half, Golden hour overlapping Fløyen and slightly Rain. Each region shows small photo
   cards (48 px) packed inside it, and each non-empty intersection has a count bubble
   (`Bergen ∩ Rain 24`). Overflowing regions end in a stack card **"+38"**.
   - *Drag in progress:* 12 cards follow the cursor as a fanned stack labelled "12"; the region
     under the cursor lights up and a label at the cursor reads **"+ Bergen + Rain"**. Over
     empty table: **"− Rain"** in red if the cards currently carry Rain.
   - *After drop:* cards settle into the lens; the counts tick (Bergen ∩ Rain 24 → 36); a toast
     at the bottom: **"Tagged 12 photos: Bergen, Rain · Undo"**.
3. **Tray** (bottom, 140 px, full width under the table): photos in the scope with none of the
   table's tags, as a scrollable filmstrip, **"Untagged here: 288"**, with shift/ctrl
   multi-select. In hint mode each tray card shows a faint arrow toward its likeliest circle.
4. **Card inspector** (on hover, a floating card): larger thumbnail, filename, and its tags,
   with the table's tags highlighted and others shown as `+2 more`.

```
┌ Tables ──────────┐┌──────────────────────────────────────────────────────────────┐
│ ▸ Bergen book    ││        .─────── Bergen 96 ──────.                             │
│   Contest 2026   ││      /   .─ Fløyen 18 ─.        \ .──── Rain 31 ───.          │
│ + New table      ││     |   | ▫▫▫  .──Golden hour 14─.▫▫▫ \              |        │
│                  ││     |   | ▫▫▫ (  ▫▫  )  |       ▫▫▫▫ |  ▫▫▫        |        │
│ Circles          ││     |    '──────'──────'  ▫▫▫ [∩ 24] |  ▫▫          |        │
│ ■ Bergen      96 ││      \   ▫▫▫▫▫▫ ▫▫▫ +38        ▫▫▫  /   ▫▫        /         │
│  ■ Fløyen     18 ││        '────────────────────────'──'───────────'              │
│ ■ Rain        31 ││                     ┌▫▫▫ 12 ┐  ← dragging: "+ Bergen + Rain"  │
│ ■ Golden hour 14 ││                     └───────┘                                 │
│ + Add tag…       │├──────────────────────────────────────────────────────────────┤
│ ☐ Hint drift     ││ Untagged here: 288  ▫ ▫ ▫ ▣ ▣ ▣ ▫ ▫ ▫ ▫ ▫ ▫ ▫ ▫ ▫ ▫ ▫ ▫ ▫ → │
└──────────────────┘└──────────────────────────────────────────────────────────────┘
                     Tagged 12 photos: Bergen, Rain · Undo
```

## 6. Comparison

| | A — Slate | B — Piles | C — Tag Table |
|---|---|---|---|
| What changes | *When* you tag: during the cull, per scene | *What you tag*: groups the machine found | *What a tag looks like*: a place on a table |
| Gesture unit | a scene (span of frames) | a pile (visual cluster) | a drop into a region (photo set × tag set) |
| Best for | every shoot, place/subject/event tags | first pass over a big untagged scope | multi-tag sorting, books, contests, fixing |
| New vs ChairPhoto | tags in the cull; tags as running state | naming non-face clusters; split → hierarchy | editable set view; intersections as targets |
| Needs a model | no (time + dHash, both exist) | CLIP index (Smart Tagging); fallback to bursts | no (optional classifier hints) |
| New tables | `slate__spans`, `slate__codes` | `piles__sessions`, `__members`, `__exclusions` | `tagtable__tables`, `__circles` |
| Core writes | `assign_tags` per frame | `assign_tags` per pile | `assign_tags` / `remove_tags` per drop |
| Scale limit | linear in the cull | clustering scope cap (~5 000 two-stage beyond) | drawing capped per region; counts in SQL |
| Main risk | a wrong slate tags many frames | clusters by look, not meaning | accidental removal; >4 circles unreadable |
| Needs undo | yes (span records make it possible) | light (pile exclusions) | yes, essential |
| Size | S–M | M | L |
| Smallest prototype | `t` + carry-forward in `cull.rs` | contact sheets per cluster from a script | two circles, drop-to-add only |

## 7. Recommendation

**Prototype Slate first.**

- It sits on the pass the owner already makes for every shoot — culling large RAW sets is what
  ChairPhoto is optimised for (`AGENTS.md`) — so it costs no extra session and its benefit
  repeats on every card. Rodden & Wood's finding that extra annotation features go unused is the
  argument for tagging inside an existing pass rather than adding one (inference from an
  abstract; the paper's details were not read).
- It needs no model and no new index: capture time and dHash are already computed, and the write
  path is the cull session's existing queue. That makes it the cheapest to build and the easiest
  to throw away if it does not feel right.
- Its smallest prototype answers the one question that matters — does a tag that rides forward
  feel like help or like a trap? — in an evening on a real card.
- It produces tagged photos that make the other two better: Smart Tagging's classifiers need 10+
  confirmed examples per tag (`docs/ai-tagging.md`), and Piles reuses those embeddings and tags.

Piles is the strongest second: it is the biggest step up for tagging an *archive* (tens of
thousands of untagged frames), and the smallest test is a script, not app code. Tag Table is the
most novel and the most expensive; it is worth a paper prototype before any code, and it depends
on tag-write undo, which would serve Slate as well and could be built as shared groundwork.

Shared prerequisite worth recording separately: **undo for tag writes** (absent today, see § 1)
is needed by Slate's retitle and essential to Tag Table's removal-by-moving.
