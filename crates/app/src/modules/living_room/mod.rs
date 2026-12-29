//! The Living-room review module (docs/living-room-review.md): the owner starts a review of
//! the selected photos, the TV shows a QR code, and family and friends join from their
//! phones on the home network to pick favourites, give stars, suggest tags and name people.
//! Core does the work (`chairphoto_core::app::review`): the server, the copies, the record.
//!
//! It contributes one action, "Living-room review", which opens [`view::Console`]: the
//! start form, then the room (the QR code, who joined, the TV's remote, End), and
//! afterwards what guests suggested, each to accept or drop.
//!
//! A review outlives the dialog that started it: [`ReviewHost`], one per loaded module, owns
//! it. Closing the dialog leaves the review open; ending it, its time running out, a catalog
//! switch, turning the module off or quitting the app closes it.
//!
//! **Privacy.** This module is the app's only listener that serves photos. Enabling it opens
//! nothing: each review is started by hand, after the form has said what is open to whom,
//! and is answered only on the home network it was started on. Nothing leaves that network.

pub mod view;

#[cfg(test)]
mod tests;

use super::dialog::DialogHost;
use super::{ActionKind, Contributions, Module, ModuleAction, ModuleHost, ModuleInstance, ModuleMeta};
use crate::model::AppModelEvent;
use crate::storage::Runner;
use chairphoto_core::app::review::{self, CopyRenderer, Running, Start};
use chairphoto_core::app::{CatalogIdentity, CoreEvent};
use chairphoto_core::review::net::Network;
use chairphoto_core::review::qr::Qr;
use chairphoto_core::review::server::Ended;
use chairphoto_core::review::state::{Remote, Review};
use gpui_kit::{App, AppContext as _, Context, Entity, Subscription, Task, Window};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

pub const LIVING_ROOM_ID: &str = "living-room";
pub const LIVING_ROOM_ACTION: &str = "living-room-review";

const DIALOG_WIDTH: f32 = 760.;

/// How often the room is looked at while a review is open.
const LOOK_EVERY: Duration = Duration::from_millis(500);

/// Where the copies and the networks come from; tests answer for both.
#[derive(Clone)]
pub struct Backend {
    pub render: CopyRenderer,
    /// The home networks this computer is on. Called on a worker.
    pub networks: Arc<dyn Fn() -> Vec<Network> + Send + Sync>,
}

impl Default for Backend {
    fn default() -> Self {
        Backend { render: review::current_look(), networks: Arc::new(review::networks) }
    }
}

#[derive(Default)]
pub struct LivingRoomModule {
    pub backend: Backend,
}

struct Instance {
    host: ModuleHost,
    backend: Backend,
    review: Entity<ReviewHost>,
}

impl Module for LivingRoomModule {
    fn meta(&self) -> ModuleMeta {
        ModuleMeta::new(LIVING_ROOM_ID, "Living-room review")
            .description(
                "Look through photos together: the TV shows a QR code, family and friends join from their phones on your home \
                 Wi-Fi and pick favourites, give stars, suggest tags and name people. Each review is started by hand and is \
                 answered only on your home network; nothing goes to the internet, and nothing guests enter changes the \
                 catalog until you accept it.",
            )
            .backend_feature("review")
    }

    fn load(&self, host: ModuleHost, cx: &mut App) -> Result<Box<dyn ModuleInstance>, String> {
        let dialog = DialogHost::new(host.model(), host.shell(), None, cx);
        let backend = self.backend.clone();
        let review = cx.new(|cx| ReviewHost::new(dialog, backend.clone(), cx));
        Ok(Box::new(Instance { host, backend, review }))
    }
}

impl ModuleInstance for Instance {
    fn contributions(&self) -> Contributions {
        let (host, backend, review) = (self.host.clone(), self.backend.clone(), self.review.clone());
        Contributions {
            actions: vec![ModuleAction {
                id: LIVING_ROOM_ACTION.into(),
                label: "Living-room review".into(),
                kind: ActionKind::Run(Rc::new(move |window: &mut Window, cx: &mut App| {
                    let dialog = DialogHost::new(host.model(), host.shell(), host.images().cloned(), cx);
                    open(dialog, backend.clone(), review.clone(), window, cx);
                })),
            }],
            ..Default::default()
        }
    }

    /// Turning the module off ends the review: nothing listens for a module that is off.
    fn on_unload(&mut self, cx: &mut App) {
        self.review.update(cx, |r, cx| r.shut(cx));
    }
}

/// Open the console over the current selection.
pub fn open(host: DialogHost, backend: Backend, review: Entity<ReviewHost>, window: &mut Window, cx: &mut App) -> Entity<view::Console> {
    let view = cx.new(|cx| view::Console::new(host, backend, review, window, cx));
    // Not closed by a click beside it: the room is something one comes back to.
    super::dialog::open("Living-room review", DIALOG_WIDTH, false, view.clone(), window, cx);
    view
}

/// A review that has ended, for the console to show what it offers.
#[derive(Debug, Clone, PartialEq)]
pub struct Finished {
    pub session: i64,
    pub catalog: CatalogIdentity,
    /// Why it ended, in words.
    pub why: String,
}

/// The open review, as the console draws it.
pub struct Open {
    pub running: Running,
    /// The room when it was last looked at.
    pub seen: Review,
    pub qr: Option<Qr>,
    pub guest_address: String,
    pub tv_address: String,
    /// The devices showing the TV's page when it was last looked at.
    pub screens: Vec<std::net::IpAddr>,
    /// End was pressed: it closes once its record is complete.
    pub ending: bool,
}

/// Owns the review: starts it, looks at the room while it is open, and ends it.
pub struct ReviewHost {
    host: DialogHost,
    backend: Backend,
    pub open: Option<Open>,
    /// A start is on its way.
    pub starting: bool,
    /// The review that ended last, until the next one starts.
    pub finished: Option<Finished>,
    /// Why the last start failed.
    pub error: Option<String>,
    /// Bumped by every start and every end: a start that lands late is dropped, which
    /// closes its review.
    attempt: u64,
    look: Option<Task<()>>,
    _events: Subscription,
}

const DIED: &str = "The review stopped unexpectedly before it opened";

impl ReviewHost {
    pub fn new(host: DialogHost, backend: Backend, cx: &mut Context<Self>) -> Self {
        let _events = cx.subscribe(&host.model.clone(), |this: &mut Self, _, event: &AppModelEvent, cx| {
            if matches!(event, AppModelEvent::Core(CoreEvent::CatalogSwitched(_))) {
                this.on_switch(cx);
            }
        });
        ReviewHost { host, backend, open: None, starting: false, finished: None, error: None, attempt: 0, look: None, _events }
    }

    pub fn busy(&self) -> bool {
        self.starting || self.open.is_some()
    }

    /// Start a review of `start.photo_ids`, read from catalog `from`. Nothing happens while
    /// another is open or starting.
    pub fn start(&mut self, from: CatalogIdentity, start: Start, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        self.attempt += 1;
        let attempt = self.attempt;
        self.starting = true;
        self.error = None;
        self.finished = None;
        let (app, render) = (self.host.app.clone(), self.backend.render.clone());
        let started = Runner::get(cx).run(move || {
            let started = review::start(&app, from, start, render)?;
            let seen = started.room.look();
            let open = Open { qr: started.room.qr(), guest_address: started.room.guest_address(), tv_address: started.room.tv_address(), screens: Vec::new(), seen, ending: false, running: started };
            Ok::<Open, String>(open)
        });
        cx.spawn(async move |this, cx| {
            let result = started.await.unwrap_or_else(|_| Err(DIED.into()));
            // If the module is gone, or this start was overtaken (a switch, an unload), the
            // review is dropped here, which closes it.
            this.update(cx, |host, cx| host.land(attempt, result, cx)).ok();
        })
        .detach();
        cx.notify();
    }

    fn land(&mut self, attempt: u64, result: Result<Open, String>, cx: &mut Context<Self>) {
        if attempt != self.attempt {
            return;
        }
        self.starting = false;
        match result {
            Ok(open) => {
                self.host.status(format!("The review is open on {}", open.running.room.lan().label()), cx);
                self.open = Some(open);
                self.look = Some(cx.spawn(async move |this, cx| loop {
                    cx.background_executor().timer(LOOK_EVERY).await;
                    let Ok(true) = this.update(cx, |host, cx| host.look_now(cx)) else { return };
                }));
            }
            Err(why) => {
                self.host.status(format!("The review did not start: {why}"), cx);
                self.error = Some(why);
            }
        }
        cx.notify();
    }

    /// Look at the room: who joined, what was chosen, whether it has ended. `false` once
    /// there is no review to look at.
    pub fn look_now(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(open) = self.open.as_mut() else { return false };
        let room = &open.running.room;
        match room.ended() {
            // Its record is complete: only now is what it offers read.
            Some(why) if room.is_recorded() => {
                let finished = Finished { session: open.running.session, catalog: open.running.catalog, why: why.words() };
                self.host.status(format!("The review has ended. {}", finished.why), cx);
                self.finished = Some(finished);
                self.open = None;
                self.look = None;
                cx.notify();
                false
            }
            Some(_) => {
                open.ending = true;
                cx.notify();
                true
            }
            None => {
                let seen = room.look();
                if seen.version() != open.seen.version() || seen.settled() != open.seen.settled() {
                    open.seen = seen;
                }
                open.screens = room.screens();
                // The time left changes without anything else changing.
                cx.notify();
                true
            }
        }
    }

    /// End the review. Its address stops answering at once; what it offers is ready when
    /// its record is complete ([`Self::look_now`]).
    pub fn end(&mut self, cx: &mut Context<Self>) {
        if let Some(open) = self.open.as_mut() {
            open.running.room.close(Ended::Owner);
            open.ending = true;
            self.look_now(cx);
            cx.notify();
        }
    }

    /// Remove a guest: what they entered goes, and their device does not join again.
    pub fn remove(&mut self, guest: u32, cx: &mut Context<Self>) {
        if let Some(open) = self.open.as_mut() {
            match open.running.room.remove(guest) {
                Ok(()) => open.seen = open.running.room.look(),
                Err(why) => self.host.status(why.words(), cx),
            }
            cx.notify();
        }
    }

    /// Give the TV a new address: every screen showing the old one is told the review has
    /// ended. For a screen that should not be showing it.
    pub fn new_tv_address(&mut self, cx: &mut Context<Self>) {
        if let Some(open) = self.open.as_mut() {
            open.running.room.new_tv_code();
            open.tv_address = open.running.room.tv_address();
            open.screens = open.running.room.screens();
            cx.notify();
        }
    }

    /// The TV's remote.
    pub fn remote(&mut self, remote: Remote, cx: &mut Context<Self>) {
        if let Some(open) = self.open.as_mut() {
            open.running.room.remote(remote);
            open.seen = open.running.room.look();
            cx.notify();
        }
    }

    /// Another catalog is open: the review was the old one's. Core has stopped it already
    /// (the switch trips its job); this drops the handle and what it offered.
    fn on_switch(&mut self, cx: &mut Context<Self>) {
        self.shut(cx);
        self.finished = None;
        self.error = None;
    }

    /// Close the review and forget a start on its way.
    pub fn shut(&mut self, cx: &mut Context<Self>) {
        self.attempt += 1;
        self.starting = false;
        self.look = None;
        // Dropping the handle closes the review.
        self.open = None;
        cx.notify();
    }
}
