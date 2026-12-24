//! The inspector's "ChairFrame" block on the publish tab ([`PublishedPanel`]): the albums the
//! photo shown is in, with each version's shapes and when it was sent, and "Remove", which
//! deletes that album's files on the server after a second press.
//!
//! What it lists is ChairPhoto's own record, read while the tab is open. The server is asked
//! only for its frames, to say which shapes no frame has any more: once a photo that was sent
//! is shown, and again when that answer is [`FRAMES_AGE`] old. Without an answer nothing is
//! marked.
//!
//! Everything is bound to the catalog the photo was read from; a row's Remove captures that
//! catalog, photo and album when it is drawn.

use super::Sender;
use crate::inspector::publication_date;
use crate::modules::dialog::DialogHost;
use crate::shell::state::InspectorTab;
use crate::shell::style::{Colors, TEXT_BODY};
use crate::storage::{ui, Runner};
use chairphoto_core::app::chairframe::{frames, published, remove, Connect, InAlbum, InVersion, Published, Removed};
use chairphoto_core::app::{with_catalog_as, AppState, CatalogIdentity};
use chairphoto_model::chairframe::{cuts_line, removed_line, Frame};
use gpui_kit::prelude::*;
use gpui_kit::{div, px, AnyElement, Context, Entity, SharedString, Subscription, TestSupportExt as _, Window};
use std::time::{Duration, Instant};

const FRAMES_AGE: Duration = Duration::from_secs(600);

/// A photo, in the catalog its id was read from.
type Shown = (CatalogIdentity, i64);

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
    /// The album whose Remove was pressed once.
    pub asking: Option<String>,
    pub removing: bool,
    /// The house's frames, by the catalog whose server has them, and when it was asked.
    frames: Option<(CatalogIdentity, Instant, Option<Vec<Frame>>)>,
    ended: u64,
    _subscriptions: Vec<Subscription>,
}

impl PublishedPanel {
    pub fn new(host: DialogHost, connect: Connect, sender: Entity<Sender>, cx: &mut Context<Self>) -> Self {
        let _subscriptions = vec![
            cx.observe(&host.shell, |this: &mut Self, _, cx| this.sync(cx)),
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
            frames: None,
            ended,
            _subscriptions,
        };
        this.sync(cx);
        this
    }

    /// Follow the photo the inspector shows, while its publish tab is open.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let shell = self.host.shell.read(cx);
        let open = shell.inspector_tab == InspectorTab::Publish;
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
                    let sent = !p.albums.is_empty();
                    panel.published = Some(p);
                    if sent {
                        panel.ask_for_frames(from, cx);
                    }
                }
                Err(e) => panel.note = Some(e),
            }
        });
    }

    fn ask_for_frames(&mut self, from: CatalogIdentity, cx: &mut Context<Self>) {
        if self.frames.as_ref().is_some_and(|(of, at, _)| *of == from && at.elapsed() < FRAMES_AGE) {
            return;
        }
        let before = self.frames.take().filter(|(of, ..)| *of == from).and_then(|(.., f)| f);
        let asked = Instant::now();
        self.frames = Some((from, asked, before));
        self.run(cx, move |app, connect| frames(app, from, connect), move |panel, result, _| {
            if let (Ok(devices), Some((of, at, seen))) = (result, panel.frames.as_mut()) {
                if (*of, *at) == (from, asked) {
                    *seen = Some(devices.into_iter().map(|d| Frame { name: d.name, size: d.size, portrait: d.portrait }).collect());
                }
            }
        });
    }

    /// Delete the photo's files in `album`. `of`: the photo whose row was pressed.
    pub fn remove(&mut self, of: Shown, album: String, cx: &mut Context<Self>) {
        if self.removing {
            return;
        }
        (self.removing, self.asking, self.note) = (true, None, None);
        let (from, id) = of;
        self.run(cx, move |app, connect| remove(app, from, connect, id, &album), move |panel, result, cx| {
            panel.removing = false;
            let line = match &result {
                Ok(Removed { album, files, gone, left, stopped }) => removed_line(album, *files, *gone, left, stopped.as_deref()),
                Err(e) => e.clone(),
            };
            if result.is_ok() {
                panel.host.model.update(cx, |m, cx| m.refresh(cx));
            }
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

    pub(super) fn version_line(&self, of: Shown, v: &InVersion) -> String {
        let seen = self.frames.as_ref().filter(|(from, ..)| *from == of.0).and_then(|(.., f)| f.as_deref());
        let name = v.name.as_deref().unwrap_or("Original");
        format!("{name} · {} · {}", cuts_line(&v.cuts, seen), publication_date(v.sent_at))
    }

    fn album(&self, i: usize, of: Shown, a: &InAlbum, busy: bool, colors: Colors, cx: &mut Context<Self>) -> AnyElement {
        let asked = self.asking.as_ref() == Some(&a.album);
        let chip = |name: &str, label: String, on: bool| ui::chip(SharedString::from(format!("chairframe-{name}-{i}")), label, on, colors);
        let mut head = ui::row().child(div().flex_1().min_w_0().text_size(TEXT_BODY).text_color(colors.txt).child(a.album.clone()));
        if asked {
            let album = a.album.clone();
            head = head
                .child(ui::clickable(
                    chip("remove-yes", format!("Remove {}", ui::plural(a.files(), "file", "files")), !busy),
                    !busy,
                    cx.listener(move |p, _, _, cx| p.remove(of, album.clone(), cx)),
                ))
                .child(ui::clickable(chip("remove-no", "Keep".into(), true), true, cx.listener(|p, _, _, cx| {
                    p.asking = None;
                    cx.notify();
                })));
        } else {
            let album = a.album.clone();
            head = head.child(ui::clickable(chip("remove", "Remove…".into(), !busy), !busy, cx.listener(move |p, _, _, cx| {
                p.asking = Some(album.clone());
                cx.notify();
            })));
        }
        let lines = a.versions.iter().map(|v| ui::sub(self.version_line(of, v), colors));
        div()
            .id(SharedString::from(format!("chairframe-album-{i}")))
            .flex()
            .flex_col()
            .gap(px(2.))
            .py(px(4.))
            .child(head)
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
            if p == Published::default() {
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
