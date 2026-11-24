//! Compile the unchanged file-transfer Engine beside the private Provider fixture.
#[path = "context.rs"]
mod context;
pub(crate) use context::Context;

macro_rules! transfer_loopback_goodput_test {
    () => {
        #[path = "transfers_loopback_goodput.rs"]
        mod loopback_goodput;
    };
}

#[expect(
    dead_code,
    reason = "The LIB goodput fixture includes the actual Engine without its UI Reject/Cancel callers"
)]
#[path = "transfers_core.rs"]
mod transfers_core;
