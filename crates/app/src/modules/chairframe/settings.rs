//! Preferences → ChairFrame: the server's address and key, the size of the files, and what
//! they say about a photo. Save keeps them and then asks the server what it has, so a wrong
//! address or key shows at once.
//!
//! The tab outlives a catalog switch, so it follows the open catalog, as the OAuth sections
//! do (`publishing::oauth`): a switch empties it and drops every answer in flight, the next
//! catalog read fills it again, and Save refuses until the fields show that catalog's values.
//!
//! Photos that were removed from the catalog have no inspector to be taken off the frames in:
//! their files are listed here, with Remove. And after the address was changed, this is where
//! the user says that it is still the same server.

use super::super::ModuleHost;
use super::published::line_of_removal;
use crate::model::AppModelEvent;
use crate::modules::publishing::oauth::NOT_LOADED;
use crate::shell::style::{Colors, TEXT_BODY};
use crate::storage::{ui, Runner};
use chairphoto_core::app::chairframe::{forget, leftovers, look, read_settings, remove, save_settings, server_moved, Connect, Leftovers, House, Settings, LONG_EDGES};
use chairphoto_core::app::{AppState, CatalogIdentity, CoreEvent};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::Disableable as _;
use gpui_kit::prelude::*;
use gpui_kit::{div, px, Context, Entity, FontWeight, SharedString, Subscription, TestSupportExt as _, Window};

pub struct ChairframeSettings {
    app: AppState,
    connect: Connect,
    pub address: Entity<InputState>,
    pub key: Entity<InputState>,
    /// The size and the switches as shown. The address and key are the two fields'.
    pub shown: Settings,
    /// The address and key to put in the fields on the next render, which has the window.
    fill: Option<(String, String)>,
    /// The catalog the values were read from; `None` until they are.
    pub loaded: Option<CatalogIdentity>,
    /// Bumped by a switch: an answer for the catalog before is dropped.
    generation: u64,
    /// A Save is being written: the next one waits, so that the last one is what is kept.
    saving: bool,
    pub status: String,
    /// The files no photo's inspector can take off the frames.
    pub left: Leftovers,
    /// The address as it is saved.
    saved: String,
    /// The strays' Remove was pressed once.
    asking: bool,
    removing: bool,
    /// The address whose "moved" was pressed once.
    asking_moved: Option<String>,
    /// Why files are still at another address.
    pub moved_note: Option<String>,
    /// What the last Remove did.
    pub strays_note: Option<String>,
    _events: Subscription,
}

impl ChairframeSettings {
    pub fn new(host: &ModuleHost, connect: Connect, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let address = cx.new(|cx| InputState::new(window, cx).placeholder("http://192.168.1.13:8090"));
        let key = cx.new(|cx| InputState::new(window, cx).masked(true));
        let _events = cx.subscribe(host.model(), |this: &mut Self, model, event: &AppModelEvent, cx| match event {
            AppModelEvent::Core(CoreEvent::CatalogSwitched(_)) => this.clear(cx),
            AppModelEvent::CatalogRead => {
                let open = model.read(cx).catalog_identity();
                if let Some(open) = open.filter(|&o| Some(o) != this.loaded) {
                    this.clear(cx);
                    this.load(open, cx);
                } else if let Some(open) = open {
                    // A photo may have been removed.
                    this.read_leftovers(open, cx);
                }
            }
            _ => {}
        });
        let mut view = ChairframeSettings {
            app: host.model().read(cx).state().clone(),
            connect,
            address,
            key,
            shown: Settings::default(),
            fill: None,
            loaded: None,
            generation: 0,
            saving: false,
            status: String::new(),
            left: Leftovers::default(),
            saved: String::new(),
            asking: false,
            removing: false,
            asking_moved: None,
            moved_note: None,
            strays_note: None,
            _events,
        };
        if let Some(open) = host.settings().catalog() {
            view.load(open, cx);
        }
        view
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.loaded = None;
        self.saving = false;
        self.shown = Settings::default();
        self.fill = Some(Default::default());
        self.status.clear();
        self.left = Leftovers::default();
        self.saved.clear();
        (self.asking, self.removing, self.strays_note) = (false, false, None);
        (self.asking_moved, self.moved_note) = (None, None);
        cx.notify();
    }

    fn run<R: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&AppState, &Connect) -> Result<R, String> + Send + 'static,
        land: impl FnOnce(&mut Self, Result<R, String>, &mut Context<Self>) + 'static,
    ) {
        let (app, connect, generation) = (self.app.clone(), self.connect.clone(), self.generation);
        let rx = Runner::get(cx).run(move || work(&app, &connect));
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("It stopped unexpectedly".into()));
            this.update(cx, |v, cx| {
                if v.generation == generation {
                    land(v, result, cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn load(&mut self, from: CatalogIdentity, cx: &mut Context<Self>) {
        self.run(cx, move |app, _| read_settings(app, from), move |v, result, _| match result {
            Ok(settings) => {
                v.fill = Some((settings.address.clone(), settings.key.clone()));
                v.saved = settings.server();
                v.shown = settings;
                v.loaded = Some(from);
            }
            Err(e) => v.status = e,
        });
        self.read_leftovers(from, cx);
    }

    fn read_leftovers(&mut self, from: CatalogIdentity, cx: &mut Context<Self>) {
        self.run(cx, move |app, _| leftovers(app, from), |v, result, _| match result {
            Ok(left) if left == v.left => {}
            Ok(left) => (v.left, v.asking, v.asking_moved) = (left, false, None),
            Err(e) => v.strays_note = Some(e),
        });
    }

    /// Delete the listed files on the server, or only `forget` them.
    fn clear_strays(&mut self, only_forget: bool, cx: &mut Context<Self>) {
        let Some(from) = self.loaded.filter(|_| !self.removing) else { return };
        let files: Vec<i64> = self.left.strays.iter().map(|s| s.id).collect();
        (self.removing, self.asking, self.strays_note) = (true, false, None);
        let work = move |app: &AppState, connect: &Connect| match only_forget {
            true => forget(app, from, &files).map(|()| "Forgot them. Nothing was deleted.".to_string()),
            false => remove(app, from, connect, &files).map(|r| line_of_removal("the frames", &r)),
        };
        self.run(cx, work, move |v, result, cx| {
            v.removing = false;
            v.strays_note = Some(result.unwrap_or_else(|e| e));
            v.read_leftovers(from, cx);
        });
    }

    /// The server that was at `old` is the one at the address saved now.
    fn moved(&mut self, old: String, cx: &mut Context<Self>) {
        let Some(from) = self.loaded.filter(|_| !self.removing) else { return };
        let to = self.saved.clone();
        (self.removing, self.asking_moved, self.moved_note) = (true, None, None);
        self.run(cx, move |app, _| server_moved(app, from, &old, &to), move |v, result, cx| {
            v.removing = false;
            v.moved_note = match result {
                Ok(0) => None,
                Ok(n) => Some(format!(
                    "{} stayed behind: a file of the same name was sent to the new address since. Forget the old one in the photo's Publish tab, or below if the photo is no longer in the catalog.",
                    ui::plural(n, "file", "files")
                )),
                Err(e) => Some(e),
            };
            v.read_leftovers(from, cx);
        });
    }

    fn render_elsewhere(&self, colors: Colors, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.left.elsewhere.is_empty() || self.saved.is_empty() {
            return None;
        }
        let on = !self.removing;
        let mut col = div().id("chairframe-elsewhere").flex().flex_col().gap(px(4.)).child(ui::label("Files sent to another address", colors));
        for (i, (server, n)) in self.left.elsewhere.iter().enumerate() {
            let old = server.clone();
            let chip = |name: &str, label: String| ui::chip(SharedString::from(format!("chairframe-{name}-{i}")), label, on, colors);
            col = col.child(ui::sub(format!("{} to {server}", ui::plural(*n, "file", "files")), colors));
            col = col.child(if self.asking_moved.as_ref() == Some(server) {
                ui::row()
                    .child(ui::clickable(
                        chip("moved-yes", format!("Yes, it is at {} now", self.saved)),
                        on,
                        cx.listener(move |v, _, _, cx| v.moved(old.clone(), cx)),
                    ))
                    .child(ui::clickable(chip("moved-no", "No".into()), on, cx.listener(|v, _, _, cx| {
                        v.asking_moved = None;
                        cx.notify();
                    })))
            } else {
                ui::row().child(ui::clickable(chip("moved", "It is the same server, moved…".into()), on, cx.listener(move |v, _, _, cx| {
                    v.asking_moved = Some(old.clone());
                    cx.notify();
                })))
            });
        }
        col = col.children(self.moved_note.clone().map(|note| ui::sub(note, colors)));
        let why = format!("If they are on the server at {} now, ChairPhoto can replace and remove them again. This cannot be undone.", self.saved);
        Some(col.child(ui::sub(why, colors)).test_support())
    }

    fn render_strays(&self, colors: Colors, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.left.strays.is_empty() && self.strays_note.is_none() {
            return None;
        }
        const LISTED: usize = 8;
        let n = self.left.strays.len();
        let mut col = div().id("chairframe-strays").flex().flex_col().gap(px(4.)).child(ui::label("Photos no longer in this catalog", colors));
        if n > 0 {
            let on = !self.removing;
            col = col.child(ui::sub(format!("{} of theirs may still be on the frames:", ui::plural(n, "file", "files")), colors));
            let lines = self.left.strays.iter().take(LISTED).map(|s| {
                let at = if s.server == self.saved { String::new() } else { format!(" · {}", s.server) };
                ui::sub(format!("{} · {}{at}", s.album, s.name), colors)
            });
            col = col.children(lines);
            if n > LISTED {
                col = col.child(ui::sub(format!("and {} more", n - LISTED), colors));
            }
            let chip = |id: &'static str, label: &'static str| ui::chip(id, label, on, colors);
            col = col.child(if self.asking {
                ui::row()
                    .child(ui::clickable(chip("chairframe-strays-yes", "Remove from the frames"), on, cx.listener(|v, _, _, cx| v.clear_strays(false, cx))))
                    .child(ui::clickable(chip("chairframe-strays-forget", "Only forget them"), on, cx.listener(|v, _, _, cx| v.clear_strays(true, cx))))
                    .child(ui::clickable(chip("chairframe-strays-no", "Keep"), on, cx.listener(|v, _, _, cx| {
                        v.asking = false;
                        cx.notify();
                    })))
            } else {
                ui::row().child(ui::clickable(chip("chairframe-strays-remove", "Remove…"), on, cx.listener(|v, _, _, cx| {
                    v.asking = true;
                    cx.notify();
                })))
            });
        }
        Some(col.children(self.strays_note.clone().map(|note| ui::sub(note, colors))).test_support())
    }

    /// Save, then ask the server what it has.
    pub fn save(&mut self, cx: &mut Context<Self>) {
        let Some(from) = self.loaded else {
            self.status = NOT_LOADED.into();
            cx.notify();
            return;
        };
        if self.saving {
            return;
        }
        let (address, key) = match &self.fill {
            Some(waiting) => waiting.clone(),
            None => (self.address.read(cx).value().to_string(), self.key.read(cx).value().to_string()),
        };
        let settings = Settings { address: address.trim().into(), key: key.trim().into(), ..self.shown.clone() };
        let (off, saved_as) = (settings.address.is_empty(), settings.server());
        self.status = "Saving…".into();
        self.saving = true;
        self.run(cx, move |app, _| save_settings(app, from, &settings), move |v, saved, cx| {
            v.saving = false;
            if saved.is_ok() {
                v.saved = saved_as;
                v.read_leftovers(from, cx);
            }
            match saved {
                Err(e) => v.status = e,
                Ok(()) if off => v.status = "Saved. Without an address nothing can be sent.".into(),
                Ok(()) => {
                    v.status = "Saved. Asking the server…".into();
                    v.run(cx, move |app, connect| look(app, from, connect), |v, house, _| {
                        v.status = match house {
                            Ok(house) => format!("Saved. {}", found(&house)),
                            Err(e) => format!("Saved, but: {e}"),
                        }
                    });
                }
            }
        });
    }
}

/// "The server answers: 3 frames, 5 albums."
fn found(house: &House) -> String {
    let (frames, albums) = (house.frames.len(), house.albums.len());
    format!("The server answers: {}, {}.", ui::plural(frames, "frame", "frames"), ui::plural(albums, "album", "albums"))
}

impl Render for ChairframeSettings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = Colors::get(cx);
        if let Some((address, key)) = self.fill.take() {
            self.address.update(cx, |i, cx| i.set_value(address, window, cx));
            self.key.update(cx, |i, cx| i.set_value(key, window, cx));
        }
        let ready = self.loaded.is_some();
        let this = cx.entity().downgrade();
        let switch = |id: &'static str, label: &'static str, on: bool, set: fn(&mut Settings, bool)| {
            let this = this.clone();
            ui::checkbox(id, label).checked(on).disabled(!ready).on_change(move |on, _, cx| {
                this.update(cx, |v, cx| {
                    set(&mut v.shown, *on);
                    cx.notify();
                })
                .ok();
            })
        };
        let gps = switch("chairframe-gps", "GPS position", self.shown.gps, |s, on| s.gps = on);
        let place = switch("chairframe-place", "City and country", self.shown.place, |s, on| s.place = on);
        let people = switch("chairframe-people", "Names of the people in it", self.shown.people, |s, on| s.people = on);
        let mut edges = ui::row();
        for edge in LONG_EDGES {
            let chip = ui::chip(SharedString::from(format!("chairframe-edge-{edge}")), format!("{edge} px"), ready, colors);
            let chip = if self.shown.long_edge == edge { chip.border_color(colors.accent).text_color(colors.txt) } else { chip };
            edges = edges.child(ui::clickable(chip, ready, cx.listener(move |v, _, _, cx| {
                v.shown.long_edge = edge;
                cx.notify();
            })));
        }
        let field = |label: &'static str, id: &'static str, input: &Entity<InputState>| {
            div().flex().flex_col().gap(px(4.)).child(ui::label(label, colors)).child(div().id(id).w(px(360.)).child(Input::new(input)).test_support())
        };
        let (elsewhere, strays) = (self.render_elsewhere(colors, cx), self.render_strays(colors, cx));
        ui::body()
            .id("chairframe-settings")
            .text_size(TEXT_BODY)
            .child(div().font_weight(FontWeight::SEMIBOLD).text_color(colors.txt).child("ChairFrame"))
            .child(ui::sub("Publish → ChairFrame sends photos to this server, and nowhere else.", colors))
            .child(field("Server address", "chairframe-address", &self.address))
            .child(field("Key", "chairframe-key", &self.key))
            .child(ui::sub("The key is the server's NOTIFY_KEY. It is kept only in this catalog.", colors))
            .child(ui::label("Longest side of the files", colors))
            .child(edges)
            .child(ui::label("What a file says about its photo, besides its title and date", colors))
            .child(div().flex().flex_col().gap(px(6.)).child(gps).child(place).child(people))
            .child(
                ui::row()
                    .child(ui::clickable(ui::primary("chairframe-save", "Save", ready && !self.saving, colors), ready && !self.saving, cx.listener(|v, _, _, cx| v.save(cx))))
                    .child(div().id("chairframe-settings-status").child(ui::sub(self.status.clone(), colors)).test_support()),
            )
            .children(elsewhere)
            .children(strays)
            .test_support()
    }
}
