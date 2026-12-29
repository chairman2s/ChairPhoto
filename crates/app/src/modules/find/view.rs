//! The "Find by pointing" view: the trail of rounds on the left, the photos of this round in
//! the middle under what the person knows (year, month, people, places, tags), and on the right
//! what the taps have in common.
//!
//! Tiles show the whole picture, not a crop: which is closer is judged on all of it.

use super::{Finder, From, Loading};
use super::{Found, FocusDown, FocusLeft, FocusRight, FocusUp, GoOn, Leave, MarkCloser, MarkWrong, NoneClose, StepBack};
use crate::image_store::ImageState;
use crate::keymap::contexts;
use crate::shell::style::{heading, Colors, RADIUS_CONTROL, RADIUS_PANEL, TEXT_BODY, TEXT_DISPLAY, TEXT_HEADING, TEXT_META, TEXT_TITLE};
use crate::shell::title_bar::tooltip;
use chairphoto_core::app::find::Library;
use chairphoto_core::find::facts::{month_name, Fact};
use chairphoto_core::image_pool::ImageKind;
use chairphoto_model::find::{found_line, grouped, nothing_line, photos, Left, source, without_line, Mark, Session, FEW, MANY};
use gpui_kit::prelude::*;
use gpui_kit::{
    div, img, px, relative, AnyElement, App, ClickEvent, Context, Div, Entity, FocusHandle, FontWeight, Hsla, ObjectFit,
    SharedString, Stateful, Subscription, TestSupportExt as _, Window,
};
use std::sync::Arc;

const TRAIL_W: f32 = 214.;
const FACTS_W: f32 = 270.;
/// Below this window width the trail gives its place to the photos; Backspace still steps back.
const TRAIL_MIN_WINDOW_W: f32 = 1100.;
const CHART_H: f32 = 40.;

/// One window's view over the module's [`Finder`].
pub struct FindView {
    finder: Entity<Finder>,
    focus: FocusHandle,
    _observe: Subscription,
    _images: Option<Subscription>,
}

impl FindView {
    pub fn new(finder: Entity<Finder>, cx: &mut Context<Self>) -> Self {
        let _observe = cx.observe(&finder, |_, _, cx| cx.notify());
        let images = finder.read(cx).images().cloned();
        let _images = images.map(|i| cx.observe(&i, |_, _, cx| cx.notify()));
        FindView { finder, focus: cx.focus_handle(), _observe, _images }
    }

    #[cfg(test)]
    pub fn finder(&self) -> &Entity<Finder> {
        &self.finder
    }

    /// How many photos to a line.
    fn columns(shown: usize) -> usize {
        if shown > FEW {
            6
        } else {
            4
        }
    }

    fn move_focus(&mut self, by: isize, lines: isize, cx: &mut Context<Self>) {
        self.finder.update(cx, |f, cx| {
            let shown = f.session().and_then(|s| s.now()).map_or(0, |s| s.round.shown.len());
            let to = f.focus as isize + by + lines * Self::columns(shown) as isize;
            if (0..shown as isize).contains(&to) {
                f.focus = to as usize;
                cx.notify();
            }
        });
    }

    fn mark_focused(&mut self, mark: Mark, cx: &mut Context<Self>) {
        self.finder.update(cx, |f, cx| f.mark(f.focus, mark, cx));
    }

    fn say(&mut self, fact: Fact, so: bool, cx: &mut Context<Self>) {
        self.finder.update(cx, |f, cx| f.change(cx, |s| s.say(fact, so)));
    }

    // --- the trail ---------------------------------------------------------------------------

    fn render_trail(&self, colors: Colors, cx: &mut Context<Self>) -> impl IntoElement {
        let finder = self.finder.read(cx);
        let mut rounds = div().id("find-rounds").flex().flex_col().flex_1().min_h_0().overflow_y_scroll().gap(px(14.));
        if let (Some(session), Some(library)) = (finder.session(), finder.library()) {
            let last = session.trail().len().saturating_sub(1);
            let all = library.pool.ids.len();
            for (at, step) in session.trail().iter().enumerate() {
                let now = at == last;
                let left = step.round.outlook.possible.len();
                // On a scale of orders of magnitude: from 160,000 to 40 is not a sliver of a bar.
                let share = ((left as f32 + 1.).ln() / (all as f32 + 1.).ln()).clamp(0.02, 1.);
                let color = if now { colors.accent } else { colors.dim };
                let marked = step.marks.iter().map(|(&tile, &mark)| {
                    self.picture(library, step.round.shown[tile], cx)
                        .size(px(38.))
                        .rounded(RADIUS_CONTROL)
                        .border_1()
                        .border_color(if mark == Mark::Closer { colors.accent } else { colors.border })
                        .when(mark == Mark::Wrong, |d| d.opacity(0.35))
                });
                rounds = rounds.child(
                    div()
                        .id(SharedString::from(format!("find-round-{at}")))
                        .flex()
                        .flex_col()
                        .gap(px(5.))
                        .pr(px(6.))
                        .when(!now, |d| {
                            d.cursor_pointer()
                                .tooltip(tooltip("Go back to these photos"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.finder.update(cx, |f, cx| f.change(cx, |s| s.step_back_to(at)))
                                }))
                        })
                        .child(
                            div()
                                .flex()
                                .justify_between()
                                .text_size(TEXT_BODY)
                                .child(div().font_weight(FontWeight::SEMIBOLD).text_color(if now { colors.accent } else { colors.txt }).child(if at == 0 { "First photos".to_string() } else { format!("Step {}", at + 1) }))
                                .child(div().text_color(colors.dim).child(grouped(left))),
                        )
                        .child(div().h(px(3.)).rounded_full().bg(colors.line).child(div().h_full().rounded_full().bg(color).w(relative(share))))
                        .child(div().flex().flex_wrap().gap(px(4.)).children(marked))
                        .when(step.none, |d| d.child(note("None of these was close", colors)))
                        .test_support(),
                );
            }
        }
        let mut starts = div().flex().flex_col().items_start().gap(px(6.)).pt(px(10.)).border_t_1().border_color(colors.border);
        if let Some(id) = finder.photo_to_start_from(cx) {
            starts = starts.child(
                pill("find-from-photo", "Start from the selected photo", colors)
                    .on_click(cx.listener(move |this, _, _, cx| this.finder.update(cx, |f, cx| f.search(From::Photo(id), cx))))
                    .test_support(),
            );
        }
        if let Some((id, name)) = finder.tag_to_start_from(cx) {
            starts = starts.child(
                pill("find-from-tag", format!("Start with only “{name}”"), colors)
                    .on_click(cx.listener(move |this, _, _, cx| this.finder.update(cx, |f, cx| f.search(From::Tag(id), cx))))
                    .test_support(),
            );
        }
        starts = starts.child(
            pill("find-new", "New search", colors)
                .on_click(cx.listener(|this, _, _, cx| this.finder.update(cx, |f, cx| f.search(From::Nothing, cx))))
                .test_support(),
        );
        column(TRAIL_W, colors)
            .border_r_1()
            .child(heading("The trail", colors))
            .child(note("You can always step back and tap differently.", colors))
            .child(rounds)
            .child(starts)
    }

    // --- the photos of this round ------------------------------------------------------------

    /// The whole picture at `row`, or an empty place while it loads.
    fn picture(&self, library: &Arc<Library>, row: usize, cx: &App) -> Div {
        let id = library.pool.ids[row];
        let state = self.finder.read(cx).images().map(|i| i.read(cx).peek_in(id, ImageKind::Thumb, Some(library.catalog)));
        let frame = div().flex().items_center().justify_center().overflow_hidden();
        match state {
            Some(ImageState::Ready(loaded)) => frame.child(img(loaded.image).size_full().object_fit(ObjectFit::Contain)),
            Some(ImageState::Failed(_)) => frame.child(div().text_size(TEXT_META).child("no preview")),
            _ => frame,
        }
    }

    fn render_tiles(&self, session: &Session, library: &Arc<Library>, colors: Colors, cx: &mut Context<Self>) -> impl IntoElement {
        let finder = self.finder.read(cx);
        let Some(step) = session.now() else { return div().flex_1().into_any_element() };
        let columns = Self::columns(step.round.shown.len());
        let focus = finder.focus;
        let mut lines = div().id("find-tiles").flex().flex_col().flex_1().min_h_0().gap(px(8.)).when(session.dealing(), |d| d.opacity(0.6));
        for (line, rows) in step.round.shown.chunks(columns).enumerate() {
            let mut row_el = div().flex().flex_1().min_h_0().gap(px(8.));
            for place in 0..columns {
                let Some(&row) = rows.get(place) else {
                    row_el = row_el.child(div().flex_1());
                    continue;
                };
                let tile = line * columns + place;
                let mark = step.marks.get(&tile).copied();
                let found = session.found() == Some(row);
                let edge: Hsla = match (found, mark) {
                    (true, _) => colors.ok,
                    (_, Some(Mark::Closer)) => colors.accent,
                    _ if tile == focus => colors.dim,
                    _ => colors.border,
                };
                let group = SharedString::from(format!("find-tile-{tile}"));
                let wrong = mark == Some(Mark::Wrong);
                row_el = row_el.child(
                    div()
                        .id(group.clone())
                        .group(group.clone())
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .rounded(RADIUS_CONTROL)
                        .border_2()
                        .border_color(edge)
                        .bg(colors.well)
                        .overflow_hidden()
                        .cursor_pointer()
                        .aria_label(SharedString::from(match (found, mark) {
                            (true, _) => format!("Photo {}: found", tile + 1),
                            (_, Some(Mark::Closer)) => format!("Photo {}: closer", tile + 1),
                            (_, Some(Mark::Wrong)) => format!("Photo {}: wrong kind", tile + 1),
                            _ => format!("Photo {}", tile + 1),
                        }))
                        .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                            this.finder.update(cx, |f, cx| {
                                // The second click of a double click takes the first one's
                                // mark off again.
                                f.mark(tile, Mark::Closer, cx);
                                if e.click_count() > 1 {
                                    f.found_at(tile, cx);
                                }
                            })
                        }))
                        .child(self.picture(library, row, cx).size_full().when(wrong, |d| d.opacity(0.2)))
                        .when(mark == Some(Mark::Closer), |d| d.child(badge("closer", colors.accent, colors.onaccent)))
                        .when(wrong, |d| d.child(badge("wrong kind", colors.elev, colors.dim)))
                        .child(
                            div()
                                .id(SharedString::from(format!("find-wrong-{tile}")))
                                .absolute()
                                .top(px(4.))
                                .right(px(4.))
                                .size(px(22.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .bg(colors.scrim)
                                .text_size(TEXT_BODY)
                                .text_color(colors.txt)
                                .when(!wrong && tile != focus, |d| d.invisible().group_hover(group, |d| d.visible()))
                                .tooltip(tooltip("The wrong kind of picture (X)"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.finder.update(cx, |f, cx| f.mark(tile, Mark::Wrong, cx))
                                }))
                                .child("✕")
                                .test_support(),
                        )
                        .test_support(),
                );
            }
            lines = lines.child(row_el);
        }
        lines.test_support().into_any_element()
    }

    fn render_head(&self, session: &Session, library: &Arc<Library>, colors: Colors, cx: &mut Context<Self>) -> impl IntoElement {
        let possible = session.now().map_or(library.pool.ids.len(), |s| s.round.outlook.possible.len());
        let tiles = self.finder.read(cx).tiles();
        let size = |n: usize| {
            let on = tiles == n;
            div()
                .id(SharedString::from(format!("find-size-{n}")))
                .px(px(8.))
                .py(px(2.))
                .rounded_full()
                .cursor_pointer()
                .text_size(TEXT_META)
                .text_color(if on { colors.txt } else { colors.mute })
                .when(on, |d| d.bg(colors.sel))
                .tooltip(tooltip(if n == MANY { "24 photos at a time" } else { "12 larger photos at a time" }))
                .on_click(cx.listener(move |this, _, _, cx| this.finder.update(cx, |f, cx| f.set_tiles(n, cx))))
                .child(n.to_string())
                .test_support()
        };
        div()
            .flex()
            .items_start()
            .justify_between()
            .gap(px(20.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .min_w_0()
                    .child(div().text_size(TEXT_TITLE).font_weight(FontWeight::SEMIBOLD).child("Which of these are closer to the one you mean?"))
                    .child(
                        div()
                            .text_size(TEXT_BODY)
                            .text_color(colors.dim)
                            .child("Tap the closer ones, ✕ what is the wrong kind of picture. Double-click it when you see it."),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_start()
                    .gap(px(18.))
                    .child(div().flex().p(px(2.)).rounded_full().border_1().border_color(colors.border).child(size(FEW)).child(size(MANY)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_end()
                            .child(
                                div()
                                    .id("find-possible")
                                    .text_size(TEXT_DISPLAY)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(colors.accent)
                                    .child(grouped(possible))
                                    .aria_label(SharedString::from(photos(possible)))
                                    .test_support(),
                            )
                            .child(div().text_size(TEXT_META).text_color(colors.dim).child("still in play")),
                    ),
            )
    }

    fn render_buttons(&self, session: &Session, colors: Colors, cx: &mut Context<Self>) -> impl IntoElement {
        let possible = session.now().map_or(0, |s| s.round.outlook.possible.len());
        let can = session.can_go_on();
        let more = session.can_say_none();
        let hint = if session.left() == Left::NoneFits {
            "Nothing agrees with everything you said. Take something back, or step back."
        } else if session.left() == Left::Seen {
            "You have seen every photo that fits. Double-click the one you mean, or step back to the others."
        } else if session.is_full(Mark::Closer) {
            "Three are enough. Tap one again to take it off."
        } else if can {
            ""
        } else {
            "Tap up to three that are closer, or say that none is close."
        };
        div()
            .flex()
            .items_center()
            .gap(px(10.))
            .child(
                primary("find-next", "Show closer ones  ↵", can, colors)
                    .when(can, |d| d.on_click(cx.listener(|this, _, _, cx| this.finder.update(cx, |f, cx| f.go_on(cx)))))
                    .test_support(),
            )
            .child(
                pill("find-none", "None of these is close", colors)
                    .tooltip(tooltip("N"))
                    .when(!more, |d| d.opacity(0.4))
                    .on_click(cx.listener(|this, _, _, cx| this.finder.update(cx, |f, cx| f.change(cx, |s| s.none_close()))))
                    .test_support(),
            )
            .child(div().id("find-hint").flex_1().min_w_0().text_size(TEXT_META).text_color(colors.dim).child(hint).aria_label(hint).test_support())
            .when(possible > 0, |d| {
                d.child(
                    pill("find-show-all", format!("Show all {} in the grid", grouped(possible)), colors)
                        .on_click(cx.listener(|this, _, _, cx| this.finder.update(cx, |f, cx| f.show_possible(cx))))
                        .test_support(),
                )
            })
    }

    fn render_found(&self, session: &Session, colors: Colors, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let found = &self.finder.read(cx).found()?.photo;
        let name = found.path.rsplit('/').next().unwrap_or(&found.path).to_string();
        let taken = found.capture_time.as_deref().map(|t| t.get(..16).unwrap_or(t).replace('T', " "));
        let about: Vec<String> = [Some(name), taken, found.camera_model.clone()].into_iter().flatten().filter(|t| !t.is_empty()).collect();
        Some(
            div()
                .id("find-found")
                .flex()
                .items_center()
                .gap(px(14.))
                .px(px(14.))
                .py(px(9.))
                .rounded(RADIUS_PANEL)
                .border_1()
                .border_color(colors.ok)
                .bg(colors.ok.opacity(0.08))
                .child(div().flex_none().text_size(TEXT_BODY).font_weight(FontWeight::SEMIBOLD).text_color(colors.ok).child(found_line(session)))
                .child(div().flex_1().min_w_0().truncate().text_size(TEXT_BODY).text_color(colors.dim).child(about.join(" · ")))
                .child(
                    primary("find-open", "Open in the loupe  ↵", true, colors)
                        .on_click(cx.listener(|this, _, _, cx| this.finder.update(cx, |f, cx| f.open_found(cx))))
                        .test_support(),
                )
                .when(found.capture_time.is_some(), |d| {
                    d.child(
                        pill("find-day", "Show that whole day", colors)
                            .on_click(cx.listener(|this, _, _, cx| this.finder.update(cx, |f, cx| f.show_day(cx))))
                            .test_support(),
                    )
                })
                .test_support(),
        )
    }

    // --- what the person knows ----------------------------------------------------------------------

    fn render_known(&self, session: &Session, library: &Arc<Library>, colors: Colors, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let outlook = &session.now()?.round.outlook;
        let said = session.conditions();
        let year_said = |y: i16| said.iter().any(|c| c.so && matches!(c.fact, Fact::Years(a, b) if (a..=b).contains(&y)));
        let month_said = |m: u8| {
            said.iter().any(|c| c.so && matches!(c.fact, Fact::Months(a, b) if if a <= b { (a..=b).contains(&m) } else { m >= a || m <= b }))
        };
        // Where all of them would touch, only every so many is named.
        let named = outlook.years.len().div_ceil(16);
        let years: Vec<Bar> = outlook
            .years
            .iter()
            .enumerate()
            .map(|(i, &(y, all, left))| Bar {
                id: format!("find-year-{y}").into(),
                label: if i % named == 0 { y.to_string().into() } else { "".into() },
                tip: in_play(&y.to_string(), left, all),
                all,
                left,
                said: year_said(y),
            })
            .collect();
        let months: Vec<Bar> = (1u8..)
            .zip(&outlook.months)
            .map(|(m, &(all, left))| Bar {
                id: format!("find-month-{m}").into(),
                label: month_name(m)[..1].into(),
                tip: in_play(month_name(m), left, all),
                all,
                left,
                said: month_said(m),
            })
            .collect();
        let finder = self.finder.clone();
        let shown: Arc<[i16]> = outlook.years.iter().map(|y| y.0).collect();
        let years = bars(years, colors, move |i, cx| finder.update(cx, |f, cx| f.change(cx, |s| s.pick_year(shown[i]))));
        let finder = self.finder.clone();
        let months = bars(months, colors, move |i, cx| finder.update(cx, |f, cx| f.change(cx, |s| s.pick_month(i as u8 + 1))));

        let details = &library.pool.details;
        let chip = |id: String| {
            div().id(SharedString::from(id)).flex().gap(px(5.)).px(px(9.)).py(px(3.)).rounded_full().border_1().text_size(TEXT_BODY).cursor_pointer()
        };
        let said_chips = said.iter().enumerate().map(|(i, c)| {
            let fact = c.fact;
            let text = if c.so { details.words(&fact) } else { format!("not {}", details.words(&fact)) };
            chip(format!("find-said-{i}"))
                .border_color(if c.so { colors.accent } else { colors.border })
                .when(c.so, |d| d.bg(colors.accent.opacity(0.14)))
                .tooltip(tooltip("Take it back"))
                .on_click(cx.listener(move |this, _, _, cx| this.finder.update(cx, |f, cx| f.change(cx, |s| s.forget(&fact)))))
                .aria_label(SharedString::from(text.clone()))
                .child(text)
                .child(div().text_color(colors.dim).child("✕"))
                .test_support()
        });
        let ask_chips = session.questions().enumerate().map(|(i, (fact, n))| {
            let text = details.words(&fact);
            chip(format!("find-ask-{i}"))
                .border_color(colors.border)
                .text_color(colors.dim)
                .hover(|d| d.bg(colors.elev))
                .tooltip(tip(format!("Show only these: {} still in play", photos(n))))
                .on_click(cx.listener(move |this, _, _, cx| this.say(fact, true, cx)))
                .aria_label(SharedString::from(text.clone()))
                .child(text)
                .test_support()
        });
        let chips: Vec<AnyElement> = said_chips.map(|c| c.into_any_element()).chain(ask_chips.map(|c| c.into_any_element())).collect();
        Some(
            div()
                .id("find-remember")
                .flex()
                .flex_col()
                .flex_none()
                .gap(px(8.))
                .p(px(12.))
                .rounded(RADIUS_PANEL)
                .bg(colors.panel)
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .child(heading("Do you know something about it?", colors))
                        .child(note("Click what you are sure of: a year or a month, and another for a span. Click again to take it back.", colors)),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(24.))
                        .child(div().flex_1().min_w_0().child(years))
                        .child(div().w(px(220.)).flex_none().child(months)),
                )
                .when(!chips.is_empty(), |d| d.child(div().flex().flex_wrap().gap(px(6.)).children(chips)))
                .test_support(),
        )
    }

    // --- facts -----------------------------------------------------------------------------------

    fn render_facts(&self, colors: Colors, cx: &mut Context<Self>) -> impl IntoElement {
        let finder = self.finder.read(cx);
        let mut body = div().id("find-facts").flex().flex_col().flex_1().min_h_0().overflow_y_scroll().gap(px(12.));
        let (Some(session), Some(library)) = (finder.session(), finder.library()) else {
            return column(FACTS_W, colors).border_l_1().child(body);
        };
        let details = &library.pool.details;
        let row = |id: String, fact: Fact, under: String| {
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_size(TEXT_BODY).truncate().child(details.words(&fact)))
                        .child(div().text_size(TEXT_META).text_color(colors.dim).truncate().child(under)),
                )
                .child(
                    small(SharedString::from(format!("find-so-{id}")), "Yes", colors)
                        .tooltip(tooltip("It is so: show only such photos"))
                        .on_click(cx.listener(move |this, _, _, cx| this.say(fact, true, cx)))
                        .test_support(),
                )
                .child(
                    small(SharedString::from(format!("find-not-{id}")), "No", colors)
                        .tooltip(tooltip("It is not so: show no such photos"))
                        .on_click(cx.listener(move |this, _, _, cx| this.say(fact, false, cx)))
                        .test_support(),
                )
        };

        let shared: Vec<AnyElement> = session
            .open_facts()
            .enumerate()
            .map(|(i, s)| row(format!("shared-{i}"), s.fact, source(s, details)).into_any_element())
            .collect();
        let empty = shared.is_empty();
        body = body.child(
            section("What your taps have in common", None, colors)
                .children(shared)
                .when(empty, |d| d.child(note("Nothing yet that the catalog knows of. It is read from dates, places, people, tags and cameras, never guessed.", colors))),
        );

        let mut foot = div().flex().flex_col().gap(px(6.)).pt(px(10.)).border_t_1().border_color(colors.border);
        if let Some(line) = without_line(library.without) {
            foot = foot.child(div().id("find-without").text_size(TEXT_META).text_color(colors.dim).child(line.clone()).aria_label(SharedString::from(line)).test_support());
        }
        foot = foot.child(note("Compares how pictures look, on this computer. Nothing is sent anywhere and nothing is changed.", colors));
        column(FACTS_W, colors).border_l_1().child(body).child(foot)
    }

    // --- instead of a search -------------------------------------------------------------------

    fn render_waiting(&self, colors: Colors, cx: &mut Context<Self>) -> impl IntoElement {
        let finder = self.finder.read(cx);
        let page = div().size_full().flex().flex_col().items_center().justify_center().gap(px(12.)).text_size(TEXT_BODY);
        match &finder.loading {
            Loading::Reading(done, of) => {
                let line = if *of == 0 { "Getting the photos ready…".to_string() } else { format!("Getting the photos ready… {} of {}", grouped(*done), grouped(*of)) };
                let share = *done as f32 / (*of).max(1) as f32;
                page.child(div().id("find-loading").text_color(colors.dim).child(line.clone()).aria_label(SharedString::from(line)).test_support())
                    .child(div().w(px(260.)).h(px(4.)).rounded_full().bg(colors.line).child(div().h_full().rounded_full().bg(colors.accent).w(relative(share))))
            }
            Loading::Failed(e) => page
                .child(div().id("find-error").text_color(colors.danger).child(e.clone()).aria_label(SharedString::from(e.clone())).test_support())
                .child(
                    pill("find-retry", "Try again", colors)
                        .on_click(cx.listener(|this, _, _, cx| this.finder.update(cx, |f, cx| f.search(From::Nothing, cx))))
                        .test_support(),
                ),
            Loading::No => {
                let without = finder.library().map_or(0, |l| l.without);
                let line = finder.library().map_or(String::new(), |l| nothing_line(finder.session(), &l.pool.details, without));
                page.child(div().id("find-none-ready").text_size(TEXT_HEADING).font_weight(FontWeight::SEMIBOLD).child(line.clone()).aria_label(SharedString::from(line)).test_support())
                    .when(without > 0, |d| {
                        d.child(div().max_w(px(460.)).text_center().text_color(colors.dim).child(
                            "Find by pointing compares how pictures look, and Smart Tagging works that out, on this computer. \
                             Turn it on in Preferences → Modules, then select a photo and press Index under “Similar tags” \
                             in the Tags tab on the right.",
                        ))
                    })
                    .child(
                        pill("find-retry", if finder.session().is_some() { "New search" } else { "Look again" }, colors)
                            .on_click(cx.listener(|this, _, _, cx| this.finder.update(cx, |f, cx| f.search(From::Nothing, cx))))
                            .test_support(),
                    )
            }
        }
    }
}

impl Render for FindView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.finder.update(cx, |f, _| f.take_wants_keys()) {
            self.focus.focus(window, cx);
        }
        let colors = Colors::get(cx);
        let root = div()
            .id("find-root")
            .key_context(contexts::FIND)
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &FocusLeft, _, cx| this.move_focus(-1, 0, cx)))
            .on_action(cx.listener(|this, _: &FocusRight, _, cx| this.move_focus(1, 0, cx)))
            .on_action(cx.listener(|this, _: &FocusUp, _, cx| this.move_focus(0, -1, cx)))
            .on_action(cx.listener(|this, _: &FocusDown, _, cx| this.move_focus(0, 1, cx)))
            .on_action(cx.listener(|this, _: &MarkCloser, _, cx| this.mark_focused(Mark::Closer, cx)))
            .on_action(cx.listener(|this, _: &MarkWrong, _, cx| this.mark_focused(Mark::Wrong, cx)))
            .on_action(cx.listener(|this, _: &GoOn, _, cx| this.finder.update(cx, |f, cx| f.go_on(cx))))
            .on_action(cx.listener(|this, _: &NoneClose, _, cx| this.finder.update(cx, |f, cx| f.change(cx, |s| s.none_close()))))
            .on_action(cx.listener(|this, _: &StepBack, _, cx| this.finder.update(cx, |f, cx| f.change(cx, |s| s.step_back()))))
            .on_action(cx.listener(|this, _: &Found, _, cx| this.finder.update(cx, |f, cx| f.found_at(f.focus, cx))))
            .on_action(cx.listener(|this, _: &Leave, _, cx| this.finder.update(cx, |f, cx| f.leave(cx))))
            // A click anywhere in the view gives it the keys back.
            .on_mouse_down(gpui_kit::MouseButton::Left, cx.listener(|this, _, window, cx| this.focus.focus(window, cx)))
            .size_full()
            .flex()
            .bg(colors.canvas)
            .text_color(colors.txt)
            .test_support();
        let finder = self.finder.clone();
        let finder = finder.read(cx);
        let (Some(session), Some(library)) = (finder.session(), finder.library().cloned()) else {
            return root.child(self.render_waiting(colors, cx));
        };
        // The search can change only through `self.finder`, which nothing below does while it
        // draws; a copy per frame is some tens of photos.
        let session = session.clone();
        if session.now().is_none() && session.left() != Left::Some {
            return root.child(self.render_waiting(colors, cx));
        }
        let wide = f32::from(window.viewport_size().width) >= TRAIL_MIN_WINDOW_W;
        let trail = wide.then(|| self.render_trail(colors, cx).into_any_element());
        let head = self.render_head(&session, &library, colors, cx).into_any_element();
        let tiles = self.render_tiles(&session, &library, colors, cx).into_any_element();
        let found = self.render_found(&session, colors, cx).map(|f| f.into_any_element());
        let buttons = match found {
            Some(found) => found,
            None => self.render_buttons(&session, colors, cx).into_any_element(),
        };
        let known = self.render_known(&session, &library, colors, cx).map(|c| c.into_any_element());
        let facts = self.render_facts(colors, cx).into_any_element();
        root.children(trail)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(px(12.))
                    .px(px(20.))
                    .py(px(16.))
                    .child(head)
                    .children(known)
                    .child(tiles)
                    .child(buttons),
            )
            .child(facts)
    }
}

// --- small shapes ----------------------------------------------------------------------------------

/// A tooltip whose text is made while drawing.
fn tip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> gpui_kit::AnyView + 'static {
    let text = text.into();
    move |window, cx| gpui_kit::component::tooltip::Tooltip::new(text.clone()).build(window, cx)
}

fn column(width: f32, colors: Colors) -> Div {
    div().flex().flex_col().flex_none().w(px(width)).h_full().gap(px(10.)).p(px(14.)).bg(colors.panel).border_color(colors.border)
}

fn note(text: &'static str, colors: Colors) -> Div {
    div().text_size(TEXT_META).text_color(colors.dim).child(text)
}

fn section(title: &'static str, under: Option<&'static str>, colors: Colors) -> Div {
    div().flex().flex_col().gap(px(8.)).child(heading(title, colors)).children(under.map(|u| note(u, colors)))
}

fn badge(text: &'static str, bg: Hsla, fg: Hsla) -> Div {
    div().absolute().top(px(5.)).left(px(5.)).px(px(7.)).py(px(1.)).rounded_full().bg(bg).text_color(fg).text_size(TEXT_META).font_weight(FontWeight::SEMIBOLD).child(text)
}

fn pill(id: &'static str, text: impl Into<SharedString>, colors: Colors) -> Stateful<Div> {
    let text = text.into();
    div()
        .id(id)
        .flex_none()
        .px(px(11.))
        .py(px(5.))
        .rounded_full()
        .border_1()
        .border_color(colors.border)
        .text_size(TEXT_BODY)
        .cursor_pointer()
        .hover(|d| d.bg(colors.elev))
        .aria_label(text.clone())
        .child(text)
}

fn primary(id: &'static str, text: &'static str, can: bool, colors: Colors) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .px(px(13.))
        .py(px(6.))
        .rounded_full()
        .bg(colors.accent)
        .text_color(colors.onaccent)
        .text_size(TEXT_BODY)
        .font_weight(FontWeight::SEMIBOLD)
        .aria_label(text)
        .when(can, |d| d.cursor_pointer())
        .when(!can, |d| d.opacity(0.4))
        .child(text)
}

fn small(id: SharedString, text: &'static str, colors: Colors) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .px(px(7.))
        .py(px(2.))
        .rounded(RADIUS_CONTROL)
        .border_1()
        .border_color(colors.border)
        .text_size(TEXT_META)
        .cursor_pointer()
        .hover(|d| d.bg(colors.elev))
        .child(text)
}

/// "November: 123 of 614 photos": of those with a vector and a date.
fn in_play(when: &str, left: usize, all: usize) -> SharedString {
    format!("{when}: {} of the {} that can come up still in play", grouped(left), photos(all)).into()
}

/// One year or month: how many photos can come up here, and how many are still possible.
struct Bar {
    id: SharedString,
    label: SharedString,
    tip: SharedString,
    all: usize,
    left: usize,
    said: bool,
}

/// Grey behind: every photo that can come up here, against the fullest bar. Accent before it: the ones still
/// possible, against the fullest of those, so that forty photos show as well as forty thousand.
fn bars(bars: Vec<Bar>, colors: Colors, click: impl Fn(usize, &mut App) + Clone + 'static) -> impl IntoElement {
    let most = |f: fn(&Bar) -> usize| bars.iter().map(f).max().unwrap_or(0).max(1) as f32;
    let (all, left) = (most(|b| b.all), most(|b| b.left));
    div().flex().gap(px(2.)).children(bars.into_iter().enumerate().map(move |(i, b)| {
        let click = click.clone();
        let height = |n: usize, of: f32| if n == 0 { px(0.) } else { px((n as f32 / of * CHART_H).max(2.)) };
        let piece = |h, color| div().absolute().bottom_0().left_0().right_0().h(h).rounded_t(px(2.)).bg(color);
        div()
            .id(b.id)
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .gap(px(3.))
            .cursor_pointer()
            .tooltip(tip(b.tip))
            .on_click(move |_, _, cx| click(i, cx))
            .child(
                div()
                    .relative()
                    .h(px(CHART_H))
                    .child(piece(height(b.all, all), colors.elev))
                    .child(piece(height(b.left, left), colors.accent.opacity(0.85))),
            )
            .child(
                div()
                    .h(px(15.))
                    .text_size(TEXT_META)
                    .text_center()
                    .whitespace_nowrap()
                    .text_color(if b.said { colors.accent } else { colors.mute })
                    .when(b.said, |d| d.border_t_2().border_color(colors.accent))
                    .child(b.label),
            )
            .test_support()
    }))
}
