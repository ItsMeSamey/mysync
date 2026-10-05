mod dynamic;
mod fixed;

pub(crate) use dynamic::DynamicBitfield as Bitfield;
#[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
pub(crate) use dynamic::{BitfieldPageProvider, BitfieldPageVisitor};
