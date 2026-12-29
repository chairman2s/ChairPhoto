//! The shared publish flow (`src/modules/plugins/publishing.tsx`, ticket #123): what every
//! publish target's form reads and writes, and the two forms the OAuth services share.
//!
//! - [`PublishSubject`] — the photos a form publishes, snapshotted when it opens: the
//!   selection (or the active photo), the active photo and the version the loupe shows, and
//!   the catalog their ids were read from.
//! - [`VersionPicker`] — the active photo's versions, read on a worker under that catalog,
//!   and the one chosen (default: the active version; `None` = Original).
//! - Recording is core's `app::publications::record_publications_as` — under the module's
//!   marker, bound to the subject's catalog, in one transaction.
//! - [`PublishService`] — the per-service plumbing Flickr and SmugMug implement (#124), and
//!   the forms they share: [`panel::PublishPanel`] (version, title, description, tags,
//!   album, Publish → a publication with its URL) and [`oauth::OAuthSettings`] (API key and
//!   secret, max long edge, Connect, paste the verifier, Finish).
//!
//! **Catalog identity** (#92's standing rule). Every id a form holds is the Library's, read
//! under [`ShellState::rows_from`]; every backend call it makes is bound to that catalog, so
//! it fails closed with `CATALOG_CHANGED` once another catalog is open, even before
//! `catalog:switched` reaches the UI. When the event does arrive the form's dialog closes
//! ([`super::dialog::close_on_switch`]).
//!
//! **A publish is a job** (`chairphoto_core::app::uploads`), its own: claimed, rendered into
//! a job-scoped, private directory (`chairphoto_core::publishing::JobTempDir`, mode 0700, a
//! random name) removed however the job ends, then uploaded. The panel shows each step; Cancel
//! stops it before the upload starts; its terminal answer is the upload's own result.

pub mod oauth;
pub mod panel;

#[cfg(test)]
pub(crate) mod tests;

use crate::shell::state::Surface;
use crate::shell::ShellState;
use crate::storage::Runner;
use chairphoto_core::app::uploads::{RenderedJob, UploadJob, UploadService};
use chairphoto_core::app::{with_catalog_as, AppState, CatalogIdentity};
use chairphoto_core::catalog::PhotoVersion;
use gpui_kit::component::button::Button;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::Sizable as _;
use gpui_kit::prelude::*;
use gpui_kit::{App, ClickEvent, Context, Entity, SharedString, WeakEntity, Window};
use std::sync::Arc;

/// The photo the loupe/inspector shows: what the version picker and the pre-flight read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ActivePhoto {
    pub id: i64,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

/// What a publish form publishes, as of when it opened (`getSelectedPhotos()` /
/// `getActivePhotoId()` / `getActiveVersionId()`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PublishSubject {
    /// The selection, else the active photo — what a multi-photo target (LocalSend) sends.
    pub targets: Vec<i64>,
    pub active: Option<ActivePhoto>,
    /// The version the loupe shows for the active photo (`None` = Original).
    pub active_version: Option<i64>,
    /// The loupe or the Darkroom is open, so `active_version` is what the user is looking at. From the grid
    /// it is `None` unless one was picked, though the grid shows the photo's cover version.
    pub in_loupe: bool,
    /// The catalog the ids were read from; `None` when no rows have been read (every backend
    /// call then refuses).
    pub catalog: Option<CatalogIdentity>,
}

impl PublishSubject {
    pub fn take(shell: &Entity<ShellState>, cx: &App) -> Self {
        let shell = shell.read(cx);
        let sel = shell.library.selection();
        let active = sel.active.map(|p| ActivePhoto { id: p.id, width: p.width, height: p.height });
        PublishSubject {
            targets: sel.targets.clone(),
            active,
            active_version: shell.active_version().map(|v| v.id),
            in_loupe: shell.loupe_open || shell.surface == Surface::Develop,
            catalog: shell.rows_from(),
        }
    }
}

/// What a form answers when it has no catalog to bind its ids to.
pub const NO_ROWS: &str = "The library has not been read yet; select a photo and open Publish again.";

/// The active photo's versions and the one chosen.
#[derive(Debug, Clone, Default)]
pub struct VersionPicker {
    pub versions: Vec<PhotoVersion>,
    /// `None` = Original.
    pub chosen: Option<i64>,
    /// Nobody has said which version, and the one the grid shows has not been read yet: sending
    /// now would send the original in its place.
    waiting: bool,
}

/// What a form answers when its photo's versions have not been read.
pub const NO_VERSIONS: &str = "The photo's versions have not been read yet; try again, or choose one.";

impl VersionPicker {
    /// Starts on what the user is looking at: the active version, what the loupe shows, or — from
    /// the grid — the photo as the grid shows it, once [`Self::load`] has read which version that
    /// is.
    pub fn new(subject: &PublishSubject) -> Self {
        let looked_at = subject.in_loupe || subject.active_version.is_some();
        let waiting = !looked_at && subject.active.is_some() && subject.catalog.is_some();
        VersionPicker { versions: Vec::new(), chosen: subject.active_version, waiting }
    }

    /// A picker of these versions with `chosen` chosen.
    pub fn of(versions: Vec<PhotoVersion>, chosen: Option<i64>) -> Self {
        VersionPicker { versions, chosen, waiting: false }
    }

    /// The user chose this version.
    pub fn pick(&mut self, version: Option<i64>) {
        self.chosen = version;
        self.waiting = false;
    }

    /// Whether what goes out is known.
    pub fn ready(&self) -> bool {
        !self.waiting
    }

    /// The versions were read, and `shown` is the one the grid shows.
    fn land(&mut self, versions: Vec<PhotoVersion>, shown: Option<i64>) {
        self.versions = versions;
        if std::mem::take(&mut self.waiting) {
            self.chosen = shown;
        }
    }

    /// The chosen version, when it is one of the listed ones.
    pub fn chosen_version(&self) -> Option<&PhotoVersion> {
        self.chosen.and_then(|id| self.versions.iter().find(|v| v.id == id))
    }

    /// The chosen version's name, or "Original".
    pub fn chosen_label(&self) -> SharedString {
        self.chosen_version().map_or("Original".into(), |v| v.name.clone().into())
    }

    /// Read the active photo's versions on a worker, bound to the subject's catalog. Lands in
    /// the picker `of` the view; a failure leaves the list empty.
    pub fn load<V: 'static>(
        app: &AppState,
        subject: &PublishSubject,
        cx: &mut Context<V>,
        of: impl FnOnce(&mut V) -> &mut VersionPicker + 'static,
    ) {
        let (Some(active), Some(catalog)) = (subject.active, subject.catalog) else { return };
        let app = app.clone();
        let rx = Runner::get(cx).run(move || {
            with_catalog_as(&app, catalog, |c| Ok((c.list_versions(active.id)?, c.cover_of(active.id)?.map(|(id, ..)| id))))
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok((versions, shown))) = rx.await else { return };
            this.update(cx, |v, cx| {
                of(v).land(versions, shown);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The version dropdown ("Original" + every version, the chosen one checked); a pick
    /// calls `pick` on the view.
    pub fn menu<V: 'static>(
        &self,
        id: &'static str,
        this: WeakEntity<V>,
        pick: impl Fn(&mut V, Option<i64>, &mut Context<V>) + 'static,
    ) -> impl IntoElement {
        let versions = self.versions.clone();
        let current = self.chosen;
        let pick = Arc::new(pick);
        Button::new(id).outline().small().label(self.chosen_label()).tooltip("Which version to send").dropdown_menu(
            move |menu, _, _| {
                let item = |label: SharedString, value: Option<i64>| {
                    let (this, pick) = (this.clone(), pick.clone());
                    PopupMenuItem::new(label).checked(current == value).on_click(
                        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                            this.update(cx, |v, cx| {
                                pick(v, value, cx);
                                cx.notify();
                            })
                            .ok();
                        },
                    )
                };
                let mut menu = menu.item(item("Original".into(), None));
                for v in &versions {
                    menu = menu.item(item(v.name.clone().into(), Some(v.id)));
                }
                menu
            },
        )
    }
}

/// An upload-target album (`SmugMugAlbum`): SmugMug is the only service with albums today.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Album {
    pub uri: String,
    pub name: String,
}

/// What one Publish asks a service to do.
#[derive(Debug, Clone, PartialEq)]
pub struct PublishRequest {
    /// The catalog the photo id was read from: the publish job is claimed against it
    /// (`chairphoto_core::app::uploads::claim_upload`), so it fails closed once another opens.
    pub catalog: CatalogIdentity,
    pub photo_id: i64,
    /// `None` = Original.
    pub version_id: Option<i64>,
    pub title: String,
    pub description: String,
    /// The chosen album's URI; empty for a service without albums.
    pub album_uri: String,
    /// The service's own tag format; empty for a service without tags.
    pub tags: String,
}

/// The per-service plumbing the shared forms call (`PublishService` in publishing.tsx): what
/// the Flickr and SmugMug modules implement (#124). Every method is **blocking** (network,
/// catalog, render) and runs on a worker; `settings` is the module's own namespaced settings
/// handle, bound to the catalog its form opened on.
///
/// A Publish is core's publish job (`chairphoto_core::app::uploads`) in three worker steps the
/// panel shows as it goes: [`ready`](Self::ready) and the claim, [`render`](Self::render),
/// [`upload`](Self::upload). Its Cancel or a catalog switch stops it before the render and
/// before the upload (a newer publish does not: each is its own job); an upload in flight
/// finishes.
pub trait PublishService: Send + Sync + 'static {
    /// Display name, e.g. "Flickr".
    fn name(&self) -> SharedString;
    /// Where to register the developer app (shown as a hint).
    fn signup_url(&self) -> SharedString;
    /// The job family a publish claims (one per service).
    fn service(&self) -> UploadService;
    /// Whether a publish may start (signed in): checked before anything is claimed or rendered.
    fn ready(&self, _settings: &super::ModuleSettings) -> Result<(), String> {
        Ok(())
    }
    /// Render a claimed publish (the service's size rules).
    fn render(&self, settings: &super::ModuleSettings, job: UploadJob) -> Result<RenderedJob, String>;
    /// Upload the render; returns the published page/image URL (recorded on the publication
    /// when it is a web address). Must check [`RenderedJob::ensure_live`] before sending.
    fn upload(&self, settings: &super::ModuleSettings, rendered: &RenderedJob, request: &PublishRequest) -> Result<String, String>;
    /// Start the OAuth 1.0a out-of-band flow; the URL to authorize at.
    fn begin_auth(&self, settings: &super::ModuleSettings) -> Result<String, String>;
    /// Finish it with the verifier the user pasted.
    fn complete_auth(&self, settings: &super::ModuleSettings, verifier: &str) -> Result<(), String>;
    fn connected(&self, settings: &super::ModuleSettings) -> Result<bool, String>;
    /// Services with native tags (Flickr): whether the form shows a Tags field.
    fn has_tags(&self) -> bool {
        false
    }
    /// The Tags prefill from the photo's catalog keywords, in the service's own format.
    fn suggest_tags(&self, _settings: &super::ModuleSettings, _catalog: CatalogIdentity, _photo_id: i64) -> Result<String, String> {
        Ok(String::new())
    }
    /// Services with albums (SmugMug): whether the form shows the album picker.
    fn has_albums(&self) -> bool {
        false
    }
    fn list_albums(&self, _settings: &super::ModuleSettings) -> Result<Vec<Album>, String> {
        Ok(Vec::new())
    }
    /// `None`: the service cannot create albums (no "+ New").
    fn can_create_album(&self) -> bool {
        false
    }
    fn create_album(&self, _settings: &super::ModuleSettings, _name: &str) -> Result<Album, String> {
        Err("This service cannot create albums".into())
    }
}
