//! Read-only folder-level presentation. Confirmation belongs to the main permissions owner.
use super::*;
use centeral_sdk::protocol::{GroupRecord, ResourceRecord};
use iced::widget::column;

pub struct FolderAccessSnapshot<'a> {
    pub context: &'a Context,
    pub groups: &'a [GroupRecord],
    pub resources: &'a [ResourceRecord],
    /// A failed/incomplete snapshot must not imply that this folder is private.
    pub error: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderAccessIntent {
    pub context: Context,
    pub expected_attachment: Attachment,
    pub expected_request: ManagedSyncRequestRecord,
    pub group_id: String,
    pub revoke: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub(super) context: Context,
    groups: Vec<GroupRecord>,
    resources: Vec<ResourceRecord>,
    error: Option<String>,
}

pub fn reconcile_access(
    ui: &mut UiState,
    state: &State,
    snapshot: Option<FolderAccessSnapshot<'_>>,
) {
    let snapshot = snapshot.filter(|snapshot| state.context() == Some(snapshot.context));
    let unchanged = match (&ui.folder_access, &snapshot) {
        (None, None) => true,
        (Some(saved), Some(next)) => {
            &saved.context == next.context
                && saved.groups.as_slice() == next.groups
                && saved.resources.as_slice() == next.resources
                && saved.error.as_deref() == next.error
        }
        _ => false,
    };
    if !unchanged {
        ui.folder_access = snapshot.map(|snapshot| Snapshot {
            context: snapshot.context.clone(),
            groups: snapshot.groups.to_vec(),
            resources: snapshot.resources.to_vec(),
            error: snapshot.error.map(str::to_owned),
        });
    }
    reconcile(ui, state);
}

pub(super) fn row_current(state: &State, context: &Context, item: &Attachment) -> bool {
    state.context() == Some(context)
        && state.loaded()
        && item.account_id == context.account_id
        && state
            .attachments()
            .iter()
            .filter(|row| row.id == item.id)
            .count()
            == 1
        && state.attachments().iter().any(|row| row == item)
}

pub(super) fn request<'a>(
    state: &'a State,
    item: &Attachment,
) -> Option<&'a ManagedSyncRequestRecord> {
    if item.needs_review {
        return None;
    }
    let mode = match item.mode {
        SyncMode::SendReceive => centeral_sdk::managed_sync::ManagedSyncMode::SendReceive,
        SyncMode::SendOnly => centeral_sdk::managed_sync::ManagedSyncMode::SendOnly,
        SyncMode::ReceiveOnly => centeral_sdk::managed_sync::ManagedSyncMode::ReceiveOnly,
    };
    let mut matches = state.requests().iter().filter(|request| {
        request.attachment_id.as_deref() == Some(item.id.as_str())
            && request.app_id == item.application_id
            && request.intent.expected_account == item.account_id
            && request.intent.descriptor.set_id() == item.sync_point_id
            && request.revision == item.revision
            && request.selected_mode == Some(mode)
            && matches!(
                request.status,
                ManagedSyncStatus::Approved
                    | ManagedSyncStatus::Paused
                    | ManagedSyncStatus::Stopped
            )
    });
    let first = matches.next()?;
    (matches.next().is_none() && first.intent.validate_for(&first.app_id).is_ok()).then_some(first)
}

fn snapshot<'a>(
    ui: &'a UiState,
    state: &State,
    item: &Attachment,
) -> Option<(&'a Snapshot, &'a [GroupRecord])> {
    let saved = ui.folder_access.as_ref()?;
    if saved.error.is_some() || !row_current(state, &saved.context, item) {
        return None;
    }
    let request = request(state, item)?;
    if !request.intent.expected_bundle.iter().all(|expected| {
        let mut matches = saved
            .resources
            .iter()
            .filter(|resource| resource.key == expected.key);
        matches.next() == Some(expected) && matches.next().is_none()
    }) {
        return None;
    }
    let mut ids = std::collections::BTreeSet::new();
    if !saved.groups.iter().all(|group| {
        !group.id.is_empty()
            && ids.insert(&group.id)
            && group
                .resources
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                == group.resources.len()
    }) {
        return None;
    }
    Some((saved, &saved.groups))
}

pub(super) fn included(group: &GroupRecord, request: &ManagedSyncRequestRecord) -> usize {
    request
        .intent
        .expected_bundle
        .iter()
        .filter(|resource| group.resources.contains(&resource.key))
        .count()
}
fn admin(group: &GroupRecord, account: &str) -> bool {
    let mut members = std::collections::BTreeSet::new();
    group
        .members
        .iter()
        .all(|member| members.insert(member.public_key.to_ascii_lowercase()))
        && group.members.iter().any(|member| {
            member.public_key.eq_ignore_ascii_case(account) && member.role.can_admin()
        })
}

pub fn folder_access_control_id(intent: &FolderAccessIntent) -> String {
    control_id(
        &intent.context,
        &format!(
            "access-review:{}:{}:{}:{}",
            intent.expected_attachment.id,
            intent.expected_attachment.revision,
            intent.group_id,
            if intent.revoke { "revoke" } else { "grant" }
        ),
    )
}

pub fn access_intent_current(ui: &UiState, state: &State, intent: &FolderAccessIntent) -> bool {
    if ui.form.is_some()
        || ui.picker.is_some()
        || state.pending().is_some()
        || state.deferred().is_some()
        || state.application_held(&intent.expected_attachment.application_id)
        || !in_scope(ui, &intent.expected_attachment.application_id)
        || !row_current(state, &intent.context, &intent.expected_attachment)
        || request(state, &intent.expected_attachment) != Some(&intent.expected_request)
    {
        return false;
    }
    let Some((_, groups)) = snapshot(ui, state, &intent.expected_attachment) else {
        return false;
    };
    let Some(group) = groups.iter().find(|group| group.id == intent.group_id) else {
        return false;
    };
    let count = included(group, &intent.expected_request);
    admin(group, &intent.context.account_id) && if intent.revoke { count > 0 } else { count < 3 }
}

pub(super) fn expanded(ui: &UiState, context: &Context, item: &Attachment) -> bool {
    ui.expanded_access
        .iter()
        .any(|(bound, row)| bound == context && row == item)
}

pub(super) fn view<'a>(
    ui: &UiState,
    state: &State,
    context: &Context,
    item: &'a Attachment,
    owner: &Accessibility,
) -> Element<'a, Message> {
    let control = |id: String, label: &str, message: Option<Message>| {
        semantic_adapter::control(ui, state, owner, id, label, message)
    };
    let Some((saved, groups)) = snapshot(ui, state, item) else {
        let detail = ui
            .folder_access
            .as_ref()
            .filter(|saved| &saved.context == context)
            .and_then(|saved| saved.error.as_deref());
        return column![
            line("Configured group access"),
            line("Access unavailable — refresh to review this folder's current access."),
            line(
                detail
                    .unwrap_or("Current folder identities and group access could not be verified.")
            )
        ]
        .width(Length::Fill)
        .spacing(4)
        .into();
    };
    let request = request(state, item).expect("snapshot validates the exact request");
    let shared = groups
        .iter()
        .filter(|group| included(group, request) == 3)
        .count();
    let partial = groups
        .iter()
        .filter(|group| matches!(included(group, request), 1 | 2))
        .count();
    let summary = if partial > 0 {
        format!("{shared} shared · {partial} sharing needs attention")
    } else if shared > 0 {
        format!(
            "Shared with {shared} {}",
            if shared == 1 { "group" } else { "groups" }
        )
    } else {
        "Not shared with the listed groups".into()
    };
    let open = expanded(ui, context, item);
    let mut body = column![
        line(format!("Configured group access · {summary}")),
        control(
            control_id(context, &row_key("access", item)),
            if open {
                "Hide folder access"
            } else {
                "Review folder access"
            },
            row_current(state, context, item)
                .then(|| Message::ToggleAccess(context.clone(), item.clone()))
        )
    ]
    .width(Length::Fill)
    .spacing(8);
    if open {
        body = body.push(line("This summary covers configured groups. Other or direct access may still apply. Local sync direction does not change anyone's permissions."));
        if groups.is_empty() {
            body = body.push(line(
                "No groups are listed. Manage groups in People before sharing this folder.",
            ));
        }
        for group in groups {
            let count = included(group, request);
            let status = match count {
                3 => "Shared",
                0 => "Not shared",
                _ => "Sharing needs attention",
            };
            let name = if group.name.trim().is_empty() {
                &group.id
            } else {
                &group.name
            };
            let action: Element<'_, Message> = if admin(group, &context.account_id) {
                let mut actions = iced::widget::Row::new().spacing(8);
                for revoke in [false, true] {
                    if (revoke && count == 0) || (!revoke && count == 3) {
                        continue;
                    }
                    let intent = FolderAccessIntent {
                        context: saved.context.clone(),
                        expected_attachment: item.clone(),
                        expected_request: request.clone(),
                        group_id: group.id.clone(),
                        revoke,
                    };
                    let allowed = access_intent_current(ui, state, &intent);
                    actions = actions.push(control(
                        folder_access_control_id(&intent),
                        if revoke {
                            "Review removal"
                        } else if count > 0 {
                            "Review sharing repair"
                        } else {
                            "Review sharing"
                        },
                        allowed.then(|| Message::ReviewAccess(Box::new(intent))),
                    ));
                }
                actions.wrap().into()
            } else {
                line("Only a current group admin can change this access.")
            };
            body = body.push(
                column![line(format!("{name} · {status}")), action]
                    .width(Length::Fill)
                    .spacing(4),
            );
        }
    }
    body.into()
}
