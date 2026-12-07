//! Explicit file-sending semantics bound to the current provider and view state.
//! Queued targets contain public action identities, never paths, file bytes or engines.
use super::*;
use crate::app::semantics::{self, Accessibility, Metadata, Target};
use iced_winit::accessibility::{GroupRole, TextRole};

fn account(context: Option<&Context>) -> Option<(String, u64)> {
    context.map(|context| (context.account_id.clone(), context.generation))
}

#[derive(Clone, Debug)]
pub struct SemanticTarget {
    account: Option<(String, u64)>,
    epoch: u64,
    revision: u64,
    action: Action,
}

#[derive(PartialEq, Eq)]
struct TransferAdmission {
    id: String,
    name: String,
    peer: String,
    identity: Option<core::PeerIdentity>,
    size: u64,
    incoming: bool,
    locally_settled: bool,
    phase: Phase,
    destination: Option<PathBuf>,
}

// Compare only during reduction. Byte progress and progress prose must not revoke
// a currently focused Cancel button on every worker tick.
#[derive(PartialEq, Eq)]
pub(super) struct AdmissionState {
    desired: Option<(String, u64)>,
    current: Option<(String, u64)>,
    epoch: u64,
    ready: bool,
    retiring: bool,
    connected: bool,
    pending: Option<Job>,
    retry: bool,
    orphaned: bool,
    recipients: Vec<Recipient>,
    recipients_loading: bool,
    selected: Option<Recipient>,
    menu: bool,
    recipient_details: bool,
    dropped: Option<(u64, bool)>,
    expanded: std::collections::BTreeSet<String>,
    transfers: Vec<TransferAdmission>,
    error: Option<String>,
}

pub(super) fn visible_error(state: &State) -> Option<&str> {
    state
        .shutdown_error
        .as_deref()
        .or(state.error.as_deref())
        .or(state
            .snapshot
            .error
            .as_deref()
            .filter(|error| Some(*error) != state.dismissed_error.as_deref()))
}

pub(super) fn admission_state(state: &State) -> AdmissionState {
    AdmissionState {
        desired: account(state.desired.as_ref()),
        current: account(state.current.as_ref()),
        epoch: state.epoch,
        ready: state.ready(),
        retiring: state.retiring,
        connected: state.engine.is_some(),
        pending: state.pending.map(|(_, kind)| kind),
        retry: state.needs_retry,
        orphaned: !state.orphans.is_empty(),
        recipients: state.snapshot.recipients.clone(),
        recipients_loading: state.snapshot.recipients_loading,
        selected: state.recipient.clone(),
        menu: state.recipient_menu,
        recipient_details: state.recipient_details,
        dropped: state.drop_files.admission(),
        expanded: state.expanded.clone(),
        transfers: state
            .snapshot
            .transfers
            .iter()
            .map(|transfer| TransferAdmission {
                id: transfer.id.clone(),
                name: transfer.name.clone(),
                peer: transfer.peer.clone(),
                identity: transfer.peer_identity.clone(),
                size: transfer.size,
                incoming: transfer.incoming,
                locally_settled: transfer.locally_settled,
                phase: transfer.phase.clone(),
                destination: transfer.destination.clone(),
            })
            .collect(),
        error: visible_error(state).map(str::to_owned),
    }
}

pub(super) fn invalidate_if_changed(state: &mut State, before: AdmissionState) {
    if before != admission_state(state) {
        match state.semantic_revision.checked_add(1) {
            Some(revision) => state.semantic_revision = revision,
            None => state.exhaust_admission("File transfer action identities are exhausted."),
        }
    }
}

pub fn semantic_revision(state: &State) -> u64 {
    state.semantic_revision
}

pub(super) fn unique_transfer<'a>(state: &'a State, id: &str) -> Option<&'a core::Transfer> {
    let mut matching = state
        .snapshot
        .transfers
        .iter()
        .filter(|transfer| transfer.id == id);
    let transfer = matching.next()?;
    matching.next().is_none().then_some(transfer)
}

fn unique_recipient(state: &State, recipient: &Recipient) -> bool {
    state
        .snapshot
        .recipients
        .iter()
        .filter(|row| row.target == recipient.target)
        .count()
        == 1
        && state.snapshot.recipients.contains(recipient)
}

pub(super) fn selected_send_recipient<'a>(
    state: &'a State,
    original: &Recipient,
) -> Option<&'a Recipient> {
    state
        .recipient
        .as_ref()
        .filter(|selected| selected.target == original.target && unique_recipient(state, selected))
}

pub(super) fn previous_offer_phase<'a>(state: &'a State, id: &str) -> Option<&'a Phase> {
    unique_transfer(state, id)
        .filter(|row| !row.incoming)
        .map(|row| &row.phase)
}

pub(super) fn previous_offer_settled(state: &State, id: &str) -> bool {
    unique_transfer(state, id)
        .is_some_and(|row| !row.incoming && row.locally_settled && row.phase == Phase::Complete)
}

pub(super) fn picker_operation_enabled(state: &State, operation: &PickOperation) -> bool {
    state.ready()
        && match operation {
            PickOperation::Send(recipient) => {
                state.send_selection.is_none()
                    && state.drop_files.admission().is_none()
                    && selected_send_recipient(state, recipient).is_some()
            }
            PickOperation::Receive { id, resume } => action_enabled(
                state,
                &Action::Receive {
                    id: id.clone(),
                    resume: *resume,
                },
            ),
        }
}

/// Shared by ordinary UI reduction and assistive dispatch. The worker remains the
/// final authority; stale visible actions must be rejected before opening a picker.
pub(super) fn action_enabled(state: &State, action: &Action) -> bool {
    if state.identity_exhausted {
        return false;
    }
    if matches!(action, Action::CloseRecipients) {
        return state.recipient_menu;
    }
    if state.recipient_menu {
        return matches!(action, Action::ChooseRecipient(recipient)
            if state.ready() && unique_recipient(state, recipient));
    }
    match action {
        Action::Retry => {
            return state.pending.is_none()
                && (state.needs_retry
                    || state.shutdown_error.is_some()
                    || !state.orphans.is_empty());
        }
        Action::DismissError { revision } => {
            return *revision == state.semantic_revision
                && visible_error(state).is_some()
                && state.shutdown_error.is_none()
                && !state.needs_retry;
        }
        Action::ToggleRecipientDetails | Action::CopyRecipientIdentity { .. } => {
            return state.current.is_some()
                && state.current == state.desired
                && state.engine.is_some()
                && !state.retiring
                && state.orphans.is_empty()
                && !state
                    .pending
                    .is_some_and(|(_, kind)| matches!(kind, Job::Picker | Job::Close))
                && state
                    .recipient
                    .as_ref()
                    .is_some_and(|recipient| unique_recipient(state, recipient))
                && selected_identity(state).is_some()
                && (matches!(action, Action::ToggleRecipientDetails) || state.recipient_details);
        }
        Action::ToggleDetails(id) | Action::CopyIdentity { id, .. } => {
            if state.current.is_none()
                || state.current != state.desired
                || state.engine.is_none()
                || state.retiring
                || !state.orphans.is_empty()
                || state
                    .pending
                    .is_some_and(|(_, kind)| kind == Job::Picker || kind == Job::Close)
            {
                return false;
            }
            let Some(transfer) = unique_transfer(state, id) else {
                return false;
            };
            return match action {
                Action::ToggleDetails(_) => true,
                Action::CopyIdentity { account, .. } => {
                    state.expanded.contains(id)
                        && transfer.peer_identity.as_ref().is_some_and(|identity| {
                            if *account {
                                !identity.account_id.is_empty()
                            } else {
                                !identity.device_id.is_empty()
                            }
                        })
                }
                _ => false,
            };
        }
        _ => {}
    }
    if !state.ready() {
        return false;
    }
    match action {
        Action::OpenRecipients => !state.snapshot.recipients.is_empty(),
        Action::OpenDevices | Action::OpenPeople => {
            state.snapshot.recipients.is_empty()
                && !state.snapshot.recipients_loading
                && state.snapshot.error.is_none()
        }
        Action::ChooseRecipient(_) | Action::CloseRecipients => false,
        Action::ReviewDroppedFiles { selection, scope } => {
            file_drop::can_review(state, *selection, *scope)
        }
        Action::DiscardDroppedFiles { selection, scope } => {
            state.drop_files.can_discard(*selection, *scope)
        }
        Action::ChooseFile => {
            state.send_selection.is_none()
                && state.drop_files.admission().is_none()
                && state
                    .recipient
                    .as_ref()
                    .is_some_and(|recipient| unique_recipient(state, recipient))
        }
        Action::SendReviewedFile { selection, index } => {
            state.send_selection.as_ref().is_some_and(|draft| {
                draft.id == *selection
                    && draft.index == *index
                    && !draft.stopped
                    && draft
                        .previous_offer
                        .as_ref()
                        .is_none_or(|id| previous_offer_settled(state, id))
                    && selected_send_recipient(state, &draft.recipient).is_some()
                    && state
                        .snapshot
                        .transfers
                        .iter()
                        .filter(|row| {
                            matches!(
                                row.phase,
                                Phase::Waiting | Phase::Sending | Phase::Receiving
                            )
                        })
                        .count()
                        < 4
            })
        }
        Action::DiscardFileSelection(selection) => state
            .send_selection
            .as_ref()
            .is_some_and(|draft| draft.id == *selection),
        Action::Refresh => true,
        Action::ReviewIncoming(selection) => incoming_review_current(state, selection),
        Action::Receive { id, .. } => unique_transfer(state, id)
            .is_some_and(|transfer| transfer.incoming && transfer.phase == Phase::Offered),
        Action::Reject(id) => unique_transfer(state, id)
            .is_some_and(|transfer| transfer.incoming && transfer.phase == Phase::Offered),
        Action::Resume(id) => unique_transfer(state, id).is_some_and(|transfer| {
            !transfer.incoming && matches!(transfer.phase, Phase::Interrupted | Phase::Failed)
        }),
        Action::Cancel(id) => unique_transfer(state, id).is_some_and(|transfer| {
            matches!(
                transfer.phase,
                Phase::Waiting | Phase::Sending | Phase::Receiving | Phase::Failed
            ) || (!transfer.incoming && transfer.phase == Phase::Interrupted)
        }),
        Action::ToggleRecipientDetails
        | Action::CopyRecipientIdentity { .. }
        | Action::Retry
        | Action::DismissError { .. }
        | Action::ToggleDetails(_)
        | Action::CopyIdentity { .. } => false,
    }
}

pub(super) fn control_id(state: &State, key: &str) -> String {
    format!("file-transfer-{}-{key}", state.epoch)
}

pub(super) fn control_target(state: &State, message: &Message) -> Option<SemanticTarget> {
    let Message::Action { epoch, action } = message else {
        return None;
    };
    if *epoch != state.epoch || !action_enabled(state, action) {
        return None;
    }
    Some(SemanticTarget {
        account: account(state.desired.as_ref()),
        epoch: state.epoch,
        revision: state.semantic_revision,
        action: action.clone(),
    })
}

pub fn resolve_semantic(state: &State, target: SemanticTarget) -> Option<Message> {
    if target.account != account(state.desired.as_ref())
        || target.epoch != state.epoch
        || target.revision != state.semantic_revision
        || !action_enabled(state, &target.action)
    {
        return None;
    }
    Some(state.action(target.action))
}

pub(super) fn annotated<'a>(
    state: &State,
    owner: &Accessibility,
    key: &str,
    label: String,
    message: Option<&Message>,
    metadata: Metadata,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    semantics::control(
        owner,
        iced::widget::Id::from(control_id(state, key)),
        label,
        metadata,
        message
            .and_then(|message| control_target(state, message))
            .map(Target::Transfers),
        content,
    )
}

pub(super) fn readable<'a>(
    state: &State,
    key: &str,
    value: String,
    announce: bool,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    crate::app::semantics_groups::text(
        control_id(state, key),
        TextRole::Status,
        value,
        announce,
        content,
    )
}

pub(super) fn group<'a>(
    state: &State,
    key: &str,
    role: GroupRole,
    label: String,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    crate::app::semantics_groups::group(control_id(state, key), role, label, content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_aba_and_provider_epoch_reject_old_assistive_actions() {
        let mut state = State {
            error: Some("First error".into()),
            ..State::default()
        };
        let original = control_target(
            &state,
            &state.action(Action::DismissError {
                revision: state.semantic_revision,
            }),
        )
        .unwrap();
        for error in ["Second error", "First error"] {
            let before = admission_state(&state);
            state.error = Some(error.into());
            invalidate_if_changed(&mut state, before);
        }
        assert!(resolve_semantic(&state, original).is_none());
        let current = control_target(
            &state,
            &state.action(Action::DismissError {
                revision: state.semantic_revision,
            }),
        )
        .unwrap();
        assert!(matches!(
            resolve_semantic(&state, current.clone()),
            Some(Message::Action {
                action: Action::DismissError { .. },
                ..
            })
        ));
        state.epoch += 1;
        assert!(resolve_semantic(&state, current).is_none());
    }

    #[test]
    fn progress_does_not_revoke_actions_but_phase_and_identity_changes_do() {
        let mut state = State {
            error: Some("Fixture error".into()),
            ..State::default()
        };
        state.snapshot.transfers.push(core::Transfer {
            id: "transfer".into(),
            name: "fixture.txt".into(),
            peer: "Owned peer".into(),
            requested_target: None,
            peer_identity: Some(core::PeerIdentity {
                account_id: "account".into(),
                device_id: "device".into(),
            }),
            size: 8192,
            offset: 0,
            incoming: true,
            locally_settled: false,
            phase: Phase::Receiving,
            detail: "Receiving".into(),
            destination: None,
        });
        let original = control_target(
            &state,
            &state.action(Action::DismissError {
                revision: state.semantic_revision,
            }),
        )
        .unwrap();
        let before = admission_state(&state);
        state.snapshot.transfers[0].offset = 4096;
        state.snapshot.transfers[0].detail = "Receiving 4096 bytes".into();
        invalidate_if_changed(&mut state, before);
        assert!(resolve_semantic(&state, original.clone()).is_some());
        let before = admission_state(&state);
        state.snapshot.transfers[0].phase = Phase::Complete;
        invalidate_if_changed(&mut state, before);
        assert!(resolve_semantic(&state, original).is_none());
        let current = control_target(
            &state,
            &state.action(Action::DismissError {
                revision: state.semantic_revision,
            }),
        )
        .unwrap();
        let before = admission_state(&state);
        state.snapshot.transfers[0]
            .peer_identity
            .as_mut()
            .unwrap()
            .device_id = "replacement".into();
        invalidate_if_changed(&mut state, before);
        assert!(resolve_semantic(&state, current).is_none());
    }
}
