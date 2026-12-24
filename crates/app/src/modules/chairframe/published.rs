//! The inspector's "ChairFrame" block on the publish tab ([`PublishedPanel`]): the albums the
//! photo shown is in, with each version's shapes and when it was sent, and "Remove", which
//! deletes that album's files on the server after a second press.
//!
//! Files sent to another address than the one in Preferences say so. Remove leaves them
//! recorded, since they may still play there; Forget drops them. That the same server has
//! moved is said in Preferences.
//!
//! What it lists is ChairPhoto's own record, read while the tab shows and again when the
//! catalog is read anew (a mark, a version renamed or deleted). The server is asked
//! only for its frames, to say which shapes no frame has any more: once a photo that was sent
//! is shown, and again when that answer is [`FRAMES_AGE`] old. Without an answer nothing is
//! marked.
//!
//! Everything is bound to the catalog the photo was read from; a row's Remove captures that
//! catalog, photo and files when it is drawn.

use super::Sender;
use crate::inspector::publication_date;
use crate::modules::dialog::DialogHost;
use crate::model::AppModelEvent;
use crate::shell::state::{InspectorTab, Side, Surface};
use crate::shell::style::{Colors, TEXT_BODY};
use crate::storage::{ui, Runner};
use chairphoto_core::app::chairframe::{forget, frames, published, remove, Arrival, Connect, InAlbum, InVersion, Published, Removed};
use chairphoto_core::chairframe::shape::Cut;
use chairphoto_core::app::{with_catalog_as, AppState, CatalogIdentity};
use chairphoto_model::chairframe::{cuts_line, removed_line, Frame};
use gpui_kit::prelude::*;
use gpui_kit::{div, px, AnyElement, Context, Entity, SharedString, Subscription, TestSupportExt as _, Window};
use std::time::{Duration, Instant};

const FRAMES_AGE: Duration = Duration::from_secs(600);

/// A photo, in the catalog its id was read from.
type Shown = (CatalogIdentity, i64);

/// What the house has, by the catalog and the address that were asked, and when.
struct House {
    from: CatalogIdentity,
    server: String,
    asked: Instant,
    /// `None` until it has answered.
    frames: Option<Vec<Frame>>,
}

/// What a removal did, in words. `place`: what the files were removed from.
pub fn line_of_removal(place: &str, r: &Removed) -> String {
    removed_line(place, r.files, r.gone, &r.left, r.elsewhere, r.stopped.as_deref())
}

pub struct PublishedPanel {
    host: DialogHost,
    connect: Connect,
    sender: Entity<Sender>,
    pub(super) shown: Option<Shown>,
    pub published: Option<Published>,
    /// Why it could not be read, or what the last Remove of this photo came to.
    pub note: Option<String>,
    /// Bumped by every read: an older answer is dropped.
    attempt: u64,
    /// The files whose Remove was pressed once.
    pub asking: Option<Vec<i64>>,
    pub removing: bool,
    house: Option<House>,
    ended: u64,
    _subscriptions: Vec<Subscription>,
}

impl PublishedPanel {
    pub fn new(host: DialogHost, connect: Connect, sender: Entity<Sender>, cx: &mut Context<Self>) -> Self {
        let _subscriptions = vec![
            cx.observe(&host.shell, |this: &mut Self, _, cx| this.sync(cx)),
            cx.subscribe(&host.model, |this: &mut Self, _, event: &AppModelEvent, cx| {
                if matches!(event, AppModelEvent::CatalogRead) && this.shown.is_some() {
                    this.read(cx);
                }
            }),
            cx.observe(&sender, |this: &mut Self, sender, cx| {
                let ended = sender.read(cx).ended;
                if std::mem::replace(&mut this.ended, ended) != ended {
                    this.read(cx);
                }
                cx.notify();
            }),
        ];
        let ended = sender.read(cx).ended;
        let mut this = PublishedPanel {
            host,
            connect,
            sender,
            shown: None,
            published: None,
            note: None,
            attempt: 0,
            asking: None,
            removing: false,
            house: None,
            ended,
            _subscriptions,
        };
        this.sync(cx);
        this
    }

    /// Follow the photo the inspector shows, while its publish tab is open.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let shell = self.host.shell.read(cx);
        let open = shell.inspector_tab == InspectorTab::Publish && shell.panel_visible(Side::Right) && shell.surface != Surface::Develop;
        let shown = shell.rows_from().zip(shell.loupe_target().map(|p| p.id)).filter(|_| open);
        if shown != self.shown {
            self.shown = shown;
            (self.published, self.note, self.asking) = (None, None, None);
            self.read(cx);
        }
    }

    /// Run `work` on a worker, and `land` its answer here.
    fn run<R: Send + 'static>(
        &self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&AppState, &Connect) -> Result<R, String> + Send + 'static,
        land: impl FnOnce(&mut Self, Result<R, String>, &mut Context<Self>) + 'static,
    ) {
        let (app, connect) = (self.host.app.clone(), self.connect.clone());
        let rx = Runner::get(cx).run(move || work(&app, &connect));
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("It stopped unexpectedly".into()));
            this.update(cx, |panel, cx| {
                land(panel, result, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn read(&mut self, cx: &mut Context<Self>) {
        self.attempt += 1;
        let attempt = self.attempt;
        let Some((from, id)) = self.shown else { return cx.notify() };
        self.run(cx, move |app, _| published(app, from, id), move |panel, result, cx| {
            if panel.attempt != attempt {
                return;
            }
            match result {
                Ok(p) => {
                    if !p.albums.is_empty() {
                        panel.ask_for_frames(from, &p.server, cx);
                    }
                    panel.published = Some(p);
                }
                Err(e) => panel.note = Some(e),
            }
        });
    }

    fn ask_for_frames(&mut self, from: CatalogIdentity, server: &str, cx: &mut Context<Self>) {
        let before = self.house.take().filter(|h| h.from == from && h.server == server);
        if before.as_ref().is_some_and(|h| h.asked.elapsed() < FRAMES_AGE) {
            self.house = before;
            return;
        }
        let asked = Instant::now();
        self.house = Some(House { from, server: server.into(), asked, frames: before.and_then(|h| h.frames) });
        self.run(cx, move |app, connect| frames(app, from, connect), move |panel, result, _| {
            if let (Ok(devices), Some(house)) = (result, panel.house.as_mut().filter(|h| h.asked == asked)) {
                house.frames = Some(devices.into_iter().map(|d| Frame { name: d.name, size: d.size, portrait: d.portrait }).collect());
            }
        });
    }

    /// Delete these files, which were sent of the photo `of` to `album`.
    pub fn remove(&mut self, of: Shown, album: String, files: Vec<i64>, cx: &mut Context<Self>) {
        self.act(of, cx, move |app, connect| Ok(line_of_removal(&album, &remove(app, of.0, connect, &files)?)));
    }

    /// Drop the records of these files and leave the files where they are.
    fn forget(&mut self, of: Shown, album: String, files: Vec<i64>, cx: &mut Context<Self>) {
        self.act(of, cx, move |app, _| {
            forget(app, of.0, &files)?;
            Ok(format!("Forgot the files in {album}. Nothing was deleted."))
        });
    }

    fn act(&mut self, of: Shown, cx: &mut Context<Self>, work: impl FnOnce(&AppState, &Connect) -> Result<String, String> + Send + 'static) {
        if self.removing {
            return;
        }
        (self.removing, self.asking, self.note) = (true, None, None);
        self.run(cx, work, move |panel, result, cx| {
            panel.removing = false;
            if result.is_ok() {
                panel.host.model.update(cx, |m, cx| m.refresh(cx));
            }
            let line = result.unwrap_or_else(|e| e);
            panel.host.status(format!("ChairFrame: {line}"), cx);
            if panel.shown == Some(of) {
                panel.note = Some(line);
                panel.read(cx);
            }
        });
    }

    /// ✕ on a mark made by hand.
    fn unmark(&mut self, of: Shown, mark: i64, cx: &mut Context<Self>) {
        self.run(cx, move |app, _| with_catalog_as(app, of.0, |c| c.delete_publication(mark)), move |panel, result, cx| {
            match result {
                Ok(()) => panel.host.model.update(cx, |m, cx| m.refresh(cx)),
                Err(e) => panel.host.status(e, cx),
            }
            if panel.shown == Some(of) {
                panel.read(cx);
            }
        });
    }

    pub(super) fn version_line(&self, of: Shown, a: &InAlbum, v: &InVersion) -> String {
        // The frames of the address in Preferences say nothing about another one's.
        let house = self.house.as_ref().filter(|h| h.from == of.0 && a.elsewhere.is_none());
        let files: Vec<(Cut, Option<&str>)> = v
            .files
            .iter()
            .map(|&(cut, arrival)| {
                let note = match arrival {
                    Arrival::Shown => None,
                    Arrival::Unsure => Some("may have arrived"),
                    Arrival::Rejected => Some("the server cannot show it"),
                };
                (cut, note)
            })
            .collect();
        let name = v.name.as_deref().unwrap_or("Original");
        format!("{name} · {} · {}", cuts_line(&files, house.and_then(|h| h.frames.as_deref())), publication_date(v.sent_at))
    }

    fn album(&self, i: usize, of: Shown, a: &InAlbum, busy: bool, colors: Colors, cx: &mut Context<Self>) -> AnyElement {
        let asked = self.asking.as_ref() == Some(&a.ids);
        let chip = |name: &str, label: String, on: bool| ui::chip(SharedString::from(format!("chairframe-{name}-{i}")), label, on, colors);
        let mut head = ui::row().child(div().flex_1().min_w_0().text_size(TEXT_BODY).text_color(colors.txt).child(a.album.clone()));
        if asked {
            let (album, ids) = (a.album.clone(), a.ids.clone());
            head = head.child(ui::clickable(
                chip("remove-yes", format!("Remove {}", ui::plural(ids.len(), "file", "files")), !busy),
                !busy,
                cx.listener(move |p, _, _, cx| p.remove(of, album.clone(), ids.clone(), cx)),
            ));
            if a.elsewhere.is_some() {
                let (album, ids) = (a.album.clone(), a.ids.clone());
                head = head.child(ui::clickable(
                    chip("forget", "Forget".into(), !busy),
                    !busy,
                    cx.listener(move |p, _, _, cx| p.forget(of, album.clone(), ids.clone(), cx)),
                ));
            }
            head = head.child(ui::clickable(chip("remove-no", "Keep".into(), true), true, cx.listener(|p, _, _, cx| {
                p.asking = None;
                cx.notify();
            })));
        } else {
            let ids = a.ids.clone();
            head = head.child(ui::clickable(chip("remove", "Remove…".into(), !busy), !busy, cx.listener(move |p, _, _, cx| {
                p.asking = Some(ids.clone());
                cx.notify();
            })));
        }
        let lines = a.versions.iter().map(|v| ui::sub(self.version_line(of, a, v), colors));
        div()
            .id(SharedString::from(format!("chairframe-album-{i}")))
            .flex()
            .flex_col()
            .gap(px(2.))
            .py(px(4.))
            .child(head)
            .children(a.elsewhere.as_ref().map(|server| ui::sub(format!("Sent to {server}"), colors)))
            .children(lines)
            .test_support()
            .into_any_element()
    }
}

impl Render for PublishedPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = Colors::get(cx);
        let mut body = div().id("chairframe-published").flex().flex_col().gap(px(2.));
        let busy = self.removing || self.sender.read(cx).busy();
        if let (Some(of), Some(p)) = (self.shown, self.published.clone()) {
            if p.albums.is_empty() && p.marks.is_empty() {
                body = body.child(ui::sub("Not in any album", colors));
            }
            for (i, a) in p.albums.iter().enumerate() {
                body = body.child(self.album(i, of, a, busy, colors, cx));
            }
            for m in &p.marks {
                let id = m.id;
                let line = format!("Marked by hand · {} · {}", m.version_name.as_deref().unwrap_or("Original"), publication_date(m.published_at));
                body = body.child(ui::row().child(div().flex_1().child(ui::sub(line, colors))).child(ui::clickable(
                    ui::chip(SharedString::from(format!("chairframe-unmark-{id}")), "✕", true, colors),
                    true,
                    cx.listener(move |p, _, _, cx| p.unmark(of, id, cx)),
                )));
            }
        }
        if self.removing {
            body = body.child(ui::sub("Removing…", colors));
        }
        body.when_some(self.note.clone(), |b, note| b.child(div().id("chairframe-published-note").child(ui::sub(note, colors)).test_support()))
            .test_support()
    }
}
