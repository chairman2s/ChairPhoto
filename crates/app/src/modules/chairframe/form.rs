//! Publish → ChairFrame ([`SendForm`]): the photos the selection held when the form opened,
//! one at a time on a large stage, each with its own version, title, shapes and crops; the
//! album; and Send for all of them.
//!
//! - **The server** is asked for its frames and albums each time the form opens. There is one
//!   row per shape that can be made, and Whole photo. One of them is chosen for each photo: what
//!   the stage shows is what is sent, and the Send button names it. Without an answer Send
//!   stays off, the reason shows, and Try again asks again.
//! - **What is chosen** at first: the shape this version has in the chosen album now, else the
//!   one chosen last time (`chairphoto_model::chairframe::starting_cut`). Once the user chooses
//!   for a photo, the choice is theirs. A second shape is a second send; both stay there.
//! - **Pictures** are rendered on a worker, one at a time: the photo shown first, then the
//!   next one. Those far from the one shown are let go, with their textures; the crops drawn
//!   on them stay.
//!
//! Everything is bound to the catalog the selection came from, and the form's dialog closes
//! on a switch. A send belongs to [`Sender`] and goes on when the form closes.

use super::{line_of, Backend, Sender};
use crate::modules::dialog::{self, DialogHost, NO_ROWS};
use crate::modules::publishing::{PublishSubject, VersionPicker};
use crate::shell::style::{Colors, TEXT_BODY};
use crate::storage::{ui, Runner};
use chairphoto_core::app::chairframe::{create_album, look, open, photos_in, picture, find, standing, House, OpenPhoto, Opening, SendPhoto, Standing};
use chairphoto_core::app::CatalogIdentity;
use chairphoto_core::catalog::PhotoVersion;
use chairphoto_core::chairframe::client::Photo;
use chairphoto_core::chairframe::crop::DrawnCrop;
use chairphoto_core::chairframe::shape::{Cut, Shape};
use chairphoto_core::chairframe::store::Sent;
use chairphoto_model::chairframe::{all_cuts, cut_label, plays_on, shown_twice, soft_on, stage_size, starting_cut, CropBox, Frame};
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::prelude::*;
use gpui_kit::{
    canvas, div, img, px, AnyElement, App, ClickEvent, Context, DispatchPhase, Entity, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ObjectFit, RenderImage, ScrollWheelEvent, SharedString, Subscription, TestSupportExt as _, Window,
};
use std::sync::Arc;

/// The stage's width, and the most and least of its height.
const STAGE_W: f64 = 560.;
const STAGE_H: (f64, f64) = (240., 520.);
/// What the dialog needs above and below the stage.
const AROUND_STAGE: f64 = 320.;
const CONTROLS_W: f32 = 290.;
/// One wheel notch, or one click on Zoom in or out.
const ZOOM_STEP: f64 = 1.1;
/// How many photos away a picture is still kept.
const KEEP: usize = 3;

/// A photo's version on the stage.
pub struct View {
    version: Option<i64>,
    image: Arc<RenderImage>,
    /// The version's own size.
    pub size: (u32, u32),
    rotation: i64,
    pub boxes: Vec<CropBox>,
}

/// One photo of the form.
pub struct Entry {
    pub id: i64,
    name: String,
    pub title: String,
    versions: Vec<PhotoVersion>,
    pub version: Option<i64>,
    sent: Vec<Sent>,
    /// The one file that is sent of it, and that the stage shows. `None`: none.
    pub pick: Option<Cut>,
    /// The user chose: `pick` is theirs.
    touched: bool,
    /// The files (album, version, cut) that were deleted on the server and that the user
    /// chose again, seeing that.
    again: Vec<(String, Option<i64>, Cut)>,
    /// The crops drawn here, each on the version it was drawn on.
    drawn: Vec<(Option<i64>, Shape, DrawnCrop)>,
    pub view: Option<View>,
    /// Why there is no picture of the version.
    pub trouble: Option<String>,
}

impl Entry {
    fn new(p: OpenPhoto) -> Entry {
        Entry {
            id: p.id,
            name: p.name,
            title: p.title,
            versions: p.versions,
            version: p.version,
            sent: p.sent,
            pick: None,
            touched: false,
            again: Vec::new(),
            drawn: Vec::new(),
            view: None,
            trouble: None,
        }
    }

    /// How this version's file for `cut` stands in the album; `None` = none was sent there.
    fn standing(&self, cut: Cut, server: &str, album: &str, there: &[Photo]) -> Option<Standing> {
        find(&self.sent, server, album, self.version, cut, there).map(|(_, now)| now)
    }

    /// The names of its other versions that are in the album.
    pub fn others_there(&self, server: &str, album: &str, there: &[Photo]) -> Vec<String> {
        let mut names = Vec::new();
        for s in self.sent.iter().filter(|s| s.album == album && !s.is_of(self.version)) {
            let name = s.version_name.clone().unwrap_or_else(|| "Original".into());
            if standing(s, server, there) == Some(Standing::There) && !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }

    /// The other addresses it was sent to, for this album.
    pub fn elsewhere(&self, server: &str, album: &str) -> Vec<String> {
        let mut servers: Vec<_> = self.sent.iter().filter(|s| s.album == album && s.server != server).map(|s| s.server.clone()).collect();
        servers.sort();
        servers.dedup();
        servers
    }

    fn square(&self) -> bool {
        self.view.as_ref().is_some_and(|v| v.size.0 == v.size.1)
    }

    /// What is chosen, when it can be sent.
    pub fn ready(&self) -> Option<Cut> {
        self.pick.filter(|c| c.is_some() || !self.square())
    }

    fn draw(&mut self, shape: Shape, change: impl FnOnce(&mut CropBox)) {
        let Some(view) = self.view.as_mut() else { return };
        let Some(on) = view.boxes.iter_mut().find(|b| b.shape == shape) else { return };
        change(on);
        let crop = DrawnCrop { rect: on.rect, rotation: view.rotation };
        self.drawn.retain(|(v, s, _)| (*v, *s) != (view.version, shape));
        self.drawn.push((view.version, shape, crop));
    }
}

/// What the server answered.
struct Seen {
    frames: Vec<Frame>,
    albums: Vec<String>,
    knows_shapes: bool,
}

pub struct SendForm {
    host: DialogHost,
    backend: Backend,
    sender: Entity<Sender>,
    from: Option<CatalogIdentity>,
    /// What was selected when the form opened.
    subject: PublishSubject,
    pub photos: Vec<Entry>,
    /// The photo on the stage.
    pub at: usize,
    /// The photos have been read.
    opened: bool,
    /// Nothing was selected.
    empty: bool,
    last_cuts: Vec<Cut>,
    last_album: Option<String>,
    long_edge: u32,
    /// The server's address, as the sent files are recorded with it.
    address: String,
    server: Option<Seen>,
    asking: bool,
    /// The files that can be made: one per shape of the frames, and the whole photo.
    pub cuts: Vec<Cut>,
    pub album: Option<String>,
    /// What is in the album; `None` until the server has said.
    there: Option<Vec<Photo>>,
    /// Bumped for each album asked about: an older answer is dropped.
    album_attempt: u64,
    pub new_album: Entity<InputState>,
    naming_album: bool,
    pub title: Entity<InputState>,
    /// Put the photo's title in the field on the next render, which has the window.
    fill_title: bool,
    /// Bumped when the shapes change: a picture without their crops is dropped.
    picture_attempt: u64,
    rendering: bool,
    drag: Option<(f64, f64)>,
    stage_max: (f64, f64),
    /// Why the server, the album or the photos could not be read.
    pub error: Option<String>,
    ended: u64,
    _subscriptions: Vec<Subscription>,
}

impl SendForm {
    pub fn new(host: DialogHost, backend: Backend, sender: Entity<Sender>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subject = PublishSubject::take(&host.shell, cx);
        let new_album = cx.new(|cx| InputState::new(window, cx).placeholder("Name of the new album"));
        let title = cx.new(|cx| InputState::new(window, cx).placeholder("Title on the frame"));
        let subscriptions = vec![
            dialog::close_on_switch(&host.model, window, cx),
            cx.subscribe(&title, |this: &mut Self, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = input.read(cx).value().to_string();
                    if let Some(p) = this.photos.get_mut(this.at) {
                        p.title = text;
                    }
                }
            }),
            cx.subscribe(&new_album, |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.create_album(cx);
                }
            }),
            cx.observe(&sender, |this: &mut Self, sender, cx| {
                let ended = sender.read(cx).ended;
                if ended != this.ended {
                    this.ended = ended;
                    this.read_photos(None, cx);
                }
                cx.notify();
            }),
        ];
        cx.on_release(|form: &mut Self, cx| {
            for view in form.photos.iter_mut().filter_map(|p| p.view.take()) {
                cx.defer(move |cx| cx.drop_image(view.image, None));
            }
        })
        .detach();
        // What an earlier send did is not news here.
        let ended = sender.update(cx, |s, _| {
            s.last = s.last.take().filter(|_| s.busy());
            s.ended
        });
        let mut form = SendForm {
            host,
            backend,
            sender,
            from: subject.catalog,
            photos: Vec::new(),
            at: 0,
            opened: false,
            empty: subject.targets.is_empty(),
            subject: subject.clone(),
            last_cuts: Vec::new(),
            last_album: None,
            long_edge: 0,
            address: String::new(),
            server: None,
            asking: false,
            cuts: vec![None],
            album: None,
            there: None,
            album_attempt: 0,
            new_album,
            naming_album: false,
            title,
            fill_title: false,
            picture_attempt: 0,
            rendering: false,
            drag: None,
            stage_max: (STAGE_W, STAGE_H.1),
            error: None,
            ended,
            _subscriptions: subscriptions,
        };
        if form.from.is_none() {
            form.error = Some(NO_ROWS.into());
        } else if !subject.targets.is_empty() {
            form.read_photos(Some(subject), cx);
            form.ask_server(cx);
        }
        form
    }

    /// Run `work` with the catalog on a worker, and `land` its answer here.
    fn run<R: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&chairphoto_core::app::AppState, CatalogIdentity, &Backend) -> Result<R, String> + Send + 'static,
        land: impl FnOnce(&mut Self, Result<R, String>, &mut Context<Self>) + 'static,
    ) {
        let Some(from) = self.from else { return };
        let (app, backend) = (self.host.app.clone(), self.backend.clone());
        let rx = Runner::get(cx).run(move || work(&app, from, &backend));
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("It stopped unexpectedly".into()));
            this.update(cx, |form, cx| {
                land(form, result, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Read the photos: all of them when the form opens (`subject`), and after a send what
    /// was sent of them.
    fn read_photos(&mut self, subject: Option<PublishSubject>, cx: &mut Context<Self>) {
        let ids = match &subject {
            Some(s) => s.targets.clone(),
            None => self.photos.iter().map(|p| p.id).collect(),
        };
        if ids.is_empty() {
            return;
        }
        self.run(cx, move |app, from, _| open(app, from, &ids), move |form, result, cx| match (result, subject) {
            (Err(e), _) => form.error = Some(e),
            (Ok(opening), Some(subject)) => form.start(opening, subject, cx),
            (Ok(opening), None) => {
                form.address = opening.server;
                for p in opening.photos {
                    if let Some(entry) = form.photos.iter_mut().find(|e| e.id == p.id) {
                        entry.again.clear();
                        entry.sent = p.sent;
                    }
                }
                form.read_album(cx);
            }
        });
    }

    fn start(&mut self, opening: Opening, subject: PublishSubject, cx: &mut Context<Self>) {
        self.photos = opening.photos.into_iter().map(Entry::new).collect();
        // The photo the loupe shows goes out as it is shown there; any other, as in the grid.
        let picked = subject.in_loupe || subject.active_version.is_some();
        if let Some(active) = subject.active.filter(|_| picked).and_then(|a| self.photos.iter_mut().find(|p| p.id == a.id)) {
            active.version = subject.active_version;
        }
        (self.last_cuts, self.last_album, self.long_edge) = (opening.last_cuts, opening.last_album, opening.long_edge);
        self.address = opening.server;
        self.opened = true;
        self.fill_title = true;
        self.settle(cx);
    }

    /// After a failure: read again what could not be read.
    pub fn try_again(&mut self, cx: &mut Context<Self>) {
        if !self.opened {
            self.read_photos(Some(self.subject.clone()), cx);
        }
        self.ask_server(cx);
    }

    /// Ask the server for its frames and albums.
    pub fn ask_server(&mut self, cx: &mut Context<Self>) {
        if self.asking {
            return;
        }
        self.asking = true;
        self.error = None;
        self.run(cx, |app, from, backend| look(app, from, &backend.connect), |form, result, cx| {
            form.asking = false;
            match result {
                Ok(house) => form.answered(house),
                Err(e) => form.error = Some(e),
            }
            form.settle(cx);
        });
    }

    fn answered(&mut self, house: House) {
        let frames: Vec<Frame> =
            house.frames.into_iter().map(|d| Frame { name: d.name, size: d.size, portrait: d.portrait }).collect();
        self.cuts = all_cuts(&frames);
        self.server = Some(Seen { frames, albums: house.albums, knows_shapes: house.features.shape });
    }

    /// The photos or the server's answer landed: with both, pick the album and what to send.
    fn settle(&mut self, cx: &mut Context<Self>) {
        if !self.opened || self.asking {
            return;
        }
        // The pictures were rendered without the crops of shapes that are known only now.
        self.picture_attempt += 1;
        self.drop_views(|_| true, cx);
        if let Some(server) = &self.server {
            let listed = |a: &String| server.albums.contains(a);
            if self.album.is_none() {
                self.album = self.last_album.clone().filter(listed);
            }
            self.preselect();
            self.read_album(cx);
        }
        self.render_next(cx);
    }

    /// The shape whose crop is on the stage: the chosen one's.
    pub fn shown(&self) -> Cut {
        self.photos.get(self.at).and_then(|p| p.pick).flatten()
    }

    /// Choose for every photo the user has not chosen for. No choice, theirs or not, stays on
    /// a file that was changed or deleted on the server before they saw that.
    fn preselect(&mut self) {
        let there = self.there.as_deref().unwrap_or_default();
        let album = self.album.as_deref().unwrap_or_default();
        for p in &mut self.photos {
            let (mut kept, mut lost) = (Vec::new(), Vec::new());
            if self.there.is_some() {
                for &cut in &self.cuts {
                    match p.standing(cut, &self.address, album, there) {
                        Some(Standing::There) => kept.push(cut),
                        Some(_) => lost.push(cut),
                        None => {}
                    }
                }
            }
            if p.touched {
                let known = |c: &Cut| p.again.contains(&(album.to_string(), p.version, *c));
                p.pick = p.pick.filter(|c| !lost.contains(c) || known(c));
            } else {
                p.pick = starting_cut(&self.cuts, &kept, &lost, &self.last_cuts);
            }
        }
    }

    pub fn pick_album(&mut self, album: String, cx: &mut Context<Self>) {
        self.album = Some(album);
        self.read_album(cx);
    }

    /// Ask what is in the chosen album.
    fn read_album(&mut self, cx: &mut Context<Self>) {
        self.album_attempt += 1;
        self.there = None;
        let attempt = self.album_attempt;
        let Some(album) = self.album.clone() else { return cx.notify() };
        self.run(cx, move |app, from, backend| photos_in(app, from, &backend.connect, &album), move |form, result, _| {
            if form.album_attempt != attempt {
                return;
            }
            match result {
                Ok(there) => {
                    form.there = Some(there);
                    form.error = None;
                    form.preselect();
                }
                Err(e) => form.error = Some(e),
            }
        });
    }

    pub fn create_album(&mut self, cx: &mut Context<Self>) {
        let name = self.new_album.read(cx).value().trim().to_string();
        if name.is_empty() {
            return;
        }
        let attempt = self.album_attempt;
        self.run(cx, move |app, from, backend| create_album(app, from, &backend.connect, &name), move |form, result, cx| match result {
            Ok(album) => {
                if let Some(server) = form.server.as_mut().filter(|s| !s.albums.contains(&album)) {
                    server.albums.push(album.clone());
                }
                form.naming_album = false;
                // Not when another album was chosen meanwhile.
                if form.album_attempt == attempt {
                    form.pick_album(album, cx);
                }
            }
            Err(e) => form.error = Some(e),
        });
    }

    // ── The photo on the stage ────────────────────────────────────────────────

    /// Show photo `at`.
    pub fn go(&mut self, at: usize, cx: &mut Context<Self>) {
        if at >= self.photos.len() || at == self.at {
            return;
        }
        self.at = at;
        self.fill_title = true;
        self.drag = None;
        self.drop_views(|i| i.abs_diff(at) > KEEP, cx);
        self.render_next(cx);
        cx.notify();
    }

    pub fn pick_version(&mut self, version: Option<i64>, cx: &mut Context<Self>) {
        let Some(p) = self.photos.get_mut(self.at) else { return };
        if p.version != version {
            p.version = version;
            let at = self.at;
            self.drop_views(|i| i == at, cx);
            self.preselect();
            self.render_next(cx);
        }
    }

    /// Send this photo as `cut`, and put its crop on the stage. `None`: do not send it.
    pub fn choose(&mut self, pick: Option<Cut>, cx: &mut Context<Self>) {
        let Some(p) = self.photos.get_mut(self.at) else { return };
        p.touched = true;
        if let (Some(cut), Some(album), Some(there)) = (pick, &self.album, &self.there) {
            let file = (album.clone(), p.version, cut);
            p.again.retain(|f| *f != file);
            if p.standing(cut, &self.address, album, there) == Some(Standing::Gone) {
                p.again.push(file);
            }
        }
        p.pick = pick;
        self.drag = None;
        cx.notify();
    }

    /// Change the crop on the stage.
    pub fn draw(&mut self, change: impl FnOnce(&mut CropBox), cx: &mut Context<Self>) {
        if let (Some(shape), Some(p)) = (self.shown(), self.photos.get_mut(self.at)) {
            p.draw(shape, change);
            cx.notify();
        }
    }

    pub fn drag_by(&mut self, dx: f64, dy: f64, cx: &mut Context<Self>) {
        let max = self.stage_max;
        self.draw(|b| b.move_by(dx, dy, stage_size(b.aspect, max)), cx);
    }

    /// Let go of the pictures of the photos at the places `which` names, to be rendered
    /// again when they are needed.
    fn drop_views(&mut self, which: impl Fn(usize) -> bool, cx: &mut Context<Self>) {
        for (_, p) in self.photos.iter_mut().enumerate().filter(|(i, _)| which(*i)) {
            p.trouble = None;
            if let Some(view) = p.view.take() {
                cx.defer(move |cx| cx.drop_image(view.image, None));
            }
        }
    }

    /// Render the picture that is needed next, if any: the photo shown, else the one after.
    fn render_next(&mut self, cx: &mut Context<Self>) {
        let needed = |i: &usize| self.photos.get(*i).is_some_and(|p| p.view.is_none() && p.trouble.is_none());
        let Some(i) = [self.at, self.at + 1].into_iter().find(needed) else { return };
        if self.rendering {
            return;
        }
        self.rendering = true;
        let attempt = self.picture_attempt;
        let (id, version) = (self.photos[i].id, self.photos[i].version);
        let shapes: Vec<Shape> = self.cuts.iter().flatten().copied().collect();
        self.run(
            cx,
            move |app, from, backend| {
                let p = picture(app, from, id, version, &shapes, &backend.frames)?;
                Ok((crate::image_store::to_bgra(p.image), p.size, p.rotation, p.crops))
            },
            move |form, result, cx| {
                form.rendering = false;
                let wanted = form.picture_attempt == attempt && i.abs_diff(form.at) <= KEEP;
                let p = &mut form.photos[i];
                if !wanted || p.version != version || p.view.is_some() {
                    if let Ok((image, ..)) = result {
                        cx.defer(move |cx| cx.drop_image(image, None));
                    }
                    form.render_next(cx);
                    return;
                }
                match result {
                    Ok((image, size, rotation, crops)) => {
                        let aspect = f64::from(size.0) / f64::from(size.1);
                        let drawn = |shape: Shape| {
                            let (_, _, d) = p.drawn.iter().find(|(v, s, _)| (*v, *s) == (version, shape))?;
                            d.on(aspect, shape.aspect(), rotation)
                        };
                        let boxes = crops.iter().map(|&(shape, rect, _)| CropBox { aspect, shape, rect: drawn(shape).unwrap_or(rect) }).collect();
                        p.view = Some(View { version, image, size, rotation, boxes });
                    }
                    Err(e) => p.trouble = Some(e),
                }
                form.render_next(cx);
            },
        );
    }

    // ── Sending ───────────────────────────────────────────────────────────────

    /// How many photos have a file to send.
    pub fn ready_photos(&self) -> usize {
        self.photos.iter().filter(|p| p.ready().is_some()).count()
    }

    pub fn can_send(&self, cx: &App) -> bool {
        self.there.is_some() && self.ready_photos() > 0 && !self.sender.read(cx).busy()
    }

    pub fn send(&mut self, cx: &mut Context<Self>) {
        let (Some(from), Some(album), true) = (self.from, self.album.clone(), self.can_send(cx)) else { return };
        // What the next photo starts with: the choice on the stage, else another photo's.
        let chosen = self.photos.get(self.at).and_then(Entry::ready).or_else(|| self.photos.iter().find_map(Entry::ready));
        let photos = self
            .photos
            .iter()
            .map(|p| SendPhoto {
                photo_id: p.id,
                version: p.version,
                title: p.title.clone(),
                cuts: p.ready().into_iter().collect(),
                again: p.again.iter().filter(|(a, v, _)| *a == album && *v == p.version).map(|f| f.2).collect(),
                drawn: p.drawn.iter().filter(|(v, ..)| *v == p.version).map(|&(_, s, d)| (s, d)).collect(),
            })
            .collect();
        self.sender.update(cx, |s, cx| s.send(from, album, chosen.into_iter().collect(), photos, cx));
    }

    // ── What it looks like ────────────────────────────────────────────────────

    fn stage(&self, colors: Colors, cx: &mut Context<Self>) -> AnyElement {
        let (max_w, max_h) = self.stage_max;
        let frame = div().w(px(max_w as f32)).h(px(max_h as f32)).flex().items_center().justify_center().bg(colors.line.opacity(0.35));
        let Some(p) = self.photos.get(self.at) else { return frame.child(ui::sub("Reading…", colors)).into_any_element() };
        let Some(view) = &p.view else {
            let text = p.trouble.clone().unwrap_or_else(|| "Rendering…".into());
            return frame.child(div().id("chairframe-no-picture").px(px(24.)).child(ui::sub(text, colors)).test_support()).into_any_element();
        };
        let aspect = f64::from(view.size.0) / f64::from(view.size.1);
        let (w, h) = stage_size(aspect, self.stage_max);
        let at = |l: f64, t: f64, w: f64, h: f64| div().absolute().left(px(l as f32)).top(px(t as f32)).w(px(w as f32)).h(px(h as f32));
        let mut stage = div()
            .id("chairframe-stage")
            .relative()
            .w(px(w as f32))
            .h(px(h as f32))
            .overflow_hidden()
            .child(img(view.image.clone()).absolute().left(px(0.)).top(px(0.)).w(px(w as f32)).h(px(h as f32)).object_fit(ObjectFit::Fill));
        if let Some(b) = self.shown().and_then(|shape| view.boxes.iter().find(|b| b.shape == shape)) {
            let (x, y, bw, bh) = (b.rect.x * w, b.rect.y * h, b.rect.w * w, b.rect.h * h);
            let shade = |l, t, w: f64, h: f64| at(l, t, w.max(0.), h.max(0.)).bg(gpui_kit::black().opacity(0.6));
            stage = stage
                .cursor_move()
                .on_mouse_down(MouseButton::Left, cx.listener(|form, e: &MouseDownEvent, _, cx| {
                    form.drag = Some((f64::from(e.position.x), f64::from(e.position.y)));
                    cx.notify();
                }))
                .on_scroll_wheel(cx.listener(|form, e: &ScrollWheelEvent, _, cx| {
                    let dy = f64::from(e.delta.pixel_delta(px(16.)).y);
                    if dy != 0.0 {
                        form.draw(|b| b.zoom(if dy > 0.0 { ZOOM_STEP } else { 1.0 / ZOOM_STEP }), cx);
                    }
                }))
                .child(shade(0., 0., w, y))
                .child(shade(0., y + bh, w, h - y - bh))
                .child(shade(0., y, x, bh))
                .child(shade(x + bw, y, w - x - bw, bh))
                .child(at(x, y, bw, bh).id("chairframe-crop").border_1().border_color(gpui_kit::white()).test_support())
                .child(self.follow_the_pointer(cx));
        }
        frame.child(stage.test_support()).into_any_element()
    }

    /// While the crop is dragged, follow the pointer also outside the stage.
    fn follow_the_pointer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (this, dragging) = (cx.weak_entity(), self.drag.is_some());
        canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                if !dragging {
                    return;
                }
                let form = this.clone();
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble {
                        form.update(cx, |form, cx| {
                            let (x, y) = (f64::from(e.position.x), f64::from(e.position.y));
                            if let Some((from_x, from_y)) = form.drag.replace((x, y)) {
                                form.drag_by(x - from_x, y - from_y, cx);
                            }
                        })
                        .ok();
                    }
                });
                let form = this.clone();
                window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble && e.button == MouseButton::Left {
                        form.update(cx, |form, cx| {
                            form.drag = None;
                            cx.notify();
                        })
                        .ok();
                    }
                });
            },
        )
        .absolute()
        .size_full()
    }

    /// Under the stage: which photo it is, and the crop's buttons.
    fn under_the_stage(&self, colors: Colors, cx: &mut Context<Self>) -> impl IntoElement {
        let (at, n) = (self.at, self.photos.len());
        let mut row = ui::row();
        if let Some(p) = self.photos.get(at) {
            row = row.child(div().id("chairframe-name").child(ui::sub(p.name.clone(), colors)).test_support());
        }
        if n > 1 {
            let (back, on) = (at > 0, at + 1 < n);
            row = row
                .child(ui::clickable(ui::chip("chairframe-previous", "Previous", back, colors), back, cx.listener(move |f, _, _, cx| f.go(f.at.saturating_sub(1), cx))))
                .child(ui::clickable(ui::chip("chairframe-next", "Next", on, colors), on, cx.listener(|f, _, _, cx| f.go(f.at + 1, cx))))
                .child(div().id("chairframe-place").child(ui::sub(format!("{} of {n}", at + 1), colors)).test_support());
        }
        if self.shown().is_some() && self.photos.get(at).is_some_and(|p| p.view.is_some()) {
            let button = |id: &'static str, label: &'static str, change: fn(&mut CropBox)| {
                ui::clickable(ui::chip(id, label, true, colors), true, cx.listener(move |f, _, _, cx| f.draw(change, cx)))
            };
            row = row
                .child(div().flex_1())
                .child(button("chairframe-zoom-in", "Zoom in", |b| b.zoom(ZOOM_STEP)))
                .child(button("chairframe-zoom-out", "Zoom out", |b| b.zoom(1.0 / ZOOM_STEP)))
                .child(button("chairframe-reset", "Reset", CropBox::reset));
        }
        row
    }

    fn albums(&self, colors: Colors, cx: &mut Context<Self>) -> impl IntoElement {
        let albums = self.server.as_ref().map(|s| s.albums.clone()).unwrap_or_default();
        let (this, chosen) = (cx.entity().downgrade(), self.album.clone());
        let label: SharedString = chosen.clone().unwrap_or_else(|| "Choose an album".into()).into();
        let menu = Button::new("chairframe-album").outline().small().label(label).disabled(albums.is_empty()).dropdown_menu(move |mut menu, _, _| {
            for album in &albums {
                let (this, name) = (this.clone(), album.clone());
                menu = menu.item(PopupMenuItem::new(album.clone()).checked(chosen.as_ref() == Some(album)).on_click(
                    move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                        this.update(cx, |form, cx| form.pick_album(name.clone(), cx)).ok();
                    },
                ));
            }
            menu
        });
        let can = self.server.is_some();
        let mut col = div().flex().flex_col().gap(px(6.)).child(ui::label("Album", colors)).child(ui::row().child(menu).child(ui::clickable(
            ui::chip("chairframe-new-album", "New album…", can, colors),
            can,
            cx.listener(|f, _, window, cx| {
                f.naming_album = !f.naming_album;
                if f.naming_album {
                    f.new_album.update(cx, |i, cx| i.set_value("", window, cx));
                    f.new_album.update(cx, |i, cx| i.focus(window, cx));
                }
                cx.notify();
            }),
        )));
        if self.naming_album {
            col = col.child(
                ui::row()
                    .child(div().id("chairframe-album-name").w(px(190.)).child(Input::new(&self.new_album)).test_support())
                    .child(ui::clickable(ui::chip("chairframe-create-album", "Create", true, colors), true, cx.listener(|f, _, _, cx| f.create_album(cx)))),
            );
        }
        col
    }

    /// One row per file that can be made, of which one is chosen: the frames it plays on, and
    /// what there is to know about it. Then what each frame plays.
    fn shapes(&self, colors: Colors, cx: &mut Context<Self>) -> impl IntoElement {
        let mut col = div().flex().flex_col().gap(px(2.)).child(ui::label("Send as", colors));
        let (Some(server), Some(p)) = (&self.server, self.photos.get(self.at)) else { return col };
        let size = p.view.as_ref().map(|v| v.size);
        for &cut in &self.cuts {
            let id = cut.map_or_else(|| "whole".into(), |s| s.to_string());
            let square = cut.is_none() && p.square();
            let on = !square && p.pick == Some(cut);
            let mut notes = Vec::new();
            let frames = plays_on(cut, size, &server.frames);
            if square {
                notes.push("The frames cannot show a square photo whole".into());
            } else if !frames.is_empty() {
                notes.push(format!("Plays on {}", frames.join(", ")));
            } else if cut.is_some() {
                notes.push(if server.knows_shapes {
                    "No frame has this shape: the file waits in the album until one does".into()
                } else {
                    "No frame has this shape".into()
                });
            } else if size.is_some() {
                notes.push("No frame hangs this way".into());
            }
            let boxed = cut.zip(p.view.as_ref()).and_then(|(shape, v)| v.boxes.iter().find(|b| b.shape == shape).zip(Some(v.size)));
            if let Some((b, size)) = boxed {
                let soft = soft_on(b.rect, b.shape, size, self.long_edge, &server.frames);
                if !soft.is_empty() {
                    notes.push(format!("Soft on {}", soft.join(", ")));
                }
            }
            if let (Some(album), Some(there)) = (&self.album, &self.there) {
                match p.standing(cut, &self.address, album, there) {
                    Some(Standing::There) => notes.push("In the album; sending replaces it".into()),
                    Some(Standing::Changed) => notes.push("Changed on the server since; sending leaves it alone".into()),
                    Some(Standing::Gone) => notes.push("Was deleted on the server".into()),
                    None => {}
                }
            }
            col = col.child(choice(format!("chairframe-cut-{id}"), cut_label(cut), notes.join(". "), on, !square, colors, cx.listener(move |form, _, _, cx| form.choose(Some(cut), cx))));
        }
        if self.photos.len() > 1 {
            let skip = cx.listener(|form: &mut Self, _: &ClickEvent, _, cx| form.choose(None, cx));
            col = col.child(choice("chairframe-cut-none".into(), "Do not send this photo".into(), String::new(), p.pick.is_none(), true, colors, skip));
        }
        if let (Some(cut), Some(album), Some(there)) = (p.ready(), &self.album, &self.there) {
            let is_there = |c: &Cut| p.standing(*c, &self.address, album, there) == Some(Standing::There);
            let others: Vec<Cut> = self.cuts.iter().copied().filter(|c| *c != cut && is_there(c)).collect();
            let twice = shown_twice(cut, &others, size, &server.frames, server.knows_shapes);
            if !twice.is_empty() {
                let text = format!(
                    "{} will show this photo twice: {album} has another shape of it. To show only this one, remove the photo in the inspector's Publish tab first.",
                    twice.join(", ")
                );
                col = col.child(div().id("chairframe-twice").child(ui::sub(text, colors)).test_support());
            }
        }
        if let (Some(album), Some(there)) = (&self.album, &self.there) {
            let others = p.others_there(&self.address, album, there);
            if !others.is_empty() {
                let text = format!("Another version is in {album} already: {}. The frames may show both.", others.join(", "));
                col = col.child(div().id("chairframe-other-version").child(ui::sub(text, colors)).test_support());
            }
        }
        let elsewhere = self.album.as_ref().map(|album| p.elsewhere(&self.address, album)).unwrap_or_default();
        if !elsewhere.is_empty() {
            let text = format!(
                "This photo was sent to {} before. If that is the same server, moved, say so in Preferences first: otherwise it gets a second file.",
                elsewhere.join(", ")
            );
            col = col.child(div().id("chairframe-sent-elsewhere").child(ui::sub(text, colors)).test_support());
        }
        if !server.frames.is_empty() {
            col = col.child(div().pt(px(8.)).child(ui::label("Frames", colors)));
        }
        for (i, frame) in server.frames.iter().enumerate() {
            let line = ui::sub(frame.accepts(&self.cuts), colors);
            col = col.child(div().id(SharedString::from(format!("chairframe-frame-{i}"))).child(line).test_support());
        }
        col
    }

    /// What Send sends of several photos: "2 as 9:16, 1 as Whole photo".
    pub fn summary(&self) -> String {
        let count = |cut: Cut| self.photos.iter().filter(|p| p.ready() == Some(cut)).count();
        let parts = self.cuts.iter().map(|&c| (count(c), c)).filter(|(n, _)| *n > 0);
        parts.map(|(n, c)| format!("{n} as {}", cut_label(c))).collect::<Vec<_>>().join(", ")
    }

    fn footer(&self, colors: Colors, cx: &mut Context<Self>) -> impl IntoElement {
        let sender = self.sender.read(cx);
        let (busy, cancelling, progress, last) = (sender.busy(), sender.cancelling(), sender.progress(), sender.last.clone());
        let (can, n) = (self.can_send(cx), self.ready_photos());
        let label = match self.photos.as_slice() {
            [one] => one.ready().map_or("Send".into(), |cut| cut.map_or("Send whole photo".into(), |s| format!("Send {}", s.label()))),
            _ => format!("Send {}", ui::plural(n, "photo", "photos")),
        };
        let mut row = ui::row().child(ui::clickable(ui::primary("chairframe-send", label, can, colors), can, cx.listener(|f, _, _, cx| f.send(cx))));
        let status = if cancelling {
            "Stopping after this file…".into()
        } else if let Some((done, total)) = progress {
            format!("{done} of {} sent", ui::plural(total, "file", "files"))
        } else if busy {
            "Starting…".into()
        } else if let Some(last) = &last {
            line_of(last)
        } else if self.asking {
            "Asking the server…".into()
        } else if self.server.is_some() && self.album.is_none() {
            "Choose an album.".into()
        } else if self.there.is_some() && n == 0 {
            "Choose what to send.".into()
        } else if self.there.is_some() && self.photos.len() > 1 {
            self.summary()
        } else {
            String::new()
        };
        if busy && !cancelling {
            let cancel = cx.listener(|f: &mut Self, _: &ClickEvent, _, cx| f.sender.update(cx, |s, cx| s.cancel(cx)));
            row = row.child(ui::clickable(ui::chip("chairframe-cancel", "Cancel", true, colors), true, cancel));
        }
        row = row.child(div().id("chairframe-status").flex_1().child(ui::sub(status, colors)).test_support());
        let mut col = div().flex().flex_col().gap(px(8.)).child(row);
        // One problem is in the line above.
        if let Some(last) = last.filter(|l| !busy && l.problems.len() > 1) {
            let lines = last.problems.iter().map(|p| ui::sub(p.clone(), colors));
            col = col.child(div().id("chairframe-problems").max_h(px(120.)).overflow_y_scroll().flex().flex_col().children(lines).test_support());
        }
        col
    }
}

/// One of the things to choose from, with a line about it.
fn choice(
    id: String,
    label: String,
    note: String,
    on: bool,
    can: bool,
    colors: Colors,
    choose: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let dot = div().size(px(6.)).rounded_full().when(on, |d| d.bg(colors.accent));
    let ring = div().size(px(14.)).flex().items_center().justify_center().rounded_full().border_1();
    let ring = ring.border_color(if on { colors.accent } else { colors.dim }).child(dot);
    let row = div()
        .id(SharedString::from(id))
        .flex()
        .flex_col()
        .gap(px(2.))
        .px(px(8.))
        .py(px(6.))
        .rounded(px(4.))
        .border_1()
        .border_color(if on { colors.accent } else { gpui_kit::transparent_black() })
        .child(div().flex().items_center().gap(px(8.)).child(ring).child(div().text_color(if can { colors.txt } else { colors.dim }).child(label)))
        .when(!note.is_empty(), |r| r.child(div().pl(px(22.)).child(ui::sub(note, colors))));
    ui::clickable(row.when(can, |r| r.cursor_pointer()), can, choose)
}

impl Render for SendForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = Colors::get(cx);
        let body = ui::body().id("chairframe-form").text_size(TEXT_BODY);
        if self.empty {
            return body.child(ui::empty("chairframe-empty", "Select a photo", colors)).test_support();
        }
        self.stage_max = (STAGE_W, (f64::from(window.viewport_size().height) - AROUND_STAGE).clamp(STAGE_H.0, STAGE_H.1));
        if std::mem::take(&mut self.fill_title) {
            let title = self.photos.get(self.at).map(|p| p.title.clone()).unwrap_or_default();
            self.title.update(cx, |i, cx| i.set_value(title, window, cx));
        }
        let mut controls = div().w(px(CONTROLS_W)).flex().flex_col().gap(px(12.)).child(self.albums(colors, cx));
        if let Some(p) = self.photos.get(self.at) {
            let versions = VersionPicker { versions: p.versions.clone(), chosen: p.version };
            let menu = versions.menu("chairframe-version", cx.entity().downgrade(), |f: &mut Self, v, cx| f.pick_version(v, cx));
            let part = |label: &'static str| div().flex().flex_col().gap(px(6.)).child(ui::label(label, colors));
            controls = controls
                .child(part("Version").child(div().child(menu)))
                .child(part("Title").child(div().id("chairframe-title").child(Input::new(&self.title)).test_support()))
                .child(self.shapes(colors, cx));
        }
        let stage = div().flex().flex_col().gap(px(8.)).w(px(STAGE_W as f32)).child(self.stage(colors, cx)).child(self.under_the_stage(colors, cx));
        body.child(div().flex().flex_row().flex_wrap().items_start().gap(px(20.)).child(stage).child(controls))
            .when_some(self.error.clone(), |b, e| {
                let again = !self.asking && self.from.is_some();
                b.child(ui::row().child(ui::error("chairframe-error", e, colors)).child(ui::clickable(
                    ui::chip("chairframe-try-again", "Try again", again, colors),
                    again,
                    cx.listener(|f, _, _, cx| f.try_again(cx)),
                )))
            })
            .child(self.footer(colors, cx))
            .test_support()
    }
}
