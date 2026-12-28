//! Living-room review: family and friends on the home network look at chosen photos on their
//! phones and a TV, and pick, rate, tag and name. See docs/living-room-review.md.
//!
//! - [`state`], [`rules`] and [`qr`] are pure and compiled in every build: what a review
//!   holds and what each screen is told, what a guest may send, and the QR code of the
//!   address.
//! - The tables, the copies and the server need the `review` feature.
//!
//! **This is the one place ChairPhoto answers the network with catalog content.** The rules
//! that keep it small (the document's "Rules that must hold"):
//!
//! - Nothing listens until the owner starts a review, and nothing after it ends.
//! - The server holds JPEGs made for the review in memory and has no file-system code: a
//!   request cannot name a file, and no original, path or metadata is in reach.
//! - Everything a guest sends goes through [`rules`] and then into [`state`], which holds it
//!   with who said it. Nothing reaches the catalog's own data until the owner accepts it
//!   (the owner's settling).

pub mod qr;
pub mod rules;
pub mod state;
