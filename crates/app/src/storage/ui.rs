//! The small pieces the storage dialogs share, after App.css's modal classes: `.chip`,
//! `.chip-danger`, `.scan-btn`, `.modal-sub`, `.modal-error`, `.term-note`, `.panel-empty`.

use crate::shell::style::{Colors, RADIUS_PANEL, TEXT_BODY, TEXT_META};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::Sizable as _;
use gpui_kit::prelude::*;
use gpui_kit::{div, px, AnyElement, Div, FontWeight, SharedString, Stateful, TestSupportExt as _};

/// `.chip`: a small bordered button. Disabled chips are dimmed and take no clicks (the
/// caller adds `on_click` only when enabled — see [`clickable`]).
pub fn chip(id: impl Into<SharedString>, label: impl Into<SharedString>, enabled: bool, colors: Colors) -> Stateful<Div> {
    chip_with(id, label.into(), enabled, colors)
}

/// A [`chip`] no wider than its container, its label cut with an ellipsis where it does not
/// fit (a long LUT file name in the Darkroom rail, #180). The caller adds a tooltip with the
/// whole name.
pub fn truncating_chip(id: impl Into<SharedString>, label: impl Into<SharedString>, enabled: bool, colors: Colors) -> Stateful<Div> {
    chip_with(id, div().min_w_0().truncate().child(label.into()), enabled, colors).max_w_full().min_w_0()
}

/// A [`chip`] showing a 13 px icon instead of a label — the app's stroke-icon size — for a
/// glyph the UI font lacks (the loupe's ↺ / ↻ fell back to a font that drew them tiny, #172).
/// `label` names it for assistive tech and tests.
pub fn icon_chip(
    id: impl Into<SharedString>,
    icon: impl gpui_kit::component::IconNamed,
    label: impl Into<SharedString>,
    enabled: bool,
    colors: Colors,
) -> Stateful<Div> {
    chip_with(id, gpui_kit::component::Icon::new(icon).size(px(13.)), enabled, colors).aria_label(label)
}

/// A findable 13 px icon alone, for a layout assertion that it draws at normal size — not a
/// UI-font fallback's tiny mark (←/→, #197; ↺/↻, #172).
pub fn sized_icon(id: impl Into<SharedString>, icon: impl gpui_kit::component::IconNamed) -> AnyElement {
    div().id(id.into()).child(gpui_kit::component::Icon::new(icon).size(px(13.))).test_support().into_any_element()
}

/// An icon beside text, at the app's 13 px stroke-icon size — icon first, or after `text` when
/// `after` — for a label whose glyph the embedded UI font lacks and a fallback font drew tiny
/// (←/→, #197). [`icon_chip`] is for a chip with no text of its own (the loupe's rotate chips,
/// #172).
pub fn icon_label(icon: impl gpui_kit::component::IconNamed, after: bool, text: impl Into<SharedString>) -> Div {
    let icon_el = gpui_kit::component::Icon::new(icon).size(px(13.));
    let row = div().flex().items_center().gap(px(4.));
    if after { row.child(text.into()).child(icon_el) } else { row.child(icon_el).child(text.into()) }
}

/// A [`chip`] pairing [`icon_label`] — e.g. "← Prev" read as [left-arrow icon] Prev — for a
/// chip whose label the UI font cannot draw at full size (#197).
pub fn icon_label_chip(
    id: impl Into<SharedString>,
    icon: impl gpui_kit::component::IconNamed,
    after: bool,
    text: impl Into<SharedString>,
    enabled: bool,
    colors: Colors,
) -> Stateful<Div> {
    chip_with(id, icon_label(icon, after, text), enabled, colors)
}

/// A chip around any element, for a caller that needs a child [`chip`]/[`icon_label`] cannot
/// build alone — e.g. a composite whose icon also needs its own id (the duel's "This one"
/// buttons, #197, tag their arrow for a layout assertion that it is the icon, not the label).
pub(crate) fn chip_with(id: impl Into<SharedString>, child: impl IntoElement, enabled: bool, colors: Colors) -> Stateful<Div> {
    div()
        .id(id.into())
        .flex()
        .flex_none()
        .items_center()
        .h(px(24.))
        .px(px(10.))
        .border_1()
        .border_color(colors.border)
        .rounded_full()
        .text_size(TEXT_BODY)
        .text_color(colors.dim)
        .child(child)
        .when(enabled, |b| b.cursor_pointer().hover(|s| s.border_color(colors.dim).text_color(colors.txt)))
        .when(!enabled, |b| b.opacity(0.4))
}

/// `.chip-danger` / `.trash-danger`.
pub fn danger_chip(id: impl Into<SharedString>, label: impl Into<SharedString>, enabled: bool, colors: Colors) -> Stateful<Div> {
    chip(id, label, enabled, colors).text_color(colors.danger).border_color(colors.danger)
}

/// `.scan-btn`: the dialog's primary action.
pub fn primary(id: impl Into<SharedString>, label: impl Into<SharedString>, enabled: bool, colors: Colors) -> Stateful<Div> {
    div()
        .id(id.into())
        .flex()
        .flex_none()
        .items_center()
        .h(px(28.))
        .px(px(14.))
        .rounded(RADIUS_PANEL)
        .bg(colors.accent)
        .text_color(colors.onaccent)
        .text_size(TEXT_BODY)
        .font_weight(FontWeight::SEMIBOLD)
        .child(label.into())
        .when(enabled, |b| b.cursor_pointer())
        .when(!enabled, |b| b.opacity(0.4))
}

/// Attach `on_click` only when `enabled`, and make the element findable in tests.
pub fn clickable(
    el: Stateful<Div>,
    enabled: bool,
    f: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    let el = if enabled { el.on_click(f) } else { el };
    el.test_support().into_any_element()
}

/// `.modal-sub`.
pub fn sub(text: impl Into<SharedString>, colors: Colors) -> Div {
    div().text_size(TEXT_BODY).text_color(colors.dim).child(text.into())
}

/// `.modal-error`.
pub fn error(id: &'static str, text: impl Into<SharedString>, colors: Colors) -> AnyElement {
    div().id(id).text_size(TEXT_BODY).text_color(colors.danger).child(text.into()).test_support().into_any_element()
}

/// `.field > label`.
pub fn label(text: impl Into<SharedString>, colors: Colors) -> Div {
    div().text_size(TEXT_META).text_color(colors.mute).child(text.into())
}

/// `.panel-empty`.
pub fn empty(id: &'static str, text: impl Into<SharedString>, colors: Colors) -> AnyElement {
    div().id(id).py(px(12.)).text_size(TEXT_BODY).text_color(colors.mute).child(text.into()).test_support().into_any_element()
}

/// `.term-export`'s 12 px: the label size of React's checkbox rows (`<label><input
/// type="checkbox">…`). Preferences' own rows inherit the 13 px body text instead.
pub const CHECKBOX_TEXT: f32 = 12.5; // TEXT_BODY

/// A labelled checkbox at body-text size. gpui-component's default (`Medium`) sets the label
/// in `text_base`, 16 px, far above the 11.5–13 px text around it (#180); `small` keeps the
/// box near a native one and the label is set to [`CHECKBOX_TEXT`] (a caller may override it
/// with `text_size`).
pub fn checkbox(id: impl Into<gpui_kit::ElementId>, label: impl Into<SharedString>) -> Checkbox {
    Checkbox::new(id).small().label(label.into()).text_size(px(CHECKBOX_TEXT))
}

/// A row of controls.
pub fn row() -> Div {
    div().flex().flex_row().flex_wrap().items_center().gap(px(8.))
}

/// The body column every dialog renders into.
pub fn body() -> Div {
    div().flex().flex_col().gap(px(10.)).w_full()
}

/// "1 photo" / "3 photos".
pub fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// A destructive confirm: gpui-component's `AlertDialog` through a oneshot (shell-apis.md
/// § 5). `true` only for the OK button; Cancel, Escape or a dismissal is `false` (a dropped
/// sender reads as `Err`, which callers treat as `false`).
pub fn confirm(
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
    title: SharedString,
    body: SharedString,
    ok_text: &'static str,
) -> futures::channel::oneshot::Receiver<bool> {
    use gpui_kit::component::button::ButtonVariant;
    use gpui_kit::component::WindowExt as _;
    use std::cell::RefCell;
    use std::rc::Rc;
    let (tx, rx) = futures::channel::oneshot::channel();
    let tx = Rc::new(RefCell::new(Some(tx)));
    window.open_alert_dialog(cx, move |alert, _, _| {
        let (ok, cancel) = (tx.clone(), tx.clone());
        alert
            .title(title.clone())
            .description(body.clone())
            .confirm()
            .ok_text(ok_text)
            .ok_variant(ButtonVariant::Danger)
            .on_ok(move |_, _, _| {
                if let Some(t) = ok.borrow_mut().take() {
                    let _ = t.send(true);
                }
                true
            })
            .on_cancel(move |_, _, _| {
                if let Some(t) = cancel.borrow_mut().take() {
                    let _ = t.send(false);
                }
                true
            })
    });
    rx
}
