//! Finding photos (`docs/marking-and-finding.md`): the search box over the grid, the date
//! filter's dialog, and the words for what the Library is filtered by — the removable chips
//! and the empty grid say the same thing.
//!
//! The box holds what is being typed; the search itself is the scope's
//! (`LibraryScope::search`), so it combines with every other filter, goes when the filters are
//! cleared or the catalog switches, and runs on the storage runner with the rest of the query.

use crate::albums::rule::{DATE_FORMAT_ERROR, DATE_ORDER_ERROR};
use crate::model::{AppModel, AppModelEvent};
use crate::shell::command_pill::{storage_chip_label, FILTERS};
use crate::shell::state::{Lists, ScopeInfo, ShellState, StageView, Surface};
use crate::shell::style::Colors;
use crate::storage::{ui, CloseDialog};
use crate::view::RootView;
use chairphoto_core::app::CoreEvent;
use chairphoto_core::catalog::{normalize_date, CullingFilter, StorageTier};
use chairphoto_model::library::session::{LibraryScope, LibrarySession};
use gpui_kit::component::input::{Escape, Input, InputEvent, InputState};
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::*;
use gpui_kit::{div, px, AnyElement, Context, Entity, EventEmitter, SharedString, Subscription, Task, TestSupportExt as _, Window};
use std::rc::Rc;
use std::time::Duration;

/// How long the typing pauses before the search runs.
pub const SEARCH_DEBOUNCE: Duration = Duration::from_millis(200);

/// The search box's state, on the root view.
pub struct FindBox {
    pub input: Entity<InputState>,
    /// The scope's search the box last showed: a change that did not come from the box (a
    /// chip's ✕, a catalog switch) is written into it.
    seen: String,
    due: Option<Task<()>>,
    _subscriptions: [Subscription; 2],
}

impl FindBox {
    pub fn new(shell: &Entity<ShellState>, window: &mut Window, cx: &mut Context<RootView>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find photos"));
        let _subscriptions = [
            cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => this.search_soon(cx),
                InputEvent::PressEnter { .. } => {
                    this.search_now(cx);
                    this.focus_stage(window, cx);
                }
                _ => {}
            }),
            cx.observe_in(shell, window, |this, shell, window, cx| {
                let search = shell.read(cx).library.scope().search.clone();
                if search != this.find.seen {
                    this.find.seen = search;
                    this.show_search(window, cx);
                }
            }),
        ];
        FindBox { input, seen: String::new(), due: None, _subscriptions }
    }
}

impl RootView {
    fn typed_search(&self, cx: &Context<Self>) -> String {
        self.find.input.read(cx).value().trim().to_string()
    }

    /// Search once the typing pauses.
    fn search_soon(&mut self, cx: &mut Context<Self>) {
        if self.typed_search(cx) == self.find.seen {
            self.find.due = None;
            return;
        }
        let timer = cx.background_executor().timer(SEARCH_DEBOUNCE);
        self.find.due = Some(cx.spawn(async move |this, cx| {
            timer.await;
            this.update(cx, |this, cx| this.search_now(cx)).ok();
        }));
    }

    fn search_now(&mut self, cx: &mut Context<Self>) {
        self.find.due = None;
        let text = self.typed_search(cx);
        self.find.seen = text.clone();
        self.shell.update(cx, |s, cx| {
            if s.library.scope().search != text {
                s.update_scope(cx, |l| l.set_search(&text))
            }
        });
    }

    /// The box shows the scope's search, dropping what was typed and not yet searched for.
    pub(crate) fn show_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find.due = None;
        let seen = self.find.seen.clone();
        if self.typed_search(cx) != seen {
            self.find.input.update(cx, |i, cx| i.set_value(seen, window, cx));
        }
    }

    /// Ctrl+F: to the search box, where there is one (the Library's grid and loupe).
    pub(crate) fn find_photos(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let shell = self.shell.read(cx);
        let shown = shell.surface == Surface::Library && shell.stage_view() != StageView::Compare;
        if shown && self.cull.is_none() && self.stacks.is_none() {
            self.find.input.update(cx, |i, cx| i.focus(window, cx));
        }
    }

    pub(crate) fn render_search(&self, colors: Colors, cx: &Context<Self>) -> AnyElement {
        div()
            .id("photo-search-box")
            // The one part of the bar that gives way in a narrow window.
            .w(px(190.))
            .min_w(px(96.))
            .mr(px(6.))
            .tooltip(crate::shell::title_bar::tooltip("Search file names, titles, captions, places and tags (Ctrl+F)"))
            // Escape empties the box and goes back to the photos.
            .capture_action(cx.listener(|this, _: &Escape, window, cx| {
                this.find.input.update(cx, |i, cx| i.set_value("", window, cx));
                this.search_now(cx);
                this.focus_stage(window, cx);
                cx.stop_propagation();
            }))
            .child(
                Input::new(&self.find.input)
                    .id("photo-search")
                    .small()
                    .prefix(Icon::new(IconName::Search).size(px(12.)).text_color(colors.mute)),
            )
            .test_support()
            .into_any_element()
    }

    /// ＋ Filter → Date taken…
    pub(crate) fn open_date_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (model, shell) = (self.model.clone(), self.shell.clone());
        let view = cx.new(|cx| DateFilter::new(&model, shell, window, cx));
        let first = view.read(cx).from.clone();
        self.show_view_dialog("Date taken", 380., view, window, cx);
        // After the dialog, which takes the focus as it opens.
        first.update(cx, |i, cx| i.focus(window, cx));
    }
}

/// One removable filter: its chip's id and words, and how to take it off.
pub struct ScopePart {
    pub id: SharedString,
    pub text: String,
    pub clear: Rc<dyn Fn(&mut LibrarySession)>,
}

/// "3 stars or more".
pub fn stars_text(stars: i64) -> String {
    match stars {
        5 => "5 stars".into(),
        1 => "1 star or more".into(),
        n => format!("{n} stars or more"),
    }
}

/// "Taken 2025-07-18 to 2025-11-02"; `None` without a date.
pub fn dates_text(dates: &(Option<String>, Option<String>)) -> Option<String> {
    Some(match dates {
        (None, None) => return None,
        (Some(from), Some(to)) if from == to => format!("Taken {from}"),
        (Some(from), Some(to)) => format!("Taken {from} to {to}"),
        (Some(from), None) => format!("Taken {from} or later"),
        (None, Some(to)) => format!("Taken {to} or earlier"),
    })
}

/// The scope's removable parts, in the order of their chips.
pub fn scope_parts(scope: &LibraryScope, info: &ScopeInfo, lists: &Lists) -> Vec<ScopePart> {
    let mut parts = Vec::new();
    let mut add = |id: String, text: String, clear: Rc<dyn Fn(&mut LibrarySession)>| {
        parts.push(ScopePart { id: id.into(), text, clear })
    };
    let name = |n: &Option<String>| n.clone().unwrap_or_else(|| "…".into());
    if !scope.search.is_empty() {
        add("chip-search".into(), format!("Search: {}", scope.search), Rc::new(|l| l.set_search("")));
    }
    if scope.min_rating > 0 {
        add("chip-stars".into(), stars_text(scope.min_rating), Rc::new(|l| l.set_min_rating(0)));
    }
    if let Some(text) = dates_text(&scope.dates) {
        add("chip-dates".into(), text, Rc::new(|l| l.set_dates(None, None)));
    }
    if scope.tag_id.is_some() {
        add("chip-tag".into(), format!("Tag: {}", name(&info.tag_name)), Rc::new(|l| l.select_tag(None)));
    }
    if scope.album_id.is_some() {
        add("chip-album".into(), format!("Album: {}", name(&info.album_name)), Rc::new(|l| l.select_album(None)));
    }
    if scope.smart_album_id.is_some() {
        let text = format!("Smart album: {}", name(&info.smart_album_name));
        add("chip-smart-album".into(), text, Rc::new(|l| l.select_smart_album(None)));
    }
    if let Some(batch) = &scope.batch {
        let text = format!("Batch: {}", crate::shell::title_bar::batch_label(batch));
        add("chip-batch".into(), text, Rc::new(|l| l.select_batch(None)));
    }
    if let Some(ids) = &scope.only {
        let text = format!("Found: {}", crate::shell::mark_history::photos(ids.len()));
        add("chip-only".into(), text, Rc::new(|l| l.select_only(None)));
    }
    for key in &scope.facets {
        let text = lists.facets.iter().find(|f| &f.key == key).map_or(key.clone(), |f| f.label.clone());
        let facet = key.clone();
        add(format!("chip-facet-{key}"), text, Rc::new(move |l| l.toggle_facet(&facet)));
    }
    if let Some(camera) = &scope.camera {
        add("chip-camera".into(), format!("Camera: {camera}"), Rc::new(|l| l.set_camera(None)));
    }
    if let Some(lens) = &scope.lens {
        add("chip-lens".into(), format!("Lens: {lens}"), Rc::new(|l| l.set_lens(None)));
    }
    if let Some(label) = storage_chip_label(scope.storage_tier) {
        add("chip-storage".into(), label.into(), Rc::new(|l| l.set_storage_tier(StorageTier::All)));
    }
    parts
}

/// What an empty grid says: everything it was asked for, the bar's buttons and dots included.
pub fn empty_message(scope: &LibraryScope, info: &ScopeInfo, lists: &Lists) -> String {
    let mut asked: Vec<String> = scope_parts(scope, info, lists).into_iter().map(|p| p.text).collect();
    if scope.storage_tier == StorageTier::Nas && asked.len() == 1 && scope.labels.is_empty() && scope.filter == CullingFilter::All {
        return "No NAS-only photos yet. Older photos move here when offloaded — set a day count in \
                Preferences → Storage → Local / NAS tiering, or click “Offload older now”."
            .into();
    }
    if let Some((_, label)) = FILTERS.iter().find(|(f, _)| *f == scope.filter && *f != CullingFilter::All) {
        asked.push(label.to_string());
    }
    if !scope.labels.is_empty() {
        let names: Vec<&str> = scope.labels.iter().map(|l| if l.is_empty() { "No" } else { l.as_str() }).collect();
        asked.push(format!("{} label", names.join(" or ")));
    }
    if asked.is_empty() {
        return "No photos. Scan a folder to begin.".into();
    }
    let hint = if scope.search.is_empty() {
        "."
    } else {
        ". Search looks in file names, titles, captions, places and tags, and every word must be found."
    };
    format!("No photos match {}{hint}", asked.join(" · "))
}

/// The date filter's dialog: a first and a last day, either of which may be left empty.
pub struct DateFilter {
    shell: Entity<ShellState>,
    pub from: Entity<InputState>,
    pub to: Entity<InputState>,
    pub error: Option<&'static str>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<CloseDialog> for DateFilter {}

impl DateFilter {
    fn new(model: &Entity<AppModel>, shell: Entity<ShellState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (from, to) = shell.read(cx).library.scope().dates.clone();
        let mut field = |value: Option<String>, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::new(window, cx).placeholder("YYYY-MM-DD").default_value(value.unwrap_or_default()))
        };
        let (from, to) = (field(from, cx), field(to, cx));
        let mut _subscriptions: Vec<Subscription> = [&from, &to]
            .map(|input| {
                cx.subscribe(input, |this: &mut Self, _, event: &InputEvent, cx| match event {
                    InputEvent::Change => {
                        this.error = None;
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => this.apply(cx),
                    _ => {}
                })
            })
            .into();
        // The scope it was opened over is gone.
        _subscriptions.push(cx.subscribe(model, |_, _, event: &AppModelEvent, cx| {
            if matches!(event, AppModelEvent::Core(CoreEvent::CatalogSwitched(_))) {
                cx.emit(CloseDialog);
            }
        }));
        DateFilter { shell, from, to, error: None, _subscriptions }
    }

    /// The two days as typed, or what is wrong with them.
    fn dates(&self, cx: &Context<Self>) -> Result<(Option<String>, Option<String>), &'static str> {
        let day = |input: &Entity<InputState>| match input.read(cx).value().trim() {
            "" => Ok(None),
            typed => normalize_date(typed).map(Some).ok_or(DATE_FORMAT_ERROR),
        };
        let (from, to) = (day(&self.from)?, day(&self.to)?);
        match (&from, &to) {
            (Some(from), Some(to)) if from > to => Err(DATE_ORDER_ERROR),
            _ => Ok((from, to)),
        }
    }

    pub fn apply(&mut self, cx: &mut Context<Self>) {
        match self.dates(cx) {
            Ok((from, to)) => {
                self.shell.update(cx, |s, cx| s.update_scope(cx, |l| l.set_dates(from, to)));
                cx.emit(CloseDialog);
            }
            Err(e) => self.error = Some(e),
        }
        cx.notify();
    }
}

impl Render for DateFilter {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = Colors::get(cx);
        let field = |label: &'static str, id: &'static str, input: &Entity<InputState>| {
            div().flex().flex_col().flex_1().gap(px(4.)).child(ui::label(label, colors)).child(Input::new(input).id(id))
        };
        ui::body()
            .id("date-filter")
            .child(
                div()
                    .flex()
                    .gap(px(10.))
                    .child(field("First day", "date-from", &self.from))
                    .child(field("Last day", "date-to", &self.to)),
            )
            .child(ui::sub("Both days are included. Leave one empty for no limit on that side.", colors))
            .children(self.error.map(|e| ui::error("date-error", e, colors)))
            .child(
                ui::row()
                    .child(ui::clickable(
                        ui::chip("date-cancel", "Cancel", true, colors),
                        true,
                        cx.listener(|_, _, _, cx| cx.emit(CloseDialog)),
                    ))
                    .child(ui::clickable(
                        ui::primary("date-apply", "Show photos", true, colors),
                        true,
                        cx.listener(|this, _, _, cx| this.apply(cx)),
                    )),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chairphoto_model::library::session::default_scope;

    fn message(scope: &LibraryScope) -> String {
        empty_message(scope, &ScopeInfo::default(), &Lists::default())
    }

    #[test]
    fn the_empty_grid_says_what_was_asked_for() {
        let mut scope = default_scope();
        assert_eq!(message(&scope), "No photos. Scan a folder to begin.");
        // The sort is not a filter.
        scope.sort = chairphoto_core::catalog::PhotoSort::SharpnessAsc;
        assert_eq!(message(&scope), "No photos. Scan a folder to begin.");
        scope.labels = vec!["Red".into(), String::new()];
        assert_eq!(message(&scope), "No photos match Red or No label.");
        scope.labels.clear();
        scope.filter = CullingFilter::Pick;
        scope.min_rating = 3;
        scope.dates = (Some("2025-07-18".into()), Some("2025-07-18".into()));
        assert_eq!(message(&scope), "No photos match 3 stars or more · Taken 2025-07-18 · Picks.");
        scope = default_scope();
        scope.search = "owl".into();
        assert!(message(&scope).starts_with("No photos match Search: owl. Search looks in"));
        scope = default_scope();
        scope.only = Some([4, 9].into());
        assert_eq!(message(&scope), "No photos match Found: 2 photos.");
        scope = default_scope();
        scope.storage_tier = StorageTier::Nas;
        assert!(message(&scope).starts_with("No NAS-only photos yet."));
        scope.search = "owl".into();
        assert!(message(&scope).starts_with("No photos match Search: owl · NAS only."));
    }

    #[test]
    fn stars_and_dates_read_as_words() {
        assert_eq!([1, 3, 5].map(stars_text), ["1 star or more", "3 stars or more", "5 stars"]);
        let day = |s: &str| Some(s.to_string());
        assert_eq!(dates_text(&(None, None)), None);
        assert_eq!(dates_text(&(day("2025-01-01"), None)).unwrap(), "Taken 2025-01-01 or later");
        assert_eq!(dates_text(&(None, day("2025-01-01"))).unwrap(), "Taken 2025-01-01 or earlier");
        assert_eq!(dates_text(&(day("2025-01-01"), day("2025-02-01"))).unwrap(), "Taken 2025-01-01 to 2025-02-01");
    }
}
