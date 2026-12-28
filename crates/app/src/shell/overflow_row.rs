//! One row of a fixed-height strip that never runs past its box: what does not fit goes into
//! a "…" menu. The shell's strips (title bar, command pill, bench) keep their height, so
//! their rows cannot wrap as a panel's do; the title bar's More ⋯ is the menu this follows.
//!
//! The row measures its children and chooses at layout time, against the width it was just
//! given, so there is no frame at the wrong width after a resize and no text width to guess.
//! What fits where is [`fit`], a pure function.

use gpui_kit::prelude::*;
use gpui_kit::{
    point, px, relative, AnyElement, App, AvailableSpace, Bounds, Element, ElementId, GlobalElementId, InspectorElementId,
    LayoutId, Pixels, Style, Window,
};

/// What a row of a given width shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Fit {
    /// The caption, which only repeats what is said elsewhere: the first to go.
    pub caption: bool,
    /// The picture strip: the last to go, once no button is left to move into the menu.
    pub strip: bool,
    /// How many of the buttons show, from the first; the rest are in the "…" menu, which
    /// shows only if there is a rest.
    pub items: usize,
}

/// What fits in `width`: everything; else without the caption; else with the last buttons in
/// the "…" menu (`more` wide); else without the strip too. The tail always shows, and so does
/// the menu when a button is in it. Every two neighbours are `gap` apart.
pub(crate) fn fit(width: f32, gap: f32, caption: f32, strip: f32, items: &[f32], more: f32, tail: f32) -> Fit {
    // Layout rounds to whole device pixels; a row that fits exactly must not lose a button.
    let width = width + 0.5;
    let buttons = |n: usize| items[..n].iter().map(|w| w + gap).sum::<f32>();
    let whole = strip + gap + buttons(items.len()) + tail;
    if caption + gap + whole <= width {
        return Fit { caption: true, strip: true, items: items.len() };
    }
    if whole <= width {
        return Fit { caption: false, strip: true, items: items.len() };
    }
    let with_menu = more + gap + tail;
    let show = strip + gap + with_menu <= width;
    let used = if show { strip + gap + with_menu } else { with_menu };
    if !show && buttons(items.len()) + tail <= width {
        return Fit { caption: false, strip: false, items: items.len() };
    }
    let n = (0..items.len()).rev().find(|&n| used + buttons(n) <= width).unwrap_or(0);
    Fit { caption: false, strip: show, items: n }
}

/// The "…" menu's trigger for the items from an index on.
type More = Box<dyn FnOnce(usize) -> AnyElement>;

/// The row, right-aligned in its box and centred vertically. See the module docs.
pub(crate) struct OverflowRow {
    pub gap: f32,
    pub caption: AnyElement,
    pub strip: AnyElement,
    pub items: Vec<AnyElement>,
    /// Builds the menu's trigger, which must be `more_w` wide, for the items not shown.
    pub more: Option<More>,
    pub more_w: f32,
    pub tail: AnyElement,
}

impl IntoElement for OverflowRow {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for OverflowRow {
    type RequestLayoutState = ();
    /// The children shown, in order.
    type PrepaintState = Vec<AnyElement>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Vec<AnyElement> {
        let mut measure = |e: &mut AnyElement| e.layout_as_root(AvailableSpace::min_size(), window, cx);
        let caption = measure(&mut self.caption);
        let strip = measure(&mut self.strip);
        let items: Vec<_> = self.items.iter_mut().map(&mut measure).collect();
        let tail = measure(&mut self.tail);
        let widths: Vec<f32> = items.iter().map(|s| f32::from(s.width)).collect();
        let fit = fit(
            f32::from(bounds.size.width),
            self.gap,
            f32::from(caption.width),
            f32::from(strip.width),
            &widths,
            self.more_w,
            f32::from(tail.width),
        );

        let mut shown = Vec::new();
        if fit.caption {
            shown.push((std::mem::replace(&mut self.caption, gpui_kit::Empty.into_any_element()), caption));
        }
        if fit.strip {
            shown.push((std::mem::replace(&mut self.strip, gpui_kit::Empty.into_any_element()), strip));
        }
        shown.extend(self.items.drain(..).zip(items).take(fit.items));
        if let Some(more) = self.more.take().filter(|_| fit.items < widths.len()) {
            let mut more = more(fit.items);
            let size = more.layout_as_root(AvailableSpace::min_size(), window, cx);
            shown.push((more, size));
        }
        shown.push((std::mem::replace(&mut self.tail, gpui_kit::Empty.into_any_element()), tail));

        let gaps = px(self.gap * (shown.len() - 1) as f32);
        let mut x = bounds.right() - gaps - shown.iter().map(|(_, s)| s.width).sum::<Pixels>();
        shown
            .into_iter()
            .map(|(mut e, size)| {
                e.prepaint_at(point(x, bounds.top() + (bounds.size.height - size.height) / 2.), window, cx);
                x += size.width + px(self.gap);
                e
            })
            .collect()
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        shown: &mut Vec<AnyElement>,
        window: &mut Window,
        cx: &mut App,
    ) {
        for e in shown {
            e.paint(window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Three 50 px buttons, a 40 px caption, a 60 px strip, a 20 px menu and tail, 10 px gaps.
    fn at(width: f32) -> (bool, bool, usize) {
        let f = fit(width, 10., 40., 60., &[50., 50., 50.], 20., 20.);
        (f.caption, f.strip, f.items)
    }

    #[test]
    fn the_caption_goes_first_then_the_last_buttons_then_the_strip() {
        assert_eq!(at(320.), (true, true, 3), "everything, exactly");
        assert_eq!(at(319.), (false, true, 3), "without the caption");
        assert_eq!(at(270.), (false, true, 3));
        assert_eq!(at(269.), (false, true, 2), "the last button makes room for the menu");
        assert_eq!(at(240.), (false, true, 2));
        assert_eq!(at(239.), (false, true, 1));
        assert_eq!(at(120.), (false, true, 0), "the strip and the menu");
        assert_eq!(at(119.), (false, false, 1), "no strip: the buttons have its room");
        assert_eq!(at(50.), (false, false, 0), "the menu and the tail are always there");
        assert_eq!(at(0.), (false, false, 0));
    }

    #[test]
    fn a_menu_is_never_made_for_buttons_that_fit_without_it() {
        // A wide strip: without it, the one button fits, and a menu in its place would not
        // save anything.
        let f = fit(80., 10., 40., 300., &[50.], 20., 20.);
        assert_eq!(f, Fit { caption: false, strip: false, items: 1 });
    }
}
