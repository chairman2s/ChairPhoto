//! ChairFrame: publishing photos to the house's photo frames through ChairFrame-Server's
//! upload API. See docs/plans/chairframe.md for the plan and its order of work; the server's
//! own `docs/uploads.md` and `docs/web-api.md` describe the API.
//!
//! - [`shape`] and [`crop`] are pure and compiled in every build: which shape a frame has and
//!   which frames play a file made for it, and the crop of a photo to a shape.
//! - [`client`] (the network), [`render`] (the JPEG), [`naming`] (titles and file names) and
//!   [`store`] (the drawn crops) need the `chairframe` feature.

pub mod crop;
pub mod shape;

#[cfg(feature = "chairframe")]
pub mod client;
#[cfg(feature = "chairframe")]
pub mod naming;
#[cfg(feature = "chairframe")]
pub mod render;
#[cfg(feature = "chairframe")]
pub mod store;
#[cfg(all(test, feature = "chairframe"))]
pub(crate) mod test_server;
