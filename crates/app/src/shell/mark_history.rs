//! Undo and redo of culling marks (stars, pick/reject, colour labels), one step per action
//! however many photos it touched.
//!
//! [`MarkHistory`] is the two stacks; the writes go through `ShellState`'s one mark queue
//! (`ShellState::undo_marks`), so an undo waits for the marks made before it. A step names the
//! catalog its ids came from, and is written back only there (`with_catalog_as`). A photo
//! whose value something else has changed since keeps it (`Catalog::restore_marks`).
//!
//! The Darkroom has its own Ctrl+Z for edits. These keys bind only in the contexts that cull
//! (the grid, the loupe, Compare, the cull session), never at the root.

use crate::loupe::compare::Verdict;
use crate::shell::state::Mark;
use crate::shell::style::grouped;
use chairphoto_core::app::CatalogIdentity;
use chairphoto_core::catalog::{MarkChange, PickState};
use gpui_kit::SharedString;
use std::collections::HashSet;

/// How many actions can be taken back, and how many photos' values they may hold in all: a
/// mark on a whole large library is one action of that many. The newest is always kept.
const MAX_STEPS: usize = 200;
const MAX_CHANGES: usize = 500_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Undo,
    Redo,
}

/// One action: what it changed, in the order it was written.
#[derive(Debug, Clone, PartialEq)]
pub struct MarkStep {
    pub from: CatalogIdentity,
    pub changes: Vec<MarkChange>,
    /// The Compare verdict this action was, so that Compare goes back to the same pair.
    pub verdict: Option<Verdict>,
}

/// Something else done to photos, which Ctrl+Z does not take back. It is on the undo stack all
/// the same: an undo right after it would otherwise take back an older mark, and not say so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OtherAction {
    Trash,
    Remove,
    Tags,
    Stacks,
    Captions,
    Turn,
    Faces,
    /// What guests suggested in Living-room review and the owner accepted: ratings and tags.
    #[cfg(feature = "review")]
    Guests,
}

impl OtherAction {
    /// What the first Ctrl+Z after it says. Two lines are all the status has room for.
    pub fn line(self) -> &'static str {
        match self {
            OtherAction::Trash => "Trash can't be undone here. Restore photos in Trash.",
            OtherAction::Remove => "Removing a photo can't be undone.",
            OtherAction::Tags => "Tags can't be undone here.",
            OtherAction::Stacks => "Stacks can't be undone here.",
            OtherAction::Captions => "Captions can't be undone here.",
            OtherAction::Turn => "Turning a photo can't be undone here.",
            OtherAction::Faces => "Faces can't be undone here.",
            #[cfg(feature = "review")]
            OtherAction::Guests => "What guests suggested can't be undone here.",
        }
    }
}

#[derive(Debug, Clone)]
enum Entry {
    Mark(MarkStep),
    Other(OtherAction),
}

impl Entry {
    fn held(&self) -> usize {
        match self {
            Entry::Mark(step) => step.changes.len(),
            Entry::Other(_) => 0,
        }
    }
}

/// What [`MarkHistory::take`] finds.
#[derive(Debug, Clone, PartialEq)]
pub enum Taken {
    Mark(MarkStep),
    Other(OtherAction),
    Nothing,
}

#[derive(Debug, Default)]
pub struct MarkHistory {
    undo: Vec<Entry>,
    redo: Vec<Entry>,
}

impl MarkHistory {
    /// A new action was written: it can be taken back, and what had been undone before it can
    /// no longer be redone.
    pub fn record(&mut self, step: MarkStep) {
        self.redo.clear();
        self.push(Direction::Undo, step);
    }

    /// Something other than a mark was done. Several in a row are one stop.
    pub fn other(&mut self, action: OtherAction) {
        if matches!(self.undo.last(), Some(Entry::Other(_))) {
            self.undo.pop();
        }
        self.undo.push(Entry::Other(action));
    }

    /// Put `step` on top of the stack that `direction` takes from.
    pub fn push(&mut self, direction: Direction, step: MarkStep) {
        let stack = self.stack(direction);
        stack.push(Entry::Mark(step));
        let mut held: usize = stack.iter().map(Entry::held).sum();
        let mut drop = 0;
        while stack.len() - drop > 1 && (stack.len() - drop > MAX_STEPS || held > MAX_CHANGES) {
            held -= stack[drop].held();
            drop += 1;
        }
        stack.drain(..drop);
    }

    /// The newest step that still means something. A verdict that changed no mark only moves
    /// its own Compare (`live`): once that is closed, it is dropped.
    pub fn take(&mut self, direction: Direction, live: impl Fn(&Verdict) -> bool) -> Taken {
        let means = |step: &MarkStep| !step.changes.is_empty() || step.verdict.as_ref().is_some_and(&live);
        let stack = self.stack(direction);
        while let Some(entry) = stack.pop() {
            match entry {
                Entry::Mark(step) if means(&step) => return Taken::Mark(step),
                Entry::Mark(_) => {}
                Entry::Other(action) => return Taken::Other(action),
            }
        }
        Taken::Nothing
    }

    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }

    fn stack(&mut self, direction: Direction) -> &mut Vec<Entry> {
        match direction {
            Direction::Undo => &mut self.undo,
            Direction::Redo => &mut self.redo,
        }
    }
}

impl Direction {
    pub fn opposite(self) -> Self {
        match self {
            Direction::Undo => Direction::Redo,
            Direction::Redo => Direction::Undo,
        }
    }

    /// `changes`, as written by the action, as what this direction has to take back — and the
    /// other way round.
    pub fn oriented(self, changes: Vec<MarkChange>) -> Vec<MarkChange> {
        match self {
            Direction::Undo => changes,
            Direction::Redo => changes.into_iter().rev().map(MarkChange::reversed).collect(),
        }
    }
}

/// An undo or redo ran (or found nothing to do): what the photos hold now, and the line that
/// says so. The cull session, which holds its own copy of the photos, follows this.
#[derive(Debug, Clone)]
pub struct MarksRestored {
    pub from: Option<CatalogIdentity>,
    pub direction: Direction,
    /// Each photo and the value put back on it, in order.
    pub now: Vec<(i64, Mark)>,
    pub line: SharedString,
}

/// How many photos `changes` touched.
pub fn photo_count(changes: &[MarkChange]) -> usize {
    changes.iter().map(|c| c.photo_id).collect::<HashSet<_>>().len()
}

/// "stars", "pick and reject", "colour label": what the action set.
pub fn marks_named<'a>(marks: impl IntoIterator<Item = &'a Mark>) -> String {
    let mut names: Vec<&str> = Vec::new();
    for mark in marks {
        let name = match mark {
            Mark::Rating(_) => "stars",
            Mark::Pick(PickState::Pick) => "pick",
            Mark::Pick(PickState::Reject) => "reject",
            Mark::Pick(PickState::None) => "pick or reject",
            Mark::Label(_) => "colour label",
        };
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names.join(" and ")
}

/// The line under the count after an undo or redo. `name` is the photo's file name when only
/// one was restored.
pub fn restored_line(direction: Direction, restored: &[MarkChange], skipped: usize, name: Option<String>) -> String {
    let (did, done) = match direction {
        Direction::Undo => ("Undid", "undone"),
        Direction::Redo => ("Redid", "redone"),
    };
    if restored.is_empty() {
        return match skipped {
            0 => format!("{did} the last choice. No marks had changed."),
            _ => format!("Nothing {done}: the marks have changed since."),
        };
    }
    let count = photo_count(restored);
    let whom = match name {
        Some(name) if count == 1 => name,
        _ => photos(count),
    };
    let mut line = format!("{did} {} on {whom}.", marks_named(restored.iter().map(|c| &c.after)));
    if skipped > 0 {
        line.push_str(&format!(" {} changed since and kept.", photos(skipped)));
    }
    line
}

/// "1 photo", "1,234 photos".
pub fn photos(n: usize) -> String {
    format!("{} photo{}", grouped(n), if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(id: i64, before: Mark, after: Mark) -> MarkChange {
        MarkChange { photo_id: id, uuid: format!("u{id}"), before, after }
    }

    #[test]
    fn the_line_says_what_and_how_many() {
        let stars: Vec<_> = (1..=42).map(|i| change(i, Mark::Rating(3), Mark::Rating(0))).collect();
        assert_eq!(restored_line(Direction::Undo, &stars, 0, None), "Undid stars on 42 photos.");
        assert_eq!(
            restored_line(Direction::Redo, &stars[..1], 2, Some("a.RAF".into())),
            "Redid stars on a.RAF. 2 photos changed since and kept."
        );
        let verdict = [
            change(1, Mark::Pick(PickState::None), Mark::Pick(PickState::Reject)),
            change(2, Mark::Pick(PickState::None), Mark::Pick(PickState::Pick)),
        ];
        assert_eq!(restored_line(Direction::Undo, &verdict, 0, None), "Undid reject and pick on 2 photos.");
        assert_eq!(restored_line(Direction::Undo, &[], 3, None), "Nothing undone: the marks have changed since.");
    }
}
