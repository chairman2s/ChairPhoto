//! "Set EO1 crop…" ([`CropDialog`]): choose the 9:16 slice of a photo the EO1 frame shows.
//!
//! - The list: the selection when the dialog opened, then every linked album's photos a sync
//!   found square or landscape ("needs a look": not sent until a crop is confirmed), read
//!   with the catalog the selection came from (`crop_candidates`). Each row captures its own
//!   photo id when it is drawn.
//! - The stage: the photo's chosen version, rendered as the sync renders it on the storage
//!   worker (`crop_preview`, which also records its size so the next sync knows its shape),
//!   converted to a texture there, never on the UI thread. Over it a 9:16 frame — its aspect
//!   fixed — that a drag moves and the wheel or Zoom in / out resizes, kept inside the photo
//!   (`chairphoto_model::eo1::CropFrame`). Reset goes back to the default.
//! - Confirm crop stores it for that version (`set_crop`, bound to the catalog); the next
//!   sync writes the photo with it.
//!
//! A preview answer for a photo no longer chosen is dropped (`preview_attempt`), and a
//! replaced or released preview's texture leaves the atlas. The dialog closes on a switch.

use crate::shell::style::{TEXT_BODY};
use super::state::Eo1State;
use crate::modules::dialog::{self, SelectionSnapshot};
use crate::shell::style::Colors;
use crate::storage::{ui, Runner};
use chairphoto_core::app::eo1::{crop_candidates, crop_preview, set_crop, CropCandidate};
use chairphoto_core::app::CatalogIdentity;
use chairphoto_model::eo1::CropFrame;
use gpui_kit::prelude::*;
use gpui_kit::{
    canvas, div, img, px, AnyElement, Context, DispatchPhase, Entity, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit,
    RenderImage, ScrollWheelEvent, SharedString, Subscription, TestSupportExt as _, Window,
};
use std::sync::Arc;

/// The stage's box: the preview is fitted inside it.
pub const STAGE: f64 = 440.;
/// One wheel notch or Zoom chip: this much in or out.
const ZOOM_STEP: f64 = 1.1;

/// The photo on the stage.
pub struct Preview {
    pub photo_id: i64,
    pub version_key: i64,
    pub image: Arc<RenderImage>,
    pub frame: CropFrame,
    pub confirmed: bool,
    /// The photo's user rotation the preview was rendered at: the crop is drawn on that
    /// frame, and Confirm binds it ([`set_crop`] refuses it once the photo is turned).
    pub rotation: i64,
}

pub struct CropDialog {
    state: Entity<Eo1State>,
    /// The catalog the list was read from (the selection's, else the UI's).
    pub from: Option<CatalogIdentity>,
    pub candidates: Option<Vec<CropCandidate>>,
    pub preview: Option<Preview>,
    /// The photo whose preview is being rendered.
    pub loading: Option<i64>,
    preview_attempt: u64,
    /// The pointer's last position while dragging the frame.
    drag: Option<(f64, f64)>,
    pub error: Option<String>,
    pub saving: bool,
    _subscriptions: Vec<Subscription>,
}

/// The stage size for a frame of `aspect`: fitted inside [`STAGE`]×[`STAGE`].
pub fn stage_size(aspect: f64) -> (f64, f64) {
    if aspect >= 1.0 {
        (STAGE, STAGE / aspect)
    } else {
        (STAGE * aspect, STAGE)
    }
}

impl CropDialog {
    pub fn new(state: Entity<Eo1State>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = state.read(cx).model().clone();
        let snapshot = SelectionSnapshot::take(state.read(cx).shell(), cx);
        let from = snapshot.catalog.or_else(|| model.read(cx).catalog_identity());
        let selection = if snapshot.catalog.is_some() { snapshot.ids() } else { Vec::new() };
        let subs = vec![dialog::close_on_switch(&model, window, cx)];
        cx.on_release(|d: &mut Self, cx| {
            if let Some(old) = d.preview.take() {
                cx.defer(move |cx| cx.drop_image(old.image, None));
            }
        })
        .detach();
        let mut this = CropDialog {
            state,
            from,
            candidates: None,
            preview: None,
            loading: None,
            preview_attempt: 0,
            drag: None,
            error: None,
            saving: false,
            _subscriptions: subs,
        };
        this.read_candidates(selection, cx);
        this
    }

    fn read_candidates(&mut self, selection: Vec<i64>, cx: &mut Context<Self>) {
        let Some(from) = self.from else {
            self.error = Some("No catalog is open.".into());
            return;
        };
        let app = self.state.read(cx).app().clone();
        let rx = Runner::get(cx).run(move || crop_candidates(&app, from, &selection));
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("the worker stopped".into()));
            this.update(cx, |d, cx| {
                match result {
                    Ok(list) => {
                        let first = list.first().map(|c| c.photo_id);
                        d.candidates = Some(list);
                        if let Some(id) = first {
                            d.show(id, cx);
                        }
                    }
                    Err(e) => d.error = Some(e),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Put `photo_id` on the stage: render it on the worker.
    pub fn show(&mut self, photo_id: i64, cx: &mut Context<Self>) {
        let Some(from) = self.from else { return };
        self.preview_attempt += 1;
        let attempt = self.preview_attempt;
        self.loading = Some(photo_id);
        self.error = None;
        let (app, frames) = {
            let s = self.state.read(cx);
            (s.app().clone(), s.backend.frames.clone())
        };
        let rx = Runner::get(cx).run(move || {
            crop_preview(&app, from, photo_id, &frames).map(|p| {
                let frame = CropFrame { aspect: p.aspect, rect: p.rect };
                (p.photo_id, p.version_key, crate::image_store::to_bgra(p.image), frame, p.confirmed, p.rotation)
            })
        });
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("the worker stopped".into()));
            this.update(cx, |d, cx| {
                if d.preview_attempt != attempt {
                    if let Ok((_, _, image, _, _, _)) = result {
                        cx.defer(move |cx| cx.drop_image(image, None));
                    }
                    return;
                }
                d.loading = None;
                match result {
                    Ok((photo_id, version_key, image, frame, confirmed, rotation)) => {
                        if let Some(old) = d.preview.replace(Preview { photo_id, version_key, image, frame, confirmed, rotation }) {
                            cx.defer(move |cx| cx.drop_image(old.image, None));
                        }
                    }
                    Err(e) => d.error = Some(e),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub fn zoom(&mut self, factor: f64, cx: &mut Context<Self>) {
        if let Some(p) = self.preview.as_mut() {
            p.frame.zoom(factor);
            cx.notify();
        }
    }

    pub fn reset(&mut self, cx: &mut Context<Self>) {
        if let Some(p) = self.preview.as_mut() {
            p.frame.reset();
            cx.notify();
        }
    }

    /// Move the frame by a pointer delta on the stage.
    pub fn drag_by(&mut self, dx: f64, dy: f64, cx: &mut Context<Self>) {
        if let Some(p) = self.preview.as_mut() {
            let (w, h) = stage_size(p.frame.aspect);
            p.frame.move_frame(dx, dy, w, h);
            cx.notify();
        }
    }

    /// Store the frame as this photo version's EO1 crop.
    pub fn confirm(&mut self, cx: &mut Context<Self>) {
        let (Some(from), Some(p)) = (self.from, self.preview.as_ref()) else { return };
        let (photo_id, version_key, rotation, rect) = (p.photo_id, p.version_key, p.rotation, p.frame.rect);
        let app = self.state.read(cx).app().clone();
        self.saving = true;
        let rx = Runner::get(cx).run(move || set_crop(&app, from, photo_id, version_key, rotation, rect));
        let state = self.state.clone();
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("the worker stopped".into()));
            this.update(cx, |d, cx| {
                d.saving = false;
                match result {
                    Ok(()) => {
                        if let Some(c) = d.candidates.as_mut().and_then(|l| l.iter_mut().find(|c| c.photo_id == photo_id)) {
                            c.confirmed = true;
                            c.needs_look = false;
                        }
                        if let Some(p) = d.preview.as_mut().filter(|p| p.photo_id == photo_id) {
                            p.confirmed = true;
                        }
                        state.update(cx, |s, cx| s.status("EO1 crop saved: the next sync sends it", cx));
                    }
                    Err(e) => d.error = Some(e),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn list(&self, colors: Colors, cx: &mut Context<Self>) -> AnyElement {
        let Some(list) = self.candidates.clone() else { return ui::sub("Reading photos…", colors).into_any_element() };
        if list.is_empty() {
            return ui::empty(
                "eo1-crop-none",
                "Select photos in the library, or sync a linked album: its square and landscape photos are listed here.",
                colors,
            );
        }
        let on = self.preview.as_ref().map(|p| p.photo_id).or(self.loading);
        let mut col = div().id("eo1-crop-list").flex().flex_col().gap(px(4.)).w(px(200.)).max_h(px(STAGE as f32)).overflow_y_scroll();
        for c in list {
            let id = c.photo_id;
            let mark = if c.confirmed {
                " ✓"
            } else if c.needs_look {
                " — needs a look"
            } else {
                ""
            };
            let chip = ui::truncating_chip(format!("eo1-crop-photo-{id}"), format!("{}{mark}", c.name), true, colors);
            let chip = if on == Some(id) { chip.border_color(colors.accent).text_color(colors.txt) } else { chip };
            col = col.child(ui::clickable(chip, true, cx.listener(move |d, _, _, cx| d.show(id, cx))));
        }
        col.test_support().into_any_element()
    }

    fn stage(&self, colors: Colors, cx: &mut Context<Self>) -> AnyElement {
        let Some(p) = self.preview.as_ref() else {
            let text = if self.loading.is_some() { "Rendering…" } else { "" };
            return div().w(px(STAGE as f32)).h(px(STAGE as f32)).flex().items_center().justify_center().child(ui::sub(text, colors)).into_any_element();
        };
        let (w, h) = stage_size(p.frame.aspect);
        let r = p.frame.rect;
        let (fx, fy, fw, fh) = (r.x * w, r.y * h, r.w * w, r.h * h);
        let shade = gpui_kit::black().opacity(0.55);
        let dim = |l: f64, t: f64, dw: f64, dh: f64| div().absolute().left(px(l as f32)).top(px(t as f32)).w(px(dw as f32)).h(px(dh as f32)).bg(shade);
        let this = cx.weak_entity();
        let dragging = self.drag.is_some();
        let capture = canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                if !dragging {
                    return;
                }
                let this2 = this.clone();
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble {
                        this2
                            .update(cx, |d, cx| {
                                let (x, y) = (f64::from(e.position.x), f64::from(e.position.y));
                                if let Some((lx, ly)) = d.drag.replace((x, y)) {
                                    d.drag_by(x - lx, y - ly, cx);
                                }
                            })
                            .ok();
                    }
                });
                let this2 = this.clone();
                window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble && e.button == MouseButton::Left {
                        this2
                            .update(cx, |d, cx| {
                                d.drag = None;
                                cx.notify();
                            })
                            .ok();
                    }
                });
            },
        )
        .absolute()
        .size_full();
        div()
            .id("eo1-crop-stage")
            .relative()
            .w(px(w as f32))
            .h(px(h as f32))
            .overflow_hidden()
            .cursor_move()
            .on_mouse_down(MouseButton::Left, cx.listener(|d, e: &MouseDownEvent, _, cx| {
                d.drag = Some((f64::from(e.position.x), f64::from(e.position.y)));
                cx.notify();
            }))
            .on_scroll_wheel(cx.listener(|d, e: &ScrollWheelEvent, _, cx| {
                let dy = f64::from(e.delta.pixel_delta(px(16.)).y);
                if dy != 0.0 {
                    d.zoom(if dy > 0.0 { ZOOM_STEP } else { 1.0 / ZOOM_STEP }, cx);
                }
            }))
            .child(img(p.image.clone()).absolute().left(px(0.)).top(px(0.)).w(px(w as f32)).h(px(h as f32)).object_fit(ObjectFit::Fill))
            .child(dim(0., 0., w, fy))
            .child(dim(0., fy + fh, w, (h - fy - fh).max(0.)))
            .child(dim(0., fy, fx, fh))
            .child(dim(fx + fw, fy, (w - fx - fw).max(0.), fh))
            .child(
                div()
                    .id("eo1-crop-frame")
                    .absolute()
                    .left(px(fx as f32))
                    .top(px(fy as f32))
                    .w(px(fw as f32))
                    .h(px(fh as f32))
                    .border_2()
                    .border_color(colors.accent)
                    .test_support(),
            )
            .child(capture)
            .test_support()
            .into_any_element()
    }
}

impl Render for CropDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = Colors::get(cx);
        let has = self.preview.is_some();
        let ready = has && !self.saving && self.loading.is_none();
        let chip = |id: &'static str, label: &'static str, f: fn(&mut Self, &mut Context<Self>), cx: &mut Context<Self>| {
            ui::clickable(ui::chip(id, label, has, colors), has, cx.listener(move |d, _, _, cx| f(d, cx)))
        };
        let zoom_in = chip("eo1-crop-zoom-in", "Zoom in", |d, cx| d.zoom(ZOOM_STEP, cx), cx);
        let zoom_out = chip("eo1-crop-zoom-out", "Zoom out", |d, cx| d.zoom(1.0 / ZOOM_STEP, cx), cx);
        let reset = chip("eo1-crop-reset", "Reset", |d, cx| d.reset(cx), cx);
        let label: SharedString = match &self.preview {
            Some(p) if p.confirmed => "Crop confirmed".into(),
            Some(_) => "Drag the frame; scroll or Zoom to resize it.".into(),
            None => "".into(),
        };
        ui::body()
            .id("eo1-crop-dialog")
            .text_size(TEXT_BODY)
            .child(ui::sub("The EO1 frame shows a 9:16 portrait slice. Square and landscape photos are not sent until a crop is confirmed.", colors))
            .child(ui::row().items_start().child(self.list(colors, cx)).child(self.stage(colors, cx)))
            .child(ui::sub(label, colors))
            .when_some(self.error.clone(), |b, e| b.child(ui::error("eo1-crop-error", e, colors)))
            .child(
                ui::row()
                    .child(zoom_in)
                    .child(zoom_out)
                    .child(reset)
                    .child(ui::clickable(
                        ui::primary("eo1-crop-confirm", if self.saving { "Saving…" } else { "Confirm crop" }, ready, colors),
                        ready,
                        cx.listener(|d, _, _, cx| d.confirm(cx)),
                    )),
            )
            .test_support()
    }
}
