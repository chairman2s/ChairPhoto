//! Photos whose disk or NAS was away when they were asked for show again once it is back.
//!
//! The image layer remembers that a photo's file could not be found, or drawing would ask for it
//! on every frame. While it remembers any, a worker looks for some of those files every
//! [`EVERY`]; the first one found makes the image layer ask for all of them again. A dead mount
//! is asked for once per look, never by two looks at a time, and never on the UI thread; with
//! nothing missing, nothing runs.

use super::Runner;
use crate::image_store::ImageStore;
use chairphoto_core::app::{any_copy_back, AppState};
use gpui_kit::{App, Entity, Subscription};
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

/// Between the end of one look and the start of the next.
pub const EVERY: Duration = Duration::from_secs(10);

/// How many photos one look tries. The rest get their turn in the next ones.
const AT_ONCE: usize = 32;

/// Look for the missing for as long as there are any.
pub fn watch(images: &Entity<ImageStore>, state: AppState, cx: &mut App) -> Subscription {
    let watching = Rc::new(Cell::new(false));
    cx.observe(images, move |images, cx| {
        if watching.get() || images.read(cx).unreachable().is_empty() {
            return;
        }
        watching.set(true);
        let (images, state, watching) = (images.downgrade(), state.clone(), watching.clone());
        cx.spawn(async move |cx| {
            for round in 0.. {
                cx.background_executor().timer(EVERY).await;
                let Ok(lost) = images.read_with(cx, |s, _| s.unreachable()) else { return };
                if lost.is_empty() {
                    break;
                }
                let some = turn(lost, round);
                let state = state.clone();
                let look = cx.update(|cx| Runner::get(cx).run(move || any_copy_back(&state, &some)));
                if let Ok(Ok(true)) = look.await {
                    images.update(cx, |s, cx| s.retry_unreachable(cx)).ok();
                }
            }
            watching.set(false);
        })
        .detach();
    })
}

/// The photos of look `round`: the first one, which a view is showing if any is, and the others in
/// turn.
fn turn(mut lost: Vec<i64>, round: usize) -> Vec<i64> {
    let rest = lost.len() - 1;
    if rest >= AT_ONCE {
        lost[1..].sort_unstable();
        lost[1..].rotate_left(round * (AT_ONCE - 1) % rest);
        lost.truncate(AT_ONCE);
    }
    lost
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_missing_photo_gets_its_turn_and_the_shown_one_every_time() {
        let lost: Vec<i64> = std::iter::once(500).chain(0..100).collect();
        let looks: Vec<Vec<i64>> = (0..4).map(|round| turn(lost.clone(), round)).collect();
        assert!(looks.iter().all(|l| l.len() == AT_ONCE && l[0] == 500));
        assert!((0..100).all(|id| looks.iter().any(|l| l.contains(&id))));
        assert_eq!(turn(vec![3, 1, 2], 7), [3, 1, 2]);
    }
}
