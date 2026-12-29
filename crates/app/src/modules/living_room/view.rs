//! The console of the living-room review (docs/living-room-review.md): one dialog with
//! three faces.
//!
//! - **The start form**, over the selection it was opened on: what guests may do, how long
//!   the review stays open, which home network, and, before Start, what is open to whom.
//!   Below it the catalog's past reviews, each with what it still offers.
//! - **The room**, while a review is open: the QR code and the two addresses, who joined
//!   (each with Remove), the TV's remote, how the picks stand, and End.
//! - **The suggestions** of a review that has ended: every tag, name and rating guests
//!   gave, with who gave it, to accept or drop; the picks as an album. Apply carries the
//!   decisions out in core (`review::settle`), which writes each through the catalog's own
//!   path and refuses what the record does not hold.
//!
//! **Catalog identity.** The selection's ids are bound to the catalog its rows were read
//! from; the past reviews, an offer and its decisions to the catalog open when the dialog
//! opened. Core fails closed once another catalog is open, and the dialog closes on
//! `catalog:switched`. Every row's action captures that row when it is drawn.
//!
//! Everything a guest typed is drawn as text.

use super::{Backend, ReviewHost};
use crate::image_store::ImageState;
use crate::loupe::zoom::fitted;
use crate::modules::dialog::{self, DialogHost, SelectionSnapshot, NO_ROWS};
use crate::shell::style::{Colors, RADIUS_CONTROL, RADIUS_PANEL, TEXT_BODY, TEXT_META};
use crate::storage::{ui, Runner};
use crate::tags::toggle;
use chairphoto_core::app::review::{self, Offer, Past, Settled, Start};
use chairphoto_core::app::CatalogIdentity;
use chairphoto_core::image_pool::ImageKind;
use chairphoto_core::review::net::{Lan, Network};
use chairphoto_core::review::qr::Qr;
use chairphoto_core::review::state::{Remote, TvMode};
use chairphoto_model::review::{
    by_names, duration_words, rating_line, room, stars_text, start_notice, Choices, StartForm, Verdict,
};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{canvas, div, fill, point, px, size, AnyElement, Bounds, Context, Entity, FontWeight, ObjectFit, SharedString, Subscription, TestSupportExt as _, Window};
use std::time::Duration;

/// What a worker step that died (a panic) is reported as.
const STOPPED: &str = "That stopped unexpectedly";

/// A past review's suggestions, with the owner's verdicts so far.
pub struct Sheet {
    pub offer: Offer,
    pub choices: Choices,
}

pub struct Console {
    host: DialogHost,
    backend: Backend,
    pub review: Entity<ReviewHost>,
    /// The selection when the dialog opened, with the catalog its ids were read from.
    snapshot: SelectionSnapshot,
    /// The catalog open when the dialog opened: the past reviews' and their offers'.
    catalog: Option<CatalogIdentity>,
    pub form: StartForm,
    pub title: Entity<InputState>,
    /// The home networks; `None` until they are read.
    pub networks: Option<Vec<Network>>,
    /// The network chosen, of `networks`.
    pub network: usize,
    pub past: Vec<Past>,
    /// The suggestions shown, in place of the form.
    pub sheet: Option<Sheet>,
    /// What the last Apply did.
    pub settled: Option<Settled>,
    pub busy: bool,
    /// The form shows the earlier reviews in place of its settings.
    pub earlier: bool,
    pub error: Option<String>,
    /// The review whose end this console has already answered by showing its suggestions.
    answered: Option<i64>,
    _subscriptions: Vec<Subscription>,
}

impl Console {
    pub fn new(host: DialogHost, backend: Backend, review: Entity<ReviewHost>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let snapshot = SelectionSnapshot::take(&host.shell, cx);
        let catalog = host.model.read(cx).catalog_identity();
        let title = cx.new(|cx| InputState::new(window, cx).placeholder("What the TV calls it, e.g. Christmas"));
        let subscriptions = vec![
            dialog::close_on_switch(&host.model, window, cx),
            cx.observe(&review, |this: &mut Self, _, cx| this.on_review(cx)),
        ];
        let mut console = Console {
            host,
            backend,
            review,
            snapshot,
            catalog,
            form: StartForm::default(),
            title,
            networks: None,
            network: 0,
            past: Vec::new(),
            sheet: None,
            settled: None,
            busy: false,
            earlier: false,
            error: None,
            answered: None,
            _subscriptions: subscriptions,
        };
        // A review that ended while no console was open: its suggestions are not sprung on
        // the owner; it is in the list of past reviews.
        console.answered = console.review.read(cx).finished.as_ref().map(|f| f.session);
        console.read(cx);
        console
    }

    /// Read the networks and the past reviews, on a worker.
    pub fn read(&mut self, cx: &mut Context<Self>) {
        let (app, catalog, networks) = (self.host.app.clone(), self.catalog, self.backend.networks.clone());
        let read = Runner::get(cx).run(move || {
            let past = match catalog {
                Some(catalog) => review::past(&app, catalog),
                None => Ok(Vec::new()),
            };
            (networks(), past)
        });
        cx.spawn(async move |this, cx| {
            let Ok((networks, past)) = read.await else { return };
            this.update(cx, |c, cx| {
                c.network = c.network.min(networks.len().saturating_sub(1));
                c.networks = Some(networks);
                match past {
                    Ok(past) => c.past = past,
                    Err(why) => c.error = Some(why),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The review changed: redraw, and when it has just ended, show what it offers.
    fn on_review(&mut self, cx: &mut Context<Self>) {
        let finished = self.review.read(cx).finished.clone();
        if let Some(finished) = finished.filter(|f| self.answered != Some(f.session)) {
            self.answered = Some(finished.session);
            if self.catalog == Some(finished.catalog) {
                self.read(cx);
                self.show(finished.session, cx);
            }
        }
        cx.notify();
    }

    fn lan(&self) -> Option<Lan> {
        self.networks.as_ref()?.get(self.network).map(|n| n.lan)
    }

    /// Why Start is off, if it is.
    pub fn blocked(&self) -> Option<String> {
        if self.snapshot.catalog.is_none() && !self.snapshot.photos.is_empty() {
            return Some(NO_ROWS.into());
        }
        self.form.blocked(self.snapshot.photos.len(), self.networks.as_ref().map_or(1, Vec::len))
    }

    /// Start the review of the selection the dialog opened on.
    pub fn start(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        if let Some(why) = self.blocked() {
            self.error = Some(why);
            cx.notify();
            return;
        }
        let (Some(from), Some(lan)) = (self.snapshot.catalog, self.lan()) else { return };
        self.form.title = self.title.read(cx).value().to_string();
        let start = Start {
            photo_ids: self.snapshot.ids(),
            title: self.form.title_or("Photos"),
            allowed: self.form.allowed,
            tv_mode: self.form.tv_mode,
            open_for: Duration::from_secs(u64::from(self.form.minutes) * 60),
            file_names: self.form.file_names,
            lan,
        };
        self.review.update(cx, |r, cx| r.start(from, start, cx));
        cx.notify();
    }

    /// Show what past review `session` offers.
    pub fn show(&mut self, session: i64, cx: &mut Context<Self>) {
        let Some(catalog) = self.catalog else { return };
        self.error = None;
        self.settled = None;
        let app = self.host.app.clone();
        let read = Runner::get(cx).run(move || review::offer(&app, catalog, session));
        cx.spawn(async move |this, cx| {
            let offered = read.await.unwrap_or_else(|_| Err(STOPPED.into()));
            this.update(cx, |c, cx| {
                match offered {
                    Ok(offer) => {
                        let choices = Choices::new(offer.proposals.clone(), &offer.title);
                        c.sheet = Some(Sheet { offer, choices });
                    }
                    Err(why) => c.error = Some(why),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Carry out the verdicts given so far; the rest stay offered.
    pub fn apply(&mut self, cx: &mut Context<Self>) {
        let (Some(sheet), Some(catalog)) = (self.sheet.as_ref(), self.catalog) else { return };
        if self.busy {
            return;
        }
        let (session, decisions) = (sheet.offer.session, sheet.choices.decisions());
        if decisions.is_empty() {
            return;
        }
        self.busy = true;
        self.error = None;
        let app = self.host.app.clone();
        let done = Runner::get(cx).run(move || {
            let settled = review::settle(&app, catalog, session, &decisions)?;
            Ok::<_, String>((settled, review::offer(&app, catalog, session)?))
        });
        cx.spawn(async move |this, cx| {
            let done = done.await.unwrap_or_else(|_| Err(STOPPED.into()));
            this.update(cx, |c, cx| {
                c.busy = false;
                match done {
                    Ok((settled, offer)) => {
                        c.host.status(settled_line(&settled), cx);
                        if settled.accepted > 0 {
                            c.host.shell.update(cx, |s, _| s.note_other_action(crate::shell::mark_history::OtherAction::Guests, catalog));
                        }
                        // Tags, ratings and albums changed: the Library reads them again.
                        c.host.model.update(cx, |m, cx| m.refresh(cx));
                        let choices = Choices::new(offer.proposals.clone(), &offer.title);
                        c.sheet = Some(Sheet { offer, choices });
                        c.settled = Some(settled);
                        c.read(cx);
                    }
                    Err(why) => c.error = Some(why),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Delete a past review's record. What was accepted from it stays.
    pub fn discard(&mut self, session: i64, cx: &mut Context<Self>) {
        let Some(catalog) = self.catalog else { return };
        let app = self.host.app.clone();
        let done = Runner::get(cx).run(move || review::discard(&app, catalog, session));
        cx.spawn(async move |this, cx| {
            let done = done.await.unwrap_or_else(|_| Err(STOPPED.into()));
            this.update(cx, |c, cx| {
                match done {
                    Ok(()) => {
                        if c.sheet.as_ref().is_some_and(|s| s.offer.session == session) {
                            c.sheet = None;
                        }
                        c.read(cx);
                    }
                    Err(why) => c.error = Some(why),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Back from the suggestions to the form.
    pub fn back(&mut self, cx: &mut Context<Self>) {
        self.sheet = None;
        self.settled = None;
        cx.notify();
    }

    /// Change the verdicts of the sheet shown.
    pub fn decide(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Choices)) {
        if let Some(sheet) = self.sheet.as_mut() {
            change(&mut sheet.choices);
            cx.notify();
        }
    }

    // ── Drawing ───────────────────────────────────────────────────────────────

    fn chip(&self, id: impl Into<SharedString>, label: impl Into<SharedString>, on: bool, colors: Colors, cx: &mut Context<Self>, f: impl Fn(&mut Self, &mut Context<Self>) + 'static) -> AnyElement {
        let chip = ui::chip(id, label, true, colors);
        let chip = if on { chip.border_color(colors.accent).text_color(colors.txt) } else { chip };
        ui::clickable(chip, true, cx.listener(move |c, _, _, cx| {
            f(c, cx);
            cx.notify();
        }))
    }

    fn form_face(&mut self, colors: Colors, cx: &mut Context<Self>) -> Face {
        let mut foot: Vec<AnyElement> = Vec::new();
        let chosen = self.snapshot.photos.len();
        if self.earlier && !self.past.is_empty() {
            let (body, back) = (self.earlier_reviews(colors, cx), self.chip("living-room-earlier", "Back to the new review", false, colors, cx, |c, _| c.earlier = false));
            return Face { body, foot: vec![ui::row().child(back).into_any_element()] };
        }
        let mut out: Vec<AnyElement> = vec![
            div().id("living-room-photos").child(ui::sub(self.form.photos_line(chosen), colors)).test_support().into_any_element(),
            ui::label("Title", colors).into_any_element(),
            div().w(px(380.)).child(Input::new(&self.title)).into_any_element(),
            ui::label("Guests may", colors).into_any_element(),
        ];
        let allowed = self.form.allowed;
        out.push(toggle("living-room-allow-favourite", allowed.favourite, "Pick favourites", colors, cx.listener(|c, _, _, cx| {
            c.form.allowed.favourite = !c.form.allowed.favourite;
            cx.notify();
        })));
        out.push(toggle("living-room-allow-stars", allowed.stars, "Give stars (1 to 5)", colors, cx.listener(|c, _, _, cx| {
            c.form.allowed.stars = !c.form.allowed.stars;
            cx.notify();
        })));
        out.push(toggle("living-room-allow-tags", allowed.tags, "Suggest tags (they see the tags on these photos, not your other tags)", colors, cx.listener(|c, _, _, cx| {
            c.form.allowed.tags = !c.form.allowed.tags;
            cx.notify();
        })));
        out.push(toggle("living-room-allow-people", allowed.people, "Say who is in a photo (needs the Faces module; they see the faces and their names)", colors, cx.listener(|c, _, _, cx| {
            c.form.allowed.people = !c.form.allowed.people;
            cx.notify();
        })));
        out.push(toggle("living-room-file-names", self.form.file_names, "Show each photo's file name (never its folder)", colors, cx.listener(|c, _, _, cx| {
            c.form.file_names = !c.form.file_names;
            cx.notify();
        })));
        let follow = self.form.tv_mode == TvMode::Follow;
        out.push(
            ui::row()
                .child(ui::label("The TV shows", colors))
                .child(self.chip("living-room-tv-owner", "The photo you choose", !follow, colors, cx, |c, _| c.form.tv_mode = TvMode::Owner))
                .child(self.chip("living-room-tv-follow", "The photo most guests look at", follow, colors, cx, |c, _| c.form.tv_mode = TvMode::Follow))
                .child(ui::label("It closes by itself after", colors))
                .child(self.chip("living-room-minutes", self.form.minutes_label(), false, colors, cx, |c, _| c.form.next_minutes()))
                .into_any_element(),
        );
        match self.networks.clone() {
            None => out.push(ui::sub("Looking for your home network\u{2026}", colors).into_any_element()),
            Some(networks) => {
                // Always named, also when there is one: "a private address" is true of a
                // café's Wi-Fi and of a bridge for containers too, and only the owner knows
                // which network is home. The one the computer is on comes first.
                if !networks.is_empty() {
                    let mut row = ui::row().child(ui::label("Network", colors));
                    for (i, network) in networks.iter().enumerate() {
                        row = row.child(self.chip(format!("living-room-network-{i}"), network.label(), i == self.network, colors, cx, move |c, _| c.network = i));
                    }
                    out.push(row.into_any_element());
                }
                if let Some(network) = networks.get(self.network) {
                    // What is not protected, said before Start and not after.
                    let mut notice = div().id("living-room-notice").flex().flex_col().gap(px(4.)).p(px(10.)).rounded(RADIUS_PANEL).bg(colors.well);
                    for line in start_notice(&format!("{} ({})", network.lan.label(), network.interface)) {
                        notice = notice.child(ui::sub(line, colors));
                    }
                    out.push(notice.test_support().into_any_element());
                }
            }
        }
        let starting = self.review.read(cx).starting;
        let blocked = self.blocked();
        let ready = blocked.is_none() && !starting && self.networks.is_some();
        let mut actions = ui::row().child(ui::clickable(ui::primary("living-room-start", if starting { "Starting\u{2026}" } else { "Start review" }, ready, colors), ready, cx.listener(|c, _, _, cx| c.start(cx))));
        if !self.past.is_empty() {
            // Their own face, one click away: under the form they were out of sight, below
            // what must be read before Start.
            let undecided: usize = self.past.iter().map(|p| p.undecided).sum();
            let label = match undecided {
                0 => format!("Earlier reviews ({})", self.past.len()),
                n => format!("Earlier reviews ({}) \u{b7} {} to decide", self.past.len(), ui::plural(n, "suggestion", "suggestions")),
            };
            actions = actions.child(self.chip("living-room-earlier", label, false, colors, cx, |c, _| c.earlier = true));
        }
        foot.push(actions.into_any_element());
        if let Some(why) = blocked.filter(|_| self.networks.is_some()) {
            foot.push(div().id("living-room-blocked").child(ui::sub(why, colors)).test_support().into_any_element());
        }
        if let Some(why) = self.review.read(cx).error.clone() {
            foot.push(ui::error("living-room-start-error", why, colors));
        }
        Face { body: out, foot }
    }

    /// The catalog's earlier reviews: what each still offers, and deleting its record.
    fn earlier_reviews(&mut self, colors: Colors, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out: Vec<AnyElement> = vec![ui::label("Earlier reviews", colors).into_any_element()];
        {
            for past in self.past.clone() {
                let session = past.id;
                let mut words = vec![ui::plural(past.guests, "guest", "guests"), ui::plural(past.photos, "photo", "photos")];
                words.push(match (past.ended_at.is_some(), past.undecided) {
                    (false, _) => "open".into(),
                    (true, 0) => "nothing left to decide".into(),
                    (true, n) => format!("{} to decide", ui::plural(n, "suggestion", "suggestions")),
                });
                let title = if past.title.is_empty() { "Photos".to_string() } else { past.title.clone() };
                out.push(
                    ui::row()
                        .id(("living-room-past", session as usize))
                        .child(div().text_size(TEXT_BODY).text_color(colors.txt).child(title))
                        .child(ui::sub(words.join(" \u{00B7} "), colors))
                        .child(ui::clickable(ui::chip(format!("living-room-past-open-{session}"), "Suggestions", past.ended_at.is_some(), colors), past.ended_at.is_some(), cx.listener(move |c, _, _, cx| c.show(session, cx))))
                        .child(ui::clickable(ui::danger_chip(format!("living-room-past-delete-{session}"), "Delete record", past.ended_at.is_some(), colors), past.ended_at.is_some(), cx.listener(move |c, _, _, cx| c.discard(session, cx))))
                        .test_support()
                        .into_any_element(),
                );
            }
        }
        out
    }

    fn room_face(&mut self, colors: Colors, cx: &mut Context<Self>) -> Face {
        let review = self.review.read(cx);
        let Some(open) = review.open.as_ref() else { return Face::default() };
        let told = room(&open.seen);
        let (guest_address, tv_address, qr, ending) = (open.guest_address.clone(), open.tv_address.clone(), open.qr.clone(), open.ending);
        let screens = open.screens.clone();
        let left = open.running.room.seconds_left();
        let sent = open.running.room.sent_bytes();
        let network = open.running.room.lan().label();
        let people_off = !open.running.people && self.form.allowed.people;
        let _ = review;

        let mut side = div().flex().flex_col().gap(px(6.)).flex_1().min_w_0();
        side = side
            .child(div().id("living-room-headline").text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).text_color(colors.txt).child(told.headline.clone()).test_support())
            .child(ui::label("Phones: scan the code, or open", colors))
            .child(div().id("living-room-guest-address").text_size(TEXT_META).text_color(colors.dim).child(guest_address).test_support())
            .child(ui::label("The TV (its browser, or a laptop on HDMI): open", colors))
            .child(
                ui::row()
                    .child(div().id("living-room-tv-address").text_size(TEXT_BODY).text_color(colors.txt).child(tv_address.clone()).test_support())
                    .child(ui::clickable(ui::chip("living-room-open-tv", "Open it on this computer", true, colors), true, move |_, _, cx| cx.open_url(&tv_address))),
            )
            .child(ui::sub(
                format!("Only on {network}. Open for {} more. {:.1} MB sent, all of it to devices on that network.", duration_words(left), sent as f64 / 1_000_000.0),
                colors,
            ))
            .child(div().id("living-room-tv-line").child(ui::sub(told.tv.clone(), colors)).test_support());
        if let Some(copies) = told.copies.clone() {
            side = side.child(ui::sub(copies, colors));
        }
        if people_off {
            side = side.child(ui::sub("Guests cannot name people: the Faces module is off in this catalog.", colors));
        }
        let mut out: Vec<AnyElement> = vec![div().flex().flex_row().gap(px(16.)).child(qr_element(qr.as_ref(), 220., colors)).child(side).into_any_element()];

        // The listeners reach the review through the console, and hold no handle of their own.
        let remote = |id: &'static str, label: &'static str, remote: Remote, cx: &mut Context<Self>| {
            ui::clickable(ui::chip(id, label, !ending, colors), !ending, cx.listener(move |c, _, _, cx| c.review.update(cx, |r, cx| r.remote(remote, cx))))
        };
        out.push(
            ui::row()
                .child(ui::label("The TV", colors))
                .child(remote("living-room-remote-begin", "Show the photos", Remote::Begin, cx))
                .child(remote("living-room-remote-previous", "Previous", Remote::Previous, cx))
                .child(remote("living-room-remote-next", "Next", Remote::Next, cx))
                .child(remote("living-room-remote-results", "Show the results", Remote::Results, cx))
                .into_any_element(),
        );

        // Who looks without having joined: the TV's address is a pass to look.
        let showing = match screens.as_slice() {
            [] => "No screen shows the TV's page.".to_string(),
            [one] => format!("1 screen shows the TV's page: {one}."),
            many => format!("{} screens show the TV's page: {}.", many.len(), many.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")),
        };
        out.push(
            ui::row()
                .child(div().id("living-room-screens").child(ui::sub(showing, colors)).test_support())
                .child(ui::clickable(
                    ui::chip("living-room-new-tv-address", "New TV address", !ending, colors),
                    !ending,
                    cx.listener(|c, _, _, cx| c.review.update(cx, |r, cx| r.new_tv_address(cx))),
                ))
                .child(ui::sub("Turns every screen off; type the new address into yours.", colors))
                .into_any_element(),
        );

        out.push(ui::label("In the room", colors).into_any_element());
        if !told.guests.is_empty() {
            out.push(
                div()
                    .id("living-room-remove-note")
                    .child(ui::sub("Remove deletes what the guest entered and keeps that device from joining again. From another device they still can: to shut someone out, end the review and start a new one.", colors))
                    .test_support()
                    .into_any_element(),
            );
        }
        if told.guests.is_empty() {
            out.push(ui::empty("living-room-nobody", "Nobody has joined yet.", colors));
        }
        for guest in told.guests {
            // The row's action is for this guest, by number: never an index looked up later.
            let number = guest.number;
            out.push(
                ui::row()
                    .id(("living-room-guest", number as usize))
                    .child(div().text_size(TEXT_BODY).text_color(colors.txt).child(guest.name.clone()))
                    .child(ui::sub(format!("{} \u{00B7} {}", guest.doing, ui::plural(guest.picks, "pick", "picks")), colors))
                    .child(ui::clickable(ui::danger_chip(format!("living-room-remove-{number}"), "Remove", !ending, colors), !ending, cx.listener(move |c, _, _, cx| c.review.update(cx, |r, cx| r.remove(number, cx)))))
                    .test_support()
                    .into_any_element(),
            );
        }
        if !told.tiers.is_empty() {
            out.push(ui::label("How the picks stand", colors).into_any_element());
            for (i, tier) in told.tiers.iter().enumerate() {
                out.push(
                    div()
                        .id(("living-room-tier", i))
                        .child(ui::sub(format!("{}: {}", tier.heading, ui::plural(tier.photos.len(), "photo", "photos")), colors))
                        .test_support()
                        .into_any_element(),
                );
            }
        }
        let foot = vec![ui::row()
            .child(ui::clickable(
                ui::primary("living-room-end", if ending { "Ending\u{2026}" } else { "End review" }, !ending, colors),
                !ending,
                cx.listener(|c, _, _, cx| c.review.update(cx, |r, cx| r.end(cx))),
            ))
            .child(ui::sub("The address stops answering at once and the copies are deleted. Then you decide what to keep.", colors))
            .into_any_element()];
        Face { body: out, foot }
    }

    fn thumb(&self, photo: Option<i64>, key: (&'static str, usize), colors: Colors, cx: &mut Context<Self>) -> AnyElement {
        let frame = div().flex_none().w(px(48.)).h(px(36.)).rounded(RADIUS_CONTROL).overflow_hidden().bg(colors.well);
        let image = match (&self.host.images, photo) {
            (Some(images), Some(id)) => images.update(cx, |store, _| {
                store.request_batch(&[(id, ImageKind::Thumb)]);
                store.get(id, ImageKind::Thumb)
            }),
            _ => ImageState::Absent,
        };
        match image {
            ImageState::Ready(loaded) => frame.child(fitted(key, loaded.image, ObjectFit::Cover)).into_any_element(),
            _ => frame.into_any_element(),
        }
    }

    fn verdict_chips(&self, kind: &'static str, row: usize, verdict: Verdict, can_accept: bool, colors: Colors, cx: &mut Context<Self>, set: fn(&mut Choices, usize, Verdict)) -> AnyElement {
        let flip = |now: Verdict, to: Verdict| if now == to { Verdict::Later } else { to };
        let accept = ui::chip(format!("living-room-{kind}-accept-{row}"), "Accept", can_accept, colors);
        let accept = if verdict == Verdict::Accept { accept.border_color(colors.ok).text_color(colors.ok) } else { accept };
        let drop = ui::chip(format!("living-room-{kind}-drop-{row}"), "Drop", true, colors);
        let drop = if verdict == Verdict::Drop { drop.border_color(colors.danger).text_color(colors.danger) } else { drop };
        ui::row()
            .flex_none()
            .child(ui::clickable(accept, can_accept, cx.listener(move |c, _, _, cx| c.decide(cx, |choices| set(choices, row, flip(verdict, Verdict::Accept))))))
            .child(ui::clickable(drop, true, cx.listener(move |c, _, _, cx| c.decide(cx, |choices| set(choices, row, flip(verdict, Verdict::Drop))))))
            .into_any_element()
    }

    fn sheet_face(&mut self, colors: Colors, cx: &mut Context<Self>) -> Face {
        let Some(sheet) = self.sheet.as_ref() else { return Face::default() };
        let (offer, choices) = (sheet.offer.clone(), sheet.choices.clone());
        let guests = &offer.guests;
        let name_of = |place: usize| offer.photos.get(place).map(|p| p.name.clone()).unwrap_or_default();
        let id_of = |place: usize| offer.photos.get(place).and_then(|p| p.photo_id);
        let title = if offer.title.is_empty() { "Photos".to_string() } else { offer.title.clone() };
        let mut out: Vec<AnyElement> = vec![
            div().id("living-room-sheet").text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).text_color(colors.txt).child(format!("{title}: what your guests suggested")).test_support().into_any_element(),
            ui::sub("Nothing here is in your catalog yet. Accept what you want to keep and drop the rest; what you leave alone stays for later.", colors).into_any_element(),
        ];
        let row = |id: (&'static str, usize), thumb: AnyElement, what: String, who: String, chips: AnyElement| {
            ui::row()
                .id(id)
                .flex_nowrap()
                .child(thumb)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_size(TEXT_BODY).text_color(colors.txt).child(what))
                        .child(div().text_size(TEXT_META).text_color(colors.mute).child(who)),
                )
                .child(chips)
                .test_support()
                .into_any_element()
        };
        if !offer.proposals.tags.is_empty() {
            out.push(ui::label("Tags", colors).into_any_element());
        }
        // A review can leave as many suggestions as its limits let every guest make. So many
        // rows are drawn at a time; the rest come up once these are decided, and "the rest"
        // below means all of them.
        let mut held_back = 0;
        let mut shown = |all: usize| {
            held_back += all.saturating_sub(ROWS_AT_A_TIME);
            all.min(ROWS_AT_A_TIME)
        };
        let (tags, names, ratings) = (shown(offer.proposals.tags.len()), shown(offer.proposals.names.len()), shown(offer.proposals.ratings.len()));
        for (i, tag) in offer.proposals.tags.iter().enumerate().take(tags) {
            let chips = self.verdict_chips("tag", i, choices.tags[i], true, colors, cx, Choices::set_tag);
            let thumb = self.thumb(id_of(tag.photo), ("living-room-tag-thumb", i), colors, cx);
            out.push(row(("living-room-tag", i), thumb, format!("\u{201C}{}\u{201D}", tag.text), format!("{} \u{00B7} from {}", name_of(tag.photo), by_names(&tag.by, guests)), chips));
        }
        if !offer.proposals.names.is_empty() {
            out.push(ui::label("People", colors).into_any_element());
        }
        for (i, name) in offer.proposals.names.iter().enumerate().take(names) {
            let chips = self.verdict_chips("name", i, choices.names[i], true, colors, cx, Choices::set_name);
            let thumb = self.thumb(id_of(name.photo), ("living-room-name-thumb", i), colors, cx);
            let now = name.current.as_ref().map(|c| format!(" \u{00B7} now {c}")).unwrap_or_default();
            out.push(row(("living-room-name", i), thumb, format!("A face is {}", name.name), format!("{} \u{00B7} from {}{now}", name_of(name.photo), by_names(&name.by, guests)), chips));
        }
        if !offer.proposals.ratings.is_empty() {
            out.push(ui::label("Stars", colors).into_any_element());
        }
        for (i, rating) in offer.proposals.ratings.iter().enumerate().take(ratings) {
            let (stars, verdict) = choices.ratings[i];
            let open = rating.open();
            let chips = ui::row()
                .flex_none()
                .child(ui::clickable(
                    ui::chip(format!("living-room-rating-stars-{i}"), stars_text(stars), open, colors).text_color(colors.rating),
                    open,
                    cx.listener(move |c, _, _, cx| c.decide(cx, |choices| choices.next_stars(i))),
                ))
                .child(self.verdict_chips("rating", i, verdict, open, colors, cx, Choices::set_rating))
                .into_any_element();
            let thumb = self.thumb(id_of(rating.photo), ("living-room-rating-thumb", i), colors, cx);
            out.push(row(("living-room-rating", i), thumb, name_of(rating.photo), rating_line(rating, guests), chips));
        }
        if !offer.proposals.picks.is_empty() {
            out.push(ui::label("Favourites", colors).into_any_element());
            let album = choices.album;
            let photos = choices.album_photos().len();
            let needs = if choices.at_least <= 1 { "anyone".to_string() } else { format!("at least {} guests", choices.at_least) };
            out.push(toggle("living-room-album", album, format!("Make the album \u{201C}{}\u{201D} of the {} picked by {needs}", choices.album_name, ui::plural(photos, "photo", "photos")), colors, cx.listener(|c, _, _, cx| c.decide(cx, |choices| choices.album = !choices.album))));
            if choices.most_picks() > 1 {
                out.push(ui::row().child(self.chip("living-room-album-least", format!("Picked by: {needs}"), false, colors, cx, |c, cx| c.decide(cx, Choices::next_at_least))).into_any_element());
            }
        }
        if held_back > 0 {
            out.push(
                div()
                    .id("living-room-more")
                    .child(ui::sub(format!("And {} more: they come up when these are decided. \u{201C}Accept the rest\u{201D} and \u{201C}Drop the rest\u{201D} mean those too.", ui::plural(held_back, "suggestion", "suggestions")), colors))
                    .test_support()
                    .into_any_element(),
            );
        }
        if offer.proposals.is_empty() {
            out.push(ui::empty("living-room-sheet-empty", "Nothing is left to decide for this review.", colors));
        }
        if let Some(settled) = &self.settled {
            out.push(div().id("living-room-settled").child(ui::sub(settled_line(settled), colors)).test_support().into_any_element());
            for (i, problem) in settled.problems.iter().enumerate() {
                out.push(div().id(("living-room-problem", i)).text_size(TEXT_BODY).text_color(colors.danger).child(problem.clone()).test_support().into_any_element());
            }
        }
        let label = choices.apply_label();
        let ready = label.is_some() && !self.busy;
        let foot = vec![ui::row()
            .child(ui::clickable(ui::primary("living-room-apply", label.unwrap_or_else(|| "Apply".into()), ready, colors), ready, cx.listener(|c, _, _, cx| c.apply(cx))))
            .child(self.chip("living-room-accept-rest", "Accept the rest", false, colors, cx, |c, cx| c.decide(cx, Choices::accept_rest)))
            .child(self.chip("living-room-drop-rest", "Drop the rest", false, colors, cx, |c, cx| c.decide(cx, Choices::drop_rest)))
            .child(self.chip("living-room-back", "Back", false, colors, cx, |c, cx| c.back(cx)))
            .into_any_element()];
        Face { body: out, foot }
    }
}

/// Suggestions of one kind drawn at a time.
const ROWS_AT_A_TIME: usize = 100;

/// One face of the console: what scrolls, and the row of what it does, which stays in
/// sight however long the rest is.
#[derive(Default)]
struct Face {
    body: Vec<AnyElement>,
    foot: Vec<AnyElement>,
}

/// "3 accepted, 1 dropped, 1 not done".
fn settled_line(settled: &Settled) -> String {
    let mut parts = vec![format!("{} accepted", settled.accepted), format!("{} dropped", settled.dropped)];
    if !settled.problems.is_empty() {
        parts.push(format!("{} not done", settled.problems.len()));
    }
    format!("Living-room review: {}", parts.join(", "))
}

/// The QR code, dark on white with its quiet zone, in a square about `side` wide. Whole
/// pixels a module, so that no seams show.
fn qr_element(qr: Option<&Qr>, side: f32, colors: Colors) -> AnyElement {
    let Some(qr) = qr.cloned() else {
        return div().id("living-room-qr-missing").w(px(side)).child(ui::sub("The address is too long for a QR code; type it instead.", colors)).test_support().into_any_element();
    };
    const QUIET: usize = 4;
    let modules = qr.size() + 2 * QUIET;
    let cell = (side / modules as f32).floor().max(1.);
    let whole = cell * modules as f32;
    div()
        .id("living-room-qr")
        .flex_none()
        .w(px(whole))
        .h(px(whole))
        .rounded(RADIUS_CONTROL)
        .overflow_hidden()
        .child(
            canvas(
                |_, _, _| (),
                move |bounds: Bounds<gpui_kit::Pixels>, _, window, _| {
                    window.paint_quad(fill(bounds, gpui_kit::white()));
                    for y in 0..qr.size() {
                        let mut x = 0;
                        while x < qr.size() {
                            if !qr.dark(x, y) {
                                x += 1;
                                continue;
                            }
                            // One quad for a run of dark modules.
                            let from = x;
                            while x < qr.size() && qr.dark(x, y) {
                                x += 1;
                            }
                            let at = bounds.origin + point(px((from + QUIET) as f32 * cell), px((y + QUIET) as f32 * cell));
                            window.paint_quad(fill(Bounds::new(at, size(px((x - from) as f32 * cell), px(cell))), gpui_kit::black()));
                        }
                    }
                },
            )
            .size_full(),
        )
        .test_support()
        .into_any_element()
}

impl Render for Console {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = Colors::get(cx);
        let open = self.review.read(cx).open.is_some();
        let (id, face) = if open {
            ("living-room-room", self.room_face(colors, cx))
        } else if self.sheet.is_some() {
            ("living-room-suggestions", self.sheet_face(colors, cx))
        } else {
            ("living-room-form", self.form_face(colors, cx))
        };
        let scrolls = div().id("living-room-scroll").flex().flex_col().gap(px(10.)).max_h(px(600.)).overflow_y_scroll().children(face.body);
        let mut body = ui::body().id("living-room-console").child(div().id(id).flex().flex_col().gap(px(10.)).child(scrolls).children(face.foot).test_support());
        if let Some(why) = &self.error {
            body = body.child(ui::error("living-room-error", why.clone(), colors));
        }
        body.test_support()
    }
}
