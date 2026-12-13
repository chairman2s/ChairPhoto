//! The EO1 frame module's backend: keeps folders in an eo1bian-server library (a mounted
//! share, "the EO1 folder") in step with linked ChairPhoto albums, as exact 9:16 portrait
//! JPEGs. See docs/eo1.md.
//!
//! - [`crop`] and [`naming`] are pure and compiled in every build: the 9:16 crop geometry
//!   (which Snapchat's pre-flight shares) and the names on the share.
//! - [`store`] (the `eo1__*` tables), [`render`] (the JPEG), [`rescan`] (the server's
//!   rescan call), [`share`] (the marker that says "this is the share") and [`stamp`] (which
//!   catalog wrote a file) need the `eo1` feature. The sync job that drives them is
//!   `app::eo1`.

pub mod crop;
pub mod naming;
pub mod summary;

#[cfg(feature = "eo1")]
pub mod render;
#[cfg(feature = "eo1")]
pub mod rescan;
#[cfg(feature = "eo1")]
pub mod share;
#[cfg(feature = "eo1")]
pub mod stamp;
#[cfg(feature = "eo1")]
pub mod store;
