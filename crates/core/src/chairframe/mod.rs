//! ChairFrame: publishing photos to the house's photo frames through ChairFrame-Server's
//! upload API. See docs/plans/chairframe.md for the plan and its order of work; the server's
//! own `docs/uploads.md` and `docs/web-api.md` describe the API.
//!
//! - [`shape`] is pure and compiled in every build: which shape a frame has, and which frames
//!   play a file made for a shape.
//! - [`client`] is the network, behind the `chairframe` feature.

pub mod shape;

#[cfg(feature = "chairframe")]
pub mod client;
#[cfg(all(test, feature = "chairframe"))]
pub(crate) mod test_server;
