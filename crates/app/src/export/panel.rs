//! "Export N photo(s)" (`ExportPanel.tsx`): one-way export to a folder. Preset Hand-off (RAW
//! + XMP) or Show off (JPEG); a destination (default `~/Pictures/Export`); "Reach hashtags": a tag
//! group and an optional limit, a live preview, **Copy** to the OS clipboard, and
//! `hashtags.txt` written with the export. "Export as bundle…" when an import batch is the
//! scope. Export runs as an owned background job ([`ExportState::start_photos`]) whose result
//! this dialog shows when it ends; Cancel stops it before its next photo.
//!
//! **What goes out** in a JPEG is each photo as the Library shows it ([`Versions::Shown`]), with
//! the version active in the inspector for its own photo; the first line says how many of them
//! have edits, and the originals are the other choice. The size, the quality and whether the
//! location goes along are chosen here. The preset, the destination and those three are
//! remembered on this computer ([`MachinePrefs`]) when an export starts; the choice of originals
//! is not, so nobody sends unedited photos because of what they did last week.
//!
//! Bound to the catalog the photos were read from (the rows'): the tag groups, the preview and
//! the export run under that identity, and the dialog closes on a switch.

use super::state::{export_line, ExportEvent, ExportState};
use crate::albums::state::{bind_dialog, run_bound, AlbumsState};
use crate::machine_prefs::MachinePrefs;
use crate::shell::style::Colors;
use crate::storage::{ui, CloseDialog};
use chairphoto_core::app::exports::ExportRequest;
use chairphoto_core::app::{expand_home, CatalogIdentity, ExportKind};
use chairphoto_core::catalog::{ImportBatch, TagGroup};
use chairphoto_core::export::{ExportPreset, ExportResult, JpegOptions, Versions, JPEG_QUALITY};
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::Sizable as _;
use gpui_kit::prelude::*;
use gpui_kit::{div, px, ClipboardItem, Context, Entity, EventEmitter, Subscription, Window};

/// React's default destination.
pub const DEFAULT_DEST: &str = "~/Pictures/Export";

/// The long edge offered before anybody chose one, pixels.
const DEFAULT_LONG_EDGE: u32 = 2048;

// The choices remembered on this computer.
const PRESET: &str = "export.preset";
const DEST: &str = "export.destination";
const FULL_SIZE: &str = "export.fullSize";
const LONG_EDGE: &str = "export.longEdge";
const QUALITY: &str = "export.quality";
const LOCATION: &str = "export.location";

/// The dialog asks its opener to open the bundle export for this batch.
#[derive(Debug, Clone)]
pub struct ExportBatch(pub ImportBatch);

/// The version active in the inspector: what Show off renders of its photo.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveVersion {
    pub id: i64,
    pub photo_id: i64,
    pub name: String,
}

pub struct ExportPanel {
    albums: Entity<AlbumsState>,
    exports: Entity<ExportState>,
    from: CatalogIdentity,
    pub photo_ids: Vec<i64>,
    pub version: Option<ActiveVersion>,
    pub batch: Option<ImportBatch>,
    pub preset: ExportPreset,
    /// How many of the photos the Library shows with an edit, once read.
    pub edited: Option<usize>,
    /// Send the originals instead.
    pub originals: bool,
    pub full_size: bool,
    pub long_edge: Entity<InputState>,
    pub quality: Entity<InputState>,
    pub location: bool,
    pub dest: Entity<InputState>,
    pub groups: Vec<TagGroup>,
    pub group: Option<i64>,
    pub limit: Entity<InputState>,
    /// The hashtag preview for the chosen group and limit.
    pub hashtags: Vec<String>,
    preview_seq: u64,
    pub copied: bool,
    pub busy: bool,
    pub result: Option<ExportResult>,
    pub error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<CloseDialog> for ExportPanel {}
impl EventEmitter<ExportBatch> for ExportPanel {}

impl ExportPanel {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        albums: Entity<AlbumsState>,
        exports: Entity<ExportState>,
        from: CatalogIdentity,
        photo_ids: Vec<i64>,
        version: Option<ActiveVersion>,
        batch: Option<ImportBatch>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let last = |key: &str| MachinePrefs::read(cx, key).filter(|v| !v.trim().is_empty());
        let preset = if last(PRESET).as_deref() == Some("jpeg") { ExportPreset::ShowOff } else { ExportPreset::HandOff };
        let last_dest = last(DEST).unwrap_or_else(|| DEFAULT_DEST.into());
        let last_edge = last(LONG_EDGE).unwrap_or_else(|| DEFAULT_LONG_EDGE.to_string());
        let last_quality = last(QUALITY).unwrap_or_else(|| JPEG_QUALITY.to_string());
        let (full_size, location) = (last(FULL_SIZE).as_deref() != Some("0"), last(LOCATION).as_deref() == Some("1"));
        let dest = cx.new(|cx| InputState::new(window, cx).placeholder(DEFAULT_DEST).default_value(last_dest));
        let long_edge = cx.new(|cx| InputState::new(window, cx).default_value(last_edge));
        let quality = cx.new(|cx| InputState::new(window, cx).default_value(last_quality));
        let limit = cx.new(|cx| InputState::new(window, cx).placeholder("limit"));
        let mut subs = bind_dialog(&albums, Some(from), |s| s.rows_from(), cx);
        subs.push(cx.subscribe(&limit, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.preview(cx);
            }
        }));
        subs.push(cx.subscribe(&exports, |this: &mut Self, _, event: &ExportEvent, cx| match event {
            ExportEvent::PhotosEnded(result) if this.busy => {
                this.busy = false;
                match result {
                    Ok(r) => this.result = Some(r.clone()),
                    Err(e) => this.error = Some(e.clone()),
                }
                cx.notify();
            }
            // A switch closes the dialog through `bind_dialog`.
            _ => {}
        }));
        run_bound(&albums, from, cx, false, |c| c.list_tag_groups(), |s: &mut Self, r, cx| {
            if let Ok(groups) = r {
                s.groups = groups;
                cx.notify();
            }
        });
        let (ids, shown) = (photo_ids.clone(), Self::shown(version.as_ref()));
        run_bound(&albums, from, cx, false, move |c| Ok(shown.count_edited(c, &ids)), |s: &mut Self, r, cx| {
            s.edited = r.ok();
            cx.notify();
        });
        ExportPanel {
            albums,
            exports,
            from,
            photo_ids,
            version,
            batch,
            preset,
            edited: None,
            originals: false,
            full_size,
            long_edge,
            quality,
            location,
            dest,
            groups: Vec::new(),
            group: None,
            limit,
            hashtags: Vec::new(),
            preview_seq: 0,
            copied: false,
            busy: false,
            result: None,
            error: None,
            _subscriptions: subs,
        }
    }

    /// The limit field as a number; empty or unparsable is no limit (React's `limitNum`).
    pub fn limit_value(&self, cx: &gpui_kit::App) -> Option<usize> {
        self.limit.read(cx).value().trim().parse::<usize>().ok()
    }

    /// The version of each photo that goes out.
    pub fn versions(&self) -> Versions {
        if self.originals {
            Versions::Originals
        } else {
            Self::shown(self.version.as_ref())
        }
    }

    /// Every photo as the Library shows it, the open one in its active version.
    fn shown(version: Option<&ActiveVersion>) -> Versions {
        version.map_or(Versions::Shown, |v| Versions::ShownBut(v.photo_id, Some(v.id)))
    }

    /// The size, the quality and the location as chosen, or what is wrong with them.
    pub fn jpeg(&self, cx: &gpui_kit::App) -> Result<JpegOptions, &'static str> {
        let number = |input: &Entity<InputState>| input.read(cx).value().trim().parse::<u32>().ok();
        let long_edge = match self.full_size {
            true => None,
            false => Some(number(&self.long_edge).filter(|&n| n > 0).ok_or("Type the long edge in pixels, for example 2048.")?),
        };
        let quality = number(&self.quality).filter(|q| (1..=100).contains(q)).ok_or("Type a quality from 1 to 100.")?;
        Ok(JpegOptions { long_edge, quality: quality as u8, location: self.location })
    }

    /// What goes out, in one line: "12 photos, 5 with your edits".
    pub fn what(&self) -> String {
        let photos = ui::plural(self.photo_ids.len(), "photo", "photos");
        match (self.preset, self.edited) {
            (ExportPreset::HandOff, _) | (_, None) => photos,
            (_, Some(0)) => format!("{photos}, without edits"),
            (_, Some(_)) if self.originals => format!("{photos}, without your edits"),
            (_, Some(n)) if n == self.photo_ids.len() => format!("{photos}, with your edits"),
            (_, Some(n)) => format!("{photos}, {n} with your edits"),
        }
    }

    pub fn set_preset(&mut self, preset: ExportPreset, cx: &mut Context<Self>) {
        self.preset = preset;
        cx.notify();
    }

    pub fn set_group(&mut self, group: Option<i64>, cx: &mut Context<Self>) {
        self.group = group;
        self.preview(cx);
    }

    /// Re-read the hashtag preview for the group and limit; an older read is dropped.
    fn preview(&mut self, cx: &mut Context<Self>) {
        self.copied = false;
        self.preview_seq += 1;
        let seq = self.preview_seq;
        let Some(group) = self.group else {
            self.hashtags.clear();
            cx.notify();
            return;
        };
        let limit = self.limit_value(cx);
        let albums = self.albums.clone();
        run_bound(&albums, self.from, cx, false, move |c| c.assemble_hashtag_bundle(group, limit), move |s: &mut Self, r, cx| {
            if s.preview_seq == seq {
                s.hashtags = r.unwrap_or_default();
                cx.notify();
            }
        });
        cx.notify();
    }

    /// Copy: the preview, space-separated, onto the OS clipboard.
    pub fn copy(&mut self, cx: &mut Context<Self>) {
        if self.hashtags.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(self.hashtags.join(" ")));
        self.copied = true;
        cx.notify();
    }

    /// Export: hand the request to the background job.
    pub fn run(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.result = None;
        let dest = self.dest.read(cx).value().trim().to_string();
        if dest.is_empty() {
            self.error = Some("Choose a destination folder.".into());
            cx.notify();
            return;
        }
        if self.busy || self.photo_ids.is_empty() {
            return;
        }
        let show_off = self.preset == ExportPreset::ShowOff;
        let jpeg = match self.jpeg(cx) {
            Ok(jpeg) => jpeg,
            Err(wrong) if show_off => {
                self.error = Some(wrong.into());
                cx.notify();
                return;
            }
            Err(_) => JpegOptions::default(), // not used, and not shown to be put right
        };
        let flag = |on: bool| if on { "1" } else { "0" };
        MachinePrefs::set(cx, PRESET, if show_off { "jpeg" } else { "originals" });
        MachinePrefs::set(cx, DEST, &dest);
        if show_off {
            MachinePrefs::set(cx, FULL_SIZE, flag(self.full_size));
            if let Some(edge) = jpeg.long_edge {
                MachinePrefs::set(cx, LONG_EDGE, &edge.to_string());
            }
            MachinePrefs::set(cx, QUALITY, &jpeg.quality.to_string());
            MachinePrefs::set(cx, LOCATION, flag(jpeg.location));
        }
        self.busy = true;
        let request = ExportRequest {
            photo_ids: self.photo_ids.clone(),
            preset: self.preset,
            dest_dir: expand_home(&dest),
            hashtag_group_id: self.group,
            hashtag_limit: self.limit_value(cx),
            versions: self.versions(),
            jpeg,
        };
        let from = self.from;
        self.exports.update(cx, |e, cx| e.start_photos(request, from, cx));
        cx.notify();
    }

    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        self.exports.update(cx, |e, cx| e.cancel_kind(ExportKind::Photos, cx));
    }
}

impl ExportPanel {
    /// The choices of a JPEG: which pictures, how big, how good, and the location.
    fn render_jpeg(&self, colors: Colors, cx: &mut Context<Self>) -> Vec<gpui_kit::AnyElement> {
        let choice = |id, label, on: bool, set: fn(&mut Self), cx: &mut Context<Self>| {
            ui::clickable(
                radio(id, label, on, colors),
                true,
                cx.listener(move |s, _, _, cx| {
                    set(s);
                    cx.notify();
                }),
            )
        };
        let mut rows = Vec::new();
        if self.edited.is_some_and(|n| n > 0) {
            let shown = choice("export-shown", "With your edits", !self.originals, |s| s.originals = false, cx);
            let originals = choice("export-originals", "Originals", self.originals, |s| s.originals = true, cx);
            rows.push(ui::label("Pictures", colors).into_any_element());
            rows.push(ui::row().child(shown).child(originals).into_any_element());
            if let Some(v) = self.version.as_ref().filter(|_| !self.originals) {
                let hint = format!("The open photo goes out as “{}”.", v.name);
                rows.push(div().id("export-hint").child(ui::sub(hint, colors)).into_any_element());
            }
        }
        let full = choice("export-full", "Full size", self.full_size, |s| s.full_size = true, cx);
        let edge = choice("export-edge", "Long edge", !self.full_size, |s| s.full_size = false, cx);
        let small = |input: &Entity<InputState>| div().w(px(80.)).child(Input::new(input).small());
        rows.push(ui::label("Size and quality", colors).into_any_element());
        rows.push(
            ui::row()
                .child(full)
                .child(edge)
                .when(!self.full_size, |r| r.child(small(&self.long_edge)).child(ui::sub("pixels", colors)))
                .child(div().flex_1())
                .child(ui::sub("JPEG quality", colors))
                .child(small(&self.quality))
                .into_any_element(),
        );
        let this = cx.entity().downgrade();
        rows.push(
            ui::checkbox("export-location", "Include where the photo was taken (GPS and place names)")
                .checked(self.location)
                .on_click(move |on, _, cx| {
                    let on = *on;
                    this.update(cx, |s, cx| {
                        s.location = on;
                        cx.notify();
                    })
                    .ok();
                })
                .into_any_element(),
        );
        rows
    }
}

fn radio(id: &'static str, label: &'static str, on: bool, colors: Colors) -> gpui_kit::Stateful<gpui_kit::Div> {
    ui::chip(id, if on { format!("● {label}") } else { format!("○ {label}") }, true, colors)
        .when(on, |c| c.text_color(colors.txt).border_color(colors.accent))
}

impl Render for ExportPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = Colors::get(cx);
        let n = self.photo_ids.len();
        let mut body = ui::body()
            .id("export-panel")
            .child(div().id("export-title").child(ui::sub(self.what(), colors)))
            .child(ui::label("Preset", colors))
            .child(
                ui::row()
                    .child(ui::clickable(
                        radio("export-handoff", "Hand-off (RAW + XMP)", self.preset == ExportPreset::HandOff, colors),
                        true,
                        cx.listener(|s, _, _, cx| s.set_preset(ExportPreset::HandOff, cx)),
                    ))
                    .child(ui::clickable(
                        radio("export-showoff", "Show off (JPEG)", self.preset == ExportPreset::ShowOff, colors),
                        true,
                        cx.listener(|s, _, _, cx| s.set_preset(ExportPreset::ShowOff, cx)),
                    )),
            );
        body = match self.preset {
            ExportPreset::ShowOff => body.children(self.render_jpeg(colors, cx)),
            _ => body.child(div().id("export-hint").child(ui::sub(
                "Copies the original files as they are: without your edits, and with their location if they have one.",
                colors,
            ))),
        };
        let this = cx.entity().downgrade();
        let groups = self.groups.clone();
        let group_label = self
            .group
            .and_then(|g| self.groups.iter().find(|x| x.id == g))
            .map_or("None".to_string(), |g| g.name.clone());
        let group_menu = Button::new("export-group").outline().small().label(group_label).dropdown_menu(move |menu: PopupMenu, _, _| {
            let pick = |id: Option<i64>| {
                let this = this.clone();
                move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut gpui_kit::App| {
                    this.update(cx, |p, cx| p.set_group(id, cx)).ok();
                }
            };
            let menu = menu.item(PopupMenuItem::new("None").on_click(pick(None)));
            groups.iter().fold(menu, |menu, g| menu.item(PopupMenuItem::new(g.name.clone()).on_click(pick(Some(g.id)))))
        });
        body = body
            .child(ui::label("Destination", colors))
            .child(Input::new(&self.dest).id("export-dest"))
            .child(ui::label("Reach hashtags (optional)", colors))
            .child(
                ui::row()
                    .child(group_menu)
                    .when(self.group.is_some(), |r| r.child(div().w(px(90.)).child(Input::new(&self.limit).small()))),
            );
        if !self.hashtags.is_empty() {
            body = body.child(
                ui::row()
                    .child(div().id("export-hashtags").flex_1().child(ui::sub(self.hashtags.join(" "), colors)))
                    .child(ui::clickable(
                        ui::chip("export-copy", if self.copied { "Copied" } else { "Copy" }, true, colors),
                        true,
                        cx.listener(|s, _, _, cx| s.copy(cx)),
                    )),
            );
        }
        let can_run = !self.busy && n > 0;
        body = body.child(ui::sub("Written as hashtags.txt alongside the export.", colors)).child(
            ui::row()
                .child(ui::clickable(
                    ui::primary("export-run", if self.busy { "Exporting…" } else { "Export" }, can_run, colors),
                    can_run,
                    cx.listener(|s, _, _, cx| s.run(cx)),
                ))
                .when(self.busy, |r| {
                    r.child(ui::clickable(ui::chip("export-cancel", "Cancel", true, colors), true, cx.listener(|s, _, _, cx| s.cancel(cx))))
                }),
        );
        if let Some(batch) = self.batch.clone() {
            let label = crate::shell::title_bar::batch_label(&batch);
            body = body
                .child(ui::label("Bundle export", colors))
                .child(ui::row().child(ui::clickable(
                    ui::chip("export-as-bundle", "Export as bundle…", true, colors),
                    true,
                    // The opener closes this dialog and opens the bundle export.
                    cx.listener(move |_, _, _, cx| cx.emit(ExportBatch(batch.clone()))),
                )))
                .child(ui::sub(
                    format!(
                        "Packages the \"{label}\" batch's originals, XMP sidecars, and metadata into a single .chairphoto \
                         file that can be imported on another machine."
                    ),
                    colors,
                ));
        }
        if let Some(r) = &self.result {
            body = body.child(div().id("export-result").child(ui::sub(export_line(r), colors)));
        }
        if let Some(e) = &self.error {
            body = body.child(ui::error("export-error", e.clone(), colors));
        }
        body
    }
}
