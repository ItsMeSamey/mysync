//! Provider-scoped underlay ownership, using the original transport runtime.
//! Loaded only by the Linux desktop Provider's ordinary service lifecycle.

pub(super) mod actor;
mod broker_adapters;
mod descriptor_transfer;
mod dns_policy;
mod driver_runtime;
mod helper_broker;
mod helper_pump;
mod owned_client_link;
mod protected_dns;
pub(super) mod provider_driver;
mod resolver_adapter;
mod underlay_dns_discovery;

use self::actor as underlay_actor;
use centeral_sdk::underlay as underlay_api;
use centeral_sdk::underlay::wire as underlay_wire;
