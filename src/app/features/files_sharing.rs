//! Explicit full-folder sharing review; automatic sync never approves grants.
use super::*;
use centeral_sdk::protocol::GroupRole;
use centeralsync_core::SyncSharingReview;
use iced::widget::column;

// Count the names as displayed, including the fallback for blank names. Only
// ambiguous choices need a second line; the original ID remains the action key.
pub(super) struct GroupCaptions<'a>(std::collections::BTreeMap<&'a str, bool>);

impl<'a> GroupCaptions<'a> {
    pub(super) fn new(groups: &'a [GroupRecord]) -> Self {
        let mut duplicates = std::collections::BTreeMap::new();
        for group in groups {
            duplicates
                .entry(available_group_name(group).trim())
                .and_modify(|duplicate| *duplicate = true)
                .or_insert(false);
        }
        Self(duplicates)
    }

    pub(super) fn for_group<'g>(&self, group: &'g GroupRecord) -> (&'g str, Option<&'g str>) {
        let name = available_group_name(group);
        let ambiguous = group.name.trim().is_empty() || self.0.get(name.trim()) == Some(&true);
        (name, ambiguous.then_some(group.id.as_str()))
    }
}

pub(super) struct Review {
    pub id: u64,
    pub context: Context,
    pub capability: SyncSharingReview,
    // A submitted capability is single-use in the UI even when transport outcome
    // is uncertain. Only an explicit fresh review can enable another submission.
    pub consumed: bool,
}

pub(super) fn admission(state: &State) -> Option<(u64, bool)> {
    state
        .sharing_review
        .as_ref()
        .map(|review| (review.id, review.consumed))
}

pub(super) fn reviewable_set<'a>(
    state: &'a State,
    set_id: &str,
    group_id: &str,
) -> Option<&'a SyncSet> {
    admin_set(state, set_id, group_id).filter(|set| set.mode.publishes())
}

fn admin_set<'a>(state: &'a State, set_id: &str, group_id: &str) -> Option<&'a SyncSet> {
    let set = owned_set(state, set_id)?;
    let context = state.context.as_ref()?;
    (discovery_ready(state)
        && state
            .snapshot
            .as_ref()?
            .groups
            .iter()
            .filter(|group| group.id == group_id)
            .count()
            == 1
        && state
            .snapshot
            .as_ref()?
            .groups
            .iter()
            .any(|group| group.id == group_id && can_share_new_space(group, &context.account_id)))
    .then_some(set)
}

/// This is the current Provider group snapshot, not the attachment's saved
/// scheduler requirements. A partial grant is never presented as full access.
pub(super) fn granted_resources(group: &GroupRecord, set: &SyncSet) -> usize {
    granted_resources_for_id(group, &set.id)
}

fn granted_resources_for_id(group: &GroupRecord, set_id: &str) -> usize {
    ["files", "manifest", "entries"]
        .into_iter()
        .filter(|suffix| {
            let id = format!("sync/{set_id}/{suffix}");
            group
                .resources
                .iter()
                .any(|key| key.app_id == centeralsync_core::APP_ID && key.resource_id == id)
        })
        .count()
}

/// Current observed group grants, not saved requirements or connected peers.
pub(super) fn overview(state: &State, set: &SyncSet) -> String {
    if set.account_id.is_none() {
        return "Confirm the account to review access".into();
    }
    if !eligible(state, set) {
        return "Return to this folder's account to review access".into();
    }
    let unknown = "Your linked devices · Group access unavailable";
    let Some(snapshot) = state.snapshot.as_ref().filter(|snapshot| {
        discovery_ready(state)
            && snapshot.sets.iter().filter(|row| row.id == set.id).count() == 1
            && snapshot.sets.contains(set)
    }) else {
        return unknown.into();
    };
    group_overview(&snapshot.groups, &set.id)
        .map(|summary| format!("Your linked devices{summary}"))
        .unwrap_or_else(|| unknown.into())
}

// Both attached and available folders use the same current three-resource grant
// projection. Group role never supplies the separate effective write observation.
fn group_overview(groups: &[GroupRecord], set_id: &str) -> Option<String> {
    let mut seen = BTreeSet::new();
    if groups.iter().any(|group| !seen.insert(&group.id)) {
        return None;
    }
    let mut shared = groups
        .iter()
        .filter(|group| granted_resources_for_id(group, set_id) == 3)
        .collect::<Vec<_>>();
    shared.sort_by(|left, right| left.name.cmp(&right.name).then(left.id.cmp(&right.id)));
    let partial = groups
        .iter()
        .filter(|group| matches!(granted_resources_for_id(group, set_id), 1 | 2))
        .count();
    let mut summary = if shared.is_empty() {
        if partial == 0 {
            " · Not shared with a group".into()
        } else {
            String::new()
        }
    } else {
        let names = shared
            .iter()
            .take(2)
            .map(|group| {
                let name = group.name.split_whitespace().collect::<Vec<_>>().join(" ");
                if name.is_empty() {
                    return "Unnamed group".to_owned();
                }
                let mut visible = name.chars().take(24).collect::<String>();
                if name.chars().count() > 24 {
                    visible.push('…');
                }
                visible
            })
            .collect::<Vec<_>>()
            .join(", ");
        let more = if shared.len() > 2 {
            format!(" · +{} more", shared.len() - 2)
        } else {
            String::new()
        };
        format!(
            " · Shared with {} group{}: {names}{more}",
            shared.len(),
            if shared.len() == 1 { "" } else { "s" }
        )
    };
    if partial > 0 {
        summary.push_str(&format!(
            " · Sharing needs attention in {partial} group{}",
            if partial == 1 { "" } else { "s" }
        ));
    }
    Some(summary)
}

pub(super) fn available_overview(state: &State, available: &AvailableSet) -> String {
    let unknown = "Group sharing status unavailable";
    if !available_disclosure_current(state, available) {
        return unknown.into();
    }
    state
        .snapshot
        .as_ref()
        .and_then(|snapshot| group_overview(&snapshot.groups, &available.id))
        .map(|summary| summary.trim_start_matches(" · ").to_owned())
        .unwrap_or_else(|| unknown.into())
}

/// Full associated group names/IDs and their exact grant status for the existing
/// pre-attachment form. Partial grants are never called full sharing.
pub(super) fn available_groups<'a>(
    state: &'a State,
    available: &AvailableSet,
) -> Vec<(&'a GroupRecord, &'static str)> {
    if !available_disclosure_current(state, available) {
        return Vec::new();
    }
    let Some(snapshot) = state.snapshot.as_ref() else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    if snapshot.groups.iter().any(|group| !seen.insert(&group.id)) {
        return Vec::new();
    }
    let mut groups = snapshot
        .groups
        .iter()
        .filter_map(
            |group| match granted_resources_for_id(group, &available.id) {
                3 => Some((group, "Shared")),
                1 | 2 => Some((group, "Sharing needs attention")),
                _ => None,
            },
        )
        .collect::<Vec<_>>();
    groups.sort_by(|(left, _), (right, _)| left.name.cmp(&right.name).then(left.id.cmp(&right.id)));
    groups
}

pub(super) fn can_review_unsharing(state: &State, set_id: &str, group_id: &str) -> bool {
    let Some(set) = admin_set(state, set_id, group_id) else {
        return false;
    };
    state.snapshot.as_ref().is_some_and(|snapshot| {
        snapshot
            .groups
            .iter()
            .any(|group| group.id == group_id && granted_resources(group, set) != 0)
    })
}

fn origin_current(state: &State, capability: &SyncSharingReview) -> bool {
    let description = capability.description();
    if let Some(pending) = capability.pending_creation() {
        pending_setup::reviewable_group(state, pending, &description.group.group.id)
    } else {
        let current = if capability.is_revocation() {
            admin_set(
                state,
                &description.expected_set.id,
                &description.group.group.id,
            )
        } else {
            reviewable_set(
                state,
                &description.expected_set.id,
                &description.group.group.id,
            )
        };
        current.is_some_and(|set| set.same_sharing_configuration(&description.expected_set))
    }
}

pub(super) fn begin_pending_review(
    state: &mut State,
    expected: PendingSyncCreation,
    group_id: String,
) -> Task<Message> {
    if !no_form(state) || !pending_setup::reviewable_group(state, &expected, &group_id) {
        return Task::none();
    }
    let Some(ticket) = admit(state, "Reviewing setup sharing", true) else {
        return Task::none();
    };
    state.error = None;
    Task::perform(
        async move {
            let result = async {
                let mut engine = open_engine(&ticket.context, SyncEngine::default_config_dir())?;
                engine
                    .review_pending_sharing(&expected, &group_id)
                    .await
                    .map_err(|error| error.to_string())
            }
            .await;
            (ticket, result)
        },
        |(ticket, result)| Message::SharingReviewed(ticket, Box::new(result)),
    )
}

pub(super) fn can_confirm(state: &State, id: u64) -> bool {
    let Some(review) = state
        .sharing_review
        .as_ref()
        .filter(|review| review.id == id && !review.consumed)
    else {
        return false;
    };
    let description = review.capability.description();
    state.pending.is_none()
        && state.context.as_ref() == Some(&review.context)
        && origin_current(state, &review.capability)
        && state.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot
                .groups
                .iter()
                .any(|group| group == &description.group.group)
        })
}

pub(super) fn begin_review(state: &mut State, set_id: String, group_id: String) -> Task<Message> {
    begin_active_review(state, set_id, group_id, false)
}

pub(super) fn begin_unsharing(
    state: &mut State,
    set_id: String,
    group_id: String,
) -> Task<Message> {
    if !can_review_unsharing(state, &set_id, &group_id) {
        return Task::none();
    }
    begin_active_review(state, set_id, group_id, true)
}

fn begin_active_review(
    state: &mut State,
    set_id: String,
    group_id: String,
    revoke: bool,
) -> Task<Message> {
    if !no_form(state) {
        return Task::none();
    }
    let expected = if revoke {
        admin_set(state, &set_id, &group_id)
    } else {
        reviewable_set(state, &set_id, &group_id)
    };
    let Some(expected) = expected.cloned() else {
        return Task::none();
    };
    let Some(ticket) = admit(state, "Reviewing folder sharing", true) else {
        return Task::none();
    };
    state.error = None;
    Task::perform(
        async move {
            let result = async {
                let mut engine = open_engine(&ticket.context, SyncEngine::default_config_dir())?;
                if revoke {
                    engine.review_group_unsharing(&expected, &group_id).await
                } else {
                    engine.review_group_sharing(&expected, &group_id).await
                }
                .map_err(|error| error.to_string())
            }
            .await;
            (ticket, result)
        },
        |(ticket, result)| Message::SharingReviewed(ticket, Box::new(result)),
    )
}

pub(super) fn reviewed(
    state: &mut State,
    ticket: Ticket,
    result: Result<SyncSharingReview, String>,
) -> Task<Message> {
    if !finish_ticket(state, &ticket) {
        return Task::none();
    }
    if state.context.as_ref() != Some(&ticket.context) {
        return reload_replacement(state);
    }
    match result {
        Ok(capability) => {
            let description = capability.description();
            if !no_form(state) || !origin_current(state, &capability) {
                state.error = Some(
                    "The folder or account changed. Open sharing again to review current access."
                        .into(),
                );
                return Task::none();
            }
            // The core review captured this group atomically. Update only that
            // observed record, so an older list snapshot cannot disable a fresh review.
            if let Some(snapshot) = &mut state.snapshot
                && let Some(group) = snapshot
                    .groups
                    .iter_mut()
                    .find(|group| group.id == description.group.group.id)
            {
                *group = description.group.group.clone();
            }
            let id = ticket.sequence;
            state.sharing_review = Some(Review {
                id,
                context: ticket.context,
                capability,
                consumed: false,
            });
            // This completion follows the explicit Review action, never a background sync.
            return super::super::super::app_navigation::reveal_region_in(
                iced::widget::Id::new("files-content"),
                iced::widget::Id::from(control_id(state, &format!("sharing-review-context:{id}"))),
            )
            .chain(keyboard::focus_if_present(control_id(
                state,
                &format!("sharing-cancel:{id}"),
            )));
        }
        Err(error) => state.error = Some(error),
    }
    Task::none()
}

pub(super) fn cancel(state: &mut State, id: u64) -> Task<Message> {
    if state.pending.is_some()
        || !state
            .sharing_review
            .as_ref()
            .is_some_and(|review| review.id == id)
    {
        return Task::none();
    }
    let review = state.sharing_review.take().unwrap();
    state.error = None;
    let description = review.capability.description();
    let set = &description.expected_set;
    let group = &description.group.group.id;
    let origin = if let Some(pending) = review.capability.pending_creation() {
        pending_setup::reviewable_group(state, pending, group)
            .then(|| format!("pending-sharing:{}:{group}", pending.set.id))
    } else {
        let action =
            if review.capability.is_revocation() && can_review_unsharing(state, &set.id, group) {
                Some("review-unsharing")
            } else {
                reviewable_set(state, &set.id, group).map(|_| "review-sharing")
            };
        action.and_then(|action| active_return_origin(state, &review.context, set, group, action))
    }
    .unwrap_or_else(|| {
        if discovery_ready(state) {
            "add"
        } else {
            "refresh"
        }
        .into()
    });
    keyboard::focus_if_present(control_id(state, &origin))
}

// A resize can replace the inspector with the folder list during review. Return
// to the same folder's visible row, without reopening it or activating a control.
fn active_return_origin(
    state: &State,
    context: &Context,
    set: &SyncSet,
    group: &str,
    action: &str,
) -> Option<String> {
    if inspector_action_visible(state, &set.id) {
        Some(format!("{action}:{}:{group}", set.id))
    } else {
        overview_folder_open_current(
            state,
            &context.account_id,
            context.generation,
            set,
            compact_overview(state),
        )
        .then(|| format!("folder-overview:{}", set.id))
    }
}

pub(super) fn can_refresh(state: &State, id: u64) -> bool {
    state.pending.is_none()
        && state.sharing_review.as_ref().is_some_and(|review| {
            let description = review.capability.description();
            state.context.as_ref() == Some(&review.context)
                && if let Some(pending) = review.capability.pending_creation() {
                    pending_setup::reviewable_group(state, pending, &description.group.group.id)
                } else if review.capability.is_revocation() {
                    admin_set(
                        state,
                        &description.expected_set.id,
                        &description.group.group.id,
                    )
                    .is_some()
                } else {
                    reviewable_set(
                        state,
                        &description.expected_set.id,
                        &description.group.group.id,
                    )
                    .is_some()
                }
        })
        && state
            .sharing_review
            .as_ref()
            .is_some_and(|review| review.id == id)
}

pub(super) fn refresh(state: &mut State, id: u64) -> Task<Message> {
    if !can_refresh(state, id) {
        return Task::none();
    }
    let Some(review) = state
        .sharing_review
        .as_ref()
        .filter(|review| review.id == id)
    else {
        return Task::none();
    };
    let description = review.capability.description();
    let set = description.expected_set.id.clone();
    let group = description.group.group.id.clone();
    let pending = review.capability.pending_creation().cloned();
    let revoke = review.capability.is_revocation();
    state.sharing_review = None;
    if let Some(pending) = pending {
        begin_pending_review(state, pending, group)
    } else {
        begin_active_review(state, set, group, revoke)
    }
}

pub(super) fn confirm(state: &mut State, id: u64) -> Task<Message> {
    if !can_confirm(state, id) {
        return Task::none();
    }
    let capability = state.sharing_review.as_ref().unwrap().capability.clone();
    let Some(ticket) = admit(state, "Applying folder sharing", true) else {
        return Task::none();
    };
    state.sharing_review.as_mut().unwrap().consumed = true;
    state.error = None;
    Task::perform(
        async move {
            let result = async {
            let mut engine = open_engine(&ticket.context, SyncEngine::default_config_dir())?;
            engine.apply_sharing(&capability).await.map_err(|error| format!("Sharing was not confirmed: {error}. Review current access before trying again."))?;
            Ok::<_, String>(snapshot(&engine, &ticket.context).await)
        }.await;
            (ticket, id, result)
        },
        |(ticket, id, result)| Message::SharingApplied(ticket, id, result),
    )
}

pub(super) fn applied(
    state: &mut State,
    ticket: Ticket,
    id: u64,
    result: Result<Snapshot, String>,
) -> Task<Message> {
    if !finish_ticket(state, &ticket) {
        return Task::none();
    }
    if state.context.as_ref() != Some(&ticket.context) {
        if state.context.is_none()
            && let Err(error) = result
        {
            state.shutdown_error = Some((ticket.context.generation, error));
        }
        return reload_replacement(state);
    }
    match result {
        Ok(snapshot) => {
            state.snapshot = Some(snapshot);
            let revoked = state
                .sharing_review
                .as_ref()
                .is_some_and(|review| review.id == id && review.capability.is_revocation());
            let pending_origin = state.sharing_review.as_ref().is_some_and(|review| {
                review.id == id && review.capability.pending_creation().is_some()
            });
            if state
                .sharing_review
                .as_ref()
                .is_some_and(|review| review.id == id)
            {
                state.sharing_review = None;
            }
            state.notice = Some(if revoked {
                "Folder sharing removed from this group. Other grants and group roles are unchanged. Saved required groups are unchanged; sending waits for any missing required grant."
            } else if pending_origin {
                "Folder sharing confirmed; group roles are unchanged. Use Retry setup after reviewing every selected group to finish. Cancelling setup keeps this grant."
            } else { "Folder sharing confirmed. The complete folder bundle is granted; group roles are unchanged." }.into());
        }
        Err(error) => state.error = Some(error),
    }
    // Grant completion never initiates a sync, another grant, or a focus move.
    Task::none()
}

fn role_label(role: GroupRole) -> &'static str {
    match role {
        GroupRole::Admin => "Admin — read and publish; manage group",
        GroupRole::Member => "Member — read and publish",
        GroupRole::Spectator => "Spectator — read",
    }
}

pub(super) fn view<'a>(state: &'a State) -> Element<'a, Message> {
    let Some(review) = &state.sharing_review else {
        return Space::new().height(0).into();
    };
    let description = review.capability.description();
    let revoke = review.capability.is_revocation();
    let group_name = available_group_name(&description.group.group);
    let title = if revoke {
        format!(
            "Stop sharing {} with {group_name}?",
            description.expected_set.name
        )
    } else {
        format!("Share {} with {group_name}?", description.expected_set.name)
    };
    let scope = if revoke {
        "Remove all three folder resources from this group. Existing downloaded files are not deleted. Other grants and group roles stay unchanged; members may still have access through another group or their own devices."
    } else {
        "Share the complete folder with this group. Admins and Members can read, change and delete folder data; Spectators can read. Admins can also manage group members and resources. Roles apply to all resources shared with the group."
    };
    let mut body = column![
        text(title.clone())
            .size(18)
            .wrapping(text::Wrapping::WordOrGlyph),
        text(description.expected_set.local_root.display().to_string())
            .size(13)
            .wrapping(text::Wrapping::WordOrGlyph),
        text(scope).size(13),
        text(format!(
            "Group ID: {}",
            wrapped_id(&description.group.group.id)
        ))
        .size(12),
        text("Current members and roles").size(15),
    ]
    .spacing(10);
    let mut semantic = format!(
        "{title} At {}. Group {}. {scope}",
        description.expected_set.local_root.display(),
        description.group.group.id
    );
    if revoke
        && description
            .expected_set
            .group_ids
            .contains(&description.group.group.id)
    {
        let detail = if description.expected_set.mode.publishes() {
            "This group is a saved requirement for this folder. Sync will pause until its complete grant is restored. This action does not change that saved requirement."
        } else {
            "This group remains a saved requirement for sending. If you enable sending later, its complete grant must be restored. This action does not change the folder direction."
        };
        body = body.push(text(detail).size(13));
        semantic.push(' ');
        semantic.push_str(detail);
    }
    for member in &description.group.group.members {
        let value = format!(
            "{}\n{}",
            wrapped_id(&member.public_key),
            role_label(member.role)
        );
        semantic.push_str(&format!(
            " Member {}: {}.",
            member.public_key,
            role_label(member.role)
        ));
        body = body.push(text(value).size(12).wrapping(text::Wrapping::WordOrGlyph));
    }
    body = body.push(text("Resources already shared with this group").size(15));
    if description.group.group.resources.is_empty() {
        body = body.push(text("None").size(13));
    }
    for resource in &description.group.group.resources {
        let value = format!("{} / {}", resource.app_id, resource.resource_id);
        semantic.push_str(&format!(" Already shared: {value}."));
        body = body.push(text(value).size(12).wrapping(text::Wrapping::WordOrGlyph));
    }
    body = body.push(
        text(if revoke {
            "Folder resources to remove together"
        } else {
            "Folder resources to grant together"
        })
        .size(15),
    );
    for resource in &description.bundle {
        semantic.push_str(&format!(
            " {} {} with identity {}.",
            if revoke { "Remove" } else { "Grant" },
            resource.resource_id,
            resource.expected_public_key
        ));
        body = body.push(
            text(format!(
                "{}\nIdentity: {}",
                resource.resource_id,
                wrapped_id(&resource.expected_public_key)
            ))
            .size(12)
            .wrapping(text::Wrapping::WordOrGlyph),
        );
    }
    let state_detail = if review.consumed {
        "This review has been submitted. If the result is uncertain or rejected, choose Review again to inspect current access before another confirmation."
    } else if !can_confirm(state, review.id) && state.pending.is_none() {
        "The folder or group changed. Review current access again before confirming."
    } else {
        "Other grants and group roles stay unchanged. If the group or these identities change, confirmation is rejected."
    };
    if review.capability.pending_creation().is_some() {
        let pending_detail = "This folder is still pending setup. Sharing does not start sync; Retry setup checks all selected groups before activation. Cancel setup keeps any grant already applied.";
        semantic.push(' ');
        semantic.push_str(pending_detail);
        body = body.push(
            text(pending_detail)
                .size(13)
                .wrapping(text::Wrapping::WordOrGlyph),
        );
    }
    semantic.push(' ');
    semantic.push_str(state_detail);
    body = body.push(
        text(state_detail)
            .size(13)
            .style(super::super::super::muted_text_style),
    );
    semantic_adapter::group(
        state,
        "sharing-review-description",
        semantic,
        container(body)
            .id(control_id(
                state,
                &format!("sharing-review-context:{}", review.id),
            ))
            .padding(12)
            .width(Length::Fill)
            .style(super::super::super::elevated_surface_style),
    )
}

pub(super) fn actions<'a>(state: &'a State, owner: &Accessibility) -> Element<'a, Message> {
    let Some(review) = &state.sharing_review else {
        return Space::new().height(0).into();
    };
    let id = review.id;
    let cancel = control(
        state,
        owner,
        &format!("sharing-cancel:{id}"),
        "Cancel",
        true,
        Message::CancelSharing(id),
    );
    let apply = if can_confirm(state, id) {
        control(
            state,
            owner,
            &format!("sharing-confirm:{id}"),
            if review.capability.is_revocation() {
                "Stop sharing"
            } else {
                "Share folder"
            },
            true,
            Message::ConfirmSharing(id),
        )
    } else {
        control(
            state,
            owner,
            &format!("sharing-refresh:{id}"),
            "Review again",
            can_refresh(state, id),
            Message::RefreshSharing(id),
        )
    };
    container(
        row![cancel, apply]
            .spacing(8)
            .wrap()
            .align_x(iced::alignment::Horizontal::Right),
    )
    .align_right(Length::Fill)
    .into()
}

#[cfg(test)]
mod return_focus_tests {
    use super::*;

    #[test]
    fn sharing_choices_disambiguate_display_names_with_the_complete_group_id() {
        let rows = [
            ("12345678-primary-0123", "Team"),
            ("12345678-other-0123", " Team "),
            ("blank", "  "),
            ("literal", "Unnamed group"),
            ("unique", "Friends"),
        ]
        .map(|(id, name)| GroupRecord {
            id: id.into(),
            name: name.into(),
            created_at: 0,
            members: vec![],
            resources: vec![],
        });
        let captions = GroupCaptions::new(&rows);
        for group in &rows[..4] {
            assert_eq!(captions.for_group(group).1, Some(group.id.as_str()));
        }
        assert_eq!(captions.for_group(&rows[2]).0, "Unnamed group");
        assert_eq!(captions.for_group(&rows[4]), ("Friends", None));
        assert_eq!(
            GroupCaptions::new(&rows[..1]).for_group(&rows[0]),
            ("Team", None)
        );
    }

    #[test]
    fn resized_sharing_review_returns_to_the_same_visible_folder() {
        let mut state = super::super::tests::ready();
        let context = state.context.clone().unwrap();
        let sets = &mut state.snapshot.as_mut().unwrap().sets;
        let reviewed = sets[0].clone();
        for id in ["second", "third"] {
            sets.push(SyncSet {
                id: id.into(),
                ..reviewed.clone()
            });
        }
        state.expanded_folder_details.insert(reviewed.id.clone());
        let origin = |state: &State, action| {
            active_return_origin(state, &context, &reviewed, "group", action)
        };

        assert_eq!(
            origin(&state, "review-unsharing"),
            Some(format!("review-unsharing:{}:group", reviewed.id))
        );
        assert!(resize_compact_overview(&mut state, true));
        assert!(state.compact_inspection.is_none());
        for action in ["review-sharing", "review-unsharing"] {
            assert_eq!(
                origin(&state, action),
                Some(format!("folder-overview:{}", reviewed.id))
            );
        }
        // A different generation, or a replacement folder at the same ID, must
        // not receive the old review's return focus.
        state.context.as_mut().unwrap().generation += 1;
        assert_eq!(origin(&state, "review-sharing"), None);
        state.context.as_mut().unwrap().generation = context.generation;
        state.snapshot.as_mut().unwrap().sets[0]
            .name
            .push_str(" replacement");
        assert_eq!(origin(&state, "review-sharing"), None);
        assert!(state.compact_inspection.is_none());
    }
}
