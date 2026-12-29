---
title: "Marking and finding photos"
description: "What a mark lands on, undoing marks, and the search box and filters over the grid."
tags:
  - chairphoto/core
  - chairphoto/library
---

# Marking and finding photos

Stars, pick/reject and colour labels are set with one key in the grid, the loupe, Compare and
the cull session, and with the bench's and the inspector's controls. They live in the catalog
only (`photos.rating`, `pick_state`, `color_label`); no sidecar is written.

## What a mark lands on

The whole selection, else the active photo; in Compare the focused pane alone. The bench says
which: "Marking DSCF1001.RAF", or "Marking 230 photos". `ShellState::marking` answers by the
same rule `ShellState::apply_mark` writes by. With several photos the bench's stars, Pick,
Reject and label dots are on only where all of them agree, so a click that switches one off is
never decided by the active photo alone. The inspector's controls mark the photo it shows.

With photos selected, the active photo is always one of them
(`LibrarySession::keep_active_selected`): Ctrl-clicking the active photo away, or a filter that
hides it, makes the last one still selected active. So the bench, the loupe and the inspector name
the photo a mark lands on.

While the photos of a new search or filter are still being read, the grid shows the old ones: a
mark or a cull session is refused then, and the status line says so (`ShellState::rows_are_old`).

## Undo

Ctrl+Z takes the last marking action back and Ctrl+Shift+Z (or Ctrl+Y) makes it again, in the
grid, the loupe, Compare and the cull session. It covers these marks and nothing else.

- **After anything else** done to photos — moving to the trash or removing, tags, stacks, a
  caption, turning, faces, what guests suggested in Living-room review — the first Ctrl+Z changes nothing and says that this can't be undone
  here (for the trash: where to restore). The next one goes on to the mark before it
  (`OtherAction`, `ShellState::note_other_action`). Several such actions in a row are one stop.
  What a new feature does to photos has to be noted there too, or the next Ctrl+Z silently takes
  back an older mark.
- **It goes back to the photo.** An undo or redo that touched one photo makes that photo active
  again in the grid and the loupe, if the view lists it — also when it is only listed again
  because of the undo — unless another photo was chosen meanwhile. A selection that has the photo
  active already stays.
- **Keys wait for it.** What is pressed before an undo has landed is held, in order, and then
  means the photo the undo went back to (`ShellState::when_settled`; `CullView` holds its own).
- **One action is one step**, however many photos it touched. `Catalog::mark_photos` writes an
  action in one transaction and answers with each photo's own earlier value; that answer is the
  step. A mark that changed nothing is no step.
- **An undo is a mark.** It runs in the marks' own queue (`ShellState::undo_marks`), so it waits
  for the marks made before it, and it is bound to the catalog the step came from: with another
  catalog open it fails closed, and `catalog:switched` empties the history.
- **It never overwrites a newer value.** `Catalog::restore_marks` puts a value back only where
  the field still holds what the action wrote, on the same photo (id *and* uuid: SQLite reuses
  the id of a removed row). The message says how many photos were left alone.
- **Compare** steps back too: undoing a verdict returns to the pair, or the batch, it was made
  on. **The cull session** returns to the photo, and takes the decision out of its summary.
- The history is per run of the app: 200 actions, or 500,000 photo values.
- The keys bind only where photos are culled, never at the root: in the Darkroom Ctrl+Z is the
  edit's own undo, also when the loupe's window follows the Darkroom.

## Finding photos

Over the grid and the loupe: a search box (Ctrl+F), and in ＋ Filter → Stars and Date taken….
They are parts of the scope (`LibraryScope`, `PhotoQuery`) like every other filter, so they
combine with each other, with the culling buttons and with the tag, album or batch shown, or the
list that Find by pointing handed over (`docs/find-by-pointing.md`; `/`, not Ctrl+F); they
run on the storage runner with the rest of the query; and Show all photos or a catalog switch
clears them. Each active filter is a chip under the bar (`shell::find::scope_parts`); clicking
it takes that filter off. An empty grid names everything it was asked for.

- **Words** (`catalog/search.rs`). Every word must be found, in any of: the file name (not its
  folders), the IPTC title, headline and description, the city, state and country, or a tag's
  path — so a parent tag's name finds what is under it. Part of a word is enough and case never
  matters, "ålesund" and "Ålesund" included, and an accent stored as a character of its own (as
  in file names from a Mac) counts the same. Place names are the photo's own IPTC fields; a photo
  that only has coordinates has none to find. The search starts 200 ms after the last key, or at
  Enter, which also returns to the photos. Escape empties the box.
- **Stars** keep photos with that many or more.
- **Dates** include both days. They are the capture time's, so a photo without one is on no day,
  though the grid sorts it by its file's date. A camera clock that was never set (all zeros) is no
  capture time.

Search is a scan with no index of its own: what it asks (a word inside a word) no SQLite index
answers. Measured on 168,000 rows (`docs/performance-harness.md`, "Search"; core and SQLite
optimised, four cores shared with other builds, load about 9), every matching row read:

| Asked | Found | Elapsed | Processor time |
|---|---|---|---|
| a word nothing has | 0 | 115 ms | 72 ms |
| one file name | 1 | 134 ms | 74 ms |
| three words | 9 | 193 ms | 104 ms |
| a word, stars and a year | 1,273 | 45 ms | 37 ms |
| one month, no word | 1,273 | 9 ms | 4 ms |
| a city a quarter of the photos have | 42,000 | 315 ms | 196 ms |
| a word every photo has | 168,000 | 1,086 ms | 606 ms |
| no filter at all | 168,000 | 2,284 ms | 1,459 ms |

The search itself takes about 70 ms for one word. What a wide search costs beyond that is
loading the rows it found, which the list does for any filter.
