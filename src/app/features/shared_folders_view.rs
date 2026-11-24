use super::*;
use crate::app::{
    error_status_text_style, muted_text_style, primary_button_style,
    semantics::{self, Accessibility, Metadata, Target},
    semantics_groups, subtle_button_style,
};
use iced::widget::{Space, button, checkbox, column, container, responsive, row, scrollable, text};
use iced::{Element, Length};
use iced_winit::accessibility::{GroupRole, TextRole};

/// The eventual main-app bridge must map this module's SemanticTarget to its own
/// typed resolver. Missing registration disables BOTH keyboard and semantic action.
/// No Files/Transfers target is borrowed, and no UI action executes owner work here.
pub(crate) fn view<'a>(
    state: &'a State,
    owner: &'a Accessibility,
    bind: impl Fn(SemanticTarget) -> Option<Target> + Copy + 'a,
) -> Element<'a, Message> {
    responsive(move |size| Pane { state, owner, bind }.at_width(size.width)).into()
}

struct Pane<'a, F> {
    state: &'a State,
    owner: &'a Accessibility,
    bind: F,
}

#[derive(Clone, Copy)]
enum Appearance {
    Plain,
    Primary,
    Danger,
}

impl<'a, F: Fn(SemanticTarget) -> Option<Target> + Copy + 'a> Pane<'a, F> {
    fn control(
        &self,
        key: Control,
        caption: String,
        label: String,
        appearance: Appearance,
    ) -> Element<'a, Message> {
        let candidate = self.state.target(&key);
        let target = candidate.clone().and_then(self.bind);
        let message = target.as_ref().and(candidate).map(Message::Activate);
        let expanded = match &key {
            Control::Details(share) => Some(self.state.expanded(share)),
            Control::ReviewDetails(id, share) => Some(self.state.review_expanded(*id, share)),
            Control::UploadDetails(id, share) => Some(self.state.upload_expanded(*id, share)),
            Control::AdditionRecoveryDetails(row) => {
                Some(self.state.addition_recovery_expanded(row))
            }
            _ => None,
        };
        let style = match appearance {
            Appearance::Plain => subtle_button_style,
            Appearance::Primary => primary_button_style,
            Appearance::Danger => button::danger,
        };
        let content = button(text(caption).size(14).wrapping(text::Wrapping::WordOrGlyph))
            .padding([9, 12])
            .on_press_maybe(message.clone())
            .style(style);
        let keyboard = keyboard::keyboard_control_with_temporary_disable(
            self.state.id(&key),
            message,
            self.state.pending && self.state.eligible_in_projection(&key),
            content,
        );
        semantics::control(
            self.owner,
            self.state.id(&key),
            label,
            Metadata {
                expanded,
                ..Metadata::button()
            },
            target,
            keyboard,
        )
    }

    fn access_toggle(&self, key: Control, label: String, checked: bool) -> Element<'a, Message> {
        let candidate = self.state.target(&key);
        let target = candidate.clone().and_then(self.bind);
        let message = target.as_ref().and(candidate).map(Message::Activate);
        let content = checkbox(checked)
            .label(label.clone())
            .text_size(14)
            .text_wrapping(text::Wrapping::WordOrGlyph)
            .width(Length::Fill)
            .on_toggle_maybe(message.clone().map(|message| move |_| message.clone()));
        let keyboard = keyboard::keyboard_control_with_temporary_disable(
            self.state.id(&key),
            message,
            self.state.pending && self.state.eligible_in_projection(&key),
            content,
        );
        semantics::control(
            self.owner,
            self.state.id(&key),
            label,
            Metadata {
                role: iced_winit::accessibility::ControlRole::CheckBox,
                toggled: Some(checked),
                ..Metadata::button()
            },
            target,
            keyboard,
        )
    }

    fn simple(&self, key: Control, caption: &str, appearance: Appearance) -> Element<'a, Message> {
        self.control(key, caption.to_owned(), caption.to_owned(), appearance)
    }

    fn at_width(&self, width: f32) -> Element<'a, Message> {
        let compact = width < 640.0;
        let body = if let Some(key) = &self.state.stop_review {
            self.stop_review(key)
        } else {
            match &self.state.projection.screen {
                Screen::Overview => self.overview(compact),
                Screen::Review(review) => self.review(review),
                Screen::Browse(listing) => self.browse(listing, compact),
                Screen::AddFile(upload) => self.add_file(upload),
            }
        };
        semantics_groups::group(
            self.state.root_id.clone(),
            GroupRole::Region,
            "Shared folders".into(),
            container(body).id(self.state.root_id.clone()),
        )
    }

    fn status(&self, value: String, error: bool) -> Element<'a, Message> {
        let label = value.clone();
        let content = if error {
            text(value).size(14).style(error_status_text_style)
        } else {
            text(value).size(14).style(muted_text_style)
        };
        semantics_groups::text(
            self.state.status_id.clone(),
            TextRole::Status,
            label,
            true,
            content,
        )
    }

    fn overview(&self, compact: bool) -> Element<'a, Message> {
        let mut content = column![
            text("Browse current files from another device, or share a folder from this device.")
                .size(14)
                .style(muted_text_style),
        ]
        .spacing(12)
        .width(Length::Fill);
        let state = &self.state.projection;
        if state.pending_notifications > 0 {
            content = content.push(text(format!("{} saved folder stop notices await delivery. Other devices may still show an old sharing status.", state.pending_notifications))
                .size(14).wrapping(text::Wrapping::WordOrGlyph).style(muted_text_style));
        }
        match state.catalog {
            CatalogState::Loading => {
                content = content.push(self.status("Loading shared folders...".into(), false))
            }
            CatalogState::Failed(issue) => {
                content = content.push(self.status(issue_text(issue).into(), true));
                if state.refresh_available {
                    content = content.push(
                        text(if issue == Issue::RegistrationChanged {
                            "Use Refresh to reconnect."
                        } else {
                            "Use Refresh to check again."
                        })
                        .size(14),
                    );
                }
            }
            CatalogState::Ready => {}
        }
        content = content.push(text("Shared from this device").size(18));
        if state.own.is_empty() && matches!(state.catalog, CatalogState::Ready) {
            content = content.push(
                text("No folders are shared from this device.")
                    .size(14)
                    .style(muted_text_style),
            );
        }
        for share in &state.own {
            content = content.push(self.own_card(share, compact));
        }
        content = content.push(text("Available to you").size(18));
        if state.available.is_empty() && matches!(state.catalog, CatalogState::Ready) {
            content = content.push(
                text("No shared folders are currently available to this account.")
                    .size(14)
                    .style(muted_text_style),
            );
        }
        for share in &state.available {
            content = content.push(self.available_card(share, compact));
        }
        for recovery in &state.addition_recovery {
            let expanded = self.state.addition_recovery_expanded(recovery);
            let caption = if expanded {
                "Hide details"
            } else {
                "Show details"
            };
            let details: Element<'a, Message> = if expanded {
                text(identity(&recovery.key))
                    .size(13)
                    .wrapping(text::Wrapping::WordOrGlyph)
                    .into()
            } else {
                Space::new().height(0).into()
            };
            content = content.push(container(column![
                text(&recovery.name).size(16).wrapping(text::Wrapping::WordOrGlyph),
                text(if recovery.local_source_cleanup { "Temporary file cleanup is pending".into() }
                    else { format!("{} bytes · {}", recovery.size, if recovery.committed {
                        "Committed receipt saved" } else { "Outcome not confirmed" }) }).size(14),
                text(if recovery.local_source_cleanup {
                    "No file was uploaded. Refresh retries cleanup of the original empty temporary file."
                } else { "Recovery information is saved. This record does not resume the addition." })
                    .size(14).wrapping(text::Wrapping::WordOrGlyph).style(muted_text_style),
                details,
                self.control(Control::AdditionRecoveryDetails(recovery.clone()), caption.into(),
                    format!("{caption} for saved file addition {}", recovery.name), Appearance::Plain),
            ].spacing(6)).padding(12).width(Length::Fill).style(container::bordered_box));
        }
        let actions = row![
            self.simple(Control::Choose, "Share folder...", Appearance::Primary),
            self.simple(Control::Refresh, "Refresh", Appearance::Plain),
        ]
        .spacing(8)
        .width(Length::Fill)
        .wrap();
        let recovery_notice: Element<'a, Message> = if state.addition_recovery.is_empty() {
            Space::new().height(0).into()
        } else {
            container(
                text(format!(
                    "Saved file-addition recovery: {}",
                    state.addition_recovery.len()
                ))
                .size(14)
                .wrapping(text::Wrapping::WordOrGlyph),
            )
            .padding(iced::Padding {
                top: 8.0,
                ..iced::Padding::ZERO
            })
            .into()
        };
        iced::widget::Column::from_vec(vec![
            actions.into(),
            recovery_notice,
            container(self.pending())
                .padding(iced::Padding {
                    top: if self.state.pending { 8.0 } else { 0.0 },
                    ..iced::Padding::ZERO
                })
                .into(),
            container(
                scrollable(content)
                    .id(self.state.scroll_id.clone())
                    .spacing(4)
                    .height(Length::Fill),
            )
            .padding(iced::Padding {
                top: 8.0,
                ..iced::Padding::ZERO
            })
            .height(Length::Fill)
            .into(),
        ])
        .spacing(0)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn own_card(&self, share: &'a OwnShare, compact: bool) -> Element<'a, Message> {
        let control = Control::Details(share.key.clone());
        let retained_additions = share.additions.as_ref().is_some_and(|audience| {
            !matches!(share.phase, ExportPhase::Sharing)
                || share.cleanup_pending()
                || !audience.armed
        });
        let finish_cleanup = share
            .upload_cleanup
            .as_ref()
            .is_some_and(|cleanup| cleanup.cleanup_pending);
        let stop_caption = if finish_cleanup {
            "Finish cleanup for"
        } else {
            "Stop sharing"
        };
        let status = if share.cleanup_pending() {
            "Cleanup pending".to_owned()
        } else if share.notification_pending {
            "Stopped locally · Notification pending".to_owned()
        } else {
            export_phase(&share.phase).to_owned()
        };
        let title = row![
            text(&share.name)
                .size(18)
                .wrapping(text::Wrapping::WordOrGlyph)
                .width(Length::Fill),
            text(status).size(13).style(muted_text_style)
        ]
        .spacing(12)
        .width(Length::Fill);
        let mut details = column![
            self.access_details(&share.recipients, self.state.expanded(&share.key)),
            self.identity_slot(&share.key, Some(&share.local_path)),
        ]
        .spacing(4)
        .width(Length::Fill);
        if let Some(additions) = &share.additions {
            details = details.push(self.additions_details(
                additions,
                self.state.expanded(&share.key),
                retained_additions,
            ));
        }
        if self.state.expanded(&share.key)
            && let Some(cleanup) = &share.upload_cleanup
            && let Some(locator) = &cleanup.recovery_locator
        {
            details = details.push(
                text(format!("Original recovery location: {locator}"))
                    .size(13)
                    .wrapping(text::Wrapping::WordOrGlyph),
            );
        }
        let mut actions = row![
            self.details(&share.key, &share.name),
            self.control(
                Control::ManageAccess(share.key.clone()),
                "Manage access".into(),
                format!("Manage access to {}", self.own_label(share)),
                Appearance::Plain
            ),
            self.control(
                Control::Stop(share.key.clone()),
                format!("{stop_caption} {}", preview(&share.name, 36)),
                format!("{stop_caption} {}", self.own_label(share)),
                Appearance::Plain
            ),
        ];
        if share
            .upload_cleanup
            .as_ref()
            .is_some_and(|cleanup| cleanup.retained_recovery && cleanup.recovery_locator.is_some())
            && !share.stop_available
        {
            actions = actions.push(self.control(
                Control::InspectRecovery(share.key.clone()),
                "Inspect saved recovery".into(),
                format!("Inspect saved recovery for {}", self.own_label(share)),
                Appearance::Plain,
            ));
        }
        let actions = actions.spacing(8).width(Length::Fill).wrap();
        let feedback: Element<'a, Message> = if let ExportPhase::Failed(issue) = share.phase {
            text(issue_text(issue))
                .size(14)
                .style(error_status_text_style)
                .into()
        } else if matches!(share.phase, ExportPhase::Sharing) && share.announcement_incomplete {
            text("Sharing is active on this device. Some devices may not see the folder.")
                .size(14)
                .wrapping(text::Wrapping::WordOrGlyph)
                .style(muted_text_style)
                .into()
        } else {
            Space::new().height(0).into()
        };
        let access = self.access_summary(
            &share.recipients,
            "This access applies when sharing starts.",
            share.additions.is_some(),
            retained_additions,
        );
        let access: Element<'a, Message> =
            if share.additions.is_some() || share.upload_cleanup.is_some() {
                let mut content = column![access].spacing(8).width(Length::Fill);
                if let Some(additions) = &share.additions {
                    content =
                        content.push(self.additions_summary(additions, retained_additions, false));
                }
                if let Some(cleanup) = &share.upload_cleanup {
                    let unresolved = cleanup.cleanup_pending
                        || cleanup.retained_receipts > 0
                        || cleanup.storage_entered && !cleanup.staging_retired;
                    content = content.push(
                        text(if unresolved && cleanup.retained_recovery {
                            "Cleanup recovery is saved. Centeral can close normally."
                        } else if unresolved {
                            "Finishing new-file cleanup. Keep Centeral open."
                        } else if cleanup.staging_retired {
                            "New-file cleanup complete."
                        } else {
                            "No new-file storage was entered."
                        })
                        .size(14)
                        .wrapping(text::Wrapping::WordOrGlyph),
                    );
                }
                content.into()
            } else {
                access
            };
        let additions_or_cleanup = share.additions.is_some()
            || share.cleanup_pending
            || share.upload_cleanup.is_some()
            || share.notification_pending;
        let content = column![
            title,
            text(if additions_or_cleanup {
                "Folder sharing · This device"
            } else {
                "Read-only · This device"
            })
            .size(14),
            access,
            feedback,
            details,
            actions
        ]
        .spacing(if compact { 6 } else { 8 });
        semantics_groups::group(
            self.state.semantic_id(&control),
            GroupRole::Group,
            format!(
                "{}. {}",
                self.own_label(share),
                if additions_or_cleanup {
                    "Folder sharing."
                } else {
                    "Read-only."
                }
            ),
            container(content)
                .padding(12)
                .width(Length::Fill)
                .style(container::bordered_box),
        )
    }

    fn available_card(&self, share: &'a AvailableShare, compact: bool) -> Element<'a, Message> {
        let control = Control::Details(share.key.clone());
        let source = if share.device_name.is_empty() {
            format!("Device: {}", preview(&share.key.device_id, 20))
        } else {
            format!("From {}", share.device_name)
        };
        let mut content = column![
            text(&share.name)
                .size(18)
                .wrapping(text::Wrapping::WordOrGlyph),
            text(format!("Read-only browsing · {source}")).size(14),
            text(format!("Account: {}", preview(&share.key.account_id, 20)))
                .size(13)
                .style(muted_text_style)
        ]
        .spacing(if compact { 6 } else { 8 });
        let feedback: Element<'a, Message> = if let Some(issue) = share.issue {
            text(issue_text(issue))
                .size(14)
                .style(error_status_text_style)
                .into()
        } else if self
            .state
            .projection
            .addition_recovery
            .iter()
            .any(|row| row.key == share.key)
        {
            text("A previous file addition has saved recovery information.")
                .size(14)
                .wrapping(text::Wrapping::WordOrGlyph)
                .style(muted_text_style)
                .into()
        } else if !share.browse_available {
            text("Browsing is not available for this folder.")
                .size(14)
                .style(muted_text_style)
                .into()
        } else {
            Space::new().height(0).into()
        };
        content = content
            .push(feedback)
            .push(self.identity_slot(&share.key, None))
            .push(
                row![
                    self.control(
                        Control::Browse(share.key.clone()),
                        format!("Browse {}", preview(&share.name, 40)),
                        format!("Browse {}. {}", share.name, identity(&share.key)),
                        Appearance::Primary
                    ),
                    self.details(&share.key, &share.name),
                    self.control(
                        Control::CheckAdditions(share.key.clone()),
                        "Check file additions".into(),
                        format!(
                            "Check file additions for {} on {}",
                            share.name, share.device_name
                        ),
                        Appearance::Plain
                    ),
                ]
                .spacing(8)
                .width(Length::Fill)
                .wrap(),
            );
        semantics_groups::group(
            self.state.semantic_id(&control),
            GroupRole::Group,
            format!(
                "{}. Read-only browsing. {source}. {}",
                share.name,
                identity(&share.key)
            ),
            container(content)
                .padding(12)
                .width(Length::Fill)
                .style(container::bordered_box),
        )
    }

    fn own_label(&self, share: &OwnShare) -> String {
        let peers = &self.state.projection.own;
        let normalized = normalized_name(&share.name);
        if peers
            .iter()
            .filter(|row| normalized_name(&row.name) == normalized)
            .count()
            <= 1
        {
            return display_name(&share.name);
        }
        // Exact keys still bind every action; a short identity only disambiguates labels.
        let accounts: Vec<_> = peers.iter().map(|row| row.key.account_id.clone()).collect();
        let devices: Vec<_> = peers.iter().map(|row| row.key.device_id.clone()).collect();
        let exports: Vec<_> = peers.iter().map(|row| row.key.export_id.clone()).collect();
        format!(
            "{} (folder {}; device {}; account {})",
            display_name(&share.name),
            unique_preview(&share.key.export_id, &exports),
            unique_preview(&share.key.device_id, &devices),
            unique_preview(&share.key.account_id, &accounts)
        )
    }

    fn access_summary(
        &self,
        summary: &'a AccessSummary,
        prospective_notice: &'static str,
        reading_context: bool,
        retained: bool,
    ) -> Element<'a, Message> {
        let heading = if retained {
            "Last reviewed read access"
        } else if reading_context {
            "Read access"
        } else {
            "Access"
        };
        let mut content = column![text(heading).size(13).style(muted_text_style)]
            .spacing(4)
            .width(Length::Fill);
        match summary {
            AccessSummary::Checking => {
                content = content.push(text("Checking access...").size(14));
            }
            AccessSummary::Unavailable(issue) => {
                let message = match issue {
                    Issue::Changed => "Access changed. Current permissions could not be confirmed.",
                    Issue::PermissionLost => "Access to this folder is no longer available.",
                    Issue::Unavailable => "The folder’s access information is unavailable.",
                    Issue::RegistrationChanged
                    | Issue::Unsupported
                    | Issue::Io
                    | Issue::Cancelled => "Current access could not be confirmed.",
                };
                content =
                    content.push(text(message).size(14).wrapping(text::Wrapping::WordOrGlyph));
            }
            AccessSummary::Current(snapshot) => {
                if snapshot.prospective && !retained && !prospective_notice.is_empty() {
                    content = content.push(
                        text(prospective_notice)
                            .size(14)
                            .wrapping(text::Wrapping::WordOrGlyph),
                    );
                }
                for (account, label) in snapshot.accounts.iter().zip(account_labels(snapshot)) {
                    let rights = if retained {
                        if account.rights.effective.read {
                            "Read allowed in last review"
                        } else {
                            "No read access in last review"
                        }
                    } else if reading_context {
                        if account.rights.effective.read {
                            "Can read files"
                        } else {
                            "No read access"
                        }
                    } else {
                        rights_text(account.rights.effective)
                    };
                    content = content.push(
                        text(format!("{label} · {rights}"))
                            .size(14)
                            .wrapping(text::Wrapping::WordOrGlyph),
                    );
                }
                if snapshot.accounts.is_empty() {
                    content = content.push(
                        text(if retained {
                            "No accounts in the last review."
                        } else {
                            "No accounts have confirmed access."
                        })
                        .size(14),
                    );
                }
                if !snapshot.groups.is_empty() && !retained {
                    content = content.push(text("These are the known account rights. Allowed group rules also cover eligible future members, within device and resource permissions.")
                        .size(13).wrapping(text::Wrapping::WordOrGlyph).style(muted_text_style));
                }
            }
        }
        content.into()
    }

    fn access_details(&self, summary: &'a AccessSummary, expanded: bool) -> Element<'a, Message> {
        let mut content = column![].spacing(4).width(Length::Fill);
        if !expanded {
            return content.into();
        }
        let AccessSummary::Current(snapshot) = summary else {
            return content.into();
        };
        let mut values = vec![format!(
            "Access policy revision: {}",
            snapshot.policy_revision
        )];
        for (account, label) in snapshot.accounts.iter().zip(account_labels(snapshot)) {
            values.push(format!("{label} — Account ID: {}", account.rights.account));
            values.push(format!(
                "Resource rights: {} · Requested: {} · Effective: {}",
                rights_text(account.rights.resource_rights),
                rights_text(account.rights.requested),
                rights_text(account.rights.effective)
            ));
            if let Some(status) = account.status {
                values.push(format!(
                    "Account connection: {} (does not grant folder access)",
                    match status {
                        centeral_sdk::protocol::ConnectionStatus::PendingOutgoing => "Request sent",
                        centeral_sdk::protocol::ConnectionStatus::PendingIncoming =>
                            "Request received",
                        centeral_sdk::protocol::ConnectionStatus::Connected => "Connected",
                        centeral_sdk::protocol::ConnectionStatus::Blocked => "Blocked",
                    }
                ));
            }
            for source in &account.rights.sources {
                let principal = match &source.principal {
                    centeral_sdk::live_folder_policy::FolderPrincipal::Account { account } => {
                        format!("Account ID: {account}")
                    }
                    centeral_sdk::live_folder_policy::FolderPrincipal::Group { group_id } => {
                        format!("Group ID: {group_id}")
                    }
                };
                values.push(format!(
                    "Grant source — {principal} · {}",
                    rights_text(source.rights)
                ));
            }
        }
        for device in &snapshot.linked_devices {
            values.push(format!(
                "Linked device: {} · Device ID: {}",
                device.name, device.id
            ));
        }
        for group in &snapshot.groups {
            values.push(format!(
                "Resource group: {} · Group ID: {}",
                group.name, group.id
            ));
            for member in &group.members {
                let role = match member.role {
                    centeral_sdk::protocol::GroupRole::Admin => "Admin",
                    centeral_sdk::protocol::GroupRole::Member => "Member",
                    centeral_sdk::protocol::GroupRole::Spectator => "Spectator",
                };
                values.push(format!(
                    "Member account: {} · Group role: {role}",
                    member.public_key
                ));
            }
        }
        values.push("Known devices are not an exhaustive inventory of other accounts’ devices. Group roles and connection status do not grant folder access.".into());
        for value in values {
            content = content.push(text(value).size(13).wrapping(text::Wrapping::WordOrGlyph));
        }
        content.into()
    }

    fn policy_details(
        &self,
        choices: Option<&'a AccessChoices>,
        expanded: bool,
    ) -> Element<'a, Message> {
        let mut content = column![].spacing(4).width(Length::Fill);
        if !expanded {
            return content.into();
        }
        if let Some(choices) = choices {
            content = content.push(
                text(format!(
                    "Folder policy version: {} · Ceiling: {}",
                    choices.policy.version,
                    rights_text(choices.policy.ceiling)
                ))
                .size(13)
                .wrapping(text::Wrapping::WordOrGlyph),
            );
            for grant in &choices.policy.grants {
                let principal = match &grant.principal {
                    centeral_sdk::live_folder_policy::FolderPrincipal::Account { account } => {
                        format!("Account ID: {account}")
                    }
                    centeral_sdk::live_folder_policy::FolderPrincipal::Group { group_id } => {
                        format!("Group ID: {group_id}")
                    }
                };
                content = content.push(
                    text(format!(
                        "Folder rule — {principal} · {}",
                        rights_text(grant.rights)
                    ))
                    .size(13)
                    .wrapping(text::Wrapping::WordOrGlyph),
                );
            }
        }
        content.into()
    }

    fn identity_slot(&self, key: &ShareKey, path: Option<&'a str>) -> Element<'a, Message> {
        let mut details = column![].spacing(4).width(Length::Fill);
        if self.state.expanded(key) {
            if let Some(path) = path {
                details = details.push(
                    text(format!("Local folder: {path}"))
                        .size(13)
                        .wrapping(text::Wrapping::WordOrGlyph),
                );
            }
            details = details
                .push(
                    text(format!("Account: {}", key.account_id))
                        .size(13)
                        .wrapping(text::Wrapping::WordOrGlyph),
                )
                .push(
                    text(format!("Device: {}", key.device_id))
                        .size(13)
                        .wrapping(text::Wrapping::WordOrGlyph),
                )
                .push(
                    text(format!(
                        "Export: {} · Revision: {}",
                        key.export_id, key.revision
                    ))
                    .size(13)
                    .wrapping(text::Wrapping::WordOrGlyph),
                )
                .push(
                    text(format!(
                        "Resource: {} / {}",
                        key.resource.app_id, key.resource.resource_id
                    ))
                    .size(13)
                    .wrapping(text::Wrapping::WordOrGlyph),
                )
                .push(
                    text(format!("Public key: {}", key.public_key))
                        .size(13)
                        .wrapping(text::Wrapping::WordOrGlyph),
                );
        }
        // Always retain the same column slot before the same action-row slot.
        details.into()
    }

    fn details(&self, key: &ShareKey, name: &str) -> Element<'a, Message> {
        let caption = if self.state.expanded(key) {
            "Hide details"
        } else {
            "Details"
        };
        self.control(
            Control::Details(key.clone()),
            caption.into(),
            self.state
                .projection
                .own
                .iter()
                .find(|share| share.key == *key)
                .map(|share| format!("{caption} for {}", self.own_label(share)))
                .unwrap_or_else(|| format!("{caption} for {name}. {}", identity(key))),
            Appearance::Plain,
        )
    }

    fn additions_summary(
        &self,
        audience: &'a AdditionsAudience,
        retained: bool,
        prospective_group: bool,
    ) -> Element<'a, Message> {
        let retained = retained || !audience.prospective && !audience.armed;
        let mut content = column![
            text(if retained {
                "Last reviewed new-file permissions"
            } else {
                "New-file permissions"
            })
            .size(16),
            text("Existing names are preserved. Files cannot be overwritten, edited or deleted.")
                .size(14)
                .wrapping(text::Wrapping::WordOrGlyph)
        ]
        .spacing(4)
        .width(Length::Fill);
        if !audience.new_file_only || !audience.current && !retained {
            return content
                .push(text("Current additions permissions could not be confirmed.").size(14))
                .into();
        }
        let prospective_group = prospective_group && audience.prospective && !retained;
        if !prospective_group {
            content = content.push(
                text(if retained {
                    "New-file additions are inactive."
                } else if audience.prospective {
                    "These additions apply only after Start sharing."
                } else if audience.armed {
                    "New-file additions are active for this folder."
                } else {
                    "New-file additions are not active."
                })
                .size(14)
                .wrapping(text::Wrapping::WordOrGlyph),
            );
        }
        let options: Vec<_> = audience
            .accounts
            .iter()
            .map(|account| {
                let metadata = audience
                    .policy
                    .accounts
                    .iter()
                    .find(|row| row.account == account.account);
                AccessOption {
                    principal: centeral_sdk::live_folder_policy::FolderPrincipal::Account {
                        account: account.account.clone(),
                    },
                    display_name: metadata.and_then(|row| row.display_name.clone()),
                    is_local: metadata.is_some_and(|row| row.is_local),
                    add_available: false,
                }
            })
            .collect();
        for (account, label) in audience.accounts.iter().zip(option_labels(&options)) {
            let permission = if retained {
                if account.can_add_new_files {
                    "Allowed in last review"
                } else {
                    "Not allowed in last review"
                }
            } else if audience.prospective && !prospective_group {
                if account.can_add_new_files {
                    "Can add new files after Start sharing"
                } else {
                    "Cannot add files after Start sharing"
                }
            } else if account.can_add_new_files {
                "Can add new files"
            } else {
                "Cannot add files"
            };
            content = content.push(
                text(format!("{label} · {permission}"))
                    .size(14)
                    .wrapping(text::Wrapping::WordOrGlyph),
            );
        }
        if audience.accounts.is_empty() {
            content = content.push(
                text(if retained {
                    "No accounts in the last review."
                } else {
                    "No accounts have confirmed additions access."
                })
                .size(14),
            );
        }
        content = content.push(text(if retained { "Last reviewed settings, not current permission to add files." }
            else if audience.prospective { "Each device will still need resource permission and the selected folder rules." }
            else { "These are current account results. Each device still needs resource permission and the selected folder rules." })
            .size(13).wrapping(text::Wrapping::WordOrGlyph).style(muted_text_style));
        content
            .push(
                text(format!(
                    "File limit: {} · Receiving limit: {}",
                    crate::app::features::transfers::human_size(audience.limits.max_file_bytes),
                    crate::app::features::transfers::human_size(
                        audience.limits.max_receiving_bytes
                    )
                ))
                .size(13)
                .wrapping(text::Wrapping::WordOrGlyph)
                .style(muted_text_style),
            )
            .into()
    }

    fn additions_details(
        &self,
        audience: &'a AdditionsAudience,
        expanded: bool,
        retained: bool,
    ) -> Element<'a, Message> {
        let mut content = column![].spacing(4).width(Length::Fill);
        if !expanded {
            return content.into();
        }
        let scope = &audience.policy.scope;
        let mut values = vec![
            format!("Additions policy revision: {}", audience.policy.revision),
            format!(
                "Additions provider: {} · Export: {} · Revision: {}",
                scope.target.provider_instance,
                scope.target.export_id,
                scope.target.export_revision
            ),
            format!(
                "Additions account: {} · Device: {}",
                scope.account, scope.device
            ),
            format!(
                "Additions resource: {} / {}",
                scope.resource.app_id, scope.resource.resource_id
            ),
            format!(
                "Additions public key: {} · Root binding: {}",
                scope.public_key, scope.root_binding
            ),
        ];
        if let Some(policy) = &audience.policy.policy {
            values.push(format!(
                "Additions policy version: {} · Read ceiling: {} · New-file ceiling: {}",
                policy.version, policy.ceiling.read, policy.ceiling.write
            ));
            for grant in &policy.grants {
                let principal = match &grant.principal {
                    centeral_sdk::live_folder_policy::FolderPrincipal::Account { account } => {
                        format!("Account ID: {account}")
                    }
                    centeral_sdk::live_folder_policy::FolderPrincipal::Group { group_id } => {
                        format!("Group ID: {group_id}")
                    }
                };
                values.push(format!(
                    "Additions rule — {principal} · Read: {} · New files: {}",
                    grant.rights.read, grant.rights.write
                ));
            }
        }
        let permission = if retained {
            "Last reviewed new-file permission"
        } else if audience.prospective {
            "New-file permission after Start sharing"
        } else {
            "Can add new files"
        };
        for account in &audience.accounts {
            values.push(format!(
                "Account ID: {} · {permission}: {}",
                account.account, account.can_add_new_files
            ));
        }
        for account in &audience.policy.audience {
            values.push(format!("Account ID: {} · Resource rights: {} · Requested: {} · Readonly protocol effective rights: {}",
                account.account, rights_text(account.resource_rights), rights_text(account.requested), rights_text(account.effective)));
        }
        for group in &audience.policy.groups {
            values.push(format!(
                "Resource group: {} · Group ID: {}",
                group.name, group.id
            ));
            for member in &group.members {
                values.push(format!(
                    "Group member account: {} · Role: {:?}",
                    member.public_key, member.role
                ));
            }
        }
        for device in &audience.linked_devices {
            values.push(format!(
                "Linked device: {} · Device ID: {}",
                device.name, device.id
            ));
        }
        for value in values {
            content = content.push(text(value).size(13).wrapping(text::Wrapping::WordOrGlyph));
        }
        content.into()
    }

    fn additions_editor(
        &self,
        review: &'a Review,
        draft: &'a AdditionsDraft,
    ) -> Element<'a, Message> {
        let Some(choices) = review.access.as_ref() else {
            return self.form(
                self.status(
                    "Folder access choices are no longer available.".into(),
                    true,
                ),
                self.simple(
                    Control::CancelAdditionsEdit(review.id),
                    "Back",
                    Appearance::Plain,
                ),
            );
        };
        let mut content = column![text("Choose new-file additions").size(20),
            text(format!("Local folder: {}", review.local_path)).size(14).wrapping(text::Wrapping::WordOrGlyph),
            text("New files only. Existing files cannot be replaced, changed or deleted.")
                .size(14).wrapping(text::Wrapping::WordOrGlyph),
            text("Prepare allows files up to 64 MiB, with 64 MiB total temporary upload space.")
                .size(14).wrapping(text::Wrapping::WordOrGlyph),
            column![text("Folder permissions").size(16),
                self.access_toggle(Control::AdditionsReadEnabled(review.id), "Allow reading this folder".into(), draft.policy.ceiling.read),
                self.access_toggle(Control::AdditionsConsent(review.id), "Allow new files only".into(), draft.consent),
                text("Adding files requires reading. Turning off reading also turns off additions for that permission.")
                    .size(13).wrapping(text::Wrapping::WordOrGlyph).style(muted_text_style)]
                .spacing(6).width(Length::Fill)]
            .spacing(8).width(Length::Fill);
        if !draft.consent {
            content = content.push(
                text("Select Allow new files only before preparing this folder.")
                    .size(14)
                    .wrapping(text::Wrapping::WordOrGlyph),
            );
        }
        content = content.push(
            row![
                text("Accounts and groups").size(16),
                text("Choose who may use the permissions above.")
                    .size(13)
                    .style(muted_text_style)
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center)
            .width(Length::Fill)
            .wrap(),
        );
        for (option, label) in choices.options.iter().zip(option_labels(&choices.options)) {
            let grant = draft
                .policy
                .grants
                .iter()
                .find(|grant| grant.principal == option.principal);
            let read = grant.is_some_and(|grant| grant.rights.read);
            let add = grant.is_some_and(|grant| grant.rights.write);
            let named = match &option.principal {
                centeral_sdk::live_folder_policy::FolderPrincipal::Account { .. } => {
                    format!("Account · {label}")
                }
                centeral_sdk::live_folder_policy::FolderPrincipal::Group { .. } => {
                    format!("Group · {label}")
                }
            };
            let read_control = Control::AdditionsReadPrincipal(review.id, option.principal.clone());
            let read_action = if !option.add_available && grant.is_some() && !read {
                self.simple(
                    read_control,
                    &format!("Remove unavailable rule · {named}"),
                    Appearance::Plain,
                )
            } else {
                self.access_toggle(read_control, format!("Read files · {named}"), read)
            };
            let mut entry = column![
                read_action,
                self.access_toggle(
                    Control::AdditionsPrincipal(review.id, option.principal.clone()),
                    format!("New files only · {named}"),
                    add
                )
            ]
            .spacing(6)
            .width(Length::Fill);
            if !option.add_available {
                entry = entry.push(text("This rule is unavailable. Existing access can be removed; no new access can be added.")
                .size(13).wrapping(text::Wrapping::WordOrGlyph));
            }
            content = content.push(entry);
        }
        content = content.push(column![
            text("Any selected rule may allow access.").size(14).wrapping(text::Wrapping::WordOrGlyph),
            text("Prepare checks access and may create temporary files. Cancel then waits for cleanup.")
                .size(14).wrapping(text::Wrapping::WordOrGlyph)]
            .spacing(6).width(Length::Fill));
        let preparing = self
            .state
            .pending_additions
            .as_ref()
            .is_some_and(|(id, key)| *id == review.id && *key == review.key);
        let cancel = if preparing {
            Control::CancelReview(review.id)
        } else {
            Control::CancelAdditionsEdit(review.id)
        };
        let actions = row![
            self.simple(
                cancel,
                if preparing { "Cancel" } else { "Cancel edit" },
                Appearance::Plain
            ),
            self.simple(
                Control::PrepareAdditions(review.id),
                "Prepare additions",
                Appearance::Primary
            )
        ]
        .spacing(8)
        .width(Length::Fill)
        .wrap();
        self.form(content.into(), actions.into())
    }

    fn recovery_inspection(
        &self,
        review: &'a Review,
        report: &'a Option<RecoveryInspection>,
    ) -> Element<'a, Message> {
        let mut content = column![
            text("Inspect saved recovery").size(20).wrapping(text::Wrapping::WordOrGlyph),
            text("Inspect the selected folder before deciding whether empty recovery data can be removed.")
                .size(14).wrapping(text::Wrapping::WordOrGlyph),
        ].spacing(10).width(Length::Fill);
        if !review.local_path.is_empty() {
            content = content.push(
                text(format!("Selected folder: {}", review.local_path))
                    .size(13)
                    .wrapping(text::Wrapping::WordOrGlyph)
                    .style(muted_text_style),
            );
        }
        if let Some(report) = report {
            content = content.push(
                text(format!(
                    "{} saved operations · {} unresolved",
                    report.saved_operations, report.unresolved_operations
                ))
                .size(14)
                .wrapping(text::Wrapping::WordOrGlyph),
            );
            let explanation = match report.empty_cleanup {
                Some(EmptyRecoveryState::Eligible) => {
                    "This private recovery directory is empty. Remove only its saved metadata? Your files and shared folders will not be removed. Pending device notifications remain separate."
                }
                Some(EmptyRecoveryState::Retiring) => {
                    "Removing the confirmed empty recovery data and saving the local result…"
                }
                Some(EmptyRecoveryState::Completed) => {
                    "Empty recovery data removed. The local result is saved. This does not confirm delivery to other devices or restart sharing."
                }
                None => {
                    "These records do not verify current file contents or restore the original sharing session. Saved recovery remains."
                }
            };
            content = content.push(
                text(explanation)
                    .size(14)
                    .wrapping(text::Wrapping::WordOrGlyph)
                    .style(muted_text_style),
            );
        } else {
            let message = match review.phase {
                ExportPhase::Failed(issue) => format!("Recovery could not be completed: {}", issue_text(issue)),
                ExportPhase::Stopping => "Waiting for inspection to close. If the folder chooser is still open, cancel it there.".into(),
                _ if review.local_path.is_empty() => "Choose a folder in the system chooser, or cancel that chooser to return.".into(),
                _ => "Reading saved recovery records…".into(),
            };
            content =
                content.push(self.status(message, matches!(review.phase, ExportPhase::Failed(_))));
        }
        if report.is_some()
            && let ExportPhase::Failed(issue) = review.phase
        {
            content = content.push(self.status(
                format!("Recovery could not be completed: {}", issue_text(issue)),
                true,
            ));
        }
        if report.is_some() && matches!(review.phase, ExportPhase::Stopping) {
            content = content.push(self.status("Waiting for inspection to close.".into(), false));
        }
        let cancel = self.simple(
            Control::CancelReview(review.id),
            if matches!(review.phase, ExportPhase::Stopping) {
                "Closing inspection…"
            } else if report.is_some() || matches!(review.phase, ExportPhase::Failed(_)) {
                "Close"
            } else {
                "Cancel"
            },
            Appearance::Plain,
        );
        let actions = if report
            .as_ref()
            .is_some_and(|report| report.empty_cleanup == Some(EmptyRecoveryState::Eligible))
        {
            row![
                cancel,
                self.simple(
                    Control::RetireEmptyRecovery(review.id),
                    "Remove empty recovery data",
                    Appearance::Primary
                )
            ]
            .spacing(8)
            .wrap()
            .into()
        } else {
            cancel
        };
        self.form(content.into(), actions)
    }

    fn review(&self, review: &'a Review) -> Element<'a, Message> {
        if let ReviewPurpose::InspectRecovery { report } = &review.purpose {
            return self.recovery_inspection(review, report);
        }
        if let Some(draft) = self.state.additions_draft(review) {
            return self.additions_editor(review, draft);
        }
        if let Some(draft) = self.state.access_draft(review) {
            return self.access_editor(review, draft);
        }
        let managing = matches!(&review.purpose, ReviewPurpose::ManageAccess { .. });
        let additions_selected = matches!(
            review.additions,
            Some(AdditionsPreparation::Preparing { .. } | AdditionsPreparation::Prepared { .. })
        );
        // Scope both named permission lists together only for a confirmed start preview.
        let prospective_group = !managing
            && !self.state.additions_invalidated(review)
            && matches!(&review.additions, Some(AdditionsPreparation::Prepared { audience, .. })
                if audience.current && audience.prospective && audience.new_file_only)
            && matches!(&review.recipients, AccessSummary::Current(snapshot) if snapshot.prospective);
        let retained_write = !additions_selected
            && review
                .access
                .as_ref()
                .is_some_and(|choices| choices.requested_write_retained);
        let retained_edit_help = "Existing requests to add files are kept unless you turn off their rule. Adding files requires separate approval for this folder. Existing files cannot be changed or deleted.";
        let recovering = matches!(
            &review.purpose,
            ReviewPurpose::ManageAccess { recovery: true, .. }
        );
        let applying = matches!(
            &review.purpose,
            ReviewPurpose::ManageAccess {
                preview: Some(_),
                recovery: false,
                ..
            }
        );
        let feedback: Element<'a, Message> = if !matches!(review.phase, ExportPhase::Ready)
            || recovering
        {
            let mut feedback = column![self.status(
                if recovering {
                    "Current access could not be confirmed. Review it again before applying.".into()
                } else {
                    export_phase(&review.phase).into()
                },
                matches!(review.phase, ExportPhase::Failed(_))
            )]
            .spacing(6);
            if matches!(review.phase, ExportPhase::Failed(_)) && review.cancel_available {
                feedback = feedback.push(text("Cancel to return to shared folders.").size(14));
            }
            if retained_write && !managing {
                feedback = feedback.push(
                    text(retained_edit_help)
                        .size(14)
                        .wrapping(text::Wrapping::WordOrGlyph),
                );
            }
            feedback.into()
        } else if (retained_write && !managing) || applying {
            let mut feedback = column![].spacing(6).width(Length::Fill);
            if retained_write && !managing {
                feedback = feedback.push(
                    text(retained_edit_help)
                        .size(14)
                        .wrapping(text::Wrapping::WordOrGlyph),
                );
            }
            if applying {
                feedback = feedback.push(text("Applying access changes ends current folder transfers. Copies already saved remain on their devices.")
                    .size(14).wrapping(text::Wrapping::WordOrGlyph));
            }
            feedback.into()
        } else {
            Space::new().height(0).into()
        };
        let expanded = self.state.review_expanded(review.id, &review.key);
        // Keep the detail slot and its control in stable sibling positions.
        let mut details = column![
            self.access_details(&review.recipients, expanded),
            self.policy_details(review.access.as_ref(), expanded)
        ]
        .spacing(4)
        .width(Length::Fill);
        if let Some(AdditionsPreparation::Prepared { audience, .. }) = &review.additions {
            details = details.push(self.additions_details(audience, expanded, false));
        }
        if expanded {
            for value in [
                format!(
                    "Export: {} · Revision: {}",
                    review.key.export_id, review.key.revision
                ),
                format!("App: {}", review.key.app_id),
                format!("Public key: {}", review.key.public_key),
                format!(
                    "Resource: {} / {}",
                    review.key.resource.app_id, review.key.resource.resource_id
                ),
                format!("Account: {}", review.key.account_id),
                format!("Device: {}", review.key.device_id),
            ] {
                details = details.push(text(value).size(14).wrapping(text::Wrapping::WordOrGlyph));
            }
        }
        let caption = if expanded {
            "Hide details"
        } else {
            "Show details"
        };
        let disclosure = self.control(
            Control::ReviewDetails(review.id, review.key.clone()),
            caption.into(),
            format!("{caption} for selected folder {}", review.local_path),
            Appearance::Plain,
        );
        let change: Element<'a, Message> = if review.access.is_some() {
            let explanation: Element<'a, Message> = if matches!(
                review.additions,
                Some(AdditionsPreparation::Prepared { .. })
            ) {
                container(text("Changing access requires cancelling this review and selecting the folder again.")
                    .size(14).wrapping(text::Wrapping::WordOrGlyph))
                    .padding(iced::Padding { bottom: 4.0, ..iced::Padding::ZERO }).into()
            } else if matches!(&review.purpose, ReviewPurpose::StartSharing)
                && matches!(review.phase, ExportPhase::Ready)
                && !review.start_available
            {
                container(
                    text("Review access before sharing this folder.")
                        .size(14)
                        .wrapping(text::Wrapping::WordOrGlyph),
                )
                .padding(iced::Padding {
                    bottom: 4.0,
                    ..iced::Padding::ZERO
                })
                .into()
            } else {
                Space::new().height(0).into()
            };
            let content = column![
                explanation,
                self.simple(
                    Control::ChangeAccess(review.id),
                    "Change access",
                    Appearance::Plain
                )
            ]
            .spacing(0)
            .width(Length::Fill);
            if matches!(
                review.additions,
                Some(AdditionsPreparation::Available { .. })
            ) {
                content
                    .push(self.simple(
                        Control::ChangeAdditions(review.id),
                        "Choose new-file additions",
                        Appearance::Plain,
                    ))
                    .into()
            } else {
                content.into()
            }
        } else {
            Space::new().height(0).into()
        };
        let access = self.access_summary(
            &review.recipients,
            if managing {
                "This access applies only after you choose Apply access."
            } else if prospective_group {
                ""
            } else if additions_selected {
                "Read access applies only after Start sharing."
            } else {
                "This access applies when sharing starts."
            },
            additions_selected,
            false,
        );
        let access: Element<'a, Message> = if managing && retained_write {
            column![
                access,
                text(retained_edit_help)
                    .size(14)
                    .wrapping(text::Wrapping::WordOrGlyph)
            ]
            .spacing(8)
            .width(Length::Fill)
            .into()
        } else {
            access
        };
        let access: Element<'a, Message> = if self.state.additions_invalidated(review) {
            column![access, text("Preparation no longer applies. Cancel and select this folder again before allowing new files.")
                .size(14).wrapping(text::Wrapping::WordOrGlyph)].spacing(8).into()
        } else {
            match &review.additions {
                Some(AdditionsPreparation::Prepared { audience, .. }) => {
                    let permissions = column![
                        self.additions_summary(audience, false, prospective_group),
                        access
                    ]
                    .spacing(8);
                    if prospective_group {
                        column![
                            text("Permissions after Start sharing").size(16),
                            permissions
                        ]
                        .spacing(8)
                        .into()
                    } else {
                        permissions.into()
                    }
                }
                Some(AdditionsPreparation::Preparing { .. }) => column![
                    access,
                    text(
                        "Preparing new-file additions. Cancel keeps the original cleanup reachable."
                    )
                    .size(14)
                    .wrapping(text::Wrapping::WordOrGlyph)
                ]
                .spacing(8)
                .into(),
                Some(AdditionsPreparation::Unavailable(_)) => column![
                    access,
                    text(
                        "New-file preparation is unavailable. Cancel and select this folder again."
                    )
                    .size(14)
                    .wrapping(text::Wrapping::WordOrGlyph)
                ]
                .spacing(8)
                .into(),
                _ => access,
            }
        };
        // Manage already states the effective or unconfirmed rights and its next decision.
        // Keep the slot stable without promising that external access has stayed unchanged.
        let guidance: Element<'a, Message> = if managing {
            Space::new().height(0).into()
        } else {
            text("Only Start sharing makes this selected folder available. Opening it elsewhere does not start synchronization.")
                .size(14).wrapping(text::Wrapping::WordOrGlyph).style(muted_text_style).into()
        };
        let content = column![
            text(if managing {
                "Review folder access"
            } else {
                "Review folder sharing"
            })
            .size(20)
            .wrapping(text::Wrapping::WordOrGlyph),
            text(
                if matches!(review.additions, Some(AdditionsPreparation::Unavailable(_))) {
                    "New-file access could not be confirmed"
                } else if prospective_group {
                    "New files only"
                } else if additions_selected {
                    "New files only · Existing files cannot be edited or deleted"
                } else if managing {
                    "Reading access · Adding files needs separate approval"
                } else {
                    "Read-only · This share cannot accept edits"
                }
            )
            .size(14)
            .wrapping(text::Wrapping::WordOrGlyph),
            feedback,
            text(format!("Local folder: {}", review.local_path))
                .size(14)
                .wrapping(text::Wrapping::WordOrGlyph),
            access,
            change,
            guidance,
            column![details, disclosure].spacing(4).width(Length::Fill),
        ]
        .spacing(12)
        .width(Length::Fill);
        let decision: Element<'a, Message> = match &review.purpose {
            ReviewPurpose::StartSharing => match &review.additions {
                Some(AdditionsPreparation::Prepared { confirmation, .. }) => self.control(
                    Control::StartAdditions(review.id, *confirmation),
                    "Start sharing".into(),
                    format!("Start sharing {} with new-file additions", review.name),
                    Appearance::Primary,
                ),
                Some(AdditionsPreparation::Unavailable(_)) => self.control(
                    Control::Start(review.id),
                    "Start sharing".into(),
                    format!("Start sharing {}", review.name),
                    Appearance::Primary,
                ),
                _ => self.control(
                    Control::Start(review.id),
                    "Start sharing".into(),
                    format!("Start sharing {} read-only", review.name),
                    Appearance::Primary,
                ),
            },
            ReviewPurpose::ManageAccess { recovery: true, .. } => self.simple(
                Control::ReloadAccess(review.id),
                "Review again",
                Appearance::Primary,
            ),
            ReviewPurpose::ManageAccess {
                preview: Some(preview),
                ..
            } => self.simple(
                Control::ApplyAccess(review.id, *preview),
                "Apply access",
                Appearance::Primary,
            ),
            ReviewPurpose::ManageAccess { preview: None, .. }
            | ReviewPurpose::InspectRecovery { .. } => Space::new().height(0).into(),
        };
        let actions = row![
            self.simple(
                Control::CancelReview(review.id),
                "Cancel",
                Appearance::Plain
            ),
            decision
        ]
        .spacing(8)
        .width(Length::Fill)
        .wrap();
        self.form(content.into(), actions.into())
    }

    fn access_editor(
        &self,
        review: &'a Review,
        draft: &'a centeral_sdk::live_folder_policy::FolderPolicy,
    ) -> Element<'a, Message> {
        let entering_manage = matches!(
            &review.purpose,
            ReviewPurpose::ManageAccess {
                preview: None,
                recovery: false,
                ..
            }
        );
        let cancel = if entering_manage {
            Control::CancelReview(review.id)
        } else {
            Control::CancelAccessEdit(review.id)
        };
        let cancel_caption = if entering_manage {
            "Cancel"
        } else {
            "Cancel edit"
        };
        let Some(choices) = &review.access else {
            // A draft without original choices is never an actionable editor.
            return self.form(
                text("Access choices are unavailable. Cancel to return.")
                    .size(14)
                    .into(),
                self.simple(cancel, cancel_caption, Appearance::Plain),
            );
        };
        let mut content = column![
            text("Choose who can access this folder")
                .size(20)
                .wrapping(text::Wrapping::WordOrGlyph),
            text(format!("Local folder: {}", review.local_path))
                .size(14)
                .wrapping(text::Wrapping::WordOrGlyph),
            text("Reading access · Adding files needs separate approval").size(14),
            column![
                text("Folder permissions").size(16),
                self.access_toggle(
                    Control::AccessEnabled(review.id),
                    "Allow read-only access".into(),
                    draft.ceiling.read
                )
            ]
            .spacing(6)
            .width(Length::Fill),
        ]
        .spacing(8)
        .width(Length::Fill);
        if !draft.ceiling.read {
            content = content.push(
                text("Access is off for everyone. Selecting a rule does not turn access on.")
                    .size(14)
                    .wrapping(text::Wrapping::WordOrGlyph),
            );
        }
        content = content.push(
            row![
                text("Accounts and groups").size(16),
                text("Any selected rule may allow access.")
                    .size(13)
                    .style(muted_text_style)
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center)
            .width(Length::Fill)
            .wrap(),
        );
        let labels = option_labels(&choices.options);
        for (option, label) in choices.options.iter().zip(labels) {
            let selected = draft
                .grants
                .iter()
                .any(|grant| grant.principal == option.principal && grant.rights.read);
            let caption = match &option.principal {
                centeral_sdk::live_folder_policy::FolderPrincipal::Account { .. } => {
                    format!("Account · {label}")
                }
                centeral_sdk::live_folder_policy::FolderPrincipal::Group { .. } => {
                    format!("Group · {label}")
                }
            };
            let retained_off = !option.add_available
                && draft
                    .grants
                    .iter()
                    .any(|grant| grant.principal == option.principal && !grant.rights.read);
            let action = if retained_off {
                self.control(
                    Control::AccessPrincipal(review.id, option.principal.clone()),
                    format!("Remove unavailable rule · {caption}"),
                    format!("Remove unavailable rule for {caption}"),
                    Appearance::Plain,
                )
            } else {
                self.access_toggle(
                    Control::AccessPrincipal(review.id, option.principal.clone()),
                    caption,
                    selected,
                )
            };
            let mut entry = column![action].spacing(4).width(Length::Fill);
            if !option.add_available {
                entry = entry.push(text(if selected || retained_off {
                    "This rule is no longer eligible. You can remove it; it cannot be added again now."
                } else { "This rule cannot be added now." }).size(13).wrapping(text::Wrapping::WordOrGlyph)
                    .style(muted_text_style));
            }
            content = content.push(entry);
        }
        if choices.options.is_empty() {
            content = content.push(text("No account or group rules are available.").size(14));
        }
        if choices.requested_write_retained
            || choices.policy.ceiling.write
            || choices.policy.grants.iter().any(|grant| grant.rights.write)
        {
            content = content.push(text("Existing requests to add files are kept unless you turn off their rule. Adding files requires separate approval for this folder. Existing files cannot be changed or deleted.")
                .size(14).wrapping(text::Wrapping::WordOrGlyph));
        }
        content = content.push(text("An allowed group includes eligible current and future members, still limited by their device and resource permissions.")
            .size(14).wrapping(text::Wrapping::WordOrGlyph).style(muted_text_style));
        content = content.push(text("Preview checks this selection. It does not publish the folder or change existing access.")
            .size(14).wrapping(text::Wrapping::WordOrGlyph).style(muted_text_style));
        let actions = row![
            self.simple(cancel, cancel_caption, Appearance::Plain),
            self.simple(
                Control::PreviewAccess(review.id),
                "Preview access",
                Appearance::Primary
            ),
        ]
        .spacing(8)
        .width(Length::Fill)
        .wrap();
        self.form(content.into(), actions.into())
    }

    fn stop_review(&self, key: &'a ShareKey) -> Element<'a, Message> {
        let Some(share) = self.state.projection.own.iter().find(|row| row.key == *key) else {
            return self.form(
                self.status("This shared folder is no longer available.".into(), true),
                self.simple(Control::CancelStop(key.clone()), "Back", Appearance::Plain),
            );
        };
        let finish_cleanup = share
            .upload_cleanup
            .as_ref()
            .is_some_and(|cleanup| cleanup.cleanup_pending);
        let caption = if finish_cleanup {
            "Finish cleanup for"
        } else {
            "Stop sharing"
        };
        // Same-key disclosure preserves the caller's existing expansion and control ID.
        // Keep both slots mounted so expanding identity does not replace the action subtree.
        let mut details = column![self.identity_slot(key, None)]
            .spacing(4)
            .width(Length::Fill);
        if self.state.expanded(key) {
            details = details.push(
                text(format!("App: {}", key.app_id))
                    .size(13)
                    .wrapping(text::Wrapping::WordOrGlyph),
            );
        }
        let content = column![
            text(format!("{caption} {}?", share.name)).size(20).wrapping(text::Wrapping::WordOrGlyph),
            text(if finish_cleanup { "Centeral will try to finish the remaining cleanup. Copies already saved remain on their devices." }
                else if share.additions.is_some() { "New reads and new-file additions will stop. Copies already saved elsewhere cannot be recalled. Cleanup may take time." }
                else { "New reads will stop. Copies already saved elsewhere cannot be recalled. Cleanup may take time." }).size(14),
            text(format!("Local folder: {}", share.local_path)).size(14).wrapping(text::Wrapping::WordOrGlyph),
            details,
            self.details(key, &share.name),
        ].spacing(12).width(Length::Fill);
        let actions = row![
            self.simple(
                Control::CancelStop(key.clone()),
                if finish_cleanup {
                    "Not now"
                } else {
                    "Keep sharing"
                },
                Appearance::Plain
            ),
            self.control(
                Control::ConfirmStop(key.clone()),
                format!("{caption} {}", preview(&share.name, 36)),
                format!(
                    "{caption} {}. Local folder: {}",
                    self.own_label(share),
                    share.local_path
                ),
                Appearance::Danger
            ),
        ]
        .spacing(8)
        .width(Length::Fill)
        .wrap();
        self.form(content.into(), actions.into())
    }

    fn add_file(&self, upload: &'a AddFile) -> Element<'a, Message> {
        let expanded = self.state.upload_expanded(upload.id, &upload.key);
        let source: Element<'a, Message> = if let Some(source) = &upload.source {
            column![
                text(format!("File: {}", source.name))
                    .size(16)
                    .wrapping(text::Wrapping::WordOrGlyph),
                text(format!(
                    "Captured size: {}",
                    crate::app::features::transfers::human_size(source.size)
                ))
                .size(14),
            ]
            .spacing(4)
            .width(Length::Fill)
            .into()
        } else if upload.directory.is_some() && matches!(upload.phase, AddFilePhase::Ready) {
            text("Choose one source file to review before adding it.")
                .size(14)
                .wrapping(text::Wrapping::WordOrGlyph)
                .into()
        } else {
            Space::new().height(0).into()
        };
        let limit: Element<'a, Message> = if upload.directory.is_some() {
            text(format!(
                "Maximum file size: {}",
                crate::app::features::transfers::human_size(upload.max_file_bytes)
            ))
            .size(13)
            .wrapping(text::Wrapping::WordOrGlyph)
            .style(muted_text_style)
            .into()
        } else {
            Space::new().height(0).into()
        };
        let mut details = column![].spacing(4).width(Length::Fill);
        if expanded {
            details = details.push(
                text(identity(&upload.key))
                    .size(13)
                    .wrapping(text::Wrapping::WordOrGlyph),
            );
            if let Some(source) = &upload.source {
                details = details.push(
                    text(format!("Source: {}", source.display_path))
                        .size(14)
                        .wrapping(text::Wrapping::WordOrGlyph),
                );
                details = details.push(
                    text(format!("Exact captured size: {} bytes", source.size))
                        .size(13)
                        .wrapping(text::Wrapping::WordOrGlyph),
                );
                details = details.push(
                    text(format!("SHA-256: {}", source.sha256))
                        .size(13)
                        .wrapping(text::Wrapping::WordOrGlyph),
                );
            }
        }
        let caption = if expanded {
            "Hide details"
        } else {
            "Show details"
        };
        let disclosure = self.control(
            Control::UploadDetails(upload.id, upload.key.clone()),
            caption.into(),
            format!("{caption} for file addition to {}", upload.name),
            Appearance::Plain,
        );
        let content = column![
            text("Add one file").size(20),
            text(format!("To: {} on {}", upload.name, upload.device_name))
                .size(14)
                .wrapping(text::Wrapping::WordOrGlyph),
            text("Destination: shared-folder root").size(14),
            source,
            limit,
            column![details, disclosure].spacing(4).width(Length::Fill),
        ]
        .spacing(8)
        .width(Length::Fill);
        let cancelled = self.state.upload_cancelled(upload);
        let message = if cancelled
            && matches!(
                upload.phase,
                AddFilePhase::Checking
                    | AddFilePhase::Choosing
                    | AddFilePhase::Capturing
                    | AddFilePhase::Ready
                    | AddFilePhase::Sending { .. }
                    | AddFilePhase::Verifying
            ) {
            "Cancelling this file addition...".to_owned()
        } else {
            match upload.phase {
                AddFilePhase::Checking => {
                    "Checking whether this folder accepts new files...".into()
                }
                AddFilePhase::Choosing => "Choose the source file in the file chooser.".into(),
                AddFilePhase::Capturing => "Preparing the selected source file...".into(),
                AddFilePhase::Ready => String::new(),
                AddFilePhase::Sending { bytes, total } => format!(
                    "Sending: {} of {}",
                    crate::app::features::transfers::human_size(bytes),
                    crate::app::features::transfers::human_size(total)
                ),
                AddFilePhase::Verifying => "Checking the result...".into(),
                AddFilePhase::Added { bytes } => format!(
                    "Added · {}",
                    crate::app::features::transfers::human_size(bytes)
                ),
                AddFilePhase::Cancelling => "Cancelling this file addition...".into(),
                AddFilePhase::Cancelled => "File addition cancelled.".into(),
                AddFilePhase::Conflict => {
                    "A file with this name already exists. It was not replaced.".into()
                }
                AddFilePhase::Failed(AddFileIssue::PermissionLost) => {
                    "Permission to add files is no longer available.".into()
                }
                AddFilePhase::Failed(AddFileIssue::Changed) => {
                    "This folder or its access changed. No new attempt is started.".into()
                }
                AddFilePhase::Failed(AddFileIssue::Capacity) => {
                    "This folder cannot accept the file's size right now.".into()
                }
                AddFilePhase::Failed(AddFileIssue::Unavailable) => {
                    "This folder is unavailable right now.".into()
                }
                AddFilePhase::Failed(AddFileIssue::Io) => {
                    "The file addition could not finish.".into()
                }
                AddFilePhase::RecoveryRequired => "The result is not confirmed.".into(),
            }
        };
        let status: Element<'a, Message> = if message.is_empty() {
            Space::new().height(0).into()
        } else {
            let status = self.status(
                message,
                matches!(
                    upload.phase,
                    AddFilePhase::Failed(_)
                        | AddFilePhase::RecoveryRequired
                        | AddFilePhase::Conflict
                ),
            );
            if let Some(source) = &upload.source {
                column![
                    text(preview(&source.name, 40))
                        .size(14)
                        .wrapping(text::Wrapping::WordOrGlyph),
                    status
                ]
                .spacing(4)
                .width(Length::Fill)
                .into()
            } else {
                status
            }
        };
        let cleanup: Element<'a, Message> = if upload.cleanup_pending
            && matches!(
                upload.phase,
                AddFilePhase::Cancelling
                    | AddFilePhase::RecoveryRequired
                    | AddFilePhase::Added { .. }
                    | AddFilePhase::Cancelled
                    | AddFilePhase::Conflict
                    | AddFilePhase::Failed(_)
            ) {
            let caption = if matches!(upload.phase, AddFilePhase::Cancelling) {
                "Finishing cleanup..."
            } else {
                "Cleanup pending."
            };
            text(caption).size(14).style(muted_text_style).into()
        } else {
            Space::new().height(0).into()
        };
        let no_overwrite: Element<'a, Message> =
            if matches!(upload.phase, AddFilePhase::Ready) && upload.source.is_some() && !cancelled
            {
                text("New file only. An existing name is never replaced.")
                    .size(14)
                    .wrapping(text::Wrapping::WordOrGlyph)
                    .into()
            } else {
                Space::new().height(0).into()
            };
        let cancel: Element<'a, Message> = if upload.cancel_available
            || matches!(
                upload.phase,
                AddFilePhase::Checking
                    | AddFilePhase::Choosing
                    | AddFilePhase::Capturing
                    | AddFilePhase::Sending { .. }
                    | AddFilePhase::Verifying
                    | AddFilePhase::Cancelling
            ) {
            self.simple(
                Control::CancelUpload(upload.id),
                "Cancel addition",
                Appearance::Plain,
            )
        } else {
            Space::new().height(0).into()
        };
        let choose: Element<'a, Message> = if matches!(upload.phase, AddFilePhase::Ready)
            && upload.directory.is_some()
            && upload.source.is_none()
            && !cancelled
        {
            self.simple(
                Control::ChooseUpload(upload.id),
                "Choose source file...",
                Appearance::Primary,
            )
        } else {
            Space::new().height(0).into()
        };
        let add: Element<'a, Message> = if let Some(confirmation) = upload.confirmation
            && upload.source.is_some()
            && matches!(upload.phase, AddFilePhase::Ready)
            && !cancelled
        {
            self.control(
                Control::AddFile(upload.id, confirmation),
                "Add one file".into(),
                format!(
                    "Add one file to {} on {} without replacing an existing name",
                    upload.name, upload.device_name
                ),
                Appearance::Primary,
            )
        } else {
            Space::new().height(0).into()
        };
        let get: Element<'a, Message> =
            if upload.get_available && !self.state.upload_cancel_waiting(upload) {
                self.simple(
                    Control::GetUpload(upload.id),
                    "Check result",
                    Appearance::Plain,
                )
            } else {
                Space::new().height(0).into()
            };
        let close: Element<'a, Message> =
            if upload.close_available && !self.state.upload_cancel_waiting(upload) {
                self.simple(
                    Control::CloseUpload(upload.id),
                    "Back to shared folders",
                    Appearance::Plain,
                )
            } else {
                Space::new().height(0).into()
            };
        let actions = iced::widget::Row::from_vec(vec![cancel, choose, add, get, close])
            .spacing(8)
            .width(Length::Fill)
            .wrap();
        let footer =
            iced::widget::Column::from_vec(vec![status, cleanup, no_overwrite, actions.into()])
                .spacing(6)
                .width(Length::Fill);
        self.form(content.into(), footer.into())
    }

    fn browse(&self, listing: &'a Listing, compact: bool) -> Element<'a, Message> {
        let mut content = column![
            text(&listing.name)
                .size(20)
                .wrapping(text::Wrapping::WordOrGlyph),
            text(format!("Read-only · From {}", listing.device_name))
                .size(14)
                .wrapping(text::Wrapping::WordOrGlyph),
            text(format!(
                "Account: {} · Device: {}",
                preview(&listing.share.account_id, 20),
                preview(&listing.share.device_id, 20)
            ))
            .size(13)
            .style(muted_text_style),
        ]
        .spacing(if compact { 8 } else { 12 })
        .width(Length::Fill);
        match listing.state {
            CatalogState::Loading => {
                content = content.push(self.status("Loading folder contents...".into(), false))
            }
            CatalogState::Failed(issue) => {
                content = content.push(self.status(issue_text(issue).into(), true));
                if listing.refresh_available {
                    content = content.push(
                        text(if issue == Issue::RegistrationChanged {
                            "Use Refresh to reconnect."
                        } else {
                            "Use Refresh to check again."
                        })
                        .size(14),
                    );
                }
            }
            CatalogState::Ready if listing.entries.is_empty() && listing.next_cursor.is_none() => {
                content = content.push(text("This folder is empty.").size(14));
            }
            CatalogState::Ready => {}
        }
        if let Some((name, _)) = &listing.parent {
            content = content.push(self.control(
                Control::Parent(listing.id),
                format!("Up to {}", preview(name, 40)),
                format!("Open parent folder {name}"),
                Appearance::Plain,
            ));
        }
        // Unbounded identity and destination text belongs in the scroll body.
        // The pinned strip below stays compact without losing the full values.
        let copy_details: Element<'a, Message> = if let Some(copy) = &listing.copy {
            let mut details = column![
                text("Copy details").size(14),
                text(format!("File: {}", copy.file_name))
                    .size(14)
                    .wrapping(text::Wrapping::WordOrGlyph),
            ]
            .spacing(4)
            .width(Length::Fill);
            if let CopyPhase::Committed { destination, .. } = &copy.phase {
                details = details.push(
                    text(format!("Saved to: {destination}"))
                        .size(14)
                        .wrapping(text::Wrapping::WordOrGlyph),
                );
            }
            details.into()
        } else {
            Space::new().height(0).into()
        };
        content = content.push(copy_details);
        for entry in &listing.entries {
            let verb = if entry.directory {
                "Open"
            } else {
                "Save copy of"
            };
            let information = if entry.directory {
                "Folder".to_owned()
            } else {
                entry
                    .size
                    .map(|bytes| format!("{bytes} bytes"))
                    .unwrap_or_else(|| "Size unavailable".into())
            };
            let action = self.control(
                Control::Entry(listing.id, entry.handle.clone()),
                format!(
                    "{verb} {}{}",
                    preview(&entry.name, 40),
                    if entry.directory { "" } else { "..." }
                ),
                format!("{verb} {}. {}", entry.name, identity(&listing.share)),
                Appearance::Plain,
            );
            content = content.push(
                container(
                    column![
                        text(&entry.name)
                            .size(16)
                            .wrapping(text::Wrapping::WordOrGlyph),
                        text(information).size(13).style(muted_text_style),
                        action
                    ]
                    .spacing(6),
                )
                .padding(10)
                .width(Length::Fill)
                .style(container::bordered_box),
            );
        }
        if let Some(cursor) = &listing.next_cursor {
            content = content.push(self.simple(
                Control::More(listing.id, cursor.clone()),
                "Load more",
                Appearance::Plain,
            ));
        }
        if !listing.save_copy_available && listing.entries.iter().any(|entry| !entry.directory) {
            content = content.push(
                text("Saving a copy is unavailable right now.")
                    .size(14)
                    .style(muted_text_style),
            );
        }
        let copy: Element<'a, Message> = listing.copy.as_ref().map_or_else(
            || Space::new().height(0).into(),
            |copy| self.copy_status(copy),
        );
        let actions = row![
            self.simple(
                Control::Back(listing.id),
                "Back to shared folders",
                Appearance::Plain
            ),
            self.simple(
                Control::RefreshListing(listing.id),
                "Refresh",
                Appearance::Plain
            )
        ]
        .spacing(8)
        .width(Length::Fill)
        .wrap();
        // The copy slot and footer actions keep stable positions outside the entry scroller.
        // Appending directory entries must not hide progress or move Cancel out of reach.
        let footer = column![copy, actions]
            .spacing(if listing.copy.is_some() { 8 } else { 0 })
            .width(Length::Fill);
        self.form(content.into(), footer.into())
    }

    fn copy_status(&self, copy: &'a CopyPresentation) -> Element<'a, Message> {
        let message = match &copy.phase {
            CopyPhase::ChoosingDestination => "Choose where to save this copy.".to_owned(),
            CopyPhase::Receiving {
                bytes,
                total: Some(total),
            } => format!("Copying: {bytes} of {total} bytes"),
            CopyPhase::Receiving { bytes, total: None } => {
                format!("Copying: {bytes} bytes received")
            }
            CopyPhase::Verifying => "Verifying the received copy...".to_owned(),
            CopyPhase::Committed { bytes, .. } => format!("Saved · {bytes} bytes"),
            CopyPhase::Cancelling => "Cancelling this copy...".to_owned(),
            CopyPhase::Failed(issue) => issue_text(*issue).to_owned(),
        };
        let cleanup: Element<'a, Message> = if copy.cleanup_pending {
            text("Finishing cleanup...")
                .size(14)
                .style(muted_text_style)
                .into()
        } else {
            Space::new().height(0).into()
        };
        let information = column![
            text(preview(&copy.file_name, 40))
                .size(14)
                .wrapping(text::Wrapping::WordOrGlyph),
            text(message).size(14).wrapping(text::Wrapping::WordOrGlyph),
            cleanup,
        ]
        .spacing(4)
        .width(Length::Fill);
        let content = row![
            information,
            self.control(
                Control::CancelCopy(copy.id),
                "Cancel copy".into(),
                format!("Cancel copy of {}", copy.file_name),
                Appearance::Plain,
            )
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Center)
        .width(Length::Fill);
        let label = match &copy.phase {
            CopyPhase::Committed {
                destination,
                bytes,
                sha256,
            } => {
                format!(
                    "{}. Saved to {destination}. {bytes} bytes. SHA-256: {sha256}.",
                    copy.file_name
                )
            }
            _ => format!("Copy of {}", copy.file_name),
        };
        semantics_groups::group(
            self.state.semantic_id(&Control::CancelCopy(copy.id)),
            GroupRole::Group,
            label,
            container(content)
                .padding(12)
                .width(Length::Fill)
                .style(container::bordered_box),
        )
    }

    fn form(
        &self,
        content: Element<'a, Message>,
        actions: Element<'a, Message>,
    ) -> Element<'a, Message> {
        // Keep the body at one tree position when the pending notice disappears.
        // A zero-height element passed through column! would be omitted.
        let pending = container(self.pending())
            .padding(iced::Padding {
                bottom: if self.state.pending { 8.0 } else { 0.0 },
                ..iced::Padding::ZERO
            })
            .width(Length::Fill);
        let body = column![
            scrollable(content)
                .id(self.state.scroll_id.clone())
                .spacing(4)
                .height(Length::Fill),
            actions
        ]
        .spacing(8)
        .width(Length::Fill)
        .height(Length::Fill);
        iced::widget::Column::from_vec(vec![pending.into(), body.into()])
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn pending(&self) -> Element<'a, Message> {
        if self.state.pending {
            text("Working...").size(13).style(muted_text_style).into()
        } else {
            Space::new().height(0).into()
        }
    }
}

fn preview(value: &str, maximum: usize) -> String {
    if value.chars().count() <= maximum {
        return value.to_owned();
    }
    let lead = maximum.saturating_sub(7);
    let first: String = value.chars().take(lead).collect();
    let last: String = value
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{first}...{last}")
}

fn display_name(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalized_name(value: &str) -> String {
    display_name(value).to_lowercase()
}

fn unique_preview(exact: &str, identities: &[String]) -> String {
    let count = exact.chars().count();
    let mut length = 12.min(count);
    loop {
        let candidate = preview(exact, length);
        if !identities
            .iter()
            .any(|other| other != exact && preview(other, length) == candidate)
        {
            return candidate;
        }
        if length == count {
            return exact.to_owned();
        }
        length = (length + 4).min(count);
    }
}

fn account_labels(snapshot: &AccessSnapshot) -> Vec<String> {
    let identities: Vec<_> = snapshot
        .accounts
        .iter()
        .map(|account| account.rights.account.clone())
        .collect();
    let names: Vec<_> = snapshot
        .accounts
        .iter()
        .map(|account| {
            let supplied = account
                .display_name
                .as_deref()
                .map(display_name)
                .filter(|name| !name.is_empty());
            match (supplied, account.is_local) {
                (Some(name), true) => format!("{name} (you)"),
                (Some(name), false) => name,
                (None, true) => "You".into(),
                (None, false) => format!(
                    "Account {}",
                    unique_preview(&account.rights.account, &identities)
                ),
            }
        })
        .collect();
    names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            if names
                .iter()
                .filter(|other| normalized_name(other) == normalized_name(name))
                .count()
                > 1
            {
                format!(
                    "{name} ({})",
                    unique_preview(&identities[index], &identities)
                )
            } else {
                name.clone()
            }
        })
        .collect()
}

fn option_labels(options: &[AccessOption]) -> Vec<String> {
    let identities: Vec<_> = options
        .iter()
        .map(|option| match &option.principal {
            centeral_sdk::live_folder_policy::FolderPrincipal::Account { account } => {
                account.clone()
            }
            centeral_sdk::live_folder_policy::FolderPrincipal::Group { group_id } => {
                group_id.clone()
            }
        })
        .collect();
    let names: Vec<_> = options
        .iter()
        .zip(&identities)
        .map(|(option, id)| {
            let supplied = option
                .display_name
                .as_deref()
                .map(display_name)
                .filter(|name| !name.is_empty());
            match (supplied, option.is_local) {
                (Some(name), true) => format!("{name} (you)"),
                (Some(name), false) => name,
                (None, true) => "You".into(),
                (None, false) => unique_preview(id, &identities),
            }
        })
        .collect();
    names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            if names
                .iter()
                .filter(|other| normalized_name(other) == normalized_name(name))
                .count()
                > 1
            {
                format!(
                    "{name} ({})",
                    unique_preview(&identities[index], &identities)
                )
            } else {
                name.clone()
            }
        })
        .collect()
}

fn rights_text(rights: centeral_sdk::live_folder_policy::FolderRights) -> &'static str {
    match (rights.read, rights.write) {
        (true, true) => "Read and write",
        (true, false) => "Read-only",
        (false, true) => "Write-only",
        (false, false) => "No access",
    }
}

fn identity(key: &ShareKey) -> String {
    format!(
        "Account: {}. Device: {}. Export: {}, revision {}. App: {}. Resource: {} / {}. Public key: {}.",
        key.account_id,
        key.device_id,
        key.export_id,
        key.revision,
        key.app_id,
        key.resource.app_id,
        key.resource.resource_id,
        key.public_key
    )
}

fn export_phase(phase: &ExportPhase) -> &'static str {
    match phase {
        ExportPhase::Opening => "Opening selected folder...",
        ExportPhase::Ready => "Ready for review",
        ExportPhase::Sharing => "Sharing",
        ExportPhase::Stopping => "Stopping sharing...",
        ExportPhase::Stopped => "Stopped",
        ExportPhase::Failed(issue) => issue_text(*issue),
    }
}

fn issue_text(issue: Issue) -> &'static str {
    match issue {
        Issue::Unavailable => "The folder or its device is unavailable.",
        Issue::PermissionLost => "Access to this folder is no longer available.",
        Issue::Changed => "This folder or file changed.",
        Issue::RegistrationChanged => "Shared folders needs to reconnect.",
        Issue::Unsupported => "The serving device does not support this operation.",
        Issue::Io => "The folder operation could not finish.",
        Issue::Cancelled => "The operation was cancelled.",
    }
}
