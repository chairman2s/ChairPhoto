---
title: "Marking and finding photos"
description: "What a mark lands on, undoing marks, and where a cull session starts."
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

## Undo

Ctrl+Z takes the last marking action back and Ctrl+Shift+Z (or Ctrl+Y) makes it again, in the
grid, the loupe, Compare and the cull session.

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
