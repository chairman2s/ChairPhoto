//! The slow stages on a graphics card (Cargo feature `gpu`): the same arithmetic as on the
//! processor, in programs a card can run through Vulkan.
//!
//! The processor stays the measure of what a picture is. A card sums in another order and rounds
//! some steps its own way, so its pictures are not the same to the last bit; [`Gpu::prove`]
//! refuses a card whose picture could be told apart, and any fault on the way makes the caller
//! start again on the processor ([`crate::develop_told_on`]).
//!
//! Without the feature there is no [`Gpu`] to be had, and every stage runs as it always did.

/// Counted up when the programs change so that a card draws other pixels, or so that one that
/// failed deserves another try. Part of the decode cache's key for pictures drawn by a card.
pub const REVISION: u32 = 4;

#[cfg(feature = "gpu")]
mod compare;
#[cfg(feature = "gpu")]
mod demosaic;
#[cfg(feature = "gpu")]
mod device;
#[cfg(feature = "gpu")]
mod look;
#[cfg(feature = "gpu")]
mod memory;
#[cfg(feature = "gpu")]
mod network;
#[cfg(feature = "gpu")]
mod patches;
#[cfg(feature = "gpu")]
mod proof;
#[cfg(feature = "gpu")]
mod scene;

#[cfg(feature = "gpu")]
pub use compare::{apart, Apart};
#[cfg(feature = "gpu")]
pub use device::{name_of, of_memory, Gpu, Moved, Pick, Taken};
#[cfg(feature = "gpu")]
pub use look::{Kind, Look, Stretch, KINDS};
#[cfg(feature = "gpu")]
pub use patches::{Way, WAYS};

/// A picture that is still on the card, one number for each photosite.
#[cfg(feature = "gpu")]
pub(crate) struct Held {
    pub(super) picture: device::Room,
}

#[cfg(feature = "gpu")]
pub(crate) use demosaic::Strips;

#[cfg(not(feature = "gpu"))]
pub(crate) enum Held {}

#[cfg(not(feature = "gpu"))]
pub(crate) enum Strips {}

/// A graphics card, of which this build knows none.
#[cfg(not(feature = "gpu"))]
pub enum Gpu {}

#[cfg(not(feature = "gpu"))]
impl Gpu {
    /// What went wrong first, if anything did. From then on this device draws nothing.
    pub fn fault(&self) -> Option<String> {
        match *self {}
    }

    pub fn laps(&self) -> Vec<(&'static str, std::time::Duration)> {
        match *self {}
    }

    pub(crate) fn begin(&self) {
        match *self {}
    }

    pub(crate) fn rest(&self) {
        match *self {}
    }

    pub(crate) fn sound(&self) -> Option<()> {
        match *self {}
    }

    pub(crate) fn within<T>(&self, _: [usize; 2], _: crate::Stop, _: impl FnMut() -> Option<T>) -> Option<T> {
        match *self {}
    }

    pub(crate) fn step(&self, _: &str, _: std::time::Instant, _: std::time::Duration) {
        match *self {}
    }

    pub fn prove(&self, _: &crate::Cfa, _: u32) -> Option<()> {
        match *self {}
    }

    pub(crate) fn guarded<T>(&self, _: impl FnOnce() -> T) -> Option<T> {
        match *self {}
    }

    pub(crate) fn clean(&self, _: &crate::denoise::small::Small, _: &crate::denoise::small::Input) -> Option<Vec<f32>> {
        match *self {}
    }

    pub(crate) fn picture(&self, _: &crate::Mosaic, _: Option<Strips>, _: &[[f32; 3]; 3], _: Vec<f32>, _: crate::Stop) -> Option<crate::Linear> {
        match *self {}
    }

    #[allow(clippy::option_option)]
    pub(crate) fn strips(&self, _: &crate::Mosaic, _: Held) -> Option<Option<Strips>> {
        match *self {}
    }

    pub(crate) fn meanwhile<T>(&self, _: &mut Strips, _: crate::Stop, _: impl FnOnce() -> T) -> Option<T> {
        match *self {}
    }

    pub(crate) fn anew(&self, _: &mut Strips, _: &crate::Mosaic) -> Option<()> {
        match *self {}
    }

    pub(crate) fn fetch(&self, _: &Held, _: &mut [f32], _: crate::Stop) -> Option<()> {
        match *self {}
    }

    pub(crate) fn denoises(&self, _: &crate::Mosaic) -> bool {
        match *self {}
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn denoise(
        &self,
        _: &crate::Mosaic,
        _: &crate::noise::NoiseModel,
        _: &crate::denoise::vst::Tables,
        _: f32,
        _: f32,
        _: &crate::denoise::patches::Grid,
        _: Option<&crate::denoise::small::Small>,
    ) -> Option<Held> {
        match *self {}
    }

    pub(crate) fn patches(&self, _: &[f32], _: &crate::denoise::patches::Grid) -> Option<Vec<f32>> {
        match *self {}
    }
}

#[cfg(all(test, feature = "gpu"))]
pub(crate) mod tests {
    use super::*;
    use std::sync::OnceLock;

    /// The device all tests share, a program that plays a card where there is none; without
    /// either the test says that it was skipped.
    pub(crate) fn card(test: &str) -> Option<&'static Gpu> {
        static CARD: OnceLock<Result<Gpu, String>> = OnceLock::new();
        match CARD.get_or_init(|| Gpu::open(Pick::Any)) {
            Ok(gpu) => Some(gpu),
            Err(why) => {
                eprintln!("SKIPPED: {test} — {why}");
                None
            }
        }
    }
}
