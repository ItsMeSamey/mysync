//! Pure receipt-binding regressions; these do not create a Provider or helper.
use super::*;
use centeral_sdk::underlay::{LeaseBinding, UnderlayPhase, UnderlayStatus};

fn binding() -> LeaseBinding {
    LeaseBinding {
        provider_instance_id: "provider-original".into(),
        provider_generation: 7,
        account_id: "aa".repeat(32),
        session_id: "original-session".into(),
        owner_app_id: "com.smallthingz.centeral.network.qa".into(),
        peer_account_id: "bb".repeat(32),
        peer_id: "exit-device".into(),
        operation_id: SessionOperationId {
            namespace: "cc".repeat(16),
            sequence: 3,
        },
        lease_id: "dd".repeat(16),
        underlay_epoch: 5,
        config_digest: "ee".repeat(32),
    }
}
fn receipt() -> ReleasedUnderlayProof {
    ReleasedUnderlayProof {
        status: UnderlayStatus {
            binding: binding(),
            phase: UnderlayPhase::Closed,
            coverage_revision: 4,
            helper_bound: true,
            cleanup_pending: false,
            diagnostics: Vec::new(),
        },
    }
}
#[test]
fn terminal_receipt_requires_every_original_binding_field() {
    let proof = receipt();
    let original = binding();
    assert!(proof.valid_for(&original));
    let mut changed = Vec::new();
    macro_rules! differing {
        ($field:ident, $value:expr) => {{
            let mut value = original.clone();
            value.$field = $value;
            changed.push(value);
        }};
    }
    differing!(provider_instance_id, "replacement-provider".into());
    differing!(provider_generation, original.provider_generation + 1);
    differing!(account_id, "ff".repeat(32));
    differing!(session_id, "other-session".into());
    differing!(owner_app_id, "other-app".into());
    differing!(peer_account_id, "11".repeat(32));
    differing!(peer_id, "other-device".into());
    differing!(
        operation_id,
        SessionOperationId {
            namespace: original.operation_id.namespace.clone(),
            sequence: 4
        }
    );
    differing!(
        operation_id,
        SessionOperationId {
            namespace: "12".repeat(16),
            sequence: 3
        }
    );
    differing!(lease_id, "22".repeat(16));
    differing!(underlay_epoch, original.underlay_epoch + 1);
    differing!(config_digest, "33".repeat(32));
    for value in changed {
        assert!(!proof.valid_for(&value));
    }
}
#[test]
fn unfinished_or_pending_status_is_never_a_terminal_receipt() {
    for phase in [
        UnderlayPhase::Preparing,
        UnderlayPhase::WaitingForHelper,
        UnderlayPhase::Protecting,
        UnderlayPhase::Ready,
        UnderlayPhase::Suspended,
        UnderlayPhase::Revoked,
        UnderlayPhase::Closing,
        UnderlayPhase::CleanupPending,
    ] {
        let mut proof = receipt();
        proof.status.phase = phase;
        assert!(!proof.valid_for(&binding()));
    }
    let mut proof = receipt();
    proof.status.cleanup_pending = true;
    assert!(!proof.valid_for(&binding()));
    proof.status.cleanup_pending = false;
    proof.status.diagnostics.push("packet_channel_lost".into());
    // Historical failure is retained separately from actual joined resource closure.
    assert!(proof.valid_for(&binding()));
}
#[test]
fn failed_prestart_consumption_does_not_invent_explicit_disable() {
    let (user_tx, user) = watch::channel(false);
    let (_owner_tx, owner) = watch::channel(None);
    let (_exclusion_tx, exclusion) = watch::channel(false);
    let original = StopContext {
        user,
        owner,
        exclusion,
    };
    let forced = original.before_start_failure();
    assert_eq!(original.reason(), None);
    assert!(forced.requested());
    assert_eq!(forced.reason(), Some(DisconnectIntent::TransportLost));
    user_tx.send_replace(true);
    assert_eq!(forced.reason(), Some(DisconnectIntent::DisableRequested));
}
