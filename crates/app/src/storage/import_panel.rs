//! "Import from card" (`ImportPanel.tsx`): pick a card/source folder (Browse… scans at once),
//! preview every photo on it — each flagged `dup` when the library already holds it — pick
//! which to import ("Select all new" / "Select all" / "Clear"; the new ones start selected),
//! name the import, and hand off to the background import ([`StorageState::start_card_import`]),
//! which shows its progress on the bench and can be cancelled there.
//!
//! The listing (`scans::list_card_photos_claimed`) and every thumbnail (`thumbnails::thumbnail_bytes`,
//! at most [`THUMB_WORKERS`] at once, as React's `cardThumbnail` limit of 6) run on the
//! [`Runner`]; a newer listing drops an older one's results. A listing is a card-scan job
//! (#272): it claims the core's card-scan generation when it starts (so a newer scan, Cancel
//! and a catalog switch stop the older scan's exiftool work), shows the phase and counts of
//! its `card_scan:progress` under the source field — with the elapsed time once it is slow —
//! and mirrors them on the bench. The last source is kept in the
//! catalog setting `import.lastSource`, as React did.

use crate::shell::style::{RADIUS_PANEL, TEXT_META};
use super::ui;
use super::{CloseDialog, Runner, StorageState};
use crate::shell::style::Colors;
use crate::loupe::zoom::fitted;
use super::state::StorageEvent;
use chairphoto_core::app::scans::{self, CardScanClaim};
use chairphoto_core::app::{
    catalog_identity, expand_home, with_catalog, AppState, CardScanProgress, CatalogIdentity, CATALOG_CHANGED,
};
use chairphoto_core::scanner::{CardPhoto, CARD_SCAN_CANCELLED};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::TestSupportExt as _;
use gpui_kit::{
    div, px, Context, Entity, EventEmitter, Image, ImageFormat, ObjectFit, PathPromptOptions, SharedString,
    Subscription, Window,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Settings key for the last-used source folder.
pub const LAST_SOURCE: &str = "import.lastSource";
/// Card thumbnails decoding at once.
pub const THUMB_WORKERS: usize = 6;
/// A scan that has run this long shows its elapsed time.
pub const ELAPSED_AFTER: Duration = Duration::from_secs(10);

/// The line a card scan's phase reads as, in the dialog and on the bench (#272).
pub fn card_scan_line(phase: &str, done: usize, total: usize) -> String {
    use crate::shell::style::grouped;
    match phase {
        "finding" if done > 0 => format!("Finding photos… {} found", grouped(done)),
        "metadata" => format!("Reading metadata {} / {}", grouped(done), grouped(total)),
        "checking" => "Checking against your library…".into(),
        _ => "Finding photos…".into(),
    }
}

/// The card scan this panel runs: its claim on the core's generation, what its job last
/// reported, and when it began.
struct ScanRun {
    claim: CardScanClaim,
    progress: Option<CardScanProgress>,
    started: Instant,
}

pub struct ImportPanel {
    app: AppState,
    storage: Entity<StorageState>,
    pub source: Entity<InputState>,
    pub name: Entity<InputState>,
    pub library_root: String,
    pub error: Option<String>,
    pub cards: Option<Vec<CardPhoto>>,
    pub scanning: bool,
    pub selected: HashSet<String>,
    thumbs: HashMap<String, Arc<Image>>,
    /// Bumped by every listing; results of an older one are dropped.
    listing: u64,
    /// The running scan, `Some` exactly while [`Self::scanning`].
    scan: Option<ScanRun>,
    /// The catalog [`Self::cards`] was listed against: the duplicate and offloaded flags are
    /// that catalog's, so an import is handed off only while it is still the open one.
    listed_from: Option<CatalogIdentity>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<CloseDialog> for ImportPanel {}

impl ImportPanel {
    pub fn new(storage: Entity<StorageState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let app = storage.read(cx).app_state().clone();
        let source = cx.new(|cx| InputState::new(window, cx).placeholder("/run/media/you/SDCARD/DCIM"));
        let name = cx.new(|cx| {
            InputState::new(window, cx).placeholder("e.g. Tønsberg 2026-06 (defaults to the card folder)")
        });
        let enter = cx.subscribe(&source, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.scan(None, cx);
            }
        });
        let followed = cx.subscribe(&storage, |this: &mut Self, _, event: &StorageEvent, cx| match event {
            StorageEvent::CardScan(p) => {
                if let Some(run) = this.scan.as_mut().filter(|run| run.claim.job == p.job) {
                    run.progress = Some(p.clone());
                    cx.notify();
                }
            }
            // The catalog the listing was made against is gone: the core tripped the scan, and
            // a finished listing's flags (duplicate, offloaded) are the left catalog's. Drop
            // it, and everything chosen from it.
            StorageEvent::CatalogSwitched => {
                this.listing += 1;
                this.cards = None;
                this.selected.clear();
                this.thumbs.clear();
                this.listed_from = None;
                this.end_scan(cx)
            }
            _ => {}
        });
        let closed = cx.on_release(|this: &mut Self, cx| {
            // The dialog is gone: nobody will read the listing, so stop reading the card.
            if let Some(run) = this.scan.take() {
                run.claim.abort.store(true, Ordering::Relaxed);
                this.storage.update(cx, |s, cx| s.set_bench_card_scan(None, cx));
            }
        });
        let mut this = ImportPanel {
            app,
            storage,
            source,
            name,
            library_root: String::new(),
            error: None,
            cards: None,
            scanning: false,
            selected: HashSet::new(),
            thumbs: HashMap::new(),
            listing: 0,
            scan: None,
            listed_from: None,
            _subscriptions: vec![enter, followed, closed],
        };
        this.restore(window, cx);
        this
    }

    /// The last-used source and the library root (where files land).
    fn restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.app.clone();
        let rx = Runner::get(cx).run(move || {
            with_catalog(&state, |c| Ok((c.get_setting(LAST_SOURCE)?, c.root().to_string_lossy().to_string())))
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok((last, root))) = rx.await else { return };
            this.update_in(cx, |s, window, cx| {
                s.library_root = root;
                if let Some(last) = last.filter(|l| !l.is_empty()) {
                    s.source.update(cx, |i, cx| i.set_value(last, window, cx));
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// List the photos on the source folder; pre-select the new ones.
    pub fn scan(&mut self, source: Option<String>, cx: &mut Context<Self>) {
        let source = source.unwrap_or_else(|| self.source.read(cx).value().to_string()).trim().to_string();
        if source.is_empty() {
            self.error = Some("Choose the card / source folder to import from.".into());
            cx.notify();
            return;
        }
        let claim = match scans::claim_card_scan(&self.app) {
            Ok(claim) => claim,
            Err(e) => {
                self.error = Some(e);
                cx.notify();
                return;
            }
        };
        self.error = None;
        self.scanning = true;
        self.cards = None;
        self.listed_from = None;
        self.thumbs.clear();
        self.listing += 1;
        let listing = self.listing;
        // Claiming tripped any older scan of this panel (and any other): its result is dropped
        // by the listing number, its exiftool work stopped by the core.
        self.scan = Some(ScanRun { claim: claim.clone(), progress: None, started: Instant::now() });
        let job = claim.job;
        self.storage.update(cx, |s, cx| s.set_bench_card_scan(Some(job), cx));
        let state = self.app.clone();
        let path = expand_home(&source);
        let rx = Runner::get(cx).run(move || {
            // The catalog the flags will be computed against, named before the listing reads it.
            let from = catalog_identity(&state)?;
            scans::list_card_photos_claimed(&state, &claim, &path).map(|list| (from, list))
        });
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.await else { return };
            this.update(cx, |s, cx| {
                if s.listing != listing {
                    return;
                }
                s.end_scan(cx);
                match result {
                    Ok((from, list)) => {
                        s.listed_from = Some(from);
                        s.selected = list.iter().filter(|c| !c.is_duplicate).map(|c| c.path.clone()).collect();
                        s.load_thumbs(&list, cx);
                        s.cards = Some(list);
                    }
                    // Stopped by the Cancel button, a newer scan or a switch: nothing to show.
                    Err(e) if e == CARD_SCAN_CANCELLED => {}
                    Err(e) => s.error = Some(e),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        // The elapsed time ticks once a second while the scan runs.
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let alive = this.update(cx, |s, cx| {
                let alive = s.listing == listing && s.scanning;
                if alive {
                    cx.notify();
                }
                alive
            });
            if !alive.unwrap_or(false) {
                return;
            }
        })
        .detach();
        cx.notify();
    }

    /// The scan is over (it ended, or was stopped): clear the dialog's and the bench's readout.
    fn end_scan(&mut self, cx: &mut Context<Self>) {
        self.scanning = false;
        if let Some(run) = self.scan.take() {
            run.claim.abort.store(true, Ordering::Relaxed);
            self.storage.update(cx, |s, cx| s.set_bench_card_scan(None, cx));
        }
        cx.notify();
    }

    /// The Cancel button: stop the scan — its exiftool is killed — and drop its result.
    pub fn cancel_scan(&mut self, cx: &mut Context<Self>) {
        let Some(run) = &self.scan else { return };
        run.claim.abort.store(true, Ordering::Relaxed);
        self.listing += 1; // whatever the worker still returns is not shown
        self.end_scan(cx);
    }

    /// The running scan's claim: its job id and abort flag.
    pub fn scan_claim(&self) -> Option<CardScanClaim> {
        self.scan.as_ref().map(|run| run.claim.clone())
    }

    /// The running scan's job id.
    pub fn scan_job(&self) -> Option<u64> {
        self.scan.as_ref().map(|run| run.claim.job)
    }

    /// What the scan under the source field says: its phase and counts, with the time it has
    /// taken once that passes [`ELAPSED_AFTER`]. `None` when no scan runs.
    pub fn scan_status(&self) -> Option<String> {
        let run = self.scan.as_ref()?;
        let line = match &run.progress {
            Some(p) => card_scan_line(&p.phase, p.done, p.total),
            None => card_scan_line("finding", 0, 0),
        };
        let elapsed = run.started.elapsed();
        Some(if elapsed >= ELAPSED_AFTER { format!("{line} · {} s", elapsed.as_secs()) } else { line })
    }

    /// A card thumbnail as [`Self::load_thumbs`] would land it, without decoding a file (which
    /// writes the user's thumbnail cache).
    #[cfg(test)]
    pub(crate) fn set_thumb(&mut self, path: String, image: Arc<Image>, cx: &mut Context<Self>) {
        self.thumbs.insert(path, image);
        cx.notify();
    }

    fn load_thumbs(&mut self, list: &[CardPhoto], cx: &mut Context<Self>) {
        let listing = self.listing;
        let queue = Arc::new(Mutex::new(list.iter().map(|c| c.path.clone()).collect::<VecDeque<_>>()));
        let runner = Runner::get(cx);
        for _ in 0..THUMB_WORKERS.min(list.len()) {
            let queue = queue.clone();
            let (tx, mut rx) = futures::channel::mpsc::unbounded::<(String, Result<Vec<u8>, String>)>();
            runner.spawn(move || loop {
                let Some(path) = queue.lock().unwrap().pop_front() else { return };
                let bytes = chairphoto_core::thumbnails::thumbnail_bytes(std::path::Path::new(&path));
                if tx.unbounded_send((path, bytes)).is_err() {
                    return; // the panel is gone
                }
            });
            cx.spawn(async move |this, cx| {
                use futures::StreamExt as _;
                while let Some((path, bytes)) = rx.next().await {
                    let Ok(bytes) = bytes else { continue };
                    let keep = this
                        .update(cx, |s, cx| {
                            if s.listing != listing {
                                return false;
                            }
                            s.thumbs.insert(path, Arc::new(Image::from_bytes(ImageFormat::Jpeg, bytes)));
                            cx.notify();
                            true
                        })
                        .unwrap_or(false);
                    if !keep {
                        return;
                    }
                }
            })
            .detach();
        }
    }

    pub fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose the card / source folder".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let picked = match rx.await {
                Ok(Ok(Some(paths))) => Ok(paths.into_iter().next()),
                Ok(Ok(None)) => Ok(None),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Ok(None),
            };
            this.update_in(cx, |s, window, cx| match picked {
                Ok(Some(path)) => {
                    let path = path.to_string_lossy().to_string();
                    s.source.update(cx, |i, cx| i.set_value(path.clone(), window, cx));
                    s.scan(Some(path), cx);
                }
                Ok(None) => {}
                Err(e) => {
                    s.error = Some(format!("Couldn't open the folder picker: {e}"));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn toggle(&mut self, path: &str, cx: &mut Context<Self>) {
        if !self.selected.remove(path) {
            self.selected.insert(path.to_string());
        }
        cx.notify();
    }

    pub fn select_new(&mut self, cx: &mut Context<Self>) {
        self.selected = self.cards.iter().flatten().filter(|c| !c.is_duplicate).map(|c| c.path.clone()).collect();
        cx.notify();
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.selected = self.cards.iter().flatten().map(|c| c.path.clone()).collect();
        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.selected.clear();
        cx.notify();
    }

    /// "Import N": remember the source, hand off to the background import, close.
    pub fn run(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        if self.selected.is_empty() {
            self.error = Some("Select at least one photo to import.".into());
            cx.notify();
            return;
        }
        // The flags the selection came from are the listing catalog's. A switch the dialog was
        // not told of yet (the event trails the swap) fails closed here.
        if self.listed_from.is_none() || catalog_identity(&self.app).ok() != self.listed_from {
            self.cards = None;
            self.selected.clear();
            self.thumbs.clear();
            self.listed_from = None;
            self.error = Some(format!("{CATALOG_CHANGED}: scan the card again."));
            cx.notify();
            return;
        }
        let source = self.source.read(cx).value().trim().to_string();
        let name = self.name.read(cx).value().trim().to_string();
        let state = self.app.clone();
        let remember = source.clone();
        Runner::get(cx).spawn(move || {
            let _ = with_catalog(&state, |c| c.set_setting(LAST_SOURCE, &remember));
        });
        // In the card's own order, as React's `[...selected]` kept insertion order.
        let selected: Vec<String> =
            self.cards.iter().flatten().filter(|c| self.selected.contains(&c.path)).map(|c| c.path.clone()).collect();
        let path = expand_home(&source);
        self.storage.update(cx, |s, cx| s.start_card_import(path, name, selected, cx));
        cx.emit(CloseDialog);
    }
}

impl Render for ImportPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = Colors::get(cx);
        let mut body = ui::body()
            .id("import-panel")
            .child(ui::label("Card / source folder", colors))
            .child(
                ui::row()
                    .child(div().flex_1().child(Input::new(&self.source).id("import-source")))
                    .child(ui::clickable(
                        ui::chip("import-browse", "Browse…", true, colors),
                        true,
                        cx.listener(|s, _, window, cx| s.browse(window, cx)),
                    ))
                    .child(if self.scanning {
                        ui::clickable(
                            ui::chip("import-scan-cancel", "Cancel", true, colors),
                            true,
                            cx.listener(|s, _, _, cx| s.cancel_scan(cx)),
                        )
                    } else {
                        ui::clickable(ui::chip("import-scan", "Scan", true, colors), true, cx.listener(|s, _, _, cx| s.scan(None, cx)))
                    }),
            );
        if let Some(status) = self.scan_status() {
            body = body.child(div().id("import-scan-status").child(ui::sub(status, colors)).test_support());
        }
        if let Some(cards) = &self.cards {
            let total = cards.len();
            let new = cards.iter().filter(|c| !c.is_duplicate).count();
            body = body.child(
                ui::row()
                    .child(
                        div().id("import-counts").child(ui::sub(
                            format!(
                                "{} · {new} new · {} already imported · {} selected",
                                ui::plural(total, "photo", "photos"),
                                total - new,
                                self.selected.len()
                            ),
                            colors,
                        )).test_support(),
                    )
                    .child(div().flex_1())
                    .child(ui::clickable(ui::chip("select-new", "Select all new", true, colors), true, cx.listener(|s, _, _, cx| s.select_new(cx))))
                    .child(ui::clickable(ui::chip("select-all", "Select all", true, colors), true, cx.listener(|s, _, _, cx| s.select_all(cx))))
                    .child(ui::clickable(ui::chip("select-clear", "Clear", true, colors), true, cx.listener(|s, _, _, cx| s.clear(cx)))),
            );
            if total == 0 {
                body = body.child(ui::empty("no-card-photos", "No photos found in that folder.", colors));
            } else {
                body = body.child(
                    div()
                        .id("card-grid")
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.))
                        .max_h(px(320.))
                        .overflow_y_scroll()
                        .children(cards.iter().enumerate().map(|(i, c)| {
                            let sel = self.selected.contains(&c.path);
                            let path = c.path.clone();
                            let thumb = self.thumbs.get(&c.path).cloned();
                            let cell = div()
                                .id(SharedString::from(format!("card-{i}")))
                                .relative()
                                .w(px(112.))
                                .h(px(92.))
                                .rounded(RADIUS_PANEL)
                                .overflow_hidden()
                                .bg(colors.well)
                                .border_2()
                                .border_color(if sel { colors.accent } else { colors.border })
                                .when(c.is_duplicate, |d| d.opacity(0.6))
                                .cursor_pointer()
                                .child(match thumb {
                                    Some(image) => fitted(SharedString::from(format!("card-{i}-picture")), image, ObjectFit::Cover).into_any_element(),
                                    None => div().size_full().into_any_element(),
                                })
                                .when(sel, |d| {
                                    d.child(div().absolute().top(px(3.)).left(px(5.)).text_color(colors.accent).child("✓"))
                                })
                                .when(c.is_duplicate, |d| {
                                    d.child(
                                        div().absolute().top(px(3.)).right(px(5.)).text_size(TEXT_META).text_color(colors.mute).child(if c.offloaded { "offloaded" } else { "dup" }),
                                    )
                                })
                                .child(
                                    div()
                                        .absolute()
                                        .bottom_0()
                                        .left_0()
                                        .right_0()
                                        .px(px(4.))
                                        .bg(colors.scrim)
                                        .text_size(TEXT_META)
                                        .text_color(colors.txt)
                                        .truncate()
                                        .child(c.name.clone()),
                                );
                            ui::clickable(cell, true, cx.listener(move |s, _, _, cx| s.toggle(&path, cx)))
                        })),
                );
            }
        }
        let n = self.selected.len();
        let can_run = self.cards.is_some() && n > 0;
        body = body
            .child(ui::label("Import name (optional)", colors))
            .child(Input::new(&self.name).id("import-name"))
            .child(ui::sub(
                format!(
                    "Files copy into {} under Year/Month/Day, then queue for NAS backup. Change the library folder in Preferences → Storage.",
                    if self.library_root.is_empty() { "the library" } else { &self.library_root }
                ),
                colors,
            ))
            .child(
                ui::row()
                    .child(ui::clickable(
                        ui::primary("import-run", if n > 0 { format!("Import {n}") } else { "Import".into() }, can_run, colors),
                        can_run,
                        cx.listener(|s, _, _, cx| s.run(cx)),
                    ))
                    .child(ui::sub("Runs in the background — progress shows on the bench, where it can be cancelled.", colors)),
            );
        if let Some(e) = &self.error {
            body = body.child(ui::error("import-error", e.clone(), colors));
        }
        body
    }
}
