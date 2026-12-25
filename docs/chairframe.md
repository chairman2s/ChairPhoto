---
title: "ChairFrame"
description: "Publish photos to the house's photo frames through ChairFrame-Server, cropped to each frame's shape."
tags:
  - chairphoto/module
  - chairphoto/publishing
aliases:
  - "EO1 frame"
---

# ChairFrame

The `chairframe` module sends photos to ChairFrame-Server, which shows them on the house's
photo frames (an EO1, an e-ink frame, a tablet). Each photo goes out as one JPEG per frame
shape, or whole. Behind the `chairframe` Cargo feature (on by default), in core and app alike.

Why it is the way it is: `docs/plans/chairframe.md`. The server's API: `docs/uploads.md` and
`docs/web-api.md` in its own repository.

## What the user sees

**Publish → ChairFrame.** Pick an album on the server (or make one), a version, a title, and
one shape per photo: the stage shows what is sent, and Send names it. Another shape of the same
photo is a second send, and both stay in the album. The shapes are those of the frames the server has now, 16:9 and 16:10
(always, even when no frame has them: such a file waits in the album), plus **Whole photo**,
which is off for a square picture because the server refuses those. Under them, each frame
says what it plays. Each shape has
its own crop box to drag and zoom. The form says which frames play it, when a crop is *soft*
(the frame has to enlarge it), when the photo is in the album already, when a file was changed
or deleted on the server, and when the photo was sent to another address. With several photos
selected, Previous and Next step through them, and Send sends them all.

**Inspector → Publish.** Where the photo is: album, version, shapes and date, with
**Remove…**, which asks once more. A file can be marked "may have arrived" (the upload's end
was never seen) or "the server cannot show it".

**Preferences → ChairFrame.**

| Setting | Default | Key |
|---|---|---|
| Server address | none; nothing works until it is set | `chairframe.address` |
| Key, the server's `NOTIFY_KEY` | none | `chairframe.key` |
| Longest side of the files | 3840 px (or 1920) | `chairframe.long_edge` |
| GPS position in the file | on | `chairframe.include_gps` |
| City and country in the file | on | `chairframe.include_place` |
| Names of the people in the file | off | `chairframe.include_people` |

The form's last album and shapes are kept as `chairframe.last_album` and `chairframe.last_shapes`.

Below the settings, only when there are any: files sent to another address, with "It is the same
server, moved…", and files of photos that are no longer in the catalog, with Remove and Forget.

## Rules that must hold

**Privacy.** Enabling the module and setting the address is the opt-in (AGENTS.md "Privacy and
originals"). It talks only to that address. Photos leave only on Send. Opening the form
and saving the preferences ask the server for its frames and albums. Choosing an album, also
the one the form opens with, asks what it holds. The inspector asks for the frames, at most
every ten minutes, and only while its Publish tab shows a photo that was sent.

**The file says only what `render::Meta` holds**: title, capture date and time, and
what the switches allow, besides what describes the picture itself (upright, sRGB). It is written fresh, never copied from the original, so no camera serial,
keyword or caption gets out. The position is the catalog's. Only confirmed faces are named.

**Never touch what is not ChairPhoto's.** Before each replace and each delete the server is
asked what the album holds. A file is ChairPhoto's while it has the name and the sha256 that
ChairPhoto recorded, or that of an upload whose end was never seen (`standing`). One that
changed is left alone and reported; Remove also drops its record, so ChairPhoto no longer
counts it as its own. One that was
deleted there is sent again only when the user chooses its shape again. The API has no
conditional `PUT` or `DELETE`, so a change in the moment between the two is lost.

**Every upload is recorded before it starts** (`store::record_new`, `record_replacing`), so
that a file whose arrival was never confirmed is still known. A sure failure undoes the record;
after an unreachable server or an answer that makes no sense it stays.

**A record outlives what it was made from**, since it is the only way back to a file that plays:

- A deleted version leaves its name. Its files are never taken for the original's.
- A photo removed from the catalog leaves its UUID. The files are listed in Preferences, and
  are the photo's again when it is imported with the same UUID (`relink`).
- A file sent to another address stays recorded until it is removed there or forgotten.

**Never guess that a server moved.** The same photo sent to two servers makes the same file
under the same name on both, so finding it proves nothing. Only the user can say it
(`server_moved`).

**Ids are used again by SQLite.** During a send a photo is known by its UUID and a version by
its photo and creation time, checked in the lock hold that records the file.

**One way.** Changes on the server are not mirrored back, and later edits change nothing until
the user publishes again. Offline, Send and Remove are refused with the reason; nothing is
queued.

## Publications

One `publications` row per photo and version with platform `chairframe`, there while any of
its files is known to be shown. `chairframe__sent.publication_id` ties them together; the row
goes with its last file. A `chairframe` publication that no file refers to is a mark made by
hand. Sending the photo takes such a mark over, and it then goes with the files.

## Jobs and locks

- One send or removal at a time: `JobRegistry::chairframe_turn`, taken **before** the catalog
  lock. Remove, Forget and "moved" are refused while it is taken.
- The network is never waited for with the catalog lock held.
- Each write goes through `with_catalog_as`. A catalog switch stops a send or removal before
  its next file; what was sent is on record in the catalog it was sent from.
- A send can be cancelled between files, not within one. It outlives the form (`Sender`).

## Tables

| Table | Holds |
|---|---|
| `chairframe__crops` | The crop drawn for a photo, version and shape, for all albums, with the photo's rotation when it was drawn. A half turn keeps it; a quarter turn does not. |
| `chairframe__sent` | One row per file: server, album and name (unique together), photo, version, shape, title, sha256, the sha256 being sent, whether it is known to be shown, its publication. |

## Where the code is

| Part | Where |
|---|---|
| Shapes, crop geometry | `core/chairframe/shape.rs`, `crop.rs` (pure, in every build; Snapchat's 9:16 check uses `within_aspect`) |
| The network, the JPEG, names, tables | `core/chairframe/client.rs`, `render.rs`, `naming.rs`, `store.rs` |
| Service: settings, form, send, remove | `core/app/chairframe.rs` |
| Form logic and wording | `model/chairframe.rs` |
| Module, form, preferences, inspector block | `app/modules/chairframe/` |

Tests run against an in-memory server and a loopback one (`test_server.rs`). Not covered:
a real server and how a photo looks on a real frame.

## History

It replaced the `eo1` module in December 2026, which kept folders on a mounted share in step
with albums. A catalog that used it may still hold `eo1__*` tables and `eo1.*` settings. Nothing
reads them, and the files it wrote on the share are not removed.
