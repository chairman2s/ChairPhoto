# Evaluation: Desert Ant Labs "Eye" as a ChairPhoto module

Date: 2026-10-26. Status: evaluation, no code. Verdict: **do not adopt**; use it as a reference
for which culling signals are worth building ourselves.

How to read this document: claims about Eye cite its own pages; **Inference** marks my
reasoning; nothing here is legal advice.

## 1. Summary

- Eye is a strong, on-device photo model (tags, scores, faces, crops, embeddings) that covers
  exactly two gaps ChairPhoto documents for itself: no blink/gaze verdict and no aesthetic
  score (`docs/sharpness-culling.md:298-299`).
- Its licence does not fit ChairPhoto:
  - a **mandatory monthly licence check** to Desert Ant's server, with a per-install ID, which
    the licence forbids disabling (§6, §7);
  - **source-available, not open source**, while ChairPhoto is GPL-3.0 (`LICENSE`);
  - a **ban on using its outputs to train a competing model** (§6), which collides with the
    owner's plan to train ChairPhoto's own models on ChairPhoto's own data (§4).
- The weights are on a **gated** Hugging Face repository (the docs say to set `HF_TOKEN`), and
  there is no Rust or C API.
- Its 558 scene tags are **Open Images class names** (§5). They are useful to us as a vocabulary
  reference, not as a reason to adopt Eye.

## 2. What Eye is

Sources: [model page](https://desertant.com/models/eye/), [docs](https://desertant.com/docs/eye/),
[model card](https://huggingface.co/desert-ant-labs/eye),
[SDK repo](https://github.com/Desert-Ant-Labs/desert-ant-core), all read 2026-10-26.

- **Status:** beta on the model page; "closed beta" in the docs.
- **Outputs:**
  - tags with calibrated confidences (cut-offs 0.5 standard, 0.9 strict), in eight groups:
    558 scenes, 17 photo types (screenshot, receipt, document, ID card, whiteboard, …),
    10 keep-or-delete reasons, 9 sensitive-content tags, 8 people tags, 6 face tags,
    3 quality tags (sharp, blurry, bokeh) and 2 photo tags (peak moment, rotated): 611 in all
    (`Sources/Eye/Tags.swift` at commit `e52b38badc`, generated from the model's
    `eye_meta.json`);
  - scores: aesthetic (a percentile: 0.81 means better than 81 % of photos), keeper, cover
    (the last two undefined in the docs);
  - faces: eyes closed, blink, smile, gaze, expression, pose, quality; it describes faces and
    does not identify people;
  - best crop for an aspect ratio (1,296 scored crop boxes), rotation fix, a blur map, and
    embeddings for similarity and near-duplicates.
- **Model:** fine-tuned from Meta's PE-Core S/16-384 encoder (Apache-2.0) with Desert Ant's own
  heads; face detector, face analyser and sharpness model trained by them from scratch. Training
  data is not named (model card).
- **Files:** `eye.tflite` (LiteRT, 66 MB, for Linux, Windows, Android, Node, browser),
  `eye.mlmodelc` (Core ML, 48 MB), `eye_meta.json` (880 KB). No ONNX file.
- **Speed (their figures, Apple M6, one photo):** 49 ms on 4 CPU threads, 30 ms on Metal GPU,
  5.5 ms on the Neural Engine. Not measured on Linux x86 by them or by us.
- **SDKs:** Swift, Kotlin, JavaScript/TypeScript (Node has a prebuilt Linux x64 core), and a
  CLI for macOS and Linux. No Rust crate and no documented C API.

## 3. What it would add to ChairPhoto

| Eye output | ChairPhoto today |
|---|---|
| Eyes closed, gaze | Missing: "No blink or gaze verdict" (`docs/sharpness-culling.md:299`; `crates/core/src/photo_signals.rs:20`) |
| Aesthetic and keeper scores | Missing: "No aesthetic scoring" (`docs/sharpness-culling.md:298`) |
| Best crop, rotation fix | Missing |
| Photo type (screenshot, receipt, document) | Missing; useful for phone imports |
| Scenes, embeddings | Partly covered by Smart Tagging (CLIP ViT-B/32, `docs/ai-tagging.md:159`) and AI Tagging |
| Sharpness, blur | Covered by sharpness culling |

## 4. Why it does not fit

All quotations are from the
[Desert Ant Labs Source-Available License 1.0](https://license.desertant.com/1.0), read
2026-10-26 through a summarising fetch; re-read the full text before relying on any clause.

1. **Mandatory licence check (privacy).** Each model fetches a monthly licence from Desert Ant's
   server. The request carries a random install ID, the model ID and revision, the SDK name and
   version, the platform and an app ID; Desert Ant says no model input or output is sent and
   that it does not store the install ID or IP (SDK repo README). The licence forbids switching
   it off: "Do not tamper with the telemetry described in Section 7, or interfere with its
   reporting" (§6). ChairPhoto sends nothing off the machine by default (`AGENTS.md`, "Privacy
   and originals"), so Eye could at most be an opt-in module that names this check before it is
   turned on. Using `eye.tflite` directly from Rust, without the SDK, would skip the check and
   so is ruled out (**Inference** from §6).
2. **Training our own models.** The licence bars using the Models, their Outputs or logs to
   train or distill a competing model (§6; the clause survives termination). The owner wants to
   train ChairPhoto's own models on ChairPhoto's own data. **Inference:**
   - training on the user's own photos and the user's own tags is unaffected by Eye's licence;
   - but once Eye has run in a catalog, its outputs (scores, tags, crops, accepted suggestions)
     sit next to the user's own labels, and keeping them out of every future training set would
     be a permanent provenance burden: every stored label would need a "came from Eye" marker,
     and any tag a user accepted from an Eye suggestion would arguably be an Eye output;
   - a model of ours that predicts blink or aesthetics would be a "competing model" in the
     plain sense.
   This alone is reason enough not to adopt it.
3. **Not open source; ChairPhoto is GPL-3.0.** The licence calls itself "Source-available (not
   open source)". **Inference, not legal advice:** linking its SDK into ChairPhoto is the
   problematic case; calling its CLI as a separate process is the usual arm's-length route. The
   owner holds ChairPhoto's copyright and could add a licence exception, but that does not solve
   points 1 and 2.
4. **Gated weights.** The docs say the Hugging Face repository is gated and to set `HF_TOKEN`.
   A desktop app cannot ask every user for a Hugging Face token. Whether this changes after the
   beta is not stated.
5. **Other terms (workable on their own):** free below 100,000 monthly active devices per model
   and platform (§3); a visible "Powered by" credit linking to desertant.com (§9); no reverse
   engineering or weight recovery (§6); Dutch law, Amsterdam courts (§15).

## 5. The 558 scene tags

- They are **Open Images class names**; the SDK labels the group "Scene (Open Images)"
  (`Tools/eye-tags.mjs`, `Sources/Eye/Tags.swift` at `e52b38badc`). Open Images publishes
  thousands of image-level classes; how Desert Ant chose these 558 is not documented.
- The list is deliberately **not copied into this repository**: read it at the source above.
  The individual names are Open Images' generic class names, but the choice of these 558 is
  Desert Ant's, and their repository is under their source-available licence.
- Open Images' own page says: "The annotations are licensed by Google LLC under CC BY 4.0
  license. The images are listed as having a CC BY 2.0 license."
  ([Open Images V7, Licenses](https://storage.googleapis.com/openimages/web/factsfigures_v7.html),
  read 2026-10-26). **Inference:** the class names and the class hierarchy
  (`bbox_labels_600_hierarchy.json`) are distributed as part of those annotations and fall
  under the same CC BY 4.0. Each class has a Freebase MID (`/m/…`); **from memory**, Wikidata
  links MIDs through property P646.
- **Observations for ChairPhoto's taxonomy work** (`docs/taxonomy.md`, and the open photo
  taxonomy project):
  - the list mixes every axis the taxonomy keeps apart: subjects (Gull is absent, but Bird,
    Owl, Eagle, Penguin are there), genres (Landscape), treatment (Black-and-white), technique
    (Aerial photography), events (Wedding, Christmas, Graduation), people's age and sex (Man,
    Woman, Adolescent, Senior citizen) and breeds (Maine coon, Siamese, Pug);
  - it is a useful **checklist** of everyday subjects for the taxonomy's seed data and for
    Smart Tagging's vocabulary, as words, not as model outputs.
- **Using such words in ChairPhoto or the taxonomy (Inference, not legal advice):**
  - a single generic word (Bird, Beach, Wedding) is free for anyone to use as a tag;
  - copying Eye's 558 as a set copies Desert Ant's selection: avoid it;
  - copying Open Images' class list wholesale is a CC BY 4.0 copy that needs credit, so it
    cannot go into the open taxonomy's CC0 core (its ADR 0007) except as a credited source;
  - the safe route is our own list, written from our own needs (`docs/my-taxonomy.md`, the
    taxonomy's seed), using such lists only to check for gaps, and linking concepts to Wikidata
    (CC0) rather than to Open Images.

## 6. If Eye is reconsidered later

Only if Desert Ant changes the terms (an opt-out licence check, or an open licence). The route
would then be: a `desertant` module behind its own Cargo feature, off by default, turned on only
after a screen naming the licence check and the credit; their Linux CLI run as a subprocess (the
`exiftool` pattern); results in prefixed `eye__*` tables, never mixed into training data.
Checks before any code: whether the CLI runs without `HF_TOKEN`; what it sends and when (one run
behind a local logging proxy); and the GPL question in §4.3.

## 7. Recommendation: build the same signals openly

Fill ChairPhoto's documented gaps with models we may train and ship freely:

- **Eyes open/closed and gaze:** a small classifier on the face crops the face pipeline already
  produces.
- **Aesthetic / keeper score:** a small head on the CLIP embeddings Smart Tagging already
  computes, trained on an openly licensed aesthetics dataset, then fine-tuned on the user's own
  picks and rejects (on device, per catalog).
- **Photo type:** a few CLIP text prompts or a small head over the same embeddings.

Which open models and datasets qualify (licences, sizes, accuracy) is not researched yet; that
is the next step if the owner wants it.
