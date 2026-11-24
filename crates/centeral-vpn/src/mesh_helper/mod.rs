//! Private native mesh helper candidate. Canonical sources/installations remain unchanged.
//! Fixed helper role, retained writer and exact native route owner; Provider launch integration is separate.
//! Future module inclusion must use cfg(all(target_os="linux",feature="linux-backend")).
#![forbid(unsafe_code)]
mod channel;
pub(crate) mod dns_codec;
mod dns_owner;
mod dns_server;
#[cfg(test)]
mod dns_tests;
pub mod frontend;
mod protocol;
mod role;
pub(crate) use protocol::ARGUMENT;
pub(crate) mod helper_main;
mod host;
// Reference planner for ownership tests; the active executor retains its observed-row checks.
#[cfg(test)]
mod route_plan;
pub(crate) mod spec;
pub(crate) mod writer_task;
pub(crate) mod writes;

#[cfg(test)]
mod tests {
    use super::{route_plan::*, spec::*};
    fn fields() -> SpecFields {
        SpecFields {
            version: 1,
            host_lease: [9; 16],
            grant_sequence: 1,
            lease: [1; 16],
            account: [2; 32],
            local_device: [3; 32],
            peer_device: [4; 32],
            provider_instance: [5; 16],
            session: "owned-session".into(),
            generation: 1,
            policy_revision: 2,
            agreement_digest: [6; 32],
            local: "100.64.1.2".parse().unwrap(),
            peer: "100.64.1.3".parse().unwrap(),
            mtu: 1280,
        }
    }
    #[test]
    fn strict_binding_roundtrip_rejects_unbound_or_extra_authority_fields() {
        let spec = MeshLeaseSpec::new(fields()).unwrap();
        assert_eq!(
            MeshLeaseSpec::decode(&spec.encode().unwrap()).unwrap(),
            spec
        );
        let mut wire = serde_json::to_value(fields()).unwrap();
        wire["default_route"] = serde_json::json!(true);
        assert!(MeshLeaseSpec::decode(&serde_json::to_vec(&wire).unwrap()).is_err());
        let mut invalid = fields();
        invalid.generation = 0;
        assert!(MeshLeaseSpec::new(invalid).is_err());
        let mut invalid = fields();
        invalid.peer_device = invalid.local_device;
        assert!(MeshLeaseSpec::new(invalid).is_err());
        let mut invalid = fields();
        invalid.peer = "8.8.8.8".parse().unwrap();
        assert!(MeshLeaseSpec::new(invalid).is_err());
        assert!(MeshLeaseSpec::decode(&vec![b' '; MAX_SPEC + 1]).is_err());
    }
    #[test]
    fn host_plan_refuses_existing_route_address_underlay_and_policy_owners() {
        let spec = MeshLeaseSpec::new(fields()).unwrap();
        let mut observed = RouteObservation {
            addresses: vec![],
            routes: vec![Prefix::new("0.0.0.0".parse().unwrap(), 0).unwrap()],
            ordinary_policy_rules: true,
            underlay_destinations: vec![],
        };
        let plan = HostRoutePlan::prepare(&spec, &observed).unwrap();
        assert_eq!(plan.prefix(), 32);
        assert!(plan.no_prefix_route());
        assert_eq!(plan.peer(), spec.fields().peer);
        assert_eq!(plan.local(), spec.fields().local);
        assert_eq!(plan.mtu(), spec.fields().mtu);
        observed
            .routes
            .push(Prefix::new("100.64.0.0".parse().unwrap(), 10).unwrap());
        assert!(HostRoutePlan::prepare(&spec, &observed).is_err());
        observed.routes.pop();
        observed.addresses.push(spec.fields().local);
        assert!(HostRoutePlan::prepare(&spec, &observed).is_err());
        observed.addresses.clear();
        observed.underlay_destinations.push(spec.fields().peer);
        assert!(HostRoutePlan::prepare(&spec, &observed).is_err());
        observed.underlay_destinations.clear();
        observed.ordinary_policy_rules = false;
        assert!(HostRoutePlan::prepare(&spec, &observed).is_err());
        assert!(Prefix::new("100.64.1.1".parse().unwrap(), 24).is_err());
    }
    #[test]
    fn endpoint_filter_rejects_wrong_direction_length_mtu_and_transit() {
        let spec = MeshLeaseSpec::new(fields()).unwrap();
        let mut packet = vec![0; 20];
        packet[0] = 0x45;
        packet[2..4].copy_from_slice(&20u16.to_be_bytes());
        packet[12..16].copy_from_slice(&spec.fields().peer.octets());
        packet[16..20].copy_from_slice(&spec.fields().local.octets());
        assert!(spec.packet(&packet, true).is_ok());
        assert!(spec.packet(&packet, false).is_err());
        packet[19] ^= 1;
        assert!(spec.packet(&packet, true).is_err());
        packet[19] ^= 1;
        packet.push(0);
        assert!(spec.packet(&packet, true).is_err());
        packet.resize(1281, 0);
        packet[2..4].copy_from_slice(&1281u16.to_be_bytes());
        assert!(spec.packet(&packet, true).is_err());
    }
}
