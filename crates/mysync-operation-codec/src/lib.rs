//! Pure app-side canonical operation/body metadata; no IPC, networking,
//! platform authority, or provider key access. Inner semantic operation
//! metadata must remain inside application-owned authenticated encryption.
//! Ordinary app operation: OperationHeader.body_digest/body_length bind the
//! app-defined exact semantic payload bytes before composing and encrypting
//! inner header+payload together. That private digest/length and optional
//! semantic commitments never cross the provider boundary. BodyObjectRef's
//! digest/length instead bind the complete opaque encrypted envelope;
//! OperationHeader.next_chain binds canonical inner header and prior chain,
//! not a circular hash of the complete envelope containing that header.
#![forbid(unsafe_code)]
mod wire;
pub use wire::*;

pub mod owned_body_local;
pub mod owned_body_reply;
