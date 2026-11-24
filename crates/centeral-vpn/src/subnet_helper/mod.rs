//! Pure subnet helper comparison and planning. No helper, route or forwarding is activated.
//! This protocol family does not extend the endpoint helper or grant native authority.
pub mod conntrack_wire;
pub mod route_plan;
pub mod spec;

#[cfg(test)]
mod tests;

pub mod actor;
pub mod channel;
pub mod frontend;
pub mod protocol;
pub mod role;

mod helper_io;
pub(crate) mod helper_main;
