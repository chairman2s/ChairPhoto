---
title: "Find by pointing"
description: "Find one photo you remember without typing: tap the ones that look closer to it."
tags:
  - chairphoto/module
  - chairphoto/search
---

# Find by pointing

The `find` module finds one photo among all of them without a word typed. It shows 24 photos;
you tap the ones closer to the one you remember, cross out the wrong kinds of picture, and the
next 24 are closer. It is for the photo you can picture but not describe, and that nobody
tagged. Behind the `find` Cargo feature (on by default), which brings `smarttags` with it:
the search compares the picture vectors that Smart Tagging's index stores
(`docs/ai-tagging.md`). Like every module it is turned on per catalog, in Preferences → Modules.

It reads the catalog and never writes to it, and nothing leaves the computer.

## What the user sees

Press `/` in the Library, the loupe or the Darkroom, or the magnifier on the rail. In a text
field it types a slash, and in a menu, a dialog or a cull session it does nothing.

- **The photos**, whole and not cropped. Tap up to three that are closer (**Space**), cross out
  up to three that are the wrong kind (**X**, or the ✕ on the tile), then **Show closer ones**
  (**Enter**). **None of these is close** (**N**) is an answer too, with
  or without crosses. The arrow keys move between
  tiles. A switch at the top shows 12 larger ones instead.
- **Do you know something about it?**, above the photos: the years and months of the library as
  bars, and the people, tags and towns that would tell the most apart. Click what you are sure
  of; click it again to take it back, and the photos that were there return. Two years, or two months, make a span. This is the
  quickest way to fewer photos (below, "Measured"). Grey bars are the
  photos that can come up here and have a date, coloured ones those still in play. Years without
  photos are left out, so one wrong camera date does not squeeze the rest.
- **What your taps have in common**, on the right: people, dates, places, tags and camera that
  most taps share, read from the catalog and never guessed from the picture. Each can be
  answered **Yes** or **No**. It changes nothing until you do.
- **In play**: how many photos are still likely. It is not a promise: the photo is among them
  most of the time, not always (below).
- **The trail**, on the left: every step with what was tapped. Click one, or press
  **Backspace**, to go back and tap differently.
- **Found it**: double-click it, or **F**. **Open in the loupe** (**Enter**) shows it in the
  Library, **Show that whole day** shows its day in the grid, photos without a vector included.
  A photo that has gone to the trash since, or whose file is missing, is refused with the reason. **Show all … in the grid** hands
  over everything still in play, in place of the filters that were on. The search box and the
  other filters then narrow that list, and its own chip takes it away again. The list is of
  that moment, by photo id: should a photo on it be removed from the catalog while it is up, a
  later import can get its id and take its place.
- **When there is nothing more to show**, the view says which it is: nothing agrees with all you
  said, or you have seen every photo that fits. The last ones stay, to mark or open.
- A search can start from the photo selected in the Library, or with only the tag the Library
  is filtered by.

**Escape** goes back to the Library; the search is still there when you return, until you start
a new one or open another catalog.

Photos Smart Tagging has not looked at cannot come up, and the view says how many there are.
When there are none it can use, it says what to turn on.

## How it works

`crates/core/src/find/` has no I/O and no photo ids, only rows.

- **Vectors** (`vectors.rs`): 512 numbers a photo, less the library's own mean (pictures of one
  library are all somewhat alike; without this the differences drown), one byte a number.
  168,000 photos take 86 MB.
- **What a tap means** (`search.rs`, `Belief`): every photo carries the odds that it is the one.
  A tap is read as a choice: *of these, this one is closest to mine*. For each photo in the
  library, how likely is that choice if that photo were the one? Its odds are multiplied by the
  answer. A share of taps is taken to be mistakes, so a wrong one costs a step or two and never
  the photo. Marks made together say partly the same thing, so several of them count for less
  than several steps would (`Tuning::echo`).
- **What to show next** (`Odds::next`): the photos whose answer would tell the most, worked out
  on some hundred photos drawn by their odds. A photo that is itself likely counts for more. So
  the first ones differ widely and the last ones are the likeliest, with no switch between the
  two. Showing only the likeliest took 8 steps where this took 6 (median of 200 searches; 10,000
  photos, 12 shown, 2 taps).
- **What the person says** (`facts.rs`, `Condition`) is a filter, not odds. A photo without a
  date is not from 2019 as far as the search knows; "not 2019" leaves it in.
- Photos already shown never come back, except by stepping back. Within a search the same
  answers show the same photos.

`crates/core/src/app/find.rs` loads the library through a connection of its own that can write
no data (`query_only`), in one snapshot, and closes it: one left open would keep the `-wal` file
from being folded into the catalog when that is closed. `crates/model/src/find.rs` is the search as the person sees it; the app
module (`crates/app/src/modules/find/`) runs its jobs on the storage `Runner` and draws. The
search is of one opening of one catalog: `Library::catalog` names it, opening a photo goes
through `with_catalog_as`, and a switch drops everything. A changed library folder opens the same
catalog anew without announcing a switch; the module compares identities and starts another search.
Photos leave the search checked by uuid, since SQLite gives the id of a removed photo out again.

A new search reads the library again when the catalog file has been written to since
(`PRAGMA data_version` and `total_changes()` of the catalog's own connection).

## Measured

By a **simulated person**, which is not a real one. It has a photo in mind, looks at those on
screen, and taps the ones closest to it as judged by *another* picture model than the search
uses. A clumsy one gives a quarter of its marks at random. Real people may do better, since they
know more about their photo than its look, or worse.

- Search: the app's own model, CLIP ViT-B/32, on 320-pixel copies. Judge: DINOv2-small.
- Photos: Creative Commons pictures of four photographers in the YFCC100M set, 40,568 in all.
- 300 searches each, on other photos than the search was tuned on. "More like these" is a grid
  of the unseen photos most like the last taps. The other kind, most like all taps so far, did
  worse everywhere but at 5,000 photos with 12 shown (13 instead of 15 in the middle).
- `crates/core/examples/find_rounds.rs` is the measurement; its header explains the input.

How many times photos were shown until the one was among them, median / nine in ten:

| | 5,000 | 10,000 | 20,000 | 40,000 photos |
|---|---|---|---|---|
| **24 shown, 3 taps, 3 crosses** (the default) | 3 / 6 | 4 / 7 | 5 / 9 | 5 / 12 |
| the same, clumsy | 4 / 7 | 4 / 8 | 5 / 9 | 6 / 12 |
| "more like these", 24 shown, 3 taps | 7 / 39 | 11 / 61 | 14 / >100 | 27 / >100 |
| 12 shown, 2 taps, 2 crosses | 5 / 10 | 6 / 12 | 7 / 16 | 8 / 20 |
| 12 shown, 1 tap | 7 / 13 | 8 / 16 | 10 / 22 | 12 / 26 |
| "more like these", 12 shown, 1 tap | 15 / 67 | 22 / >100 | 30 / >100 | 48 / >100 |

At 40,000 "more like these" had not found 74 of the 300 (24 shown) and 99 (12 shown) after a
hundred screens; this search found all of them. Random photos would take about 830 screens of 24.

Every doubling of the library costs up to one more step at 24 and one to two at 12. **Extrapolated, not
measured,** to 168,000 photos: roughly 7 in the middle and 16 or more for nine in ten, with 24 shown.

What it saves to say something first (24 shown, 40,000 photos; 5 / 12 without):

| Said | |
|---|---|
| the year, give or take two | 5 / 9 |
| the month, give or take one | 4 / 8 |
| the place, within 20 km | 4 / 9 |
| one of its tags (on at least 20 photos) | 3 / 6 |

Naming a person was not measured: the test photos have no named faces. It works as a tag does.

Using dates, places, tags or the photographer *unasked*, to weigh which taps go with which
photos, did not predict the simulated taps any better than the look alone, so the search does
not.

"In play" is the likeliest photos holding 95 % of the odds; the one looked for was among them in
86 to 94 % of steps with 24 shown. That is why nothing is dropped for good and one can always
step back.

### Speed

At 168,000 photos (made-up vectors in groups; an AVX2 processor):

- Reading the library: 1.0 s, once per search or after the catalog changed. The view is up at
  once and shows how far it is.
- The next 24 photos: 106 to 125 ms of processor time, split over the free cores. On a 4-core
  machine that was busy with other work (load 10 to 14), 114 to 173 ms went by in the middle, 103 at best.
  12 photos: about 63 ms of processor time, 64 to 104 ms by the clock.
- Under 100 ms for 24 is **expected** with two free cores, and has not been measured on an idle
  machine.

All of it runs on a worker; the screen never waits for it, and the pictures fill in as they come.

`cargo test --release -p chairphoto-core --lib large_library -- --ignored --nocapture` loads and
searches a catalog of that size.
