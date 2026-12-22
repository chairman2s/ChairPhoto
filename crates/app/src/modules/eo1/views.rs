//! The EO1 views over [`Eo1State`]: the preferences tab ([`Eo1Settings`]), "Link album to
//! EO1…" ([`LinkDialog`]) and "Send selection to EO1…" ([`SendDialog`]).
//!
//! - Preferences: EO1 folder (Browse…), server address, long edge (3840 / 1920), JPEG quality
//!   (80–95), Save — saving a new folder confirms it as the share; under the folder, what
//!   stands between it and a sync (no marker: is the share mounted?) with Use this folder
//!   when confirming the folder as it is answers it; then the linked albums — "album → EO1 album", the last sync's time and
//!   result — each with Unlink, which asks whether to delete the module's files from that EO1
//!   album or keep them; Sync now / Cancel while a sync runs.
//! - Link: the catalog's albums and smart albums (read when the dialog opens, with the
//!   catalog they came from), the EO1 album name (defaults to the album's, made safe for the
//!   share), "Link and sync".
//! - Send: the selection when the dialog opened, an EO1 album — one the share already has or
//!   a new name — and Send.
//!
//! Both dialogs close on a catalog switch (`dialog::close_on_switch`); what they hold is the
//! old catalog's.

use crate::shell::style::{TEXT_BODY};
use super::state::{AlbumChoice, Eo1State};
use crate::modules::dialog::{self, SelectionSnapshot, NO_ROWS};
use crate::shell::style::Colors;
use crate::storage::{ui, Runner};
use chairphoto_core::app::CatalogIdentity;
use chairphoto_core::eo1::naming;
use chairphoto_core::eo1::store::Source;
use chairphoto_model::eo1 as m;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::WindowExt as _;
use gpui_kit::prelude::*;
use gpui_kit::{div, px, AnyElement, Context, Entity, FontWeight, SharedString, Subscription, TestSupportExt as _, Window};

fn choice<V: 'static>(
    id: SharedString,
    label: impl Into<SharedString>,
    on: bool,
    colors: Colors,
    cx: &mut Context<V>,
    f: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> AnyElement {
    let chip = ui::chip(id, label, true, colors);
    let chip = if on { chip.border_color(colors.accent).text_color(colors.txt) } else { chip };
    ui::clickable(chip, true, cx.listener(move |v, _, window, cx| {
        f(v, window, cx);
        cx.notify();
    }))
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

// ── Preferences ───────────────────────────────────────────────────────────────

/// The module's preferences tab.
pub struct Eo1Settings {
    pub state: Entity<Eo1State>,
    pub folder: Entity<InputState>,
    pub server: Entity<InputState>,
    pub quality: Entity<InputState>,
    pub long_edge: u32,
    /// The stored values last put into the fields (and the save count they came with).
    shown: Option<u64>,
    /// The link whose Unlink is asking delete-or-keep.
    pub confirming_unlink: Option<i64>,
    /// Why the last Save was refused.
    pub error: Option<String>,
    seen_generation: u64,
    _subscriptions: Vec<Subscription>,
}

impl Eo1Settings {
    pub fn new(state: Entity<Eo1State>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let folder = cx.new(|cx| InputState::new(window, cx).placeholder("/mnt/nas/EO1"));
        let server = cx.new(|cx| InputState::new(window, cx).placeholder("http://192.168.1.13:8090 (optional)"));
        let quality = cx.new(|cx| InputState::new(window, cx).placeholder("90"));
        let _subscriptions = vec![cx.observe(&state, |this, state, cx| {
            let generation = state.read(cx).generation();
            if generation != this.seen_generation {
                this.seen_generation = generation;
                this.error = None;
                this.confirming_unlink = None;
                this.shown = None;
            }
            cx.notify();
        })];
        let seen_generation = state.read(cx).generation();
        Eo1Settings { state, folder, server, quality, long_edge: m::LONG_EDGES[0], shown: None, confirming_unlink: None, error: None, seen_generation, _subscriptions }
    }

    pub fn save(&mut self, cx: &mut Context<Self>) {
        let folder = self.folder.read(cx).value().to_string();
        let server = self.server.read(cx).value().to_string();
        let quality = self.quality.read(cx).value().to_string();
        let long_edge = self.long_edge;
        self.error = self.state.update(cx, |s, cx| s.save_settings(&folder, &server, long_edge, &quality, cx)).err();
        cx.notify();
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        dialog::pick_folder(
            "Choose the EO1 folder (the mounted share)",
            window,
            cx,
            |v, path, window, cx| v.folder.update(cx, |i, cx| i.set_value(path, window, cx)),
            |v, e, cx| {
                v.error = Some(e);
                cx.notify();
            },
        );
    }

    fn links(&self, colors: Colors, cx: &mut Context<Self>) -> AnyElement {
        let s = self.state.read(cx);
        if s.links.is_empty() {
            return ui::empty("eo1-no-links", "No album is linked yet: More ⋯ → Modules → EO1 frame → Link album to EO1…", colors);
        }
        let now = now();
        let mut list = div().id("eo1-links").flex().flex_col().gap(px(8.));
        for row in s.links.clone() {
            let id = row.link.id;
            let album = row.album_name.clone().unwrap_or_else(|| "(album deleted)".into());
            let mut line = div()
                .id(SharedString::from(format!("eo1-link-{id}")))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(div().text_color(colors.txt).child(format!("{album} → {}", row.link.eo1_album)))
                .child(ui::sub(m::last_sync_line(now, row.link.last_sync_at, &row.link.last_result), colors));
            if self.confirming_unlink == Some(id) {
                line = line.child(
                    ui::row()
                        .child(ui::sub("Unlink: delete the module's files from that EO1 album, or keep them?", colors))
                        .child(ui::clickable(
                            ui::danger_chip(format!("eo1-unlink-delete-{id}"), "Delete files", true, colors),
                            true,
                            cx.listener(move |v, _, _, cx| {
                                v.confirming_unlink = None;
                                v.state.update(cx, |s, cx| s.unlink(id, true, cx));
                            }),
                        ))
                        .child(ui::clickable(
                            ui::chip(format!("eo1-unlink-keep-{id}"), "Keep files", true, colors),
                            true,
                            cx.listener(move |v, _, _, cx| {
                                v.confirming_unlink = None;
                                v.state.update(cx, |s, cx| s.unlink(id, false, cx));
                            }),
                        ))
                        .child(ui::clickable(
                            ui::chip(format!("eo1-unlink-cancel-{id}"), "Cancel", true, colors),
                            true,
                            cx.listener(|v, _, _, cx| {
                                v.confirming_unlink = None;
                                cx.notify();
                            }),
                        )),
                );
            } else {
                line = line.child(ui::row().child(ui::clickable(
                    ui::chip(format!("eo1-unlink-{id}"), "Unlink…", true, colors),
                    true,
                    cx.listener(move |v, _, _, cx| {
                        v.confirming_unlink = Some(id);
                        cx.notify();
                    }),
                )));
            }
            list = list.child(line.test_support());
        }
        list.test_support().into_any_element()
    }
}

impl Render for Eo1Settings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = Colors::get(cx);
        let (stored, saves, ready, busy, last_run, problem) = {
            let s = self.state.read(cx);
            (s.settings.clone(), s.saves, s.settings_from.is_some(), s.busy(), s.last_run.clone(), s.folder_problem)
        };
        let warning = self.state.read(cx).confirm_warning.clone();
        // Use this folder acts on the saved folder: off while the field holds another one.
        let saved_folder = stored.as_ref().and_then(|s| s.folder.as_ref()).map(|f| f.to_string_lossy().into_owned());
        if let Some(settings) = stored {
            let key = saves + 1;
            if self.shown != Some(key) {
                self.shown = Some(key);
                let folder = settings.folder.map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                let server = settings.server.unwrap_or_default();
                self.long_edge = settings.long_edge;
                self.folder.update(cx, |i, cx| i.set_value(folder, window, cx));
                self.server.update(cx, |i, cx| i.set_value(server, window, cx));
                self.quality.update(cx, |i, cx| i.set_value(settings.quality.to_string(), window, cx));
            }
        }
        // After the refill above, so a field just filled from the stored settings counts.
        let use_folder = !busy && m::same_folder(&self.folder.read(cx).value(), saved_folder.as_deref());
        let mut edges = ui::row().child(ui::label("Long edge", colors));
        for edge in m::LONG_EDGES {
            let on = self.long_edge == edge;
            edges = edges.child(choice(format!("eo1-edge-{edge}").into(), format!("{edge} px"), on, colors, cx, move |v, _, _| v.long_edge = edge));
        }
        let mut sync = ui::row().child(ui::clickable(
            ui::primary("eo1-sync-now", if busy { "Syncing…" } else { "Sync now" }, ready && !busy, colors),
            ready && !busy,
            cx.listener(|v, _, _, cx| v.state.update(cx, |s, cx| s.sync_all(cx))),
        ));
        if busy {
            sync = sync.child(ui::clickable(ui::chip("eo1-cancel", "Cancel", true, colors), true, cx.listener(|v, _, _, cx| v.state.update(cx, |s, cx| s.cancel(cx)))));
        }
        ui::body()
            .id("eo1-settings")
            .text_size(TEXT_BODY)
            .child(div().font_weight(FontWeight::SEMIBOLD).text_color(colors.txt).child("EO1 frame"))
            .child(ui::sub(
                "Linked albums are written to the EO1 folder as 9:16 portrait JPEGs; the eo1bian-server reads them from there.",
                colors,
            ))
            .child(ui::label("EO1 folder (the mounted share)", colors))
            .child(
                ui::row()
                    .child(div().w(px(360.)).child(Input::new(&self.folder)))
                    .child(ui::clickable(ui::chip("eo1-browse", "Browse…", true, colors), true, cx.listener(|v, _, window, cx| v.browse(window, cx)))),
            )
            .when_some(problem, |b, problem| {
                let mut row = ui::row().child(div().id("eo1-folder-problem").child(ui::sub(problem.message(), colors)).test_support());
                if problem.confirmable() {
                    row = row.child(ui::clickable(
                        ui::chip("eo1-use-folder", "Use this folder", use_folder, colors),
                        use_folder,
                        cx.listener(|v, _, _, cx| {
                            let input = v.folder.read(cx).value().to_string();
                            v.state.update(cx, |s, cx| s.confirm_folder(&input, false, cx))
                        }),
                    ));
                }
                b.child(row)
            })
            .when_some(warning, |b, warning| {
                b.child(
                    ui::row().child(ui::error("eo1-confirm-warning", warning, colors)).child(ui::clickable(
                        ui::danger_chip("eo1-use-folder-anyway", "Use this folder anyway", use_folder, colors),
                        use_folder,
                        cx.listener(|v, _, _, cx| {
                            let input = v.folder.read(cx).value().to_string();
                            v.state.update(cx, |s, cx| s.confirm_folder(&input, true, cx))
                        }),
                    )),
                )
            })
            .child(ui::label("Server address (optional: only used to ask the server to rescan)", colors))
            .child(div().w(px(360.)).child(Input::new(&self.server)))
            .child(edges)
            .child(ui::label("JPEG quality (80–95)", colors))
            .child(div().w(px(80.)).child(Input::new(&self.quality)))
            .when_some(self.error.clone(), |b, e| b.child(ui::error("eo1-settings-error", e, colors)))
            .child(ui::row().child(ui::clickable(ui::primary("eo1-save", "Save", ready, colors), ready, cx.listener(|v, _, _, cx| v.save(cx)))))
            .child(div().pt(px(8.)).font_weight(FontWeight::SEMIBOLD).text_color(colors.txt).child("Linked albums"))
            .child(self.links(colors, cx))
            .child(sync)
            .when_some(last_run, |b, line| b.child(div().id("eo1-last-run").child(ui::sub(line, colors)).test_support()))
            .test_support()
            .into_any_element()
    }
}

// ── Link album to EO1… ────────────────────────────────────────────────────────

/// "Link album to EO1…".
pub struct LinkDialog {
    state: Entity<Eo1State>,
    /// The albums, and the catalog they were read from; `None` while reading.
    pub albums: Option<(CatalogIdentity, Vec<AlbumChoice>)>,
    pub picked: Option<Source>,
    pub name: Entity<InputState>,
    pub error: Option<String>,
    pub busy: bool,
    _subscriptions: Vec<Subscription>,
}

impl LinkDialog {
    pub fn new(state: Entity<Eo1State>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("EO1 album name"));
        let model = state.read(cx).model().clone();
        let subs = vec![dialog::close_on_switch(&model, window, cx)];
        let this = cx.entity().downgrade();
        state.update(cx, |s, cx| {
            s.read_albums(cx, move |result, cx| {
                this.update(cx, |d, cx| {
                    match result {
                        Ok(albums) => d.albums = Some(albums),
                        Err(e) => d.error = Some(e),
                    }
                    cx.notify();
                })
                .ok();
            })
        });
        LinkDialog { state, albums: None, picked: None, name, error: None, busy: false, _subscriptions: subs }
    }

    /// Choose `source`; the EO1 album name follows the album's.
    pub fn pick(&mut self, source: Source, window: &mut Window, cx: &mut Context<Self>) {
        self.picked = Some(source);
        let name = self.albums.as_ref().and_then(|(_, a)| a.iter().find(|a| a.source == source)).map(|a| naming::default_album_name(&a.name));
        if let Some(name) = name {
            self.name.update(cx, |i, cx| i.set_value(name, window, cx));
        }
        cx.notify();
    }

    pub fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some((from, _)), Some(source)) = (self.albums.as_ref(), self.picked) else {
            self.error = Some("Pick an album.".into());
            cx.notify();
            return;
        };
        let from = *from;
        let name = self.name.read(cx).value().to_string();
        self.busy = true;
        self.error = None;
        let this = cx.entity().downgrade();
        let window = window.window_handle();
        self.state.update(cx, |s, cx| {
            s.link(from, source, name, cx, move |result, cx| {
                let close = result.is_ok();
                this.update(cx, |d, cx| {
                    d.busy = false;
                    if let Err(e) = result {
                        d.error = Some(e);
                    }
                    cx.notify();
                })
                .ok();
                if close {
                    window.update(cx, |_, window, cx| window.close_dialog(cx)).ok();
                }
            })
        });
        cx.notify();
    }
}

impl Render for LinkDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = Colors::get(cx);
        let mut body = ui::body().id("eo1-link-dialog").text_size(TEXT_BODY);
        match self.albums.clone() {
            None => body = body.child(ui::sub("Reading albums…", colors)),
            Some((_, albums)) if albums.is_empty() => body = body.child(ui::empty("eo1-link-none", "There are no albums yet.", colors)),
            Some((_, albums)) => {
                body = body.child(ui::label("ChairPhoto album", colors));
                let mut row = ui::row();
                for a in albums {
                    let (source, on) = (a.source, self.picked == Some(a.source));
                    let id = match source {
                        Source::Album(id) => format!("eo1-album-{id}"),
                        Source::SmartAlbum(id) => format!("eo1-smart-{id}"),
                    };
                    let label = match source {
                        Source::Album(_) => a.name.clone(),
                        Source::SmartAlbum(_) => format!("{} (smart)", a.name),
                    };
                    row = row.child(choice(id.into(), label, on, colors, cx, move |d: &mut Self, window, cx| d.pick(source, window, cx)));
                }
                body = body.child(row);
            }
        }
        let ready = self.picked.is_some() && !self.busy;
        body.child(ui::label("EO1 album", colors))
            .child(div().w(px(320.)).child(Input::new(&self.name)))
            .when_some(self.error.clone(), |b, e| b.child(ui::error("eo1-link-error", e, colors)))
            .child(ui::row().child(ui::clickable(
                ui::primary("eo1-link-submit", if self.busy { "Linking…" } else { "Link and sync" }, ready, colors),
                ready,
                cx.listener(|d, _, window, cx| d.submit(window, cx)),
            )))
            .test_support()
    }
}

// ── Send selection to EO1… ────────────────────────────────────────────────────

/// "Send selection to EO1…".
pub struct SendDialog {
    state: Entity<Eo1State>,
    pub snapshot: SelectionSnapshot,
    /// The EO1 albums the share has (and linked ones), once read.
    pub existing: Vec<String>,
    pub name: Entity<InputState>,
    pub error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl SendDialog {
    pub fn new(state: Entity<Eo1State>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let snapshot = SelectionSnapshot::take(state.read(cx).shell(), cx);
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("EO1 album (existing or new)"));
        let model = state.read(cx).model().clone();
        let subs = vec![dialog::close_on_switch(&model, window, cx)];
        let (folder, linked) = {
            let s = state.read(cx);
            (s.settings.as_ref().and_then(|s| s.folder.clone()), s.links.iter().map(|l| l.link.eo1_album.clone()).collect::<Vec<_>>())
        };
        let rx = Runner::get(cx).run(move || {
            let mut names = folder.map(|f| chairphoto_core::app::eo1::eo1_albums(&f)).unwrap_or_default();
            for l in linked {
                if !names.contains(&l) {
                    names.push(l);
                }
            }
            names.sort_by_key(|n| n.to_lowercase());
            names
        });
        cx.spawn(async move |this, cx| {
            if let Ok(names) = rx.await {
                this.update(cx, |d, cx| {
                    d.existing = names;
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
        SendDialog { state, snapshot, existing: Vec::new(), name, error: None, _subscriptions: subs }
    }

    pub fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.name.read(cx).value().trim().to_string();
        if name.is_empty() {
            self.error = Some("Pick or type an EO1 album.".into());
            cx.notify();
            return;
        }
        let Some(from) = self.snapshot.catalog else {
            self.error = Some(NO_ROWS.into());
            cx.notify();
            return;
        };
        let ids = self.snapshot.ids();
        if ids.is_empty() {
            self.error = Some("Select photos in the library first.".into());
            cx.notify();
            return;
        }
        self.state.update(cx, |s, cx| s.send(from, ids, name, cx));
        window.close_dialog(cx);
    }
}

impl Render for SendDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = Colors::get(cx);
        let n = self.snapshot.photos.len();
        let mut body = ui::body()
            .id("eo1-send-dialog")
            .text_size(TEXT_BODY)
            .child(ui::sub(format!("{} selected. Sent photos are recorded but not linked: a later sync leaves them.", ui::plural(n, "photo", "photos")), colors));
        if !self.existing.is_empty() {
            body = body.child(ui::label("EO1 albums", colors));
            let mut row = ui::row();
            for (i, name) in self.existing.clone().into_iter().enumerate() {
                let value = name.clone();
                row = row.child(choice(format!("eo1-send-album-{i}").into(), name, false, colors, cx, move |d: &mut Self, window, cx| {
                    let v = value.clone();
                    d.name.update(cx, |input, cx| input.set_value(v, window, cx));
                }));
            }
            body = body.child(row);
        }
        let ready = n > 0;
        body.child(ui::label("EO1 album", colors))
            .child(div().w(px(320.)).child(Input::new(&self.name)))
            .when_some(self.error.clone(), |b, e| b.child(ui::error("eo1-send-error", e, colors)))
            .child(ui::row().child(ui::clickable(
                ui::primary("eo1-send-submit", "Send", ready, colors),
                ready,
                cx.listener(|d, _, window, cx| d.submit(window, cx)),
            )))
            .test_support()
    }
}
