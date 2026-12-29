//! ChairPhoto's native GPUI front end (docs/plans/gpui, map #92): a window over
//! `chairphoto-core`, with no Tauri and no webview.
//!
//! [`run`] is the whole startup, in this order:
//!
//! 0. the single-instance claim ([`single_instance`]): a second launch for the same app data
//!    dir forwards its `chairphoto://` URLs (or just a focus request) to the running instance
//!    and exits 0, before anything below runs; then the quit-signal handlers ([`signals`])
//!    and, in a debug build, the dev scheme-handler entry ([`desktop`]);
//! 1. an [`AppState`] with the [`events::GpuiSink`] installed — first, so nothing the core
//!    starts can send into the void ([`start_core`]);
//! 2. `app::boot_with` — crash markers, upload sweep, Omarchy watcher, decode analyzers, image
//!    pool (this pool's runner decodes to BGRA textures, [`image_store::runner`]);
//! 3. the GPUI application ([`wire`]): embedded fonts, gpui-kit's init, the theme from the
//!    current system theme (before the first window: `theme::init` switches to Light), the
//!    keymap and the quit wiring;
//! 4. the [`model::AppModel`] entity and the event router, the [`shell::ShellState`], the
//!    [`modules::ModuleRegistry`] (it restores the enabled modules on the first catalog read)
//!    and the [`image_store::ImageStore`] (cleared on every catalog switch);
//! 5. `app::open_default_catalog`, off the UI thread;
//! 6. the main window, 1400×900, `app_id` `chairphoto`; then the routers for second launches
//!    and quit signals ([`launch`]), and this launch's own `chairphoto://` URLs.
//!
//! Quitting — Ctrl+Q, closing the main window, or `SIGTERM`/`SIGINT`/`SIGHUP` (dispatched as
//! the same `Quit` action) — goes through [`quit_app`], and the quit runs
//! `crash_marker::clean_exit()`, as the Tauri shell did at `RunEvent::Exit`: decodes a
//! deliberate quit cuts short are not crashes. `clean_exit` also disarms the markers, so a
//! decode that starts between the quit and the process exit cannot leave one either.
//!
//! [`start_core`] and [`wire`] are the startup itself, not a copy of it: `run` is those two
//! calls around the event loop, and the tests call the same two functions with a test boot,
//! no default catalog and a counter for `clean_exit`.

pub mod albums;
pub mod assets;
#[cfg(feature = "edit")]
pub mod darkroom;
pub mod desktop;
pub mod events;
pub mod export;
pub mod image_store;
pub mod inspector;
pub mod keymap;
pub mod launch;
pub mod library;
pub mod loupe;
pub mod machine_prefs;
pub mod model;
pub mod preferences;
pub mod modules;
pub mod shell;
pub mod signals;
pub mod single_instance;
pub mod storage;
pub mod tags;
pub mod theme;
pub mod view;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod image_tests;

use chairphoto_core::app::{AppState, CoreEvent};
use chairphoto_core::appearance::SystemThemeResult;
use chairphoto_core::image_pool::ImagePool;
use chairphoto_model::darkroom::filmstrip::{cover_look, CoverLook};
use image_store::{ImageStore, Loaded};
use futures::channel::mpsc::{unbounded, UnboundedReceiver};
use single_instance::{Claim, ClaimError, Primary, Request};
use model::AppModel;
use gpui_kit::{
    px, size, AnyWindowHandle, App, AppContext as _, Bounds, Entity, Global, QuitMode, TitlebarOptions,
    Subscription, WindowBackgroundAppearance, WindowBounds, WindowDecorations, WindowOptions,
};
use std::rc::Rc;
use std::sync::Arc;

/// Wayland `app_id` / X11 class: the `.desktop` file and the Hyprland rules match on it.
pub const APP_ID: &str = "chairphoto";

/// The main window's options: 1400×900 centred, server-side decorations (shell-apis.md § 7;
/// the title bar is the app's own header, see `shell::title_bar`).
pub fn main_window_options(cx: &App) -> WindowOptions {
    WindowOptions {
        app_id: Some(APP_ID.into()),
        titlebar: Some(TitlebarOptions { title: Some("ChairPhoto".into()), ..Default::default() }),
        window_min_size: Some(size(px(960.), px(600.))),
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1400.), px(900.)),
            cx,
        ))),
        window_background: WindowBackgroundAppearance::Opaque,
        window_decorations: Some(WindowDecorations::Server),
        ..Default::default()
    }
}

/// Steps 1–2: a fresh [`AppState`] with the GPUI sink installed, *then* `boot` on it — so
/// whatever `boot` starts (the Omarchy watcher, workers) already has somewhere to send. Returns
/// the state, the receiver [`wire`] routes, and what `boot` returned.
pub fn start_core<B>(boot: impl FnOnce(&AppState) -> B) -> (AppState, UnboundedReceiver<CoreEvent>, B) {
    let state = AppState::default();
    let (sink, events_rx) = events::channel();
    let installed = state.set_events(Arc::new(sink));
    debug_assert!(installed, "a fresh AppState has no sink yet");
    let booted = boot(&state);
    (state, events_rx, booted)
}

/// Why the app is quitting. Recorded by [`quit_app`] as the [`QuitRequested`] global.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuitReason {
    /// The `Quit` action (Ctrl+Q).
    Requested,
    /// The main window closed. With `QuitMode::Explicit` a pop-out loupe left open would
    /// otherwise keep the app alive.
    MainWindowClosed,
}

/// Set once a quit has been asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuitRequested(pub QuitReason);

impl Global for QuitRequested {}

/// Quit the app: record why, then ask the platform. The quit observers [`wire`] registered
/// (`clean_exit`) run as the event loop ends.
pub fn quit_app(reason: QuitReason, cx: &mut App) {
    eprintln!("quit: {reason:?}");
    cx.set_global(QuitRequested(reason));
    cx.quit();
}

/// How [`wire`] starts and ends. `run` passes [`WireOptions::production`]; tests replace
/// what would touch the user's data.
pub struct WireOptions {
    /// Runs once when the app quits: `crash_marker::clean_exit` in production.
    pub on_exit: Rc<dyn Fn()>,
    /// Open the default catalog under the XDG data dir (production), or leave the catalog
    /// to the caller (tests).
    pub open_default_catalog: bool,
    /// Draw every frame while the window is unfocused too (`inactive_frame_interval:
    /// None`). Only the frame bench (`examples/grid_bench.rs`) sets it: GPUI throttles an
    /// unfocused window to 30 Hz by default, which would alias its measurement.
    pub unthrottled: bool,
    /// The per-machine preferences: read from the app data dir (production), or memory only.
    pub machine_prefs: machine_prefs::MachinePrefs,
    /// Re-reads the system theme (Preferences → Appearance, Reload theme): the Omarchy state
    /// files in production, a fixed answer in tests.
    pub read_system_theme: theme::ThemeReader,
    /// The image layer's decode pool in place of the one `run` boots: tests hand in a pool
    /// they drive by hand (`image_tests::FakePool`), to force an answer order. `None` uses
    /// [`wire`]'s `pool` argument.
    pub image_pool: Option<Arc<dyn image_store::Submit>>,
}

impl WireOptions {
    pub fn production() -> Self {
        WireOptions {
            on_exit: Rc::new(chairphoto_core::crash_marker::clean_exit),
            open_default_catalog: true,
            unthrottled: false,
            machine_prefs: machine_prefs::MachinePrefs::load_default(),
            read_system_theme: Arc::new(chairphoto_core::appearance::read_current_theme),
            image_pool: None,
        }
    }

    /// Nothing that touches the user's data: no default catalog, preferences in memory, and
    /// "no Omarchy theme" from every re-read.
    pub fn headless(on_exit: Rc<dyn Fn()>) -> Self {
        WireOptions {
            on_exit,
            open_default_catalog: false,
            unthrottled: false,
            machine_prefs: machine_prefs::MachinePrefs::in_memory(),
            read_system_theme: Arc::new(SystemThemeResult::unavailable),
            image_pool: None,
        }
    }
}

/// What [`wire`] built.
pub struct Wired {
    pub model: Entity<AppModel>,
    /// The image layer's cache and request queue (#101), cleared on every catalog switch.
    pub images: Entity<ImageStore>,
    pub shell: Entity<shell::ShellState>,
    /// The first-party modules and what the enabled ones contribute (#122).
    pub modules: Entity<modules::ModuleRegistry>,
    /// Storage and import's jobs (#114).
    pub storage: Entity<storage::StorageState>,
    /// The tag tree, the tag clipboard and the tag write path (#107).
    pub tags: Entity<tags::TagsState>,
    /// Albums and smart albums' write path (#115).
    pub albums: Entity<albums::AlbumsState>,
    /// The export jobs (#115).
    pub exports: Entity<export::ExportState>,
    /// The main window, or why it could not open (the app has then been asked to quit).
    pub main_window: Result<AnyWindowHandle, String>,
    /// The main window's root view (the shell and the Library grid), when it opened.
    pub root: Option<Entity<view::RootView>>,
}

/// Steps 3–6, inside the GPUI application: fonts, components, theme, keymap, quit wiring,
/// the entities and the event router, the default catalog, the main window.
pub fn wire(
    cx: &mut App,
    state: AppState,
    events_rx: UnboundedReceiver<CoreEvent>,
    pool: Option<Arc<ImagePool<Loaded>>>,
    initial_theme: &SystemThemeResult,
    options: WireOptions,
) -> Wired {
    if let Err(e) = assets::load_fonts(cx) {
        eprintln!("fonts: {e}; falling back to the system UI font");
    }
    gpui_kit::init(cx);
    cx.set_global(options.machine_prefs);
    theme::init_appearance(initial_theme, options.read_system_theme, cx);
    cx.bind_keys(keymap::bindings());
    cx.on_action(|_: &keymap::Quit, cx| quit_app(QuitReason::Requested, cx));
    let on_exit = options.on_exit;
    cx.on_app_quit(move |_| {
        on_exit();
        async {}
    })
    .detach();

    shell::timing::ShellTimer::install(state.clone(), cx);
    let model = cx.new(|_| AppModel::new(state, pool.clone()));
    events::spawn_router(events_rx, model.clone(), cx).detach();
    let shell = cx.new(|cx| shell::ShellState::new(&model, cx));
    // Without a pool (tests), every image request fails at once instead of waiting forever.
    let submit: Arc<dyn image_store::Submit> = match (options.image_pool.clone(), &pool) {
        (Some(submit), _) => submit,
        (None, Some(pool)) => pool.clone(),
        (None, None) => Arc::new(NoPool),
    };
    let images = cx.new(|cx| ImageStore::new(submit, image_store::DEFAULT_BUDGET_BYTES, cx));
    let probe_state = model.read(cx).state().clone();
    images.update(cx, |store, _| {
        store.set_identity_probe(Arc::new(move || chairphoto_core::app::catalog_identity(&probe_state).ok()))
    });
    clear_images_on_catalog_switch(&model, &images, cx).detach();
    note_looks_when_rows_land(&shell, &images, cx).detach();
    storage::returned::watch(&images, model.read(cx).state().clone(), cx).detach();
    let modules = modules::ModuleRegistry::install(&model, &shell, &images, cx);
    let storage = cx.new(|cx| storage::StorageState::new(&model, &shell, cx));
    let tags = cx.new(|cx| tags::TagsState::new(&model, cx));
    {
        let shell = shell.clone();
        cx.subscribe(&tags, move |_, &tags::TagsWritten(from), cx| {
            shell.update(cx, |s, _| s.note_other_action(shell::mark_history::OtherAction::Tags, from))
        })
        .detach();
    }
    let albums = cx.new(|cx| albums::AlbumsState::new(&model, &shell, cx));
    let exports = cx.new(|cx| export::ExportState::new(&model, &shell, cx));
    loupe::window::install(&model, &shell, &images, &modules, cx);
    if options.open_default_catalog {
        model.update(cx, |m, cx| m.open_default_catalog(cx));
    }

    let mut window_options = main_window_options(cx);
    if options.unthrottled {
        window_options.inactive_frame_interval = None;
    }
    let opened = gpui_kit::open_window(window_options, cx, {
        let (model, shell, images, modules, storage, tags) =
            (model.clone(), shell.clone(), images.clone(), modules.clone(), storage.clone(), tags.clone());
        let collections = view::Collections { albums: albums.clone(), exports: exports.clone() };
        move |window, cx| {
            cx.new(|cx| view::RootView::new(model, shell, images, modules, storage, tags, collections, window, cx))
        }
    });
    let root = opened.as_ref().ok().map(|(_, root)| root.clone());
    let main_window = match opened {
        Ok((handle, _)) => {
            let main = handle.window_id();
            cx.on_window_closed(move |cx, closed| {
                if closed == main {
                    quit_app(QuitReason::MainWindowClosed, cx);
                }
            })
            .detach();
            Ok(handle)
        }
        Err(e) => {
            eprintln!("could not open the main window: {e}");
            cx.quit();
            Err(e.to_string())
        }
    };
    Wired { model, images, shell, modules, storage, tags, albums, exports, main_window, root }
}

/// Become this app data dir's primary instance, serving second launches into `tx`; or hand
/// `launch` to the instance that already is, and exit. `None`: single-instance could not be
/// set up (the reason is logged) and the app runs without it.
fn claim_single_instance(launch: &Request, tx: launch::RequestSender) -> Option<Primary> {
    let endpoint = chairphoto_core::app::app_data_dir()
        .map_err(std::io::Error::other)
        .and_then(|dir| {
            // The key hashes the canonical path, which needs the directory to exist.
            std::fs::create_dir_all(&dir)?;
            single_instance::Endpoint::for_app_data_dir(&dir)
        });
    let endpoint = match endpoint {
        Ok(endpoint) => endpoint,
        // Someone else's (or a writable) runtime dir: running without single-instance would
        // let every launch open the same catalog, so stop and say what to remove.
        Err(e) if single_instance::is_unsafe_dir(&e) => {
            eprintln!("ChairPhoto will not start: {e}");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("single instance: disabled: {e}");
            return None;
        }
    };
    match single_instance::claim(&endpoint, launch, single_instance::CONNECT_PATIENCE) {
        Ok(Claim::Primary(primary)) => {
            // Taken only if the queue has room and the router still listens: the second
            // launch hears `ok` only then.
            let served = primary.serve(move |request| tx.send(request));
            served.map_err(|e| eprintln!("single instance: disabled: {e}")).ok()
        }
        Ok(Claim::Forwarded) => {
            eprintln!(
                "ChairPhoto is already running; handed it {} link(s) and asked it to come forward.",
                launch.urls.len()
            );
            std::process::exit(0);
        }
        Err(e @ ClaimError::NoAnswer(_)) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
        Err(e @ ClaimError::Endpoint(_)) => {
            eprintln!("single instance: disabled: {e}");
            None
        }
    }
}

/// Start the app and run until it quits.
pub fn run() {
    let launch = Request::from_args(std::env::args().skip(1));
    let (instance_tx, instance_rx) = launch::request_queue();
    // Held for the process's lifetime: the lock, and the socket file it removes on the way out.
    let instance = claim_single_instance(&launch, instance_tx);
    let instance_closer = instance.as_ref().map(|primary| primary.closer());

    let (quit_tx, quit_rx) = unbounded::<i32>();
    if let Err(e) = signals::install(move |signal| {
        let _ = quit_tx.unbounded_send(signal);
    }) {
        eprintln!("signals: {e}; SIGTERM/SIGINT will not quit cleanly");
    }

    // A dev build is not installed, so nothing else registers the scheme for it.
    #[cfg(debug_assertions)]
    std::thread::spawn(|| {
        let (Some(home), Some(config), Ok(exe)) =
            (desktop::data_home(), desktop::config_home(), std::env::current_exe())
        else {
            return;
        };
        if let Err(e) =
            desktop::register_dev_handler(&home, &config, &exe, desktop::opted_in(), desktop::claim_default)
        {
            eprintln!("deep-link dev registration failed: {e}");
        }
    });

    // The pool's runner decodes straight to BGRA textures (`image_store::runner`), not JPEG.
    let (state, events_rx, boot) =
        start_core(|state| chairphoto_core::app::boot_with(state, image_store::runner(state.clone())));
    // Two small files under ~/.local/state/omarchy, read before the event loop starts so the
    // first frame is already in the right palette.
    let initial_theme = chairphoto_core::appearance::read_current_theme();
    // And the per-machine preferences (one small JSON file), for the same reason: the first
    // frame paints the appearance mode they hold.
    let options = WireOptions::production();

    gpui_kit::application()
        .with_assets(assets::Assets)
        // Quit only on request: Ctrl+Q, or the main window closing (`wire`). With the default,
        // a pop-out loupe left open would keep the app alive after the main window closed.
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            let wired =
                wire(cx, state, events_rx, Some(boot.pool.clone()), &initial_theme, options);
            launch::spawn_quit_on_signal(quit_rx, cx).detach();
            if let Some(closer) = instance_closer {
                launch::close_instance_on_quit(closer, cx);
            }
            launch::spawn_request_router(instance_rx, wired.model.clone(), wired.main_window.clone().ok(), cx)
                .detach();
            // This launch's own links (the React app got them from onOpenUrl's getCurrent()).
            launch::apply_request(launch, &wired.model, None, cx);
        });
    // Also on the way out of the event loop, for a platform that returns without running
    // the quit observers. Idempotent.
    chairphoto_core::crash_marker::clean_exit();
}

/// Photo ids mean other photos after a catalog switch, so the image cache is dropped whenever
/// [`AppModel::catalog_epoch`] moves.
pub fn clear_images_on_catalog_switch(
    model: &Entity<AppModel>,
    images: &Entity<ImageStore>,
    cx: &mut App,
) -> Subscription {
    let images = images.clone();
    let mut seen = model.read(cx).catalog_epoch;
    cx.observe(model, move |model, cx| {
        let epoch = model.read(cx).catalog_epoch;
        if epoch != seen {
            seen = epoch;
            images.update(cx, |store, cx| store.clear(cx));
        }
    })
}

/// A photo's cover can change while neither the grid nor the Darkroom strip is drawn (the
/// cover version's autosave, "Use as cover" with no strip, a cover version deleted from the
/// inspector), and other views ask for thumbnails without the token. So when the rows land,
/// their cover tokens are checked against the looks the thumbnails show (rv151 L5).
pub fn note_looks_when_rows_land(shell: &Entity<shell::ShellState>, images: &Entity<ImageStore>, cx: &mut App) -> Subscription {
    let images = images.clone();
    cx.subscribe(shell, move |shell, _: &shell::state::RowsLanded, cx| {
        let shell = shell.read(cx);
        let Some(from) = shell.rows_from() else { return };
        let looks: Vec<(i64, Option<CoverLook>)> =
            shell.library.photos().iter().map(|p| (p.id, cover_look(p.cover_token.as_deref()))).collect();
        images.update(cx, |store, cx| store.note_looks(from, looks, cx));
    })
}

/// [`wire`]'s image source when there is no decode pool (tests that pass `None`): every
/// request is answered at once with an error, so no cell waits forever.
pub(crate) struct NoPool;

impl image_store::Submit for NoPool {
    fn submit_batch(&self, batch: Vec<(chairphoto_core::image_pool::JobKey, chairphoto_core::image_pool::Respond<Loaded>)>) {
        for (_, respond) in batch {
            respond(Err("no image pool".into()));
        }
    }

    fn cancel(&self, _key: &chairphoto_core::image_pool::JobKey) -> bool {
        false
    }
}
