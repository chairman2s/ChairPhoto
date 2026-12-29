//! Find by pointing: twelve photos on screen, the person taps the ones closer to the photo
//! they remember, and a few rounds later it is among the twelve. Nothing is typed.
//!
//! The logic, with no catalog, no files and no screen:
//!
//! - [`vectors`]: every photo's picture vector (Smart Tagging's index) in one block of memory.
//! - [`search`]: what the taps say about every photo, and which twelve to show next.
//! - [`facts`]: what the tapped photos have in common, read from the catalog.
//! - [`rounds`]: a search from its first round to its last.
//!
//! `app::find` loads it from the catalog and runs the rounds; `docs/find-by-pointing.md` has
//! the design and the measurements.

pub mod facts;
pub mod rounds;
pub mod search;
pub mod vectors;

#[cfg(test)]
mod tests;
