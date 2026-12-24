//! The ChairFrame module (docs/plans/chairframe.md): publishes photos to the house's photo
//! frames through ChairFrame-Server. It contributes a publish target ([`form::SendForm`]), the
//! inspector's list of where a photo is ([`published::PublishedPanel`]) and a preferences tab
//! ([`settings::ChairframeSettings`]). Core does the work
//! (`chairphoto_core::app::chairframe`), on workers.
//!
//! A send outlives the form that started it: [`Sender`], one per loaded module, owns it, puts
//! its progress and its result on the status line, and lets a form opened later cancel it.
//!
//! **Privacy.** Enabling the module and setting the server's address is the feature-specific
//! opt-in. Opening the form asks that server for its frames and albums, and the inspector's
//! publish tab asks for its frames when it shows a photo that was sent; photos leave only on
//! Send.

pub mod form;
pub mod published;
pub mod settings;

#[cfg(test)]
mod tests;

use super::dialog::DialogHost;
use super::{view, Contributions, Module, ModuleHost, ModuleInstance, ModuleMeta, Panel, PanelSlot, PublishTarget, SettingsPanel};
use crate::model::AppModelEvent;
use crate::storage::Runner;
use chairphoto_core::app::chairframe::{claim_send, over_the_network, show_off_frame, Connect, FrameRenderer, Outcome, SendPhoto, PLATFORM, SEND_CANCELLED};
use chairphoto_core::app::{CatalogIdentity, CoreEvent};
use chairphoto_core::chairframe::shape::Cut;
use chairphoto_model::chairframe::{outcome_line, progress_line};
use gpui_kit::{App, AppContext as _, Context, Entity, Subscription};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub const CHAIRFRAME_ID: &str = "chairframe";

/// The dialog's width with this target chosen: the stage, and the controls beside it.
const FORM_WIDTH: f32 = 920.;

/// Where the network and the renders come from; tests answer for both.
#[derive(Clone)]
pub struct Backend {
    pub connect: Connect,
    pub frames: FrameRenderer,
}

impl Default for Backend {
    fn default() -> Self {
        Backend { connect: over_the_network(), frames: show_off_frame() }
    }
}

#[derive(Default)]
pub struct ChairframeModule {
    pub backend: Backend,
}

struct Instance {
    host: ModuleHost,
    backend: Backend,
    sender: Entity<Sender>,
}

impl Module for ChairframeModule {
    fn meta(&self) -> ModuleMeta {
        ModuleMeta::new(CHAIRFRAME_ID, "ChairFrame")
            .description(
                "Send photos to the photo frames in your house through ChairFrame-Server, cropped to each frame's shape. \
                 Photos go only to the server address you set in its preferences.",
            )
            .backend_feature("chairframe")
            .publication_marker(PLATFORM)
    }

    fn load(&self, host: ModuleHost, cx: &mut App) -> Result<Box<dyn ModuleInstance>, String> {
        let dialog = DialogHost::new(host.model(), host.shell(), None, cx);
        let backend = self.backend.clone();
        let sender = cx.new(|cx| Sender::new(dialog, backend.clone(), cx));
        Ok(Box::new(Instance { host, backend, sender }))
    }
}

impl ModuleInstance for Instance {
    fn contributions(&self) -> Contributions {
        let (host, backend) = (self.host.clone(), self.backend.clone());
        let preferences = view(move |window, cx| settings::ChairframeSettings::new(&host, backend.connect.clone(), window, cx));
        let (host, backend, sender) = (self.host.clone(), self.backend.clone(), self.sender.clone());
        let form = view(move |window, cx| {
            let dialog = DialogHost::new(host.model(), host.shell(), None, cx);
            form::SendForm::new(dialog, backend.clone(), sender.clone(), window, cx)
        });
        let (host, backend, sender) = (self.host.clone(), self.backend.clone(), self.sender.clone());
        let published = view(move |_, cx| {
            let dialog = DialogHost::new(host.model(), host.shell(), None, cx);
            published::PublishedPanel::new(dialog, backend.connect.clone(), sender.clone(), cx)
        });
        Contributions {
            panels: vec![Panel { id: "chairframe-published".into(), label: "ChairFrame".into(), slot: PanelSlot::Publish, view: published }],
            settings: vec![SettingsPanel { id: "chairframe-settings".into(), view: preferences }],
            publish_targets: vec![PublishTarget { id: CHAIRFRAME_ID.into(), label: "ChairFrame".into(), view: form, width: Some(FORM_WIDTH) }],
            ..Default::default()
        }
    }

    fn on_unload(&mut self, cx: &mut App) {
        self.sender.update(cx, |s, cx| s.cancel(cx));
    }
}

/// The send under way.
#[derive(Default)]
struct Running {
    /// Both are known once the claim has landed.
    job: Option<u64>,
    abort: Option<Arc<AtomicBool>>,
    cancelled: bool,
    progress: Option<(usize, usize)>,
}

/// Runs one send at a time and says on the status line how it goes.
pub struct Sender {
    host: DialogHost,
    backend: Backend,
    running: Option<Running>,
    /// What the last send did.
    pub last: Option<Outcome>,
    /// How many sends have ended.
    pub ended: u64,
    _events: Subscription,
}

const DIED: &str = "The send stopped unexpectedly";

impl Sender {
    pub fn new(host: DialogHost, backend: Backend, cx: &mut Context<Self>) -> Self {
        let _events = cx.subscribe(&host.model.clone(), |this: &mut Self, _, event: &AppModelEvent, cx| {
            if let AppModelEvent::Core(CoreEvent::ChairframeProgress(p)) = event {
                this.on_progress(p.job, p.done, p.total, cx);
            }
        });
        Sender { host, backend, running: None, last: None, ended: 0, _events }
    }

    pub fn busy(&self) -> bool {
        self.running.is_some()
    }

    pub fn cancelling(&self) -> bool {
        self.running.as_ref().is_some_and(|r| r.cancelled)
    }

    /// Files done, out of all.
    pub fn progress(&self) -> Option<(usize, usize)> {
        self.running.as_ref()?.progress
    }

    fn on_progress(&mut self, job: u64, done: usize, total: usize, cx: &mut Context<Self>) {
        let Some(running) = self.running.as_mut().filter(|r| r.job == Some(job)) else { return };
        running.progress = Some((done, total));
        if !running.cancelled {
            self.host.status(progress_line(done, total), cx);
        }
        cx.notify();
    }

    /// Send `photos` to `album`. `ticked`: the shapes a photo not sent before starts with
    /// from now on. Nothing happens while another send runs.
    pub fn send(&mut self, from: CatalogIdentity, album: String, ticked: Vec<Cut>, photos: Vec<SendPhoto>, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        self.running = Some(Running::default());
        self.last = None;
        let (app, to) = (self.host.app.clone(), album.clone());
        let claim = Runner::get(cx).run(move || claim_send(&app, from, &to, &ticked, &photos));
        cx.spawn(async move |this, cx| {
            let stopped = |why: String| Outcome { album: album.clone(), stopped: Some(why), ..Default::default() };
            let outcome = match claim.await.unwrap_or_else(|_| Err(DIED.into())) {
                Err(why) => stopped(why),
                Ok(job) => {
                    let run = this.update(cx, |s, cx| {
                        let running = s.running.as_mut()?;
                        running.job = Some(job.job);
                        running.abort = Some(job.abort_handle());
                        if running.cancelled {
                            return None;
                        }
                        let backend = s.backend.clone();
                        Some(Runner::get(cx).run(move || job.run(&backend.connect, &backend.frames)))
                    });
                    match run {
                        Ok(Some(run)) => run.await.unwrap_or_else(|_| stopped(DIED.into())),
                        Ok(None) => stopped(SEND_CANCELLED.into()),
                        // The module was turned off: nobody is left to tell.
                        Err(_) => return,
                    }
                }
            };
            this.update(cx, |s, cx| s.land(outcome, cx)).ok();
        })
        .detach();
        cx.notify();
    }

    fn land(&mut self, outcome: Outcome, cx: &mut Context<Self>) {
        self.running = None;
        self.ended += 1;
        // "Published: Chairframe" may be new among the filters, or hold other photos: also when
        // nothing was sent, since a file that is gone is no longer counted.
        self.host.model.update(cx, |m, cx| m.refresh(cx));
        self.host.status(line_of(&outcome), cx);
        self.last = Some(outcome);
        cx.notify();
    }

    /// Stop the send before its next file.
    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(running) = self.running.as_mut() {
            running.cancelled = true;
            if let Some(abort) = &running.abort {
                abort.store(true, Ordering::Relaxed);
            }
            cx.notify();
        }
    }
}

fn line_of(o: &Outcome) -> String {
    outcome_line(&o.album, o.photos, o.files, &o.problems, o.stopped.as_deref())
}
