use super::*;
use futures::StreamExt;

#[test]
fn normal_folder_poll_keeps_explicitly_sampled_device_rows() {
    let mut state = query_panel_fixture(QueryPanelFixture::Together, false);
    let set = state.snapshot.as_ref().unwrap().sets[0].clone();
    let context = state.context.clone().unwrap();
    let devices = state
        .completed_queries
        .listed(&context, &set)
        .unwrap()
        .to_vec();
    let samples = |queries: &Queries| {
        queries
            .observations
            .iter()
            .map(|peer| (peer.target.clone(), peer.status.received()))
            .collect::<Vec<_>>()
    };
    let before = samples(&state.completed_queries);
    assert_eq!(before.len(), 2);
    let task = super::super::update(&mut state, Message::Tick);
    assert!(task.units() > 0);
    assert_eq!(
        state.pending.as_ref().unwrap().background,
        Some(BackgroundOperation::Poll)
    );
    assert_eq!(
        state.completed_queries.listed(&context, &set),
        Some(devices.as_slice())
    );
    assert_eq!(samples(&state.completed_queries), before);
}

async fn next_message(task: Task<Message>) -> Message {
    let mut stream = iced_runtime::task::into_stream(task).expect("one query to schedule");
    let Some(iced_runtime::Action::Output(message)) = stream.next().await else {
        panic!("expected a Files message")
    };
    assert!(stream.next().await.is_none());
    message
}

fn finish_local(state: &mut State, completion: Completion, snapshot: Snapshot) -> Task<Message> {
    let ticket = state.pending.as_ref().unwrap().ticket.clone();
    super::super::update(
        state,
        Message::Completed(
            ticket,
            Ok(Outcome {
                snapshot,
                completion,
                notice: None,
                error: None,
                refresh_failed: false,
                sync_runs: Vec::new(),
            }),
        ),
    )
}

#[tokio::test]
async fn settled_sync_rechecks_open_folder_but_hidden_or_replaced_interest_cannot_restart() {
    for disposition in ["open", "leave", "collapse", "replace", "account"] {
        let mut state = query_panel_fixture(QueryPanelFixture::Together, false);
        let mut snapshot = state.snapshot.clone().unwrap();
        let initial = snapshot.sets[0].clone();
        let _ = super::super::update(&mut state, Message::Tick);
        let _ = finish_local(&mut state, Completion::Poll, snapshot.clone());
        assert_eq!(
            state.pending.as_ref().unwrap().background,
            Some(BackgroundOperation::Sync)
        );
        if disposition == "leave" {
            leave_device_reports(&mut state);
        }
        if disposition == "replace" {
            snapshot.sets[0].local_root.push("replacement");
        }
        snapshot.sets[0].last_sync_ms = Some(321);
        let task = finish_local(&mut state, Completion::Refresh, snapshot.clone());
        if matches!(disposition, "leave" | "replace") {
            assert_eq!(task.units(), 0);
            assert!(state.completed_queries.interest.is_none());
            continue;
        }
        let message = next_message(task).await;
        let Message::CompletedViews(QueryMessage::Refresh(_, Action::Devices(expected))) = &message
        else {
            panic!("sync settlement must relist the devices before it checks any peer")
        };
        assert_eq!(expected, &snapshot.sets[0]);
        assert_ne!(expected, &initial);
        if disposition == "collapse" {
            let _ =
                super::super::update(&mut state, Message::ToggleFolderDetails(expected.clone()));
        } else if disposition == "account" {
            let mut replacement = state.context.clone().unwrap();
            replacement.generation += 1;
            let _ = set_context(&mut state, Some(replacement));
        }
        // The renderer fixture owns no live native transport. Even the unhidden
        // case must revalidate its original binding before dispatching the query.
        let stale = super::super::update(&mut state, message);
        assert_eq!(stale.units(), 0);
        assert!(state.completed_queries.joined());
        assert!(state.completed_queries.interest.is_none());
    }
}

#[tokio::test]
async fn refreshed_device_list_checks_only_the_requested_connection_generation() {
    for same_connection in [true, false] {
        let mut state = query_panel_fixture(QueryPanelFixture::Together, false);
        let (mut listing, _) = state.completed_queries.shown.clone().unwrap();
        let set = listing.action.set().clone();
        let Action::Check(_, requested) = &listing.action else {
            panic!("fixture last checked peer")
        };
        let mut advertised = requested.clone();
        if !same_connection {
            advertised.generation += 1;
        }
        let other = PeerManagedRunTarget {
            device_id: "9".repeat(64),
            ..advertised.clone()
        };
        let binding = listing.binding.clone();
        listing.action = Action::Devices(set.clone());
        state.completed_queries.automatic = true;
        let task = settle(
            &mut state,
            listing,
            QueryResult::Devices(vec![other, advertised.clone()]),
            Some((&binding, false)),
            true,
        );
        if same_connection {
            let Message::CompletedViews(QueryMessage::Refresh(_, Action::Check(folder, next))) =
                next_message(task).await
            else {
                panic!("expected a single authorized recheck")
            };
            assert_eq!(folder, set);
            assert_eq!(next, advertised);
        } else {
            assert_eq!(
                task.units(),
                0,
                "a replacement generation requires an explicit check"
            );
            assert!(state.completed_queries.observations.is_empty());
        }
    }
}

#[test]
fn leaving_during_automatic_read_drains_original_ticket_and_ignores_its_reply() {
    let mut state = query_panel_fixture(QueryPanelFixture::Together, false);
    let (mut ticket, result) = state.completed_queries.shown.clone().unwrap();
    ticket.sequence = state.completed_queries.revision;
    state.completed_queries.automatic = true;
    let (cancel, stopped) = tokio::sync::watch::channel(false);
    state.completed_queries.start(ticket.clone(), cancel);
    leave_device_reports(&mut state);
    assert!(*stopped.borrow());
    assert!(
        !is_quiescent(&state),
        "the original request still owns its reply"
    );
    let late = super::super::update(
        &mut state,
        Message::CompletedViews(QueryMessage::Finished(Box::new(ticket), result)),
    );
    assert_eq!(late.units(), 0);
    assert!(is_quiescent(&state));
    assert!(state.completed_queries.devices.is_none());
    assert!(state.completed_queries.observations.is_empty());
    assert!(state.completed_queries.shown.is_none());
}

#[tokio::test]
async fn one_refresh_visits_each_previously_checked_peer_and_keeps_other_receipt_times() {
    let mut state = query_panel_fixture(QueryPanelFixture::Together, false);
    let (recent, result) = state.completed_queries.shown.clone().unwrap();
    let QueryResult::Compared {
        check,
        received,
        lifetime,
    } = result
    else {
        panic!("fixture report")
    };
    let set = recent.action.set().clone();
    let first = state.completed_queries.observations[0].target.clone();
    let mut explicit = recent.clone();
    explicit.action = Action::Check(set.clone(), first.clone());
    let mut first_check = (*check).clone();
    first_check.report.target = first.clone();
    state
        .completed_queries
        .start(explicit.clone(), tokio::sync::watch::channel(false).0);
    state.completed_queries.pending.take();
    state.completed_queries.finish(
        explicit,
        QueryResult::Compared {
            check: Box::new(first_check.clone()),
            received,
            lifetime: lifetime.clone(),
        },
    );
    let second = check.report.target.clone();
    let mut list = recent.clone();
    list.action = Action::Devices(set.clone());
    let binding = recent.binding.clone();
    state.completed_queries.automatic = true;
    let fresh = |report| QueryResult::Compared {
        check: Box::new(report),
        received: Instant::now(),
        lifetime: None,
    };
    let task = settle(
        &mut state,
        list,
        QueryResult::Devices(vec![first.clone(), second.clone()]),
        Some((&binding, false)),
        true,
    );
    let Message::CompletedViews(QueryMessage::Refresh(_, Action::Check(_, peer))) =
        next_message(task).await
    else {
        panic!("first queued check")
    };
    assert_eq!(peer, second);
    assert!(
        state
            .completed_queries
            .observations
            .iter()
            .all(|sample| sample.status.received() == received)
    );
    let task = settle(
        &mut state,
        recent.clone(),
        fresh((*check).clone()),
        Some((&binding, false)),
        true,
    );
    let Message::CompletedViews(QueryMessage::Refresh(_, Action::Check(_, peer))) =
        next_message(task).await
    else {
        panic!("second queued check")
    };
    assert_eq!(peer, first);
    assert_eq!(
        state
            .completed_queries
            .observations
            .iter()
            .find(|sample| sample.target == first)
            .unwrap()
            .status
            .received(),
        received
    );
    let mut ticket = recent;
    ticket.action = Action::Check(set, first);
    let done = settle(
        &mut state,
        ticket,
        fresh(first_check),
        Some((&binding, false)),
        true,
    );
    assert_eq!(done.units(), 0);
    assert_eq!(state.completed_queries.observations.len(), 2);
}

#[test]
fn sync_metadata_keeps_old_display_but_a_waiting_click_requires_a_fresh_same_generation_listing() {
    let mut state = query_panel_fixture(QueryPanelFixture::Together, false);
    let (mut request, _) = state.completed_queries.shown.clone().unwrap();
    let mut latest = request.action.set().clone();
    latest.last_sync_ms = Some(1234);
    let old = request.action.set().clone();
    let user_choice = state.completed_queries.observations[0].target.clone();
    request.action = Action::Check(old, user_choice.clone());
    state.completed_queries.manual_next = Some(request.clone());
    let received = state.completed_queries.observations[0].status.received();
    state.completed_queries.pause_for_sync();
    let context = &request.context;
    let binding = &request.binding;
    let queries = &mut state.completed_queries;
    assert!(
        queries
            .display_list(context, &latest, Some(binding))
            .is_some()
    );
    assert_eq!(queries.observations[0].status.received(), received);
    assert!(
        queries
            .rebound_manual(request.clone(), &latest, Some(binding))
            .is_none()
    );
    let mut replacement = binding.clone();
    replacement.attachment_incarnation.push('1');
    assert!(
        queries
            .display_list(context, &latest, Some(&replacement))
            .is_none()
    );
    let mut list = request.clone();
    list.action = Action::Devices(latest.clone());
    queries.automatic = true;
    queries.finish(
        list.clone(),
        QueryResult::Devices(vec![user_choice.clone()]),
    );
    let queued = queries
        .manual_next
        .take()
        .expect("retain explicit click through local work");
    assert_eq!(
        queries.rebound_manual(queued.clone(), &latest, Some(binding)),
        Some(Action::Check(latest.clone(), user_choice.clone()))
    );
    assert!(
        queries
            .rebound_manual(queued.clone(), &latest, Some(&replacement))
            .is_none()
    );
    let mut newer = user_choice;
    newer.generation += 1;
    queries.finish(list, QueryResult::Devices(vec![newer]));
    assert!(
        queries
            .rebound_manual(queued, &latest, Some(binding))
            .is_none()
    );
}
