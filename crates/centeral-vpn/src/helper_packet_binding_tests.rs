//! Source-only identity regression; no TUN, proof constructor or runtime authority is fabricated.
use super::*;
use crate::underlay_wire::AllocatedPolicy;
use centeral_sdk::protocol::SessionOperationId;

fn offer() -> AllocatedClientPolicy {
    AllocatedClientPolicy {
        allocation_id: [7; 16],
        binding: LeaseBinding {
            provider_instance_id: "original-provider".into(),
            provider_generation: 1,
            account_id: "a".repeat(64),
            session_id: "original-session".into(),
            owner_app_id: "com.smallthingz.centeral.network.qa".into(),
            peer_account_id: "b".repeat(64),
            peer_id: "original-peer".into(),
            operation_id: SessionOperationId {
                namespace: "c".repeat(32),
                sequence: 1,
            },
            lease_id: "original-lease".into(),
            underlay_epoch: 1,
            config_digest: "d".repeat(64),
        },
        policy: AllocatedPolicy {
            transport_mark: 11,
            route_table: 12,
            rule_priority: 13,
        },
        expires_at_unix_seconds: u64::MAX,
    }
}

#[test]
fn suspended_receipt_guard_rejects_other_allocations_and_original_binding_changes() {
    let original = offer();
    let joined_owner = PacketBinding {
        binding: original.binding.clone(),
        allocation_id: original.allocation_id,
    };
    assert!(same_allocation(&joined_owner, &original));
    let mut other = original.clone();
    other.allocation_id[0] ^= 1;
    assert!(!same_allocation(&joined_owner, &other));
    let mut variants = Vec::new();
    let mut other = original.clone();
    other.binding.provider_generation += 1;
    variants.push(other);
    let mut other = original.clone();
    other.binding.account_id = "e".repeat(64);
    variants.push(other);
    let mut other = original.clone();
    other.binding.session_id.push_str("-replacement");
    variants.push(other);
    let mut other = original.clone();
    other.binding.peer_id.push_str("-replacement");
    variants.push(other);
    let mut other = original.clone();
    other.binding.operation_id.sequence += 1;
    variants.push(other);
    let mut other = original.clone();
    other.binding.lease_id.push_str("-replacement");
    variants.push(other);
    let mut other = original.clone();
    other.binding.underlay_epoch += 1;
    variants.push(other);
    let mut other = original.clone();
    other.binding.config_digest = "f".repeat(64);
    variants.push(other);
    for other in variants {
        assert!(other.binding.is_valid());
        assert!(!same_allocation(&joined_owner, &other));
    }
}
