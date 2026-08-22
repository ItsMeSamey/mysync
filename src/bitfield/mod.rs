mod dynamic;
mod fixed;

#[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
pub(crate) use dynamic::BitfieldPageProvider;
pub(crate) use dynamic::DynamicBitfield as Bitfield;
