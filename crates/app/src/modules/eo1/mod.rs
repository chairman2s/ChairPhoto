//! The EO1 frame module (docs/eo1.md): keeps folders in an eo1bian-server library — the EO1
//! folder, a mounted share — in step with chosen albums, as exact 9:16 portrait JPEGs the
//! server never rejects. Compiled with the `eo1` feature, like its backend
//! (`chairphoto_core::eo1`, `chairphoto_core::app::eo1`).
//!
//! - A Preferences tab ([`views::Eo1Settings`]): the EO1 folder, the server address, long
//!   edge, JPEG quality, and the linked albums with their last sync and Unlink.
//! - Four actions under More ⋯ → Modules → EO1 frame: Link album to EO1…, Sync EO1 albums
//!   now, Send selection to EO1…, and Set EO1 crop… ([`crop::CropDialog`]).
//! - [`state::Eo1State`] runs the sync as core's cancellable job on the storage worker, with
//!   progress and the summary on the status line.
//!
//! No automatic sync: every run is one of the actions. The only network call is the server's
//! rescan, and only when a server address is set.

pub mod crop;
pub mod state;
pub mod views;

#[cfg(test)]
mod tests;

use super::dialog;
use super::{view as view_factory, ActionKind, Contributions, Module, ModuleAction, ModuleHost, ModuleInstance, ModuleMeta, SettingsPanel};
use gpui_kit::{App, AppContext as _, Entity, Window};
use std::rc::Rc;

pub const EO1_ID: &str = "eo1";
pub const LINK_ACTION: &str = "eo1-link";
pub const SYNC_ACTION: &str = "eo1-sync";
pub const SEND_ACTION: &str = "eo1-send";
pub const CROP_ACTION: &str = "eo1-crop";

#[derive(Default)]
pub struct Eo1Module {
    pub backend: state::Eo1Backend,
}

pub struct Eo1Instance {
    state: Entity<state::Eo1State>,
}

impl Eo1Instance {
    pub fn state(&self) -> &Entity<state::Eo1State> {
        &self.state
    }
}

impl Module for Eo1Module {
    fn meta(&self) -> ModuleMeta {
        ModuleMeta::new(EO1_ID, "EO1 frame")
            .description(
                "Keep albums on an EO1 frame (eo1bian-server) in step: linked albums are written to the frame's shared folder \
                 as 9:16 portrait JPEGs, with a per-photo 9:16 crop.",
            )
            .backend_feature("eo1")
    }

    fn load(&self, host: ModuleHost, cx: &mut App) -> Result<Box<dyn ModuleInstance>, String> {
        let app = host.model().read(cx).state().clone();
        let (model, shell, backend) = (host.model().clone(), host.shell().clone(), self.backend.clone());
        let state = cx.new(|cx| state::Eo1State::new(app, backend, model, shell, cx));
        Ok(Box::new(Eo1Instance { state }))
    }
}

/// Open `view` in a dialog `width` wide.
fn open_dialog<V: gpui_kit::Render>(title: &'static str, width: f32, view: Entity<V>, window: &mut Window, cx: &mut App) {
    dialog::open(title, width, true, view, window, cx);
}

impl ModuleInstance for Eo1Instance {
    fn contributions(&self) -> Contributions {
        let state = self.state.clone();
        let settings = view_factory(move |window, cx| views::Eo1Settings::new(state.clone(), window, cx));
        let (link, sync, send, crop) = (self.state.clone(), self.state.clone(), self.state.clone(), self.state.clone());
        Contributions {
            settings: vec![SettingsPanel { id: "eo1-settings".into(), view: settings }],
            actions: vec![
                ModuleAction {
                    id: LINK_ACTION.into(),
                    label: "Link album to EO1…".into(),
                    kind: ActionKind::Run(Rc::new(move |window: &mut Window, cx: &mut App| {
                        let view = cx.new(|cx| views::LinkDialog::new(link.clone(), window, cx));
                        open_dialog("Link album to EO1", 520., view, window, cx);
                    })),
                },
                ModuleAction {
                    id: SYNC_ACTION.into(),
                    label: "Sync EO1 albums now".into(),
                    kind: ActionKind::Run(Rc::new(move |_: &mut Window, cx: &mut App| sync.update(cx, |s, cx| s.sync_all(cx)))),
                },
                ModuleAction {
                    id: SEND_ACTION.into(),
                    label: "Send selection to EO1…".into(),
                    kind: ActionKind::Run(Rc::new(move |window: &mut Window, cx: &mut App| {
                        let view = cx.new(|cx| views::SendDialog::new(send.clone(), window, cx));
                        open_dialog("Send selection to EO1", 520., view, window, cx);
                    })),
                },
                ModuleAction {
                    id: CROP_ACTION.into(),
                    label: "Set EO1 crop…".into(),
                    kind: ActionKind::Run(Rc::new(move |window: &mut Window, cx: &mut App| {
                        let view = cx.new(|cx| crop::CropDialog::new(crop.clone(), window, cx));
                        open_dialog("Set EO1 crop", 720., view, window, cx);
                    })),
                },
            ],
            ..Default::default()
        }
    }

    fn on_unload(&mut self, cx: &mut App) {
        self.state.update(cx, |s, cx| s.unload(cx));
    }
}
