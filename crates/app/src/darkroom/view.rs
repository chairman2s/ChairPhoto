//! [`DarkroomView`]: the Darkroom on the stage — DarkroomView.tsx's bar, stage, tone strip,
//! actions and filmstrip, and EditControls.tsx's EditStage (fit, wheel zoom toward the cursor,
//! drag to pan, "Fit NN%", Esc), ToneRail (white balance relative or Kelvin, tone, colour) and
//! EffectsRail (Color/B&W, fade, vignette, grain, split toning, LUT). It draws what the
//! [`Darkroom`] holds and turns input into [`Control`] changes; it owns only presentation
//! state (zoom, drags, the split-toning fold).
//!
//! Keys (the view's focus, not while a text field has it): ← / → step the filmstrip (no
//! wrap, ignored with modifiers), Esc fits the stage, Enter zooms to the crop, Ctrl+S saves
//! now (even in a field), Ctrl+Z undoes, Ctrl+Shift+Z / Ctrl+Y redo.
//!
//! The rails of #112 (`rails`): the version shelf and cover on the bar; History, Presets,
//! Lens and Crop & Rotate on the right rail; the crop box, perspective quad and level line
//! over the frame; the proof sheet and duel (`crate::loupe`) over the whole view.

use crate::shell::style::{RADIUS_CONTROL, RADIUS_PANEL, TEXT_BODY, TEXT_META};
use super::session::{Darkroom, DeleteOld, Sharpening};
use super::stage::FrameTier;
use crate::image_store::ImageState;
use crate::shell::style::Colors;
use crate::storage::ui::{chip, clickable, icon_label_chip, truncating_chip};
use crate::loupe::zoom::fitted;
use chairphoto_core::catalog::Photo;
use chairphoto_core::develop_source::Sharpen;
use chairphoto_core::image_pool::ImageKind;
use chairphoto_model::darkroom::controls::{
    self as ctl, EffectKey, SliderDef, SplitKey, ToneKey, COLOR_SLIDERS, EFFECT_SLIDERS, SPLIT_SLIDERS, TONE_SLIDERS,
};
use chairphoto_model::darkroom::develop_source::{BadgeTone, SourceBadge};
use chairphoto_model::darkroom::filmstrip::{step_target, KeyTarget, STRIP_LAYOUT};
use chairphoto_model::darkroom::kelvin::{kelvin_to_slider, KelvinContext, WbShown, KELVIN_TINT_RANGE, SLIDER_STEPS};
use chairphoto_model::darkroom::tone_strip::{self, ZONE_COUNT, ZONE_FILLS, ZONE_LABELS};
use chairphoto_model::editing::{bw_filters, sharpening, with_sharpening, VersionEdit};
use gpui_kit::assets::IconName;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::prelude::*;
use gpui_kit::{
    canvas, div, img, px, rgb, AnyElement, Bounds, Context, Entity, FocusHandle, FontWeight, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, ObjectFit, PathPromptOptions, Pixels, ScrollDelta, ScrollHandle, ScrollWheelEvent,
    SharedString, Subscription, TestSupportExt as _, Window,
};
use std::cell::Cell;
use std::rc::Rc;

mod rails;
pub use rails::Overlay;

// --- controls ------------------------------------------------------------------------------

/// The Sharpening slider's right end, and where new edits start.
const AUTOMATIC: f64 = Sharpen::AUTOMATIC.amount as f64;

/// A slider on the rails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Tone(ToneKey),
    /// Relative white balance.
    WbTemp,
    WbTint,
    /// Kelvin white balance: the log slider position (0..SLIDER_STEPS) and the tint.
    KelvinTemp,
    KelvinTint,
    /// Capture sharpening, in percent of the automatic amount.
    Sharpening,
    Effect(EffectKey),
    Split(SplitKey),
    LutAmount,
}

/// A slider row's double-click. Heard before the slider is: its knob keeps every press to itself,
/// and its track would put the value under the mouse after the reset. So the slider never gets the
/// second press, and a hand that moves during it drags nothing.
pub(super) fn on_double_click<'a, F: Fn(&mut DarkroomView, &mut Context<DarkroomView>) + 'static>(
    cx: &'a Context<DarkroomView>,
    reset: F,
) -> impl Fn(&MouseDownEvent, &mut Window, &mut gpui_kit::App) + 'static + use<'a, F> {
    cx.listener(move |this, e: &MouseDownEvent, _, cx| {
        if e.button == MouseButton::Left && e.click_count >= 2 {
            reset(this, cx);
            cx.stop_propagation();
        }
    })
}

impl Control {
    /// Every slider, in rail order.
    pub fn all() -> Vec<Control> {
        let mut v = vec![Control::WbTemp, Control::WbTint, Control::KelvinTemp, Control::KelvinTint];
        v.extend(TONE_SLIDERS.iter().chain(&COLOR_SLIDERS).map(|d| Control::Tone(d.key)));
        v.push(Control::Sharpening);
        v.extend(EFFECT_SLIDERS.iter().map(|d| Control::Effect(d.key)));
        v.extend(SPLIT_SLIDERS.iter().map(|d| Control::Split(d.key)));
        v.push(Control::LutAmount);
        v
    }

    /// `(label, min, max, step)`.
    pub fn def(self) -> (&'static str, f64, f64, f64) {
        fn of<K: PartialEq + Copy>(defs: &[SliderDef<K>], k: K) -> (&'static str, f64, f64, f64) {
            let d = defs.iter().find(|d| d.key == k).expect("a defined slider");
            (d.label, d.min, d.max, d.step)
        }
        match self {
            Control::Tone(k) => {
                let all: Vec<SliderDef<ToneKey>> = TONE_SLIDERS.iter().chain(&COLOR_SLIDERS).copied().collect();
                of(&all, k)
            }
            Control::WbTemp => ("Temperature", -1.0, 1.0, 0.05),
            Control::WbTint => ("Tint", -1.0, 1.0, 0.05),
            Control::KelvinTemp => ("Temperature", 0.0, SLIDER_STEPS, 1.0),
            Control::KelvinTint => ("Tint", -KELVIN_TINT_RANGE, KELVIN_TINT_RANGE, 1.0),
            Control::Sharpening => ("Sharpening", 0.0, AUTOMATIC, 1.0),
            Control::Effect(k) => of(&EFFECT_SLIDERS, k),
            Control::Split(k) => of(&SPLIT_SLIDERS, k),
            Control::LutAmount => ("LUT amount", 0.0, 1.0, 0.05),
        }
    }

    /// The element id of the slider row.
    pub fn id(self) -> SharedString {
        match self {
            Control::Tone(k) => format!("dk-{}", k.key()),
            Control::WbTemp => "dk-wb-temp".into(),
            Control::WbTint => "dk-wb-tint".into(),
            Control::KelvinTemp => "dk-kelvin".into(),
            Control::KelvinTint => "dk-kelvin-tint".into(),
            Control::Sharpening => "dk-sharpening".into(),
            Control::Effect(k) => format!("dk-{}", k.key()),
            Control::Split(k) => format!("dk-split-{}", k.key()),
            Control::LutAmount => "dk-lut-amount".into(),
        }
        .into()
    }

    /// The slider's value for `working`.
    pub fn value(self, working: &VersionEdit, kelvin: Option<&KelvinContext>) -> f64 {
        let wb = ctl::wb_of(&ctl::tone_of(working));
        match self {
            Control::Tone(k) => ctl::tone_value(&ctl::tone_of(working), k),
            Control::WbTemp => wb.temp.num_or(0.0),
            Control::WbTint => wb.tint.num_or(0.0),
            Control::KelvinTemp | Control::KelvinTint => match ctl::wb_shown_for(working, kelvin) {
                WbShown::Kelvin { kelvin, tint } => {
                    if self == Control::KelvinTemp {
                        kelvin_to_slider(kelvin)
                    } else {
                        tint
                    }
                }
                WbShown::Relative => 0.0,
            },
            // An edit on no engine yet will be engine 3's when the slider is there.
            Control::Sharpening => sharpening(working).map_or(AUTOMATIC, f64::from),
            Control::Effect(k) => ctl::effect_value(&ctl::look_of(working), k),
            Control::Split(k) => ctl::split_value(&ctl::look_of(working), k),
            Control::LutAmount => ctl::look_of(working).lut.value().map_or(1.0, |l| l.amount),
        }
    }

    /// The record after the slider moved to `v`.
    pub fn apply(self, working: &VersionEdit, kelvin: Option<&KelvinContext>, v: f64) -> VersionEdit {
        match self {
            Control::Tone(k) => ctl::set_tone_key(working, k, v),
            Control::WbTemp => ctl::set_wb_relative(working, false, v),
            Control::WbTint => ctl::set_wb_relative(working, true, v),
            Control::KelvinTemp => ctl::set_kelvin_slider(working, kelvin, v),
            Control::KelvinTint => ctl::set_kelvin_tint(working, kelvin, v),
            // `Darkroom::set_sharpening` puts an edit on its engine first.
            Control::Sharpening => with_sharpening(working, v as u8),
            Control::Effect(k) => ctl::set_effect(working, k, v),
            Control::Split(k) => ctl::set_split(working, k, v),
            Control::LutAmount => ctl::set_lut_amount(working, v),
        }
    }

    /// A double-click: the slider's reset, or `None` (the hue sliders keep their value).
    pub fn reset(self, working: &VersionEdit, kelvin: Option<&KelvinContext>) -> Option<VersionEdit> {
        Some(match self {
            Control::KelvinTemp | Control::KelvinTint => ctl::wb_as_shot(working),
            Control::Sharpening => with_sharpening(working, AUTOMATIC as u8),
            Control::Effect(k) => ctl::set_effect(working, k, k.reset_value()),
            Control::Split(k) if k.is_hue() => return None,
            Control::LutAmount => ctl::set_lut_amount(working, 1.0),
            other => other.apply(working, kelvin, 0.0),
        })
    }

    /// The value text beside the label (`toFixed(2)`, Kelvin in K, hues in degrees, a
    /// signed whole tint).
    pub fn label_value(self, v: f64, working: &VersionEdit, kelvin: Option<&KelvinContext>) -> String {
        use chairphoto_model::js_compat::{round, to_fixed};
        match self {
            Control::KelvinTemp => match ctl::wb_shown_for(working, kelvin) {
                WbShown::Kelvin { kelvin, .. } => format!("{} K", round(kelvin)),
                WbShown::Relative => String::new(),
            },
            Control::Sharpening if v == 0.0 => "0 (off)".into(),
            Control::Sharpening if v == AUTOMATIC => "100 (automatic)".into(),
            Control::Sharpening => to_fixed(v, 0),
            Control::KelvinTint => format!("{}{}", if v >= 0.0 { "+" } else { "−" }, to_fixed(v.abs(), 0)),
            Control::Split(k) if k.is_hue() => format!("{}°", round(v)),
            _ => to_fixed(v, 2),
        }
    }
}

/// A slider position as the HTML range input reported it: snapped to the step from the
/// minimum, clamped, and spelled with the step's decimals (so 3 × 0.05 is 0.15, not
/// 0.15000000000000002 — the record is written as the user would read it).
pub fn snap(v: f64, min: f64, max: f64, step: f64) -> f64 {
    let decimals = format!("{step}").split_once('.').map_or(0, |(_, f)| f.len()) as i32;
    let k = 10f64.powi(decimals);
    let snapped = min + ((v - min) / step).round() * step;
    (snapped.clamp(min, max) * k).round() / k
}

// --- the stage view ------------------------------------------------------------------------

/// The stage's zoom and pan (EditStage's `view`): `scale` 1–8 over the fitted frame, `tx`/`ty`
/// its offset in pixels from centred.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StageView {
    pub scale: f64,
    pub tx: f64,
    pub ty: f64,
}

impl StageView {
    pub const FIT: StageView = StageView { scale: 1.0, tx: 0.0, ty: 0.0 };
    pub const MAX_SCALE: f64 = 8.0;

    /// One wheel notch toward `(cx, cy)` (pixels from the stage's centre): ×1.15 in, ÷1.15
    /// out, 1–8×, the point under the cursor staying put; back at 1× it is the fit.
    pub fn zoomed(self, zoom_in: bool, cx: f64, cy: f64) -> StageView {
        let next = (self.scale * if zoom_in { 1.15 } else { 1.0 / 1.15 }).clamp(1.0, Self::MAX_SCALE);
        if next <= 1.001 {
            return StageView::FIT;
        }
        StageView {
            scale: next,
            tx: cx - (next / self.scale) * (cx - self.tx),
            ty: cy - (next / self.scale) * (cy - self.ty),
        }
    }

    /// The picture's rectangle `(x, y, w, h)` in a `sw × sh` stage: fitted (contain),
    /// scaled, centred, offset.
    pub fn image_rect(self, sw: f64, sh: f64, iw: f64, ih: f64) -> (f64, f64, f64, f64) {
        if iw <= 0.0 || ih <= 0.0 || sw <= 0.0 || sh <= 0.0 {
            return (0.0, 0.0, sw.max(0.0), sh.max(0.0));
        }
        let fit = (sw / iw).min(sh / ih);
        let (w, h) = (iw * fit * self.scale, ih * fit * self.scale);
        ((sw - w) / 2.0 + self.tx, (sh - h) / 2.0 + self.ty, w, h)
    }

    pub fn is_fit(self) -> bool {
        self.scale <= 1.001
    }

    /// "Fit NN%".
    pub fn fit_label(self) -> String {
        format!("Fit {}%", chairphoto_model::js_compat::round(self.scale * 100.0))
    }
}

/// A drag in progress on the view.
#[derive(Clone, Debug)]
enum Drag {
    /// Panning the zoomed stage: where the pointer started and the offset then.
    Pan { x: f64, y: f64, tx: f64, ty: f64 },
    /// A tone-strip zone: which, where the pointer started, the zones then.
    Zone { zone: usize, y: f64, zones: Option<Vec<f64>> },
    /// The crop body: where the pointer started and the crop then.
    CropMove { x: f64, y: f64, start: chairphoto_model::editing::Crop },
    /// A crop corner, the opposite one fixed.
    CropCorner { anchor: (f64, f64) },
    /// A perspective handle.
    Quad(chairphoto_model::editing::QuadCorner),
    /// The level line, in fit-frame pixels.
    Level { x0: f64, y0: f64, x1: f64, y1: f64 },
}

/// The Darkroom view. See the module docs.
pub struct DarkroomView {
    darkroom: Entity<Darkroom>,
    focus: FocusHandle,
    sliders: Vec<(Control, Entity<SliderState>)>,
    view: StageView,
    drag: Option<Drag>,
    show_split: bool,
    stage_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// The open (`OpenPhoto::seq`) the zoom and the overlays belong to: another open — another
    /// photo, or the same one opened again (from another catalog identity, say) — starts at
    /// fit with the proof sheet or duel closed.
    view_open: Option<u64>,
    rails: rails::RailsState,
    /// The filmstrip's scroll position.
    strip_scroll: ScrollHandle,
    /// The open (`OpenPhoto::seq`) the strip was last centred on, and the strip width that
    /// centring used ([`Self::centre_strip`]).
    strip_centred: Option<(u64, f32)>,
    /// Consecutive [`Self::centre_strip`] calls that found the strip column at zero width,
    /// for the current `(seq, viewport)` latch. Bounded by [`STRIP_ZERO_WIDTH_RETRIES`] so a
    /// column that never gets a width (narrower than the right rail, or hidden) does not ask
    /// for a fresh frame forever (#191 N2).
    strip_zero_width_retries: u32,
    _subscriptions: Vec<Subscription>,
}

/// How many times [`DarkroomView::centre_strip`] retries a zero-width strip before giving
/// up until something else changes `viewport` (a resize, most likely) — enough frames for
/// the usual one-or-two-frame layout settle, not so many that a column stuck at zero width
/// redraws for long.
const STRIP_ZERO_WIDTH_RETRIES: u32 = 3;

impl DarkroomView {
    pub fn new(darkroom: Entity<Darkroom>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut subs = vec![cx.observe_in(&darkroom, window, |this, darkroom, window, cx| {
            let open = darkroom.read(cx).open.as_ref().map(|o| o.seq);
            if open != this.view_open {
                this.view_open = open;
                this.view = StageView::FIT;
                this.photo_changed(window, cx);
            }
            this.sync_preset_renders(cx);
            cx.notify()
        })];
        subs.push(cx.subscribe(&darkroom, |this, _, event: &super::session::DarkroomEvent, cx| this.on_darkroom_event(event, cx)));
        let mut sliders = Vec::new();
        for control in Control::all() {
            let (_, min, max, step) = control.def();
            let state = cx.new(|_| SliderState::new().min(min as f32).max(max as f32).step(step as f32).default_value(0.0));
            subs.push(cx.subscribe_in(&state, window, move |this, _, event: &SliderEvent, _, cx| {
                if let SliderEvent::Change(v) = event {
                    this.set_control(control, v.start() as f64, cx);
                }
            }));
            sliders.push((control, state));
        }
        let (rails, rail_subs) = rails::RailsState::new(window, cx);
        subs.extend(rail_subs);
        DarkroomView {
            darkroom,
            focus: cx.focus_handle(),
            sliders,
            view: StageView::FIT,
            drag: None,
            show_split: false,
            stage_bounds: Rc::default(),
            view_open: None,
            rails,
            strip_scroll: ScrollHandle::new(),
            strip_centred: None,
            strip_zero_width_retries: 0,
            _subscriptions: subs,
        }
    }

    pub fn darkroom(&self) -> &Entity<Darkroom> {
        &self.darkroom
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    pub fn slider(&self, control: Control) -> &Entity<SliderState> {
        &self.sliders.iter().find(|(c, _)| *c == control).expect("every control has a slider").1
    }

    /// The wheel's zoom, without a window to scroll in.
    #[cfg(all(test, feature = "raw"))]
    pub fn zoom_in_for_test(&mut self) {
        self.view = self.view.zoomed(true, 40.0, 60.0);
    }

    pub fn stage_view(&self) -> StageView {
        self.view
    }

    /// A slider moved to `v`: snapped as the range input would, applied to the record.
    pub fn set_control(&mut self, control: Control, v: f64, cx: &mut Context<Self>) {
        let (_, min, max, step) = control.def();
        let v = snap(v, min, max, step);
        self.darkroom.update(cx, |d, cx| {
            if control == Control::Sharpening {
                return d.set_sharpening(v as u8, cx);
            }
            let kelvin = d.kelvin();
            if let Some(open) = &d.open {
                let next = control.apply(&open.working, kelvin.as_ref(), v);
                d.apply(next, None, cx);
            }
        });
    }

    /// A double-click on a slider.
    pub fn reset_control(&mut self, control: Control, cx: &mut Context<Self>) {
        self.darkroom.update(cx, |d, cx| {
            if control == Control::Sharpening {
                return d.set_sharpening(AUTOMATIC as u8, cx);
            }
            let kelvin = d.kelvin();
            if let Some(next) = d.open.as_ref().and_then(|o| control.reset(&o.working, kelvin.as_ref())) {
                d.apply(next, None, cx);
            }
        });
    }

    /// Apply a record transition to the working record (chips, the strip).
    fn edit(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&VersionEdit, Option<&KelvinContext>) -> VersionEdit) {
        self.darkroom.update(cx, |d, cx| {
            let kelvin = d.kelvin();
            if let Some(next) = d.open.as_ref().map(|o| f(&o.working, kelvin.as_ref())) {
                d.apply(next, None, cx);
            }
        });
    }

    /// ← / →: the filmstrip's neighbour (no wrap). `target` is what has the keys: a slider
    /// or field keeps its arrows.
    pub fn step(&mut self, delta: isize, target: Option<KeyTarget>, cx: &mut Context<Self>) -> bool {
        if chairphoto_model::darkroom::filmstrip::arrows_belong_to_target(target) {
            return false;
        }
        let darkroom = self.darkroom.read(cx);
        let Some(current) = darkroom.open.as_ref().map(|o| o.photo.id) else { return false };
        let ids = darkroom.shell().read(cx).library.photo_ids();
        let Some(next) = step_target(&ids, current, delta) else { return false };
        self.darkroom.update(cx, |d, cx| d.step_to(next, cx));
        true
    }

    fn on_key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &e.keystroke;
        let m = k.modifiers;
        if (m.control || m.platform) && k.key == "s" {
            self.darkroom.update(cx, |d, cx| d.flush(cx));
            cx.stop_propagation();
            return;
        }
        // The proof sheet and the duel own the keys while they are up (React's filmstrip
        // `keysDisabled`): their arrows and Esc must not also step or fit the stage. Not only
        // defensive: the proof sheet binds Esc alone, so without this ← / → would step the
        // filmstrip under it, Enter zoom to the crop, and Ctrl+Z / Ctrl+Y move the history
        // under either overlay (`the_darkroom_keys_stand_down_under_the_proof_sheet_and_the_duel`).
        if self.rails.overlay_open() {
            return;
        }
        // A text field keeps its own undo, and its own Enter and arrows.
        let typing = self.rails.typing(window, cx);
        if (m.control || m.platform) && !m.alt && !typing {
            match k.key.as_str() {
                "z" if m.shift => self.darkroom.update(cx, |d, cx| d.redo(cx)),
                "z" => self.darkroom.update(cx, |d, cx| d.undo(cx)),
                "y" => self.darkroom.update(cx, |d, cx| d.redo(cx)),
                _ => return,
            }
            cx.stop_propagation();
            return;
        }
        if m.control || m.platform || m.alt || typing {
            return;
        }
        match k.key.as_str() {
            "enter" => {
                self.zoom_to_crop(cx);
            }
            "left" | "right" => {
                if self.step(if k.key == "right" { 1 } else { -1 }, None, cx) {
                    cx.stop_propagation();
                }
            }
            "escape" => {
                self.view = StageView::FIT;
                cx.notify();
            }
            _ => {}
        }
    }

    fn on_wheel(&mut self, e: &ScrollWheelEvent, cx: &mut Context<Self>) {
        let dy = match e.delta {
            ScrollDelta::Lines(l) => l.y as f64,
            ScrollDelta::Pixels(p) => f64::from(p.y),
        };
        if dy == 0.0 {
            return;
        }
        let Some(b) = self.stage_bounds.get() else { return };
        let cx_ = f64::from(e.position.x - b.origin.x) - f64::from(b.size.width) / 2.0;
        let cy_ = f64::from(e.position.y - b.origin.y) - f64::from(b.size.height) / 2.0;
        // Wheel up (content scrolls down, delta > 0 here) zooms in, as React's deltaY < 0.
        self.view = self.view.zoomed(dy > 0.0, cx_, cy_);
        cx.notify();
    }

    fn on_mouse_move(&mut self, e: &MouseMoveEvent, cx: &mut Context<Self>) {
        if e.pressed_button != Some(MouseButton::Left) {
            self.drag = None;
            return;
        }
        let (x, y) = (f64::from(e.position.x), f64::from(e.position.y));
        match self.drag.clone() {
            Some(Drag::Pan { x: x0, y: y0, tx, ty }) => {
                self.view = StageView { tx: tx + (x - x0), ty: ty + (y - y0), ..self.view };
                cx.notify();
            }
            Some(Drag::Zone { zone, y: y0, zones }) => {
                let next = tone_strip::apply_zone_drag(zones.as_deref(), zone, tone_strip::drag_delta_ev(y0, y));
                self.edit(cx, |w, _| ctl::set_zones(w, next));
            }
            Some(other) => self.drag_frame(other, x, y, cx),
            None => {}
        }
    }

    /// "Import…" a LUT. Unfiltered, as React's `pickFile` was (and GPUI's portal picker takes no
    /// filter): `editing::import_lut_into` refuses anything but a parseable `.cube`.
    fn pick_lut(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose a .cube LUT".into()),
        });
        let darkroom = self.darkroom.clone();
        cx.spawn(async move |_, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(path) = paths.into_iter().next() {
                    let _ = darkroom.update(cx, |d, cx| d.import_lut(path, cx));
                }
            }
        })
        .detach();
    }

    /// Keep each slider's thumb on the record's value (a reset, a chip, a new photo moved
    /// it); a slider being dragged already holds it.
    fn sync_sliders(&self, working: &VersionEdit, kelvin: Option<&KelvinContext>, window: &mut Window, cx: &mut Context<Self>) {
        for (control, state) in &self.sliders {
            let v = control.value(working, kelvin) as f32;
            if (state.read(cx).value().start() - v).abs() > 1e-6 {
                state.update(cx, |s, cx| s.set_value(v, window, cx));
            }
        }
    }
}

// --- render ----------------------------------------------------------------------------------

/// The top bar's status hint: everything it can say (or nothing), in a box as wide as the longest
/// at the bar's 11 px, so the items after it hold still as it changes or clears (#273).
pub(super) const SAVING_HINT: &str = "saving…";
pub(super) const RENDERING_HINT: &str = "rendering…";
pub(super) const HINT_WIDTH: f32 = 80.;

impl DarkroomView {
    fn render_bar(&self, d: &Darkroom, colors: Colors, cx: &Context<Self>) -> AnyElement {
        let open = d.open.as_ref();
        let stage = open.map(|o| o.stage.read(cx));
        let rendering = stage.is_some_and(|s| match s.frame() {
            Some(f) => f.generation < s.generation() || f.tier == FrameTier::Fast,
            None => s.failure().is_none(),
        });
        let hint = if open.is_some_and(|o| o.saving) {
            SAVING_HINT
        } else if rendering {
            RENDERING_HINT
        } else {
            ""
        };
        let shell = d.shell().clone();
        let mut bar = div()
            .id("dk-bar")
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .h(px(40.))
            .px(px(12.))
            .border_b_1()
            .border_color(colors.line)
            .child(clickable(
                // The UI font has no U+2190; the fallback font it reaches for draws it tiny
                // (#197 L5) — Lucide's arrow instead, as the other back chips already do.
                icon_label_chip("dk-back", IconName::ArrowLeft, false, "Library", true, colors).aria_label("← Library"),
                true,
                move |_, _, cx| {
                    // DarkroomView.tsx's `markShellLeave("develop")` before `onBack()`.
                    let rows_from = shell.read(cx).rows_from();
                    crate::shell::timing::ShellTimer::leave("develop", rows_from, cx);
                    shell.update(cx, |s, cx| s.show_library(cx))
                },
            ))
            .child(div().text_size(TEXT_BODY).font_weight(FontWeight::SEMIBOLD).child("Darkroom"))
            .children(self.render_shelf(d, colors))
            .child(
                div()
                    .id("dk-hint")
                    .flex_none()
                    .w(px(HINT_WIDTH))
                    .whitespace_nowrap()
                    .text_size(TEXT_META)
                    .text_color(colors.mute)
                    .child(hint)
                    .test_support(),
            );
        if let Some(open) = open {
            if let Some(SourceBadge { label, title, tone }) = open.badge(stage.and_then(|s| s.failure())) {
                let color = match tone {
                    BadgeTone::Raw => colors.ok,
                    BadgeTone::Warn => colors.rating,
                    BadgeTone::Plain => colors.dim,
                };
                let title: SharedString = title.into();
                bar = bar.child(
                    div()
                        .id("dk-source")
                        .px(px(8.))
                        .py(px(2.))
                        .rounded_full()
                        .border_1()
                        .border_color(color)
                        .text_color(color)
                        .text_size(TEXT_META)
                        .child(label)
                        .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(title.clone()).build(window, cx))
                        .test_support(),
                );
                if open.engine1_version && open.source.token.is_some() {
                    let dk = self.darkroom.clone();
                    bar = bar.child(clickable(
                        chip("dk-new-engine", "Develop with the new engine", true, colors).tooltip(crate::shell::title_bar::tooltip(
                            "Start a new version on the RAW with this version's framing (tone and look start fresh — the engines read sliders differently)",
                        )),
                        true,
                        move |_, _, cx| dk.update(cx, |d, cx| d.develop_with_new_engine(cx)),
                    ));
                }
            }
            if open.source_token().is_some() {
                let on = open.show_clipping;
                let dk = self.darkroom.clone();
                let el = chip("dk-clipping", "◩ Clipping", true, colors)
                    .when(on, |c| c.border_color(colors.accent).text_color(colors.accent))
                    .tooltip(crate::shell::title_bar::tooltip(
                        "Mark where the sensor itself clipped — the only white no slider can bring back",
                    ));
                bar = bar.child(clickable(el, true, move |_, _, cx| dk.update(cx, |d, cx| d.set_clipping(!on, cx))));
            }
        }
        {
            let on = d.print_on_loupe;
            let dk = self.darkroom.clone();
            let el = chip("dk-loupe-print", "🖥 Loupe print", true, colors)
                .when(on, |c| c.border_color(colors.accent).text_color(colors.accent))
                .tooltip(crate::shell::title_bar::tooltip(if on {
                    "The loupe window shows this print live — click to stop"
                } else {
                    "Open the loupe window and print there live"
                }));
            bar = bar.child(clickable(el, true, move |_, _, cx| dk.update(cx, |d, cx| d.set_print_on_loupe(!on, cx))));
        }
        bar = bar.children(self.render_bar_actions(d, colors));
        bar.into_any_element()
    }

    /// "Delete old versions" was clicked: what goes, by name, and the two answers.
    fn render_delete_old(&self, asked: &DeleteOld, colors: Colors) -> AnyElement {
        let names = asked.names.iter().map(|n| format!("“{n}”")).collect::<Vec<_>>().join(", ");
        let (yes, no) = (self.darkroom.clone(), self.darkroom.clone());
        div()
            .id("dk-delete-ask")
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .px(px(12.))
            .py(px(6.))
            .border_b_1()
            .border_color(colors.line)
            .text_size(TEXT_META)
            .child(div().min_w_0().child(format!("Delete {names}? The upgraded copies stay, and so does your photo. This can't be undone.")))
            .child(clickable(chip("dk-delete-yes", "Delete", true, colors).text_color(colors.danger), true, move |_, _, cx| {
                yes.update(cx, |d, cx| d.delete_old_versions(cx))
            }))
            .child(clickable(chip("dk-delete-no", "Keep them", true, colors), true, move |_, _, cx| no.update(cx, |d, cx| d.ask_delete_old(false, cx))))
            .test_support()
            .into_any_element()
    }

    fn render_stage(&self, d: &Darkroom, colors: Colors, cx: &Context<Self>) -> AnyElement {
        // The stage's size is known only at layout: when it changes (the first frame, a
        // window resize), lay the picture out again.
        let bounds = self.stage_bounds.clone();
        let this = cx.entity().downgrade();
        let measure = canvas(
            move |b, _, cx| {
                if bounds.replace(Some(b)) != Some(b) {
                    let this = this.clone();
                    cx.defer(move |cx| {
                        this.update(cx, |_, cx| cx.notify()).ok();
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let mut stage = div()
            .id("dk-stage")
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .bg(colors.well)
            .child(measure)
            .on_scroll_wheel(cx.listener(|this, e: &ScrollWheelEvent, _, cx| this.on_wheel(e, cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, _, _| {
                    if !this.view.is_fit() {
                        let (x, y) = (f64::from(e.position.x), f64::from(e.position.y));
                        this.drag = Some(Drag::Pan { x, y, tx: this.view.tx, ty: this.view.ty });
                    }
                }),
            );
        let Some(open) = d.open.as_ref() else {
            return stage.into_any_element();
        };
        let s = open.stage.read(cx);
        let (sw, sh) = self.stage_bounds.get().map_or((0.0, 0.0), |b| (f64::from(b.size.width), f64::from(b.size.height)));
        match s.frame() {
            Some(frame) => {
                let size = frame.image.size(0);
                let (x, y, w, h) = self.view.image_rect(sw, sh, size.width.0 as f64, size.height.0 as f64);
                let place = |id: &'static str, image| {
                    div()
                        .id(id)
                        .absolute()
                        .left(px(x as f32))
                        .top(px(y as f32))
                        .w(px(w as f32))
                        .h(px(h as f32))
                        .child(img(image).size_full().object_fit(ObjectFit::Contain))
                        .test_support()
                };
                stage = stage.child(place("dk-frame", frame.image.clone()));
                if let Some(clip) = open.clip_stage.as_ref().and_then(|c| c.read(cx).frame().cloned()) {
                    stage = stage.child(place("dk-clip-layer", clip.image));
                }
                let shown = (size.width.0 as f64, size.height.0 as f64);
                stage = stage.children(self.frame_overlays(d, (x, y, w, h), shown, colors, cx));
            }
            None if s.failure().is_none() => {
                // Until the first frame: the photo's thumbnail, which the filmstrip has, at the
                // size the frame will have. Never an empty stage.
                let from = open.from;
                if let ImageState::Ready(thumb) = d.images().read(cx).peek_in(open.photo.id, ImageKind::Thumb, Some(from)) {
                    let size = thumb.image.size(0);
                    let (x, y, w, h) = self.view.image_rect(sw, sh, size.width.0 as f64, size.height.0 as f64);
                    stage = stage.child(
                        div()
                            .id("dk-placeholder")
                            .absolute()
                            .left(px(x as f32))
                            .top(px(y as f32))
                            .w(px(w as f32))
                            .h(px(h as f32))
                            .child(img(thumb.image.clone()).size_full().object_fit(ObjectFit::Contain))
                            .test_support(),
                    );
                }
                stage = stage.items_center().justify_center().flex().child(
                    div().absolute().bottom(px(12.)).text_size(TEXT_BODY).text_color(colors.mute).child("Rendering…"),
                );
            }
            None => {}
        }
        if let Some(f) = s.failure() {
            stage = stage.child(
                div()
                    .id("dk-render-failed")
                    .absolute()
                    .top(px(8.))
                    .left(px(8.))
                    .px(px(8.))
                    .py(px(3.))
                    .rounded(RADIUS_PANEL)
                    .bg(colors.danger)
                    .text_color(colors.onaccent)
                    .text_size(TEXT_META)
                    .child(format!("Render failed — the stage shows an older frame ({})", f.message))
                    .test_support(),
            );
        }
        if !self.view.is_fit() {
            stage = stage.child(
                div()
                    .absolute()
                    .bottom(px(8.))
                    .right(px(8.))
                    .child(clickable(chip("dk-fit", self.view.fit_label(), true, colors).bg(colors.panel), true, {
                        let this = cx.entity().downgrade();
                        move |_, _, cx| {
                            this.update(cx, |v, cx| {
                                v.view = StageView::FIT;
                                cx.notify();
                            })
                            .ok();
                        }
                    })),
            );
        }
        stage.into_any_element()
    }

    /// The zone's offset handle (#271), over the fill: a faint centre line for 0 EV and a thin
    /// bar at [`tone_strip::marker_position`], in the accent (it reads on every `ZONE_FILLS`
    /// colour's neighbourhood and on the well). Dim at 0, full while that zone is dragged.
    fn zone_marker(i: usize, dz: f64, dragging: bool, colors: Colors) -> impl IntoElement {
        let bar = if dragging { colors.accent } else if dz == 0.0 { colors.accent.opacity(0.45) } else { colors.accent.opacity(0.8) };
        let thick = if dragging { 3. } else { 2. };
        div()
            .absolute()
            .top(px(1.))
            .bottom(px(1.))
            .w_full()
            .child(div().absolute().top(gpui_kit::relative(0.5)).w_full().h(px(1.)).bg(colors.accent.opacity(0.25)))
            .child(
                div()
                    .id(SharedString::from(format!("dk-zone-{i}-marker")))
                    .absolute()
                    .top(gpui_kit::relative(tone_strip::marker_position(dz) as f32))
                    .mt(px(-thick / 2.))
                    .w_full()
                    .h(px(thick))
                    .rounded(RADIUS_CONTROL)
                    .bg(bar)
                    .test_support(),
            )
    }

    fn render_tone_strip(&self, d: &Darkroom, colors: Colors, cx: &Context<Self>) -> AnyElement {
        let Some(open) = d.open.as_ref() else { return div().into_any_element() };
        let heights = tone_strip::fill_heights(&open.masses);
        let zones = ctl::zones_of(&open.working).map(<[f64]>::to_vec);
        let mut strip = div().id("dk-tone-strip").flex().flex_row().gap(px(2.)).h(px(64.)).px(px(12.)).pt(px(6.));
        for i in 0..ZONE_COUNT {
            let dz = zones.as_ref().filter(|z| z.len() == ZONE_COUNT).map_or(0.0, |z| z[i]);
            let zones_now = zones.clone();
            let dragging = matches!(self.drag, Some(Drag::Zone { zone, .. }) if zone == i);
            strip = strip.child(
                div()
                    .id(SharedString::from(format!("dk-zone-{i}")))
                    .relative()
                    .flex_1()
                    .h_full()
                    .flex()
                    .flex_col()
                    .justify_end()
                    .rounded(RADIUS_CONTROL)
                    .bg(colors.well)
                    .cursor_ns_resize()
                    .tooltip(crate::shell::title_bar::tooltip(ZONE_TOOLTIPS[i]))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                            if e.click_count >= 2 {
                                let z = zones_now.clone();
                                this.edit(cx, |w, _| ctl::set_zones(w, tone_strip::reset_zone(z.as_deref(), i)));
                                this.drag = None;
                            } else {
                                this.drag = Some(Drag::Zone { zone: i, y: f64::from(e.position.y), zones: zones_now.clone() });
                            }
                            cx.stop_propagation();
                        }),
                    )
                    .child(div().w_full().h(gpui_kit::relative(heights[i] as f32)).rounded(RADIUS_CONTROL).bg(rgb(ZONE_FILLS[i])))
                    .child(Self::zone_marker(i, dz, dragging, colors))
                    // Last, so it paints over the fill and the marker; on its own backing,
                    // since the fills run from near-black to white.
                    .children(tone_strip::delta_label(dz).map(|l| {
                        div().absolute().top(px(2.)).w_full().flex().justify_center().child(
                            div()
                                .id(SharedString::from(format!("dk-zone-{i}-delta")))
                                .px(px(4.))
                                .rounded(RADIUS_CONTROL)
                                .bg(colors.panel.opacity(0.85))
                                .text_size(TEXT_META)
                                .text_color(colors.txt)
                                .aria_label(l.clone())
                                .child(l)
                                .test_support(),
                        )
                    }))
                    .test_support(),
            );
        }
        let labels = div()
            .flex()
            .flex_row()
            .gap(px(2.))
            .px(px(12.))
            .children(ZONE_LABELS.iter().map(|l| div().flex_1().min_w_0().text_size(TEXT_META).text_color(colors.mute).whitespace_nowrap().text_ellipsis().overflow_hidden().child(*l)));
        div().flex().flex_col().flex_none().child(strip).child(labels).into_any_element()
    }

    fn render_actions(&self, d: &Darkroom, colors: Colors, cx: &Context<Self>) -> AnyElement {
        let dk = self.darkroom.clone();
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .px(px(12.))
            .py(px(6.))
            .children(self.rails_actions(d, colors, cx))
            .child(clickable(
                chip("dk-reset", "Reset", true, colors)
                    .tooltip(crate::shell::title_bar::tooltip("Back to as shot — clears every adjustment, framing included")),
                true,
                move |_, _, cx| dk.update(cx, |d, cx| d.reset(cx)),
            ))
            .into_any_element()
    }

    /// Keep the open photo's frame in the middle of the filmstrip — `Filmstrip.tsx`'s
    /// `scrollIntoView({ inline: "center" })` on each change of the current photo, clamped at
    /// the strip's ends. Once per open, whatever moved it (← / →, a click, the active photo
    /// changed elsewhere), so a strip scrolled by hand stays where it was left until the
    /// photo changes. The strip's width is the last laid-out frame's, which may be stale (the
    /// window resized while the Darkroom was not on screen): each centring asks for one more
    /// frame, and centres again while the width laid out differs from the one it used. So a
    /// resize also centres again — React's `scrollIntoView` ran on the photo change alone,
    /// against the live layout. Before the strip has a width (its first frame), the next
    /// frame centres it — bounded (#191 N2): a column stuck at zero width (narrower than the
    /// right rail, or hidden) gives up after [`STRIP_ZERO_WIDTH_RETRIES`] rather than asking
    /// for a fresh frame forever; a later resize is a different `viewport`, which clears the
    /// latch through the check above and retries fresh.
    ///
    /// `shown`/`total` are the caller's one `strip()` read for this render, shared with
    /// [`render_filmstrip`](Self::render_filmstrip) — the view no longer asks for its own
    /// window twice per frame.
    fn centre_strip(&mut self, shown: &[Photo], total: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((seq, photo_id)) = self.darkroom.read(cx).open.as_ref().map(|o| (o.seq, o.photo.id)) else {
            self.strip_centred = None;
            self.strip_zero_width_retries = 0;
            return;
        };
        let viewport = f32::from(self.strip_scroll.bounds().size.width);
        if self.strip_centred == Some((seq, viewport)) {
            return;
        }
        if total <= 1 {
            return; // no strip (yet)
        }
        let Some(index) = shown.iter().position(|p| p.id == photo_id) else {
            // Not in the Library's list: no frame to centre, as React's missing ref.
            self.strip_centred = Some((seq, viewport));
            self.strip_zero_width_retries = 0;
            return;
        };
        if viewport <= 0.0 {
            if self.strip_zero_width_retries < STRIP_ZERO_WIDTH_RETRIES {
                self.strip_zero_width_retries += 1;
                window.request_animation_frame();
            } else {
                // Given up for this (seq, viewport) until something changes it.
                self.strip_centred = Some((seq, viewport));
            }
            return;
        }
        self.strip_zero_width_retries = 0;
        let x = STRIP_LAYOUT.centre(index, shown.len(), viewport);
        self.strip_scroll.set_offset(gpui_kit::point(px(-x), px(0.)));
        self.strip_centred = Some((seq, viewport));
        // The width used may be the last visit's: the next frame checks it against its layout.
        window.request_animation_frame();
    }

    /// The filmstrip's scroll position (tests).
    pub fn strip_scroll(&self) -> &ScrollHandle {
        &self.strip_scroll
    }

    fn render_filmstrip(&self, d: &Darkroom, start: usize, shown: &[Photo], total: usize, colors: Colors, cx: &Context<Self>) -> Option<AnyElement> {
        if total <= 1 {
            return None;
        }
        let current = d.open.as_ref().map(|o| o.photo.id);
        let images: Vec<ImageState> = shown.iter().map(|p| d.images().read(cx).peek(p.id, ImageKind::Thumb)).collect();
        let mut strip = div()
            .id("dk-filmstrip")
            .flex()
            .flex_row()
            .flex_none()
            .gap(px(STRIP_LAYOUT.gap))
            .h(px(64.))
            .px(px(STRIP_LAYOUT.padding))
            .py(px(4.))
            .overflow_x_scroll()
            .track_scroll(&self.strip_scroll);
        for (k, (p, image)) in shown.iter().zip(images).enumerate() {
            let id = p.id;
            let name = p.path.rsplit('/').next().unwrap_or(&p.path).to_string();
            let title: SharedString = format!("{name} ({} of {total})", start + k + 1).into();
            let is_current = Some(id) == current;
            let thumb = match image {
                ImageState::Ready(loaded) => fitted(("dk-strip-picture", id as u64), loaded.image, ObjectFit::Cover).into_any_element(),
                _ => div().size_full().bg(colors.well).into_any_element(),
            };
            let dk = self.darkroom.clone();
            strip = strip.child(
                div()
                    .id(SharedString::from(format!("dk-strip-{id}")))
                    .flex_none()
                    .w(px(STRIP_LAYOUT.frame))
                    .h_full()
                    .rounded(RADIUS_CONTROL)
                    .overflow_hidden()
                    .border_2()
                    .border_color(if is_current { colors.accent } else { colors.canvas })
                    .cursor_pointer()
                    .child(thumb)
                    .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(title.clone()).build(window, cx))
                    .on_click(move |_, _, cx| {
                        if !is_current {
                            dk.update(cx, |d, cx| d.step_to(id, cx));
                        }
                    })
                    .test_support(),
            );
        }
        Some(strip.into_any_element())
    }

    fn slider_row(
        &self,
        control: Control,
        working: &VersionEdit,
        kelvin: Option<&KelvinContext>,
        colors: Colors,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (label, ..) = control.def();
        let v = control.value(working, kelvin);
        div()
            .id(control.id())
            .flex()
            .flex_col()
            .gap(px(2.))
            .py(px(3.))
            .capture_any_mouse_down(on_double_click(cx, move |this, cx| this.reset_control(control, cx)))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .text_size(TEXT_META)
                    .child(div().text_color(colors.dim).child(label))
                    .child(div().text_color(colors.txt).child(control.label_value(v, working, kelvin))),
            )
            .child(Slider::new(self.slider(control)))
            .test_support()
            .into_any_element()
    }

    fn group(title: &str, colors: Colors) -> gpui_kit::Div {
        div().flex().flex_col().gap(px(2.)).pb(px(10.)).child(crate::shell::style::heading(title.to_string(), colors).pb(px(4.)))
    }

    /// Capture sharpening, on an engine-3 edit; nothing on any other.
    fn render_detail(&self, sharpening: Sharpening, working: &VersionEdit, colors: Colors, cx: &Context<Self>) -> Option<AnyElement> {
        let note = |id: &'static str, text: &'static str| div().id(id).text_size(TEXT_META).text_color(colors.mute).child(text).test_support();
        let slider = || self.slider_row(Control::Sharpening, working, None, colors, cx);
        let group = Self::group("Detail", colors);
        Some(match sharpening {
            Sharpening::Hidden => return None,
            Sharpening::NotForThisPhoto => group.child(note(
                "dk-sharpening-none",
                "Sharpening is not available for this photo: its sensor's colour pattern (such as Fujifilm X-Trans) is left as it is.",
            )),
            Sharpening::Later => group
                .child(div().opacity(0.5).child(slider()))
                .child(note("dk-sharpening-later", "Can be changed once the RAW is ready.")),
            Sharpening::Amount(_) => group.child(slider()),
        }
        .into_any_element())
    }

    fn render_rail(&self, d: &Darkroom, colors: Colors, cx: &Context<Self>) -> AnyElement {
        let frame = div().flex().flex_col().flex_none().w(px(280.)).h_full().border_l_1().border_color(colors.line);
        let Some(open) = d.open.as_ref() else { return frame.into_any_element() };
        let mut rail = div().id("dk-rail").flex().flex_col().flex_1().min_h_0().p(px(12.)).overflow_y_scroll();
        if !open.editable() {
            // A step, a switch or the new-engine fork is replacing the record: changes are
            // refused until it lands.
            rail = rail.opacity(0.5);
        }
        let working = open.working.clone();
        let kelvin = d.kelvin();
        let k = kelvin.as_ref();
        let look = ctl::look_of(&working);

        // White balance.
        let shown = ctl::wb_shown_for(&working, k);
        let mut wb = Self::group("White Balance", colors);
        if kelvin.is_some() {
            let label = if matches!(shown, WbShown::Kelvin { .. }) { "K" } else { "±" };
            wb = wb.child(clickable(chip("dk-wb-mode", label, true, colors), true, {
                let this = cx.entity().downgrade();
                move |_, _, cx| {
                    this.update(cx, |v, cx| v.edit(cx, |w, k| ctl::toggle_wb_mode(w, k))).ok();
                }
            }));
        }
        let wb_controls = match shown {
            WbShown::Kelvin { .. } => [Control::KelvinTemp, Control::KelvinTint],
            WbShown::Relative => [Control::WbTemp, Control::WbTint],
        };
        for c in wb_controls {
            wb = wb.child(self.slider_row(c, &working, k, colors, cx));
        }
        rail = rail.child(wb);

        // Tone and colour.
        let mut tone = Self::group("Tone", colors);
        for d in TONE_SLIDERS {
            tone = tone.child(self.slider_row(Control::Tone(d.key), &working, k, colors, cx));
        }
        tone = tone.child(div().text_size(TEXT_META).text_color(colors.mute).child("Double-click a slider to reset it."));
        rail = rail.child(tone);
        let mut colour = Self::group("Color", colors);
        for d in COLOR_SLIDERS {
            colour = colour.child(self.slider_row(Control::Tone(d.key), &working, k, colors, cx));
        }
        rail = rail.child(colour);
        rail = rail.children(self.render_detail(d.sharpening(), &working, colors, cx));
        rail = rail.child(self.render_presets(d, colors, cx));

        // Effects.
        let mut fx = Self::group("Effects", colors);
        let mut chips = div().flex().flex_wrap().gap(px(4.)).pb(px(4.));
        let on = |el: gpui_kit::Stateful<gpui_kit::Div>, on: bool| el.when(on, |c| c.border_color(colors.accent).text_color(colors.accent));
        let this = cx.entity().downgrade();
        chips = chips.child(clickable(on(chip("dk-bw-color", "Color", true, colors), ctl::is_colour(&look)), true, {
            let this = this.clone();
            move |_, _, cx| {
                this.update(cx, |v, cx| v.edit(cx, |w, _| ctl::set_bw(w, None))).ok();
            }
        }));
        for f in bw_filters() {
            let active = ctl::bw_filter_active(&look, &f.bw);
            let id = format!("dk-bw-{}", f.label.to_lowercase());
            let this = this.clone();
            chips = chips.child(clickable(on(chip(id, format!("B&W {}", f.label), true, colors), active), true, move |_, _, cx| {
                let bw = f.bw.clone();
                this.update(cx, |v, cx| v.edit(cx, move |w, _| ctl::set_bw(w, Some(bw)))).ok();
            }));
        }
        fx = fx.child(chips);
        for d in EFFECT_SLIDERS {
            fx = fx.child(self.slider_row(Control::Effect(d.key), &working, k, colors, cx));
        }
        fx = fx.child(clickable(
            chip("dk-split-toggle", if self.show_split { "Split toning ▾" } else { "Split toning ▸" }, true, colors),
            true,
            {
                let this = this.clone();
                move |_, _, cx| {
                    this.update(cx, |v, cx| {
                        v.show_split = !v.show_split;
                        cx.notify();
                    })
                    .ok();
                }
            },
        ));
        if self.show_split {
            for d in SPLIT_SLIDERS {
                fx = fx.child(self.slider_row(Control::Split(d.key), &working, k, colors, cx));
            }
        }

        // LUT.
        fx = fx.child(div().pt(px(8.)).text_size(TEXT_META).text_color(colors.dim).child("LUT (.cube)"));
        let mut luts = div().id("dk-luts").flex().flex_wrap().gap(px(4.));
        let current = look.lut.value().map(|l| l.file.clone());
        luts = luts.child(clickable(on(chip("dk-lut-none", "None", true, colors), current.is_none()), true, {
            let this = this.clone();
            move |_, _, cx| {
                this.update(cx, |v, cx| v.edit(cx, |w, _| ctl::set_lut(w, None))).ok();
            }
        }));
        for (i, (file, label)) in ctl::lut_options(&d.luts, &look).into_iter().enumerate() {
            let active = current.as_deref() == Some(file.as_str());
            let this = this.clone();
            // React's `<select>` cut a long name at its edge; the chip ellipsises inside the
            // rail and names the whole LUT in its tooltip (#180).
            let el = truncating_chip(format!("dk-lut-{i}"), label.clone(), true, colors).tooltip(crate::tags::tip(label));
            luts = luts.child(clickable(on(el, active), true, move |_, _, cx| {
                let file = file.clone();
                this.update(cx, move |v, cx| v.edit(cx, move |w, _| ctl::set_lut(w, Some(&file)))).ok();
            }));
        }
        luts = luts.child(clickable(
            chip("dk-lut-import", "Import…", true, colors).tooltip(crate::shell::title_bar::tooltip("Copy a .cube file into the LUT folder")),
            true,
            {
                let this = this.clone();
                move |_, _, cx| {
                    this.update(cx, |v, cx| v.pick_lut(cx)).ok();
                }
            },
        ));
        fx = fx.child(luts.test_support());
        if current.is_some() {
            fx = fx.child(self.slider_row(Control::LutAmount, &working, k, colors, cx));
        }
        rail = rail.child(fx);
        rail = rail.children(self.render_lens(open, colors, cx));
        rail = rail.child(self.render_geometry(d, colors, cx));
        frame.child(rail).child(self.render_history(open, colors)).into_any_element()
    }
}

const ZONE_TOOLTIPS: [&str; ZONE_COUNT] = [
    "blacks — drag up/down (±2 EV), double-click resets",
    "deep shadows — drag up/down (±2 EV), double-click resets",
    "shadows — drag up/down (±2 EV), double-click resets",
    "low mids — drag up/down (±2 EV), double-click resets",
    "high mids — drag up/down (±2 EV), double-click resets",
    "lights — drag up/down (±2 EV), double-click resets",
    "highlights — drag up/down (±2 EV), double-click resets",
    "whites — drag up/down (±2 EV), double-click resets",
];

impl Render for DarkroomView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = Colors::get(cx);
        let darkroom = self.darkroom.clone();
        if let Some((working, kelvin)) = darkroom.read(cx).open.as_ref().map(|o| (o.working.clone(), darkroom.read(cx).kelvin())) {
            self.sync_sliders(&working, kelvin.as_ref(), window, cx);
            self.rails.sync_straighten(&working, window, cx);
        }
        // One `strip()` per render (#191 N1c), shared by centring and the filmstrip itself —
        // they each used to ask for their own window of rows.
        let (start, shown, total) = darkroom.read(cx).strip(cx);
        self.centre_strip(&shown, total, window, cx);
        let d = darkroom.read(cx);
        let bar = self.render_bar(d, colors, cx);
        let error = d.error.clone();
        let stage = self.render_stage(d, colors, cx);
        let delete_old = d.open.as_ref().and_then(|o| o.delete_asked.as_ref()).map(|asked| self.render_delete_old(asked, colors));
        let strip = self.render_tone_strip(d, colors, cx);
        let actions = self.render_actions(d, colors, cx);
        let film = self.render_filmstrip(d, start, &shown, total, colors, cx);
        let rail = self.render_rail(d, colors, cx);
        let empty = d.open.is_none();
        let overlay = self.rails.overlay_element();
        div()
            .id("darkroom")
            .key_context(crate::keymap::contexts::DARKROOM)
            .relative()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, window, cx| this.on_key(e, window, cx)))
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| this.on_mouse_move(e, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, e: &gpui_kit::MouseUpEvent, _, cx| this.end_drag(e, cx)))
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| this.focus.focus(window, cx)))
            .size_full()
            .flex()
            .flex_col()
            .bg(colors.canvas)
            .text_color(colors.txt)
            .child(bar)
            .children(error.map(|e| {
                div().id("dk-error").px(px(12.)).py(px(4.)).bg(colors.danger).text_color(colors.onaccent).text_size(TEXT_META).child(e).test_support()
            }))
            .children(delete_old)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(stage)
                            .when(!empty, |c| c.child(strip).child(actions))
                            .children(film),
                    )
                    .child(rail),
            )
            .children(overlay)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snap_follows_the_range_inputs_step_and_spelling() {
        assert_eq!(snap(0.149999, -1.0, 1.0, 0.05), 0.15);
        assert_eq!(snap(0.151, -1.0, 1.0, 0.05), 0.15);
        assert_eq!(snap(2.0, -1.0, 1.0, 0.05), 1.0);
        assert_eq!(snap(-3.2, -3.0, 3.0, 0.05), -3.0);
        assert_eq!(snap(0.5000000074505806, 0.0, 1.0, 0.02), 0.5);
        assert_eq!(snap(182.4, 0.0, 360.0, 5.0), 180.0);
        assert_eq!(snap(412.6, 0.0, 1000.0, 1.0), 413.0);
    }

    #[test]
    fn the_wheel_zooms_toward_the_cursor_between_fit_and_8x() {
        let v = StageView::FIT.zoomed(true, 100.0, 0.0);
        assert!((v.scale - 1.15).abs() < 1e-9);
        // The point under the cursor stays put: x' = tx + scale·(x − 0)… for the frame centre.
        assert!((v.tx - (100.0 - 1.15 * 100.0)).abs() < 1e-9);
        assert_eq!(v.zoomed(false, 100.0, 0.0), StageView::FIT, "back to 1× is the fit");
        let mut v = StageView::FIT;
        for _ in 0..40 {
            v = v.zoomed(true, 0.0, 0.0);
        }
        assert_eq!(v.scale, StageView::MAX_SCALE);
        assert_eq!(v.fit_label(), "Fit 800%");
    }

    #[test]
    fn the_frame_is_fitted_centred_scaled_and_offset() {
        // A 3:2 frame in a 1000×500 stage: height-limited, 750×500, centred.
        assert_eq!(StageView::FIT.image_rect(1000.0, 500.0, 1500.0, 1000.0), (125.0, 0.0, 750.0, 500.0));
        let v = StageView { scale: 2.0, tx: 10.0, ty: -5.0 };
        assert_eq!(v.image_rect(1000.0, 500.0, 1500.0, 1000.0), (-240.0, -255.0, 1500.0, 1000.0));
    }

    #[test]
    fn every_control_has_a_range_an_id_and_a_reset() {
        let w = VersionEdit::default();
        let all = Control::all();
        assert_eq!(all.len(), 4 + 8 + 1 + 4 + 5 + 1);
        let ids: std::collections::HashSet<_> = all.iter().map(|c| c.id()).collect();
        assert_eq!(ids.len(), all.len(), "ids are unique");
        for c in all {
            let (_, min, max, step) = c.def();
            assert!(min < max && step > 0.0, "{c:?}");
            let hue = matches!(c, Control::Split(k) if k.is_hue());
            assert_eq!(c.reset(&w, None).is_none(), hue, "{c:?}");
        }
    }

    #[test]
    fn labels_read_as_the_rail_printed_them() {
        let w = VersionEdit::default();
        assert_eq!(Control::Tone(ToneKey::Ev).label_value(0.5, &w, None), "0.50");
        assert_eq!(Control::KelvinTint.label_value(-3.0, &w, None), "−3");
        assert_eq!(Control::KelvinTint.label_value(2.0, &w, None), "+2");
        assert_eq!(Control::Split(SplitKey::ShadowHue).label_value(35.0, &w, None), "35°");
        let sharp = |v| Control::Sharpening.label_value(v, &w, None);
        assert_eq!((sharp(0.0), sharp(40.0), sharp(100.0)), ("0 (off)".into(), "40".into(), "100 (automatic)".into()));
    }

    #[test]
    fn the_sharpening_slider_reads_and_writes_the_records_amount() {
        let old = chairphoto_model::editing::parse_edit(Some(r#"{"engine":3,"raw":{"rev":10}}"#));
        assert_eq!(Control::Sharpening.value(&old, None), 0.0, "saved before there was sharpening");
        let set = Control::Sharpening.apply(&old, None, 40.0);
        assert_eq!(Control::Sharpening.value(&set, None), 40.0);
        assert_eq!(Control::Sharpening.apply(&set, None, 0.0), old, "off");
        assert_eq!(Control::Sharpening.value(&Control::Sharpening.reset(&old, None).unwrap(), None), 100.0);
        assert_eq!(Control::Sharpening.value(&VersionEdit::default(), None), 100.0, "a new edit");
    }
}
