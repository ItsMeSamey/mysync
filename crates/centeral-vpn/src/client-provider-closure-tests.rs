//! Source-only completion aggregation regressions. No Provider receipt is minted here.
//! The client module separately tests its private ReleasedUnderlayProof constructor/binding.
use super::*;

#[test]
fn packet_eof_and_child_exit_are_not_network_or_terminal_evidence() {
    let mut state = Progress {
        child_joined: true,
        child_success: true,
        error: Some("original packet EOF".into()),
        ..Progress::default()
    };
    assert!(!network_closure_observed(&state));
    assert!(completed_route(&state, true).is_none());
    state.network_closed = true;
    assert!(network_closure_observed(&state));
    assert!(completed_route(&state, true).is_none());
}

#[test]
fn provider_closure_still_requires_actual_child_and_frontend_joins() {
    // This flag models the aggregation result after accept_provider_closure has checked a
    // sealed proof. It is not a constructor for that proof or a claim of executed cleanup.
    let mut state = Progress {
        provider_closed: true,
        ..Progress::default()
    };
    assert!(network_closure_observed(&state));
    assert!(completed_route(&state, false).is_none());
    assert!(completed_route(&state, true).is_none());
    state.child_joined = true;
    assert!(completed_route(&state, false).is_none());
    assert!(completed_route(&state, true).is_some_and(|closure| closure.complete()));
    assert!(
        !state.network_closed && !state.closed,
        "Lost CVIP receipts must remain absent"
    );
}

#[test]
fn cleanup_completion_preserves_packet_and_nonzero_exit_failure() {
    let state = Progress {
        provider_closed: true,
        child_joined: true,
        child_success: false,
        error: Some("original packet read failed before helper exit 1".into()),
        ..Progress::default()
    };
    let original = state.clone();
    assert!(completed_route(&state, true).is_some_and(|closure| closure.complete()));
    assert_eq!(state, original);
    assert!(!state.child_success);
    assert!(state.error.is_some());
}

#[test]
fn original_cvip_receipts_also_require_both_real_joins() {
    let mut state = Progress {
        network_closed: true,
        closed: true,
        child_success: true,
        ..Progress::default()
    };
    assert!(completed_route(&state, true).is_none());
    state.child_joined = true;
    assert!(completed_route(&state, false).is_none());
    assert!(completed_route(&state, true).is_some_and(|closure| closure.complete()));
    assert!(!state.provider_closed);
}
