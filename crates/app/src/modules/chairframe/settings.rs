//! Preferences → ChairFrame: the server's address and key, the size of the files, and what
//! they say about a photo. Save keeps them and then asks the server what it has, so a wrong
//! address or key shows at once.
//!
//! The tab outlives a catalog switch, so it follows the open catalog, as the OAuth sections
//! do (`publishing::oauth`): a switch empties it and drops every answer in flight, the next
//! catalog read fills it again, and Save refuses until the fields show that catalog's values.

use super::super::ModuleHost;
use crate::model::AppModelEvent;
use crate::modules::publishing::oauth::NOT_LOADED;
use crate::shell::style::{Colors, TEXT_BODY};
use crate::storage::{ui, Runner};
use chairphoto_core::app::chairframe::{look, read_settings, save_settings, Connect, House, Settings, LONG_EDGES};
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
                v.shown = settings;
                v.loaded = Some(from);
            }
            Err(e) => v.status = e,
        });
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
        let off = settings.address.is_empty();
        self.status = "Saving…".into();
        self.saving = true;
        self.run(cx, move |app, _| save_settings(app, from, &settings), move |v, saved, cx| {
            v.saving = false;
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
            .test_support()
    }
}
