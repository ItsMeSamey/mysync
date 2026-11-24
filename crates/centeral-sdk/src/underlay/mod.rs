//! Provider-owned underlay lifecycle and its private helper channel contract.
//!
//! Typed Client operations require an endpoint pinned to the original Provider.
//! Desktop authority remains the authenticated OS-user boundary; application IDs
//! identify session ownership within that boundary.
#![forbid(unsafe_code)]

mod api;
mod windows;
pub mod wire;

pub use api::*;
pub use windows::*;
pub use wire::{HandoffTicket, LeaseBinding};

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::protocol::SessionOperationId;

    pub fn prepare() -> PrepareUnderlay {
        let configuration: crate::vpn::ClientConfiguration =
            serde_json::from_value(serde_json::json!({
                "network": { "mtu": 1280, "ipv4": "10.44.0.2", "ipv6": null, "dns": ["1.1.1.1"] },
                "access": "internet_only",
                "expires_at_unix_seconds": 1,
                "dns_policy": "exit_only"
            }))
            .unwrap();
        PrepareUnderlay {
            operation_id: SessionOperationId {
                namespace: "0123456789abcdef0123456789abcdef".into(),
                sequence: 7,
            },
            provider_instance_id: "provider-test".into(),
            provider_generation: 3,
            account_id: "account-test".into(),
            session_id: "session-test".into(),
            peer_account_id: "peer-account-test".into(),
            peer_id: "peer-device-test".into(),
            config_digest: configuration.digest().unwrap(),
            configuration,
            attach_timeout_secs: 30,
        }
    }

    pub fn binding() -> LeaseBinding {
        let intent = prepare();
        LeaseBinding {
            provider_instance_id: intent.provider_instance_id,
            provider_generation: intent.provider_generation,
            account_id: intent.account_id,
            session_id: intent.session_id,
            owner_app_id: "vpn-test".into(),
            peer_account_id: intent.peer_account_id,
            peer_id: intent.peer_id,
            operation_id: intent.operation_id,
            lease_id: "lease-test".into(),
            underlay_epoch: 5,
            config_digest: intent.config_digest,
        }
    }

    pub fn query() -> UnderlayQuery {
        let binding = binding();
        UnderlayQuery {
            provider_instance_id: binding.provider_instance_id,
            provider_generation: binding.provider_generation,
            operation_id: binding.operation_id,
        }
    }

    pub fn retirement() -> RetireUnderlayOperationsThrough {
        let binding = binding();
        RetireUnderlayOperationsThrough {
            provider_instance_id: binding.provider_instance_id,
            provider_generation: binding.provider_generation,
            namespace: binding.operation_id.namespace,
            through: 7,
        }
    }

    pub fn retirement_query() -> UnderlayRetirementQuery {
        let retirement = retirement();
        UnderlayRetirementQuery {
            provider_instance_id: retirement.provider_instance_id,
            provider_generation: retirement.provider_generation,
            namespace: retirement.namespace,
        }
    }

    pub fn prepared() -> PreparedUnderlay {
        PreparedUnderlay {
            binding: binding(),
            listener_path: "/private/underlay-test.sock".into(),
            provider_uid: 1000,
            provider_pid: 42,
            ticket: HandoffTicket([137; 32]),
            attach_timeout_secs: 30,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{test_support::*, *};
    use crate::protocol::{Request, Response};
    use wire::{AllocatedPolicy, ControlPacket, decode_control, encode_control};

    #[test]
    fn requests_preserve_operation_id_inside_the_request_discriminator() {
        let request = Request::PrepareUnderlay { intent: prepare() };
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(value["operation"], "prepare_underlay");
        assert_eq!(value["intent"]["operation_id"]["sequence"], 7);
        assert!(value["intent"].get("operation").is_none());
        assert_eq!(serde_json::from_value::<Request>(value).unwrap(), request);

        let requests = [
            Request::GetUnderlayProviderIdentity,
            Request::BindUnderlayHelper {
                helper: BindUnderlayHelper {
                    binding: binding(),
                    retained_child_pid: 42,
                },
            },
            Request::GetUnderlayStatus { query: query() },
            Request::StopUnderlay { binding: binding() },
            Request::RetireUnderlayOperationsThrough {
                retirement: retirement(),
            },
            Request::GetUnderlayRetiredThrough {
                query: retirement_query(),
            },
        ];
        for request in requests {
            let bytes = serde_json::to_vec(&request).unwrap();
            assert_eq!(serde_json::from_slice::<Request>(&bytes).unwrap(), request);
        }
    }

    #[test]
    fn owned_link_messages_bind_the_exact_interface_and_reject_unknown_fields() {
        let policy = AllocatedPolicy {
            transport_mark: 0x12001,
            route_table: 42001,
            rule_priority: 12001,
        };
        let packets = [
            ControlPacket::OwnedClientLink {
                binding: binding(),
                policy,
                ifindex: 17,
                name: "cenvpn17".into(),
            },
            ControlPacket::OwnedClientLinkAccepted {
                binding: binding(),
                policy,
                ifindex: 17,
                name: "cenvpn17".into(),
            },
            ControlPacket::OwnedClientLinkRejected {
                binding: binding(),
                policy,
                ifindex: 17,
                name: "cenvpn17".into(),
            },
        ];
        for packet in packets {
            let frame = encode_control(&packet).unwrap();
            assert_eq!(decode_control(&frame).unwrap(), packet);
            let mut trailing = frame;
            trailing.push(0);
            assert!(decode_control(&trailing).is_err());
            let mut value = serde_json::to_value(&packet).unwrap();
            value["claimed_uid"] = serde_json::json!(0);
            assert!(serde_json::from_value::<ControlPacket>(value).is_err());
        }
        let oversized = ControlPacket::OwnedClientLink {
            binding: binding(),
            policy,
            ifindex: 17,
            name: "x".repeat(wire::MAX_CONTROL_BYTES),
        };
        assert!(encode_control(&oversized).is_err());
    }

    #[test]
    fn prepared_response_round_trip_keeps_the_ticket_out_of_debug_output() {
        let response = Response::UnderlayPrepared(prepared());
        let bytes = serde_json::to_vec(&response).unwrap();
        assert_eq!(
            serde_json::from_slice::<Response>(&bytes).unwrap(),
            response
        );
        let diagnostic = format!("{response:?}");
        assert!(diagnostic.contains("REDACTED"));
        assert!(!diagnostic.contains("137"));
    }
}
