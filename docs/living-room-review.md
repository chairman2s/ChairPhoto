---
title: "Living-room review"
description: "Look through photos together: the TV shows a QR code, guests join from their phones on the home network and pick, rate, tag and name."
tags:
  - chairphoto/module
  - chairphoto/network
aliases:
  - "Review on the TV"
---

# Living-room review

The `living-room` module lets the owner look through photos with family and friends. The
owner starts a review of chosen photos on the PC, the TV shows a QR code, guests scan it
with their phones and pick favourites, give stars, suggest tags and say who is in a photo.
Afterwards the owner accepts or drops each suggestion. Behind the `review` Cargo feature (on
by default), in core and app alike.

**This is the only part of ChairPhoto that accepts connections and serves photos.** It does
so only while a review is open, only on the home network, and only after the owner pressed
Start on a form that says what that means. Nothing goes to the internet.

## What the owner sees

**More ⋯ → Modules → Living-room review** opens the console over the photos selected in the
Library (to review an album or an import batch, open it and select all; at most 300 photos:
the copies are held in memory).

1. **The form.** A title for the TV; what guests may do, each with its own switch (pick
   favourites, stars 1–5, suggest tags, name people); whether they may read file names;
   whether the TV shows the photo the owner chooses or the one most guests look at; how long
   the review stays open (30 minutes to 8 hours, 2 hours unless changed); which home network,
   if the computer is on several. Under that, before Start, what is open to whom and what is
   not protected. Below, the catalog's earlier reviews.
2. **The room.** The QR code and the two addresses: one for phones (it holds a long random
   token) and one for the TV (short enough to type: `http://192.168.1.20:41873/tv/K7QF-2MXD`).
   The TV is its own browser, or a laptop on HDMI. Who joined, what each is looking at and
   how many they picked, with **Remove** per guest; the TV's remote (show the photos,
   previous, next, show the results); how the picks stand; **End review**.
3. **The suggestions.** Every tag, name and rating guests gave, with who gave it, each to
   **Accept** or **Drop**; the picks as an album, of everything picked or of what at least
   so many guests picked. What is left alone stays offered. **Apply** carries the verdicts
   out. The record of a review can be deleted; what was accepted from it stays.

Closing the dialog leaves the review open. It ends when the owner ends it, when its time is
up, when another review is started, when the catalog is switched or closed, when the module
is turned off, or when the app quits.

## What a guest sees

**On the phone** (nothing to install; any browser): a name once, then one photo at a time
with previous and next, a heart, five stars, the photo's tags and a field for a new one, and
"Who is in this photo?", which shows the faces to tap and name. A button goes to the photo
on the TV. A guest sees their own entries, not the others', until the results.

**On the TV**: first the QR code, large, with who is in the room. Then the current photo,
who chose it, the tags as they come in, names by the faces. The average rating shows only
once **every guest in the room has rated the photo**, or in the results, so that nobody
rates after the others. At the end the results, most chosen first, and each place large.

Guests see the tags that are on the reviewed photos and what guests added in this review.
They never see the owner's vocabulary, a private tag (or one under a private tag), an
automatic tag, or a person tag (people are told through faces, and only when naming is
allowed). A new tag is free text.

## Rules that must hold

### Opt-in, each time

- Enabling the module opens nothing. Each review is started by hand; the form states what
  is open before Start (`chairphoto_model::review::start_notice`).
- Nothing listens before `app::review::start` or after the review has ended. After the end
  the port is closed: the address refuses connections, and a phone that was waiting is told
  once that the review has ended.

### Only the home network

- The server binds to **one address**: that of the chosen interface. An interface counts as a
  home network when it is up, not a loopback or point-to-point link, and has a private IPv4
  address (10/8, 172.16/12, 192.168/16) or a link-local one (169.254/16: two devices with no
  router) (`review::net`). No IPv6, no public address, never
  `0.0.0.0`.
- A peer is answered only if its address is in that interface's network, narrowed to at most
  a /24. Anyone else gets a closed connection and not a byte.
- The `Host` header must be exactly the address and port; another name pointed at it gets an
  empty 404. A request with an `Origin` other than the review's own gets 403. The pages
  allow nothing from elsewhere (`Content-Security-Policy: default-src 'none'`, own images and
  inline script and style only) and may not be framed.

### What guests get

- **Copies, never originals.** Each photo is rendered once as its current look (the Library's
  cover version, upright), scaled to 1920 px on the long edge and encoded as a new JPEG from
  pixels alone: no EXIF, no XMP, no ICC, no GPS, no thumbnail (`review::copies`). The copies
  are held in memory and dropped when the review ends; nothing is written to disk.
- **No path ever.** A copy is addressed by its place in the review (`/photo/7`), checked as a
  number below the review's length. The server has no file-system code: no request can name
  a file, and there is no directory listing. A photo's file name is told only if the owner
  switched that on, and never its folder.
- Not told: ids, UUIDs, dates, cameras, places, the owner's rating, labels, albums.
- Faces (boxes and confirmed names) are told only when naming people is allowed and the
  Faces module is on in the catalog.

### Guests are untrusted

- A request's head is at most 8 KiB and its body 2 KiB, read within 5 seconds; only `GET`
  and `POST`; no chunked bodies, no second request on a connection. Bodies are JSON with
  unknown fields refused.
- A name is at most 24 characters and a tag or person at most 40, one line, with control,
  bidi-override, zero-width and private-use characters removed and `/ \ |` replaced
  (`review::rules`), so a tag can never name a branch of the tag tree. At most 12 tags a
  photo per guest, 600 in all, 600 requests a minute per guest, 24 guests at once, 6 joins
  a device.
- Nothing a guest sends is used in a path. Every SQL statement takes it as a parameter.
  The phone and TV pages put every string on screen with `textContent`; the app draws it as
  text. The pages are single files served by the app, with no script or font from anywhere.
- A device that asks for 20 wrong addresses is no longer answered in that review.

### Nothing reaches the catalog until the owner accepts it

- What guests enter is recorded in the `review__*` tables with who entered it, and nowhere
  else. Core tables are not altered.
- `app::review::settle` carries out the owner's decisions under one catalog lock, each
  through the catalog's own path, the one the app's own editors call: `assign_tag`,
  `app::faces::assign` / `assign_new_person` (which confirm the face, tag the photo and
  write its regions), `set_culling`, `create_album` + `add_photos_to_album`. `settle` adds no
  sidecar code of its own.
- Only what the record holds can be accepted: a decision for a tag, name or rating nobody
  gave is refused. A suggested tag becomes the existing tag of that name (never an automatic
  one) or a new one at the top of the tree.
- **A guest's rating never replaces the owner's.** A photo with a rating keeps it; this is
  checked again under the lock when the decision is applied. A photo without one can take the
  group's average (rounded, a half up) or what one guest gave.
- A name goes to a face only if the face still has the id **and the box** it had at the
  review; a photo is found again by UUID, so one that left the catalog gets nothing.

### One review, one catalog

- A review belongs to the catalog it was started in. `start` claims `JobRegistry::review`
  under the catalog lock (catalog → the review abort). A catalog switch or a newer review
  trips it; the server checks the flag before every answer, so nothing is answered from that
  moment, and closes within 100 ms.
- Every write names its catalog (`with_catalog_as`): the record of an entry, the end, the
  offer, the decisions. After a switch they fail closed; an entry that cannot be recorded
  ends the review.
- The console captures the catalog when it opens and closes on `catalog:switched`.

## What is not protected

- **Anyone on the home network who has the address is a guest.** There is no password and
  no per-device approval. The address is in the QR code on the TV: whoever can see the TV, or
  is sent the link, can join while the review is open. The owner sees every guest by name in
  the room and can remove one.
- **Removing a guest** deletes what they entered, tells their phone, and keeps that device's
  network address from joining again. It does not stop them joining from another device.
  To shut someone out for good, end the review and start another: it has a new address.
- **Plain HTTP.** Inside the home network the copies and what guests enter travel
  unencrypted; someone on the same Wi-Fi who can listen to it can read them. (A certificate a
  phone would accept needs a name on the internet.)
- **The TV's address is shorter** (40 bits, so it can be typed) and shows the photos being
  reviewed, the picks and the names; it cannot enter anything. Guessing is limited to 20
  tries a device.
- **A guest can lie about their name**, and can photograph the TV.
- A router that lets guests of a "guest Wi-Fi" reach the home network puts them on it.
- Not tested on real phones and TV browsers: see "Trying it".

## Jobs and locks

| Path | Order |
|---|---|
| `review::start` | catalog → the review abort (`AbortGeneration::install_fresh_numbered`) |
| The server (`review::server`) | its own mutexes are leaves: none is held across an `await`, a socket write, the recorder, or the catalog lock |
| The record | changes go through a queue to one blocking thread, in the order they were accepted; the end is recorded last (`Room::is_recorded`), and only then is an offer read |

## Tables

`review__sessions` (title, what was allowed, started, ended and why), `review__photos`
(place → photo UUID), `review__faces` (the faces shown, with their boxes), `review__guests`,
`review__picks`, `review__stars`, `review__tags`, `review__names` (each with the guest), and
`review__decisions` (what the owner accepted or dropped). Made on the first review
(`review::store::ensure_schema`). A session the app never saw end is closed when the next one
starts.

## The addresses

| Address | Who | What |
|---|---|---|
| `GET /r/<token>/` | phone | the page |
| `POST /r/<token>/join` | phone | `{name}` → `{key, number}` |
| `GET /r/<token>/state?key&since&have` | phone | waits up to 25 s for news (long-poll) |
| `POST /r/<token>/act` | phone | look, pick, stars, tag, name |
| `GET /r/<token>/photo/<place>?key` | phone | a copy |
| `GET /tv/<code>` and `/state`, `/photo/<place>`, `/qr.png` | TV | the page and what it shows |

Everything else is an empty 404. HTTP/1.1 is written by hand on tokio, like LocalSend's
register listener (`docs/adr/0001-*`); the QR code is encoded in `review::qr`. No new
dependency came with the feature.

## A TV without a browser (Chromecast)

Not built. The TV page is driven by one value, `Review::tv()` (`TvView`): the photo, who
picked it, the tags, the names, the average. A caster would render that same value into one
JPEG (the copy with the picks drawn in) whenever `Room::news()` changes, and hand the
receiver its address; `review::copies::encode` and the QR raster are the pieces. It would be
a second way out of the home network's devices, so it needs its own opt-in.

## Trying it

```bash
cargo run -p chairphoto-core --features test-hooks --example review_room -- /tmp/room a.jpg b.jpg
```

starts a review on 127.0.0.1 and reads the owner's part from standard input (`start <title>`,
`begin`, `next`, `results`, `remove <n>`, `end`, `offer`). `crates/core/tests/review_pages/e2e.js`
drives the two pages against it with Playwright at 390×844 and 1920×1080 and reads the QR
code back from the TV's screen; it is run by hand (`node e2e.js <binary> <scratch> <shots>
<photo>…`, with `playwright`, `jsqr` and `pngjs` on `NODE_PATH`).

The pages are written for old TV browsers (ES5, `XMLHttpRequest`, absolute boxes), but have
only been run in Chromium.

## Where the code is

| Layer | Files |
|---|---|
| App | `crates/app/src/modules/living_room/` (`ReviewHost` owns the review; `view.rs` `Console`) |
| Model | `crates/model/src/review.rs` (`StartForm`, `start_notice`, `room`, `Choices`) |
| Core, service | `crates/core/src/app/review.rs` (`start`, `past`, `offer`, `settle`, `discard`) |
| Core, pieces | `crates/core/src/review/`: `state.rs` (`Review`, `proposals`), `rules.rs`, `server.rs` (`open`, `Room`), `http.rs`, `net.rs`, `copies.rs`, `qr.rs`, `store.rs`, `pages/phone.html`, `pages/tv.html` |
