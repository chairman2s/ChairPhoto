//! The bench (`src/components/shell/Bench.tsx`): the 72 px strip under the stage. Left to
//! right: one background job's progress, else "N photos · M selected" and the status line;
//! the marking controls for the photo the inspector shows (Compare's focused pane, else the
//! active photo); the selection pile ("N on the table", the first three selected photos'
//! thumbnails with the marked one highlighted) with the selection's actions, of which those
//! that do not fit are in its "…" menu ([`OverflowRow`]).
//!
//! The marking and pile sections appear only with an active photo / a selection. Marks
//! write through the one culling path the grid's keys use (`ShellState::apply_mark`,
//! Bench.tsx's "one code path" invariant), without the keys' auto-advance.

use crate::shell::style::{grouped, COLOR_LABELS, Colors, RADIUS_CONTROL, TEXT_BODY, TEXT_META, TEXT_TITLE};
use crate::image_store::ImageState;
use crate::model::AppModel;
use crate::shell::actions::*;
use crate::shell::overflow_row::OverflowRow;
use crate::shell::state::{Mark, ShellState, Surface};
use crate::view::RootView;
use crate::loupe::zoom::fitted;
use chairphoto_core::catalog::{Photo, PickState};
use chairphoto_core::image_pool::ImageKind;
use chairphoto_model::darkroom::filmstrip::{cover_look, CoverLook};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu};
use gpui_kit::component::{IconName, Sizable as _};
use gpui_kit::prelude::*;
use gpui_kit::{
    div, px, relative, Action, Anchor, AnyElement, Context, FocusHandle, FontWeight, Hsla, ObjectFit, SharedString,
    TestSupportExt as _,
};

/// The bench's height (`.bench`).
pub const BENCH_H: f32 = 72.;

/// "N photos" and, with a selection, " · M selected".
pub fn count_line(total: usize, selected: usize) -> String {
    if selected > 0 {
        format!("{} photos · {} selected", grouped(total), grouped(selected))
    } else {
        format!("{} photos", grouped(total))
    }
}

/// How many of the selection's thumbnails the pile shows (App.tsx passed
/// `selection.photos.slice(0, 3)`).
pub const PILE_THUMBS: usize = 3;

/// The pile's thumbnails: the first [`PILE_THUMBS`] selected rows in row order (the selection's
/// `photos`), each with whether it is `shown` — the photo the bench marks, highlighted.
pub fn pile_thumbs<'a>(photos: &[&'a Photo], shown: Option<i64>) -> Vec<(&'a Photo, bool)> {
    photos.iter().take(PILE_THUMBS).map(|&p| (p, Some(p.id) == shown)).collect()
}

/// The count column (`.bench-prog`): its width, and what it keeps when the others need room.
const COUNT_W: f32 = 214.;
const COUNT_MIN_W: f32 = 150.;
const COUNT_TIGHT_W: f32 = 72.;
/// Against the pile's 1: the pile gives up nothing the count column still can.
const COUNT_SHRINK: f32 = 1000.;
/// At or below this main-area width the marking and the least pile do not fit beside
/// [`COUNT_MIN_W`]. With both side columns at their default widths that is a window just
/// above [`NARROW_MAX_W`](crate::shell::state::NARROW_MAX_W).
const TIGHT_MAX_W: f32 = 620.;
/// The height of the marking's "Marking <file>" line.
const MARK_NAME_H: f32 = 18.;
/// A pile thumbnail's width, and the gap between two.
const THUMB_W: f32 = 52.;
const THUMB_GAP: f32 = 4.;
/// The gap between the pile's parts.
const PILE_GAP: f32 = 11.;
/// The pile's round buttons: "…" and ✕.
const ROUND_W: f32 = 26.;
/// The least the pile shows: "…", which then holds every action, and ✕.
const PILE_MIN_W: f32 = 2. * ROUND_W + PILE_GAP;

/// One action on the selection: a button in the pile, or a row of its "…" menu when the
/// bench is too narrow for the button.
struct BenchAction {
    id: &'static str,
    label: &'static str,
    enabled: bool,
    action: Box<dyn Action>,
}

impl BenchAction {
    fn new(id: &'static str, label: &'static str, enabled: bool, action: impl Action) -> Self {
        Self { id, label, enabled, action: Box::new(action) }
    }

    fn button(&self, colors: Colors) -> AnyElement {
        let action = self.action.boxed_clone();
        div()
            .id(self.id)
            .flex()
            .items_center()
            .h(px(30.))
            .px(px(12.))
            .rounded_full()
            .border_1()
            .border_color(colors.border)
            .text_size(TEXT_BODY)
            .text_color(colors.dim)
            .whitespace_nowrap()
            .child(self.label)
            .when(self.enabled, move |b| {
                b.cursor_pointer()
                    .hover(|s| s.text_color(colors.txt))
                    .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
            })
            .when(!self.enabled, |b| b.opacity(0.4))
            .test_support()
            .into_any_element()
    }
}

/// The pile's "…": the actions from `shown` on, which have no button at this width.
fn bench_more(root: FocusHandle, actions: Vec<BenchAction>, shown: usize, colors: Colors) -> AnyElement {
    Button::new("bench-more")
        .ghost()
        .small()
        .icon(IconName::Ellipsis)
        .size(px(ROUND_W))
        .rounded_full()
        .border_1()
        .border_color(colors.border)
        .text_color(colors.dim)
        .tooltip("More for the selection")
        .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu: PopupMenu, _, _| {
            actions[shown..].iter().fold(menu.action_context(root.clone()).min_w(px(160.)), |menu, a| {
                menu.menu_with_disabled(a.label, a.action.boxed_clone(), !a.enabled)
            })
        })
        .into_any_element()
}

impl RootView {
    /// Ask for the pile's thumbnails through the image layer (decoded on the pool, never
    /// here), under the bench's own claim, which each frame becomes exactly the pile's
    /// thumbnails: the grid's releases leave them alone while the pile shows them. Each asks
    /// for the cover look its row names, as the grid does; once they are pending or cached
    /// nothing is sent.
    ///
    /// A selection that moves on — or ends, or a surface without the bench — lets go of the
    /// rest, and releases those of them the grid did not ask for last frame either. The grid
    /// asks for the same tiers without a claim, so a plain
    /// [`set_claim`](crate::image_store::ImageStore::set_claim) would cancel a visible
    /// tile's render.
    pub(crate) fn request_bench_thumbs(&mut self, cx: &mut Context<Self>) {
        let (wanted, from) = {
            let shell = self.shell.read(cx);
            let wanted: Vec<(i64, Option<CoverLook>)> = if shell.surface == Surface::Library {
                pile_thumbs(&shell.library.selection().photos, None)
                    .into_iter()
                    .map(|(p, _)| (p.id, cover_look(p.cover_token.as_deref())))
                    .collect()
            } else {
                Vec::new()
            };
            (wanted, shell.rows_from())
        };
        let (owner, library) = (self.bench_claim, self.library.clone());
        self.images.update(cx, |store, cx| {
            let tiers: Vec<(i64, ImageKind)> = wanted.iter().map(|&(id, _)| (id, ImageKind::Thumb)).collect();
            let gone: Vec<i64> =
                store.claim(owner).into_iter().filter(|t| !tiers.contains(t)).map(|(id, _)| id).collect();
            store.hold(owner, tiers.iter().copied());
            if !gone.is_empty() {
                let grid_wants = library.read(cx).requested_thumbs();
                store.release_pending(|k| {
                    k.kind != ImageKind::Thumb || !gone.contains(&k.photo) || grid_wants.contains(&k.photo)
                });
            }
            match from {
                _ if wanted.is_empty() => {}
                Some(from) => store.request_look_batch(from, &wanted, cx),
                None => store.request_batch(&tiers),
            }
        });
    }

    /// The bench in a main area `width` wide. In a narrower one the count column gives way
    /// first, then the pile's buttons and thumbnails ([`OverflowRow`]); below
    /// [`TIGHT_MAX_W`] the marking's dots go under its stars.
    pub(crate) fn render_bench(
        &self,
        shell: &ShellState,
        model: &AppModel,
        width: f32,
        colors: Colors,
        cx: &Context<Self>,
    ) -> AnyElement {
        let tight = width <= TIGHT_MAX_W;
        let selection = shell.library.selection();
        let selected = selection.ids.len();
        let total = shell.scope_info.total.or(model.catalog.as_ref().map(|c| c.photo_count)).unwrap_or(0);
        let ready = model.catalog.is_some();

        let prog = match shell.jobs.bench_progress() {
            Some(p) => {
                let fill = p.total.map_or(0.4, |t| (p.done as f32 / t.max(1) as f32).clamp(0., 1.));
                div()
                    .id("bench-progress")
                    .child(
                        div()
                            .text_size(TEXT_META)
                            .text_color(colors.mute)
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(p.label.clone()),
                    )
                    .child(
                        div()
                            .mt(px(6.))
                            .h(px(3.))
                            .rounded_full()
                            .bg(colors.elev)
                            .child(div().h_full().rounded_full().bg(colors.accent).w(relative(fill))),
                    )
                    // An import can be stopped before its next file (Storage and import, #114).
                    .when(shell.jobs.import.is_some(), |d| {
                        d.child(
                            div()
                                .id("bench-cancel-import")
                                .mt(px(4.))
                                .text_size(TEXT_META)
                                .text_color(colors.dim)
                                .cursor_pointer()
                                .hover(|s| s.text_color(colors.txt))
                                .child("Cancel import")
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(Box::new(crate::shell::actions::CancelImport), cx)
                                })
                                .test_support(),
                        )
                    })
                    // An export stops before its next photo (Albums and export, #115).
                    .when(shell.jobs.import.is_none() && (shell.jobs.export_photos.is_some() || shell.jobs.export_bundle.is_some()), |d| {
                        d.child(
                            div()
                                .id("bench-cancel-export")
                                .mt(px(4.))
                                .text_size(TEXT_META)
                                .text_color(colors.dim)
                                .cursor_pointer()
                                .hover(|s| s.text_color(colors.txt))
                                .child("Cancel export")
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(Box::new(crate::shell::actions::CancelExport), cx)
                                })
                                .test_support(),
                        )
                    })
                    .when(shell.jobs.shows_burst_merge(), |d| {
                        d.child(
                            div()
                                .id("bench-cancel-merge")
                                .mt(px(4.))
                                .text_size(TEXT_META)
                                .text_color(colors.dim)
                                .cursor_pointer()
                                .hover(|s| s.text_color(colors.txt))
                                .child("Cancel merge")
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(Box::new(crate::shell::actions::CancelMergeBurst), cx)
                                })
                                .test_support(),
                        )
                    })
                    .test_support()
                    .into_any_element()
            }
            None => div()
                .child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .text_size(TEXT_META)
                        .child(
                            div()
                                .id("bench-count")
                                .min_w_0()
                                .truncate()
                                .text_color(colors.dim)
                                .child(count_line(total, selected))
                                .test_support(),
                        )
                        // Here, where its progress and its answer appear, and not among the
                        // pile's buttons: a narrow window cuts those off.
                        .when(model.merges_bursts() && shell.burst_targets().is_some(), |d| {
                            d.child(
                                div()
                                    .id("bench-merge")
                                    .flex_none()
                                    .ml_auto()
                                    .text_color(colors.accent)
                                    .cursor_pointer()
                                    .hover(|s| s.text_color(colors.txt))
                                    .child("Merge burst")
                                    .on_click(|_, window, cx| window.dispatch_action(Box::new(MergeBurst), cx))
                                    .test_support(),
                            )
                        }),
                )
                .when(!model.status.is_empty(), |d| {
                    d.child(
                        div()
                            .id("bench-status")
                            .mt(px(3.))
                            .text_size(TEXT_META)
                            .text_color(colors.mute)
                            .line_clamp(3)
                            .text_ellipsis()
                            .child(model.status.clone())
                            .tooltip({
                                let whole = model.status.clone();
                                move |window, cx| gpui_kit::component::tooltip::Tooltip::new(whole.clone()).build(window, cx)
                            })
                            .test_support(),
                    )
                })
                .into_any_element(),
        };

        let mut bench = div()
            .id("bench")
            .flex()
            .flex_none()
            .flex_row()
            .items_center()
            .gap(px(18.))
            .h(px(BENCH_H))
            .px(px(14.))
            .bg(colors.panel)
            .border_t_1()
            .border_color(colors.line)
            .min_w_0()
            .child(
                div()
                    .w(px(COUNT_W))
                    .min_w(px(if tight { COUNT_TIGHT_W } else { COUNT_MIN_W }))
                    .flex_shrink(COUNT_SHRINK)
                    .child(prog),
            );

        // The photo the inspector shows ([`ShellState::loupe_target`], React's `shellPhoto`):
        // in Compare the focused pane, which is also the one `apply_mark` writes, so the
        // toggles below are resolved against the photo they mark.
        // With several selected they are all marked, and say so: a control is on only where all
        // of them agree, so switching it off is never a guess from one photo.
        if let Some(marking) = shell.marking() {
            let filename = marking.name;
            let rating = marking.rating.unwrap_or(0);
            let mut stars = div().flex().gap(px(3.));
            for n in 1..=5i64 {
                let on = n <= rating as i64;
                // Clicking the active star clears the rating (Bench.tsx).
                let mark = Mark::Rating(if n == rating { 0 } else { n });
                stars = stars.child(
                    div()
                        .id(SharedString::from(format!("bench-star-{n}")))
                        .text_size(TEXT_TITLE)
                        .line_height(relative(1.))
                        .cursor_pointer()
                        .text_color(if on { colors.rating } else { colors.mute })
                        .opacity(if on { 1. } else { 0.5 })
                        .child("★")
                        .on_click(cx.listener(move |this, _, _, cx| this.mark(mark.clone(), cx)))
                        .test_support(),
                );
            }
            let pick = |id: &'static str, label: &'static str, on: bool, color: Hsla| {
                div()
                    .id(id)
                    .flex()
                    .items_center()
                    .h(px(26.))
                    .px(px(11.))
                    .rounded_full()
                    .border_1()
                    .text_size(TEXT_BODY)
                    .cursor_pointer()
                    .child(label)
                    .when(on, |b| b.bg(colors.sel).border_color(color).text_color(color))
                    .when(!on, |b| b.border_color(colors.border).text_color(colors.dim).hover(|s| s.text_color(colors.txt)))
            };
            let mut dots = div().flex().items_center().gap(px(5.));
            for label in COLOR_LABELS {
                let on = marking.label.as_deref().is_some_and(|l| l.eq_ignore_ascii_case(label.name));
                let mark = Mark::Label(if on { String::new() } else { label.name.to_string() });
                dots = dots.child(
                    crate::shell::command_pill::label_dot(
                        SharedString::from(format!("bench-label-{}", label.name)),
                        Some(label.color()),
                        on,
                        colors,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.mark(mark.clone(), cx)))
                    .test_support(),
                );
            }
            let has_label = marking.label.as_deref() != Some("");
            dots = dots.child(
                crate::shell::command_pill::label_dot("bench-label-none".into(), None, false, colors).on_click(
                    cx.listener(move |this, _, _, cx| {
                        if has_label {
                            this.mark(Mark::Label(String::new()), cx)
                        }
                    }),
                ).test_support(),
            );
            let picked = marking.pick == Some(PickState::Pick);
            let rejected = marking.pick == Some(PickState::Reject);
            bench = bench.child(div().flex_none().w(px(1.)).h(px(38.)).bg(colors.border)).child(
                div()
                    .id("bench-mark")
                    .relative()
                    .flex_none()
                    .pt(px(MARK_NAME_H + if tight { 3. } else { 7. }))
                    // Out of the flow: a long file name is cut at the controls' width, and
                    // does not push the pile aside.
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .right_0()
                            .flex()
                            .gap(px(4.))
                            .text_size(TEXT_META)
                            .line_height(px(MARK_NAME_H))
                            .text_color(colors.mute)
                            .child("Marking")
                            .child(
                                div()
                                    .id("bench-mark-name")
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(colors.dim)
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(filename.clone())
                                    .aria_label(filename)
                                    .test_support(),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .map(|d| if tight { d.flex_col().gap(px(5.)) } else { d.items_center().gap(px(14.)) })
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(14.))
                                    .child(stars)
                                    .child(
                                        pick("bench-pick", "Pick", picked, colors.ok).on_click(cx.listener(move |this, _, _, cx| {
                                            this.mark(Mark::Pick(if picked { PickState::None } else { PickState::Pick }), cx)
                                        })).test_support(),
                                    )
                                    .child(
                                        pick("bench-reject", "Reject", rejected, colors.danger).on_click(cx.listener(move |this, _, _, cx| {
                                            this.mark(Mark::Pick(if rejected { PickState::None } else { PickState::Reject }), cx)
                                        })).test_support(),
                                    ),
                            )
                            .child(dots),
                    ),
            );
        }

        if selected > 0 {
            let can_compare = selected >= 2;
            let can_export = !selection.targets.is_empty();
            let can_publish = selection.active_id.is_some();
            let can_back_up = ready;
            let actions = vec![
                BenchAction::new("bench-compare", "Compare", can_compare, OpenCompare),
                BenchAction::new("bench-stack", "Stack", ready, ProposeStacks),
                BenchAction::new("bench-cull", "Cull", ready, StartCullSession),
                BenchAction::new("bench-analyse", "Analyse", ready, AnalyseBurst),
                BenchAction::new("bench-export", "Export", can_export, ExportSelection),
                BenchAction::new("bench-publish", "Publish", can_publish, PublishSelection),
                BenchAction::new("bench-backup", "Back up", can_back_up, BackUpSelection),
            ];
            let items = actions.iter().map(|a| a.button(colors)).collect();
            let root = self.focus.clone();
            let row = OverflowRow {
                gap: PILE_GAP,
                caption: div()
                    .id("bench-table-count")
                    .text_size(TEXT_META)
                    .text_color(colors.mute)
                    .whitespace_nowrap()
                    .child(format!("{} on the table", grouped(selected)))
                    .test_support()
                    .into_any_element(),
                strip: self.render_pile_strip(shell, &selection.photos, colors, cx),
                items,
                more: Some(Box::new(move |shown| bench_more(root, actions, shown, colors))),
                more_w: ROUND_W,
                tail: div()
                    .id("bench-clear")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(ROUND_W))
                    .rounded_full()
                    .text_color(colors.mute)
                    .cursor_pointer()
                    .hover(|s| s.text_color(colors.txt).bg(colors.elev))
                    .child("✕")
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(ClearSelection), cx))
                    .test_support()
                    .into_any_element(),
            };
            // Wide enough for the thumbnails, if the count column can make the room.
            let thumbs = selected.min(PILE_THUMBS) as f32;
            let basis = thumbs * THUMB_W + (thumbs - 1.) * THUMB_GAP + PILE_GAP + PILE_MIN_W;
            bench = bench.child(
                div()
                    .id("bench-pile")
                    .flex_grow_1()
                    .flex_shrink_1()
                    .flex_basis(px(basis))
                    .min_w(px(PILE_MIN_W))
                    .h_full()
                    .child(row)
                    .test_support(),
            );
        }
        bench.into_any_element()
    }

    /// The pile's strip (`.bench-strip`): up to [`PILE_THUMBS`] 52×35 thumbnails, the photo
    /// the bench marks ringed in the accent (`.thumbwrap.hl`). What the image layer holds
    /// is drawn; a thumbnail not there yet is an empty well.
    fn render_pile_strip(&self, shell: &ShellState, photos: &[&Photo], colors: Colors, cx: &Context<Self>) -> AnyElement {
        let shown = shell.loupe_target().map(|p| p.id);
        let all = shell.marking().is_some_and(|m| m.count > 1);
        let store = self.images.read(cx);
        let mut strip = div().id("bench-strip").flex().flex_none().gap(px(THUMB_GAP));
        for (photo, hl) in pile_thumbs(photos, shown) {
            let image = match store.peek(photo.id, ImageKind::Thumb) {
                ImageState::Ready(l) => fitted(("bench-thumb-picture", photo.id as u64), l.image.clone(), ObjectFit::Cover).into_any_element(),
                _ => div().size_full().bg(colors.well).into_any_element(),
            };
            let name = photo.path.rsplit('/').next().unwrap_or(&photo.path);
            let label = if hl || all { format!("{name} (marking)") } else { name.to_string() };
            strip = strip.child(
                div()
                    .id(("bench-thumb", photo.id as u64))
                    .flex_none()
                    .w(px(THUMB_W))
                    .h(px(35.))
                    .rounded(RADIUS_CONTROL)
                    .overflow_hidden()
                    .when(hl, |d| d.border_2().border_color(colors.accent))
                    .child(image)
                    .aria_label(label)
                    .test_support(),
            );
        }
        strip.into_any_element()
    }

    /// A bench mark (star, pick/reject, label): the culling keys' write path
    /// (`ShellState::apply_mark`), without their auto-advance — clicking a star must not
    /// move the selection.
    fn mark(&mut self, mark: Mark, cx: &mut Context<Self>) {
        self.shell.update(cx, |s, cx| s.apply_mark(mark, false, cx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_count_line_matches_reacts() {
        assert_eq!(count_line(0, 0), "0 photos");
        assert_eq!(count_line(12345, 0), "12,345 photos");
        assert_eq!(count_line(12345, 2), "12,345 photos · 2 selected");
    }
}
