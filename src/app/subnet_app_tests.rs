use super::*;

fn incoming_state() -> State<&'static str> {
    let mut state = state();
    let ticket = state.begin_refresh(&state.stamp()).unwrap();
    state.refreshed(
        ticket,
        Ok(Availability::Configured {
            prefixes: vec![],
            review_available: true,
            local_publication: true,
            incoming: vec![IncomingRequest {
                session: "original-request".into(),
                prefix: "192.168.30.0/24".into(),
                expires_at: "tomorrow".into(),
            }],
        }),
    );
    state
}
fn incoming_review(state: &mut State<&'static str>) -> Stamp {
    let action = Action::ReviewIncoming(state.stamp(), "original-request".into());
    let stamp = state.begin_review(&action).unwrap();
    state.reviewed(
        &stamp,
        Ok((
            "original-incoming-review",
            ReviewText {
                kind: ReviewKind::Decline { applied: false },
                title: "Review incoming subnet request".into(),
                details: vec![],
                confirm: "Decline request".into(),
            },
        )),
    );
    stamp
}

#[test]
fn incoming_review_requires_current_selected_request_and_cancel_never_enters_decision() {
    let mut state = incoming_state();
    let mut foreign = state.stamp();
    foreign.context.provider_generation += 1;
    assert!(
        state
            .begin_review(&Action::ReviewIncoming(foreign, "original-request".into()))
            .is_none()
    );
    assert!(
        state
            .begin_review(&Action::ReviewIncoming(
                state.stamp(),
                "other-request".into()
            ))
            .is_none()
    );
    state.stale = true;
    assert!(
        state
            .begin_review(&Action::ReviewIncoming(
                state.stamp(),
                "original-request".into()
            ))
            .is_none()
    );
    state.stale = false;
    let action = Action::ReviewIncoming(state.stamp(), "original-request".into());
    let pending = state.begin_review(&action).unwrap();
    state.cancel_review(&pending);
    assert!(!state.quiescent(), "read-only task delivery remains owed");
    state.reviewed(
        &pending,
        Ok((
            "late-read-only-review",
            ReviewText {
                kind: ReviewKind::Decline { applied: false },
                title: "Late request".into(),
                details: vec![],
                confirm: "Decline request".into(),
            },
        )),
    );
    assert!(state.quiescent());
    assert!(state.review.is_none() && state.operation.is_none() && state.last_outcome.is_none());
}

#[test]
fn incoming_decline_keeps_owner_and_delivery_debt_through_retirement() {
    let mut state = incoming_state();
    let review = incoming_review(&mut state);
    let (original, capability) = state.confirm(&review).unwrap();
    assert_eq!(capability, "original-incoming-review");
    assert!(
        state.confirm(&review).is_none(),
        "decision cannot be replayed"
    );
    assert_eq!(state.retire(), Some(original.clone()));
    assert_eq!(
        state.original_review(&original),
        Some(&"original-incoming-review")
    );
    assert!(state.begin_join(&original));
    state.joined(&original, Ok(Completion::default()));
    assert!(
        !state.quiescent(),
        "whole worker join does not erase original decision delivery"
    );
    assert_eq!(
        state.last_outcome.as_ref().unwrap().kind,
        ReviewKind::Decline { applied: false }
    );
    let mut foreign = original.clone();
    foreign.context.account = "other-account".into();
    state.confirmation_returned(&foreign, Ok(()));
    assert_eq!(
        state.last_outcome.as_ref().unwrap().kind,
        ReviewKind::Decline { applied: false }
    );
    state.confirmation_returned(&original, Ok(()));
    assert!(state.quiescent());
    assert_eq!(
        state.last_outcome.as_ref().unwrap().kind,
        ReviewKind::Decline { applied: true }
    );
}

#[test]
fn incoming_decline_not_entered_or_failed_never_reports_confirmed_rejection() {
    let mut state = incoming_state();
    let review = incoming_review(&mut state);
    let (original, _) = state.confirm(&review).unwrap();
    state.confirmation_returned(&original, Err("decision canceled before enrollment".into()));
    state.not_entered(&original, Completion::default());
    assert!(state.quiescent());
    let outcome = state.last_outcome.as_ref().unwrap();
    assert_eq!(outcome.kind, ReviewKind::Decline { applied: false });
    assert_eq!(
        outcome.operation_error.as_deref(),
        Some("decision canceled before enrollment")
    );
}

#[test]
fn negotiated_without_native_is_not_presented_as_still_negotiating_or_enabled() {
    assert_eq!(
        Phase::NegotiatedNoNative.label(),
        "Session negotiated; router forwarding is unavailable"
    );
    assert_ne!(
        Phase::NegotiatedNoNative.label(),
        Phase::Negotiating.label()
    );
    assert_ne!(
        Phase::NegotiatedNoNative.label(),
        Phase::EnabledReceipt.label()
    );
}

fn state() -> State<&'static str> {
    State::new(Context {
        account: "account-a".into(),
        provider_generation: 7,
        router: "router-b".into(),
    })
}
fn configured(state: &mut State<&'static str>, supported: bool) {
    let poll = state.begin_refresh(&state.stamp()).unwrap();
    state.refreshed(
        poll,
        Ok(Availability::Configured {
            prefixes: vec![Prefix {
                canonical: "192.168.30.0/24".into(),
                expires_at: "tomorrow".into(),
            }],
            review_available: supported,
            incoming: vec![],
            local_publication: false,
        }),
    );
}
fn reviewed(state: &mut State<&'static str>, kind: ReviewKind) -> Stamp {
    let action = match kind {
        ReviewKind::Setup => {
            state.availability = Availability::Unconfigured;
            Action::ReviewSetup(state.stamp())
        }
        ReviewKind::Connection | ReviewKind::Decline { .. } => {
            configured(state, true);
            Action::ReviewPrefix(state.stamp(), "192.168.30.0/24".into())
        }
    };
    let stamp = state.begin_review(&action).unwrap();
    state.reviewed(
        &stamp,
        Ok((
            "opaque-original-review",
            ReviewText {
                kind,
                title: "Selected subnet".into(),
                details: vec!["192.168.30.0/24".into()],
                confirm: "Confirm".into(),
            },
        )),
    );
    stamp
}
fn started(state: &mut State<&'static str>) -> Stamp {
    let stamp = reviewed(state, ReviewKind::Connection);
    let (stamp, original) = state.confirm(&stamp).unwrap();
    assert_eq!(original, "opaque-original-review");
    state.confirmation_returned(&stamp, Ok(()));
    stamp
}
fn observation(phase: Phase) -> Observation {
    Observation {
        router_notice: None,
        phase,
        operation_error: None,
        cleanup_error: None,
    }
}

#[test]
fn initial_loading_and_refresh_never_create_an_operation() {
    let mut s = state();
    assert_eq!(s.availability, Availability::Loading);
    assert!(s.operation.is_none());
    let key = s.focus_key("refresh");
    configured(&mut s, true);
    assert!(s.operation.is_none());
    assert!(s.review.is_none());
    assert_eq!(key, s.focus_key("refresh"));
}

#[test]
fn unavailable_review_and_unknown_prefix_do_not_mint_reviews() {
    let mut s = state();
    configured(&mut s, false);
    assert!(
        s.begin_review(&Action::ReviewPrefix(s.stamp(), "192.168.30.0/24".into()))
            .is_none()
    );
    configured(&mut s, true);
    assert!(
        s.begin_review(&Action::ReviewPrefix(s.stamp(), "0.0.0.0/0".into()))
            .is_none()
    );
    assert!(s.operation.is_none());
}

#[test]
fn prior_provider_poll_collision_cannot_clear_or_update_new_context() {
    let mut old = state();
    let old_poll = old.begin_refresh(&old.stamp()).unwrap();
    let mut new = state();
    new.context.provider_generation += 1;
    let new_poll = new.begin_refresh(&new.stamp()).unwrap();
    assert_eq!(old_poll.sequence, new_poll.sequence);
    new.refreshed(old_poll, Ok(Availability::Unconfigured));
    assert_eq!(new.availability, Availability::Loading);
    assert_eq!(new.pending_poll.as_ref(), Some(&new_poll));
    new.refreshed(
        new_poll,
        Ok(Availability::Unavailable("unavailable here".into())),
    );
    assert!(new.pending_poll.is_none());
    assert_eq!(
        new.availability,
        Availability::Unavailable("unavailable here".into())
    );
}

#[test]
fn joined_stop_before_confirm_return_retains_task_debt_and_cannot_restart() {
    let mut s = state();
    let stamp = reviewed(&mut s, ReviewKind::Connection);
    let (owned, _) = s.confirm(&stamp).unwrap();
    assert_eq!(s.original_review(&owned), Some(&"opaque-original-review"));
    assert_eq!(s.retire(), Some(owned.clone()));
    assert!(s.begin_join(&owned));
    s.joined(&owned, Ok(Completion::default()));
    assert!(!s.quiescent());
    assert!(s.operation.is_none());
    let mut wrong = owned.clone();
    wrong.context.provider_generation += 1;
    s.confirmation_returned(&wrong, Ok(()));
    assert!(!s.quiescent());
    s.confirmation_returned(&owned, Ok(()));
    assert!(s.quiescent());
    s.observe(&owned, observation(Phase::EnabledReceipt));
    assert!(s.operation.is_none());
}

#[test]
fn failed_refresh_marks_retained_information_stale_without_becoming_unconfigured() {
    let mut s = state();
    configured(&mut s, true);
    let before = s.availability.clone();
    let poll = s.begin_refresh(&s.stamp()).unwrap();
    s.refreshed(poll, Err("Provider read failed".into()));
    assert_eq!(s.availability, before);
    assert!(s.stale);
    assert!(s.operation.is_none());
}

#[test]
fn canceled_review_completion_cannot_restore_authority_and_is_drained() {
    let mut s = state();
    configured(&mut s, true);
    let stamp = s
        .begin_review(&Action::ReviewPrefix(s.stamp(), "192.168.30.0/24".into()))
        .unwrap();
    s.cancel_review(&stamp);
    assert!(!s.quiescent());
    s.reviewed(
        &stamp,
        Ok((
            "stale",
            ReviewText {
                kind: ReviewKind::Connection,
                title: "stale".into(),
                details: vec![],
                confirm: "Start".into(),
            },
        )),
    );
    assert!(s.review.is_none());
    assert!(s.confirm(&stamp).is_none());
    assert!(s.quiescent());
}

#[test]
fn stale_context_and_replayed_confirmation_cannot_start() {
    let mut s = state();
    let stamp = reviewed(&mut s, ReviewKind::Connection);
    let mut foreign = stamp.clone();
    foreign.context.provider_generation += 1;
    assert!(s.confirm(&foreign).is_none());
    assert!(s.confirm(&stamp).is_some());
    assert!(s.confirm(&stamp).is_none());
    assert_eq!(
        s.operation.as_ref().unwrap().observation.phase,
        Phase::Preparing
    );
}

#[test]
fn native_closed_and_empty_policy_do_not_complete_the_session() {
    let mut s = state();
    let owned = started(&mut s);
    s.observe(&owned, observation(Phase::NativeClosed));
    let poll = s.begin_refresh(&s.stamp()).unwrap();
    s.refreshed(
        poll,
        Ok(Availability::Configured {
            prefixes: vec![],
            review_available: false,
            incoming: vec![],
            local_publication: false,
        }),
    );
    assert!(!s.quiescent());
    assert_eq!(
        s.operation.as_ref().unwrap().observation.phase,
        Phase::NativeClosed
    );
    s.joined(&owned, Ok(Completion::default())); // No original join was entered.
    assert!(s.operation.is_some());
}

#[test]
fn stop_bypasses_pending_poll_and_failed_join_requires_original_retry() {
    let mut s = state();
    let owned = started(&mut s);
    let poll = s.begin_refresh(&s.stamp()).unwrap();
    let mut stale = owned.clone();
    stale.context.provider_generation += 1;
    assert!(!s.stop_allowed(&Action::Stop(stale)));
    let mut stale = owned.clone();
    stale.sequence += 1;
    assert!(!s.stop_allowed(&Action::RetryCleanup(stale)));
    assert!(!s.stop_allowed(&Action::Refresh(owned.clone())));
    assert!(
        !s.operation.as_ref().unwrap().stop_requested,
        "admission is read-only"
    );
    assert!(s.stop_allowed(&Action::Stop(owned.clone())));
    assert_eq!(s.request_stop(), Some(owned.clone()));
    assert!(s.begin_join(&owned));
    assert!(!s.begin_join(&owned));
    s.joined(&owned, Err("original session close unresolved".into()));
    s.refreshed(poll, Ok(Availability::Unconfigured));
    s.observe(&owned, observation(Phase::EnabledReceipt));
    assert_eq!(
        s.operation.as_ref().unwrap().observation.phase,
        Phase::CleanupPending
    );
    assert!(
        s.operation
            .as_ref()
            .unwrap()
            .observation
            .cleanup_error
            .is_some()
    );
    assert!(s.begin_review(&Action::ReviewSetup(s.stamp())).is_none());
    assert!(s.stop_allowed(&Action::RetryCleanup(owned.clone())));
    assert_eq!(s.request_stop(), Some(owned.clone()));
    assert!(s.begin_join(&owned));
    s.joined(&owned, Ok(Completion::default()));
    assert!(s.quiescent());
    assert!(!s.stop_allowed(&Action::Stop(owned)));
}

#[test]
fn retirement_retains_original_owner_and_waits_for_all_entered_work() {
    let mut s = state();
    let owned = started(&mut s);
    let poll = s.begin_refresh(&s.stamp()).unwrap();
    assert_eq!(s.retire(), Some(owned.clone()));
    assert!(!s.quiescent());
    assert!(s.begin_join(&owned));
    s.joined(&owned, Ok(Completion::default()));
    assert!(!s.quiescent());
    s.refreshed(poll, Ok(Availability::Unconfigured));
    assert!(s.quiescent());
    assert!(s.begin_refresh(&s.stamp()).is_none());
}

#[test]
fn setup_completion_never_becomes_a_connection_or_starts_after_retirement() {
    let mut s = state();
    let stamp = reviewed(&mut s, ReviewKind::Setup);
    let (owned, _) = s.confirm(&stamp).unwrap();
    assert_eq!(s.retire(), None);
    assert!(!s.quiescent());
    assert!(!s.begin_join(&owned));
    s.setup_completed(&owned, Ok(()));
    assert!(s.quiescent());
    assert_eq!(s.availability, Availability::Loading);
    assert!(s.begin_review(&Action::ReviewSetup(s.stamp())).is_none());
}

#[test]
fn failed_connection_history_survives_joined_cleanup_and_successful_refresh() {
    let mut s = state();
    let owned = started(&mut s);
    let mut failed = observation(Phase::Stopping);
    failed.operation_error = Some("router negotiation rejected".into());
    s.observe(&owned, failed);
    s.request_stop();
    assert!(s.begin_join(&owned));
    s.joined(&owned, Ok(Completion::default()));
    assert!(s.quiescent());
    configured(&mut s, true);
    assert_eq!(
        s.last_outcome.as_ref().unwrap().operation_error.as_deref(),
        Some("router negotiation rejected")
    );
    assert!(s.operation.is_none());
    assert!(s.error.is_none());
    let mut wrong = owned.clone();
    wrong.sequence += 1;
    s.dismiss_outcome(&wrong);
    assert!(s.last_outcome.is_some());
    s.dismiss_outcome(&owned);
    assert!(s.last_outcome.is_none());
}

#[test]
fn ordinary_stop_records_no_error_and_new_explicit_attempt_clears_history() {
    let mut s = state();
    let owned = started(&mut s);
    s.request_stop();
    assert!(s.begin_join(&owned));
    s.joined(&owned, Ok(Completion::default()));
    assert!(s.last_outcome.as_ref().unwrap().operation_error.is_none());
    let next_review = reviewed(&mut s, ReviewKind::Connection);
    assert!(s.last_outcome.is_some());
    assert!(s.confirm(&next_review).is_some());
    assert!(s.last_outcome.is_none());
}

#[test]
fn final_join_outcome_captures_failure_without_an_intermediate_poll() {
    let mut s = state();
    let review = reviewed(&mut s, ReviewKind::Connection);
    let (owned, _) = s.confirm(&review).unwrap();
    // Stop wins before the original confirmation Task returns. No error poll.
    s.request_stop();
    assert!(s.begin_join(&owned));
    s.joined(
        &owned,
        Ok(Completion {
            operation_error: Some("helper declined setup".into()),
        }),
    );
    assert!(!s.quiescent());
    assert!(s.operation.is_none());
    s.confirmation_returned(&owned, Ok(()));
    configured(&mut s, true);
    assert!(s.quiescent());
    assert_eq!(
        s.last_outcome.as_ref().unwrap().operation_error.as_deref(),
        Some("helper declined setup")
    );
}

#[test]
fn late_exact_confirmation_failure_updates_history_without_recreating_owner() {
    let mut s = state();
    let review = reviewed(&mut s, ReviewKind::Connection);
    let (owned, _) = s.confirm(&review).unwrap();
    s.request_stop();
    assert!(s.begin_join(&owned));
    s.joined(&owned, Ok(Completion::default()));
    let mut foreign = owned.clone();
    s.dismiss_outcome(&owned);
    assert!(s.last_outcome.is_some());
    foreign.context.provider_generation += 1;
    s.confirmation_returned(&foreign, Err("foreign failure".into()));
    assert!(!s.quiescent());
    assert!(s.last_outcome.as_ref().unwrap().operation_error.is_none());
    s.confirmation_returned(&owned, Err("original confirmation rejected".into()));
    configured(&mut s, true);
    assert!(s.quiescent());
    assert!(s.operation.is_none());
    assert_eq!(
        s.last_outcome.as_ref().unwrap().operation_error.as_deref(),
        Some("original confirmation rejected")
    );
}

#[test]
fn exact_not_entered_receipt_cannot_discard_an_undelivered_confirmation() {
    let mut s = state();
    let review = reviewed(&mut s, ReviewKind::Connection);
    let (owned, _) = s.confirm(&review).unwrap();
    s.not_entered(&owned, Completion::default());
    assert!(s.operation.is_some());
    s.confirmation_returned(&owned, Err("setup admission rejected".into()));
    assert!(!s.quiescent());
    s.not_entered(
        &owned,
        Completion {
            operation_error: Some("setup admission rejected".into()),
        },
    );
    assert!(s.quiescent());
    assert_eq!(
        s.last_outcome.as_ref().unwrap().operation_error.as_deref(),
        Some("setup admission rejected")
    );
}

#[test]
fn capacity_notice_is_owner_bound_nonterminal_and_clears_without_restarting() {
    let mut state = state();
    let stamp = started(&mut state);
    let mut observed = observation(Phase::EnabledReceipt);
    observed.router_notice = Some("New subnet connections are paused".into());
    let mut foreign = stamp.clone();
    foreign.context.provider_generation += 1;
    state.observe(&foreign, observed.clone());
    assert!(
        state
            .operation
            .as_ref()
            .unwrap()
            .observation
            .router_notice
            .is_none()
    );
    state.observe(&stamp, observed.clone());
    let owned = state.operation.as_ref().unwrap();
    assert_eq!(owned.observation.router_notice, observed.router_notice);
    assert_eq!(owned.observation.phase, Phase::EnabledReceipt);
    assert!(!owned.stop_requested && owned.observation.operation_error.is_none());
    state.observe(&stamp, observation(Phase::EnabledReceipt));
    assert!(
        state
            .operation
            .as_ref()
            .unwrap()
            .observation
            .router_notice
            .is_none()
    );
    state.observe(&stamp, observed.clone());
    assert_eq!(state.request_stop(), Some(stamp.clone()));
    state.observe(&stamp, observed);
    let owned = state.operation.as_ref().unwrap();
    assert_eq!(owned.observation.phase, Phase::Stopping);
    assert!(owned.observation.router_notice.is_none());
}

#[test]
fn incoming_access_requires_exact_request_and_retains_owner_through_stop_join() {
    let mut state = incoming_state();
    let mut stale = state.stamp();
    stale.context.provider_generation += 1;
    assert!(
        state
            .begin_review(&Action::ReviewIncomingAccess(
                stale,
                "original-request".into()
            ))
            .is_none()
    );
    assert!(
        state
            .begin_review(&Action::ReviewIncomingAccess(
                state.stamp(),
                "other-request".into()
            ))
            .is_none()
    );
    state.stale = true;
    assert!(
        state
            .begin_review(&Action::ReviewIncomingAccess(
                state.stamp(),
                "original-request".into()
            ))
            .is_none()
    );
    state.stale = false;
    let first = state
        .begin_review(&Action::ReviewIncomingAccess(
            state.stamp(),
            "original-request".into(),
        ))
        .unwrap();
    state.cancel_review(&first);
    state.reviewed(
        &first,
        Ok((
            "cancelled",
            ReviewText {
                kind: ReviewKind::Connection,
                title: "Allow subnet".into(),
                details: vec![],
                confirm: "Accept request".into(),
            },
        )),
    );
    assert!(state.quiescent());
    assert!(state.review.is_none());
    assert!(state.operation.is_none());
    let reviewed = state
        .begin_review(&Action::ReviewIncomingAccess(
            state.stamp(),
            "original-request".into(),
        ))
        .unwrap();
    state.reviewed(
        &reviewed,
        Ok((
            "original-accept",
            ReviewText {
                kind: ReviewKind::Connection,
                title: "Allow subnet".into(),
                details: vec![],
                confirm: "Accept request".into(),
            },
        )),
    );
    let (original, capability) = state.confirm(&reviewed).unwrap();
    assert_eq!(capability, "original-accept");
    assert!(
        state
            .begin_review(&Action::ReviewIncomingAccess(
                state.stamp(),
                "original-request".into()
            ))
            .is_none()
    );
    assert_eq!(state.request_stop(), Some(original.clone()));
    assert_eq!(state.original_review(&original), Some(&"original-accept"));
    state.confirmation_returned(&original, Ok(()));
    assert!(!state.quiescent());
    assert!(state.begin_join(&original));
    state.joined(&original, Err("Original cleanup remains pending".into()));
    assert!(!state.quiescent());
    assert!(
        state
            .begin_review(&Action::ReviewIncomingAccess(
                state.stamp(),
                "original-request".into()
            ))
            .is_none()
    );
    assert!(state.begin_join(&original));
    state.joined(&original, Ok(Completion::default()));
    assert!(state.quiescent());
    assert_eq!(
        state.last_outcome.as_ref().unwrap().kind,
        ReviewKind::Connection
    );
}
