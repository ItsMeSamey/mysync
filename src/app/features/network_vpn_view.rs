//! Internet routing uses the same device identities as the connection manager.
//! Review controls are fixed outside the scroll body; merely selecting a device
//! never requests a tunnel or grants another device access.
use super::core::{Access, ClientPhase, HostPhase, HostRequest};
use super::{
    Action, Message, Review, State, action_enabled, connection_request_pending, control,
    control_id, hosting_request_pending, readable, review_live,
};
use crate::app::semantics::Accessibility;
use crate::app::{
    elevated_surface_style, muted_text_style, primary_button_style, subtle_button_style,
};
use iced::widget::{Space, button, column, container, row, rule, scrollable, text};
use iced::{Element, Length};

pub(super) fn view<'a>(state: &'a State, owner: &'a Accessibility) -> Element<'a, Message> {
    let mut body = column![
        text(if state.review.is_some() {
            "Review internet access"
        } else {
            "Internet routing"
        })
        .size(24),
    ]
    .spacing(8)
    .width(Length::Fill);
    if state.review.is_none() {
        let status = client_status(state);
        body = body.push(readable(
            state,
            "client-status",
            status.into(),
            true,
            text(status).size(14),
        ));
    }
    let mut errors = Vec::new();
    if let Some(error) = &state.error {
        errors.push(error);
    }
    if let Some(error) = &state.snapshot.error
        && !errors.contains(&error)
    {
        errors.push(error);
    }
    if !errors.is_empty() {
        let mut feedback = column![text("Needs attention").size(16)].spacing(8);
        for (index, error) in errors.into_iter().enumerate() {
            feedback = feedback.push(readable(
                state,
                &format!("error-{index}"),
                error.clone(),
                true,
                note(error),
            ));
        }
        if state.error.is_some() {
            feedback = feedback.push(action_button(
                state,
                owner,
                "dismiss-error",
                "Dismiss message",
                Action::DismissError,
                false,
            ));
        }
        body = body.push(panel(feedback));
    }
    if state.review.is_none()
        && (!state.snapshot.setup_issues.is_empty() || !state.snapshot.setup_unverified.is_empty())
    {
        body = body.push(setup_summary(state, owner));
    }
    if let Some(review) = &state.review {
        body = body.push(review_body(state, owner, review));
    } else {
        body = body.push(client_card(state, owner));
        body = body.push(host_card(state, owner));
    }
    if state.snapshot.cleanup_pending {
        body = body.push(panel(column![
            text(if state.snapshot.host_recovery_running {
                "Recovering previous host cleanup…"
            } else {
                "Cleanup is not complete"
            }).size(16),
            note(if state.snapshot.host_recovery_running {
                "The original recovery task is still running. No new connection is being started."
            } else {
                "Wait for cleanup to finish before starting another connection. If it fails, you can retry. Some saved approvals still need the original connection service."
            }),
            action_button(state, owner, "retry-cleanup", "Retry cleanup", Action::RetryCleanup, false),
        ].spacing(8)));
    }
    // Keep the route, sharing controls and any cleanup action ahead of diagnostics.
    if state.review.is_none()
        && state.setup_details_open
        && (!state.snapshot.setup_issues.is_empty() || !state.snapshot.setup_unverified.is_empty())
    {
        body = body.push(setup_details(state, owner));
    }
    let scroller = scrollable(body.padding([4, 0]))
        .id("network-vpn-content")
        .spacing(8)
        .height(Length::Fill);
    let mut page = column![scroller]
        .spacing(12)
        .height(Length::Fill)
        .width(Length::Fill);
    if let Some(review) = &state.review {
        let label = match review {
            Review::Connect { .. } => "Request connection".to_owned(),
            Review::Host { .. } => format!("Allow for {} minutes", state.duration_minutes),
        };
        page = page.push(rule::horizontal(1)).push(
            row![
                Space::new().width(Length::Fill),
                action_button(
                    state,
                    owner,
                    "review-cancel",
                    "Cancel",
                    Action::CancelReview,
                    false
                ),
                action_button(
                    state,
                    owner,
                    "review-confirm",
                    &label,
                    Action::ConfirmReview,
                    true
                ),
            ]
            .spacing(8),
        );
    }
    // Keep prose and form controls readable instead of stretching across wide windows.
    let page = container(page)
        .width(Length::Fill)
        .max_width(760)
        .height(Length::Fill);
    if state.review.is_some() {
        page.id(control_id(state, "review")).into()
    } else {
        page.into()
    }
}

fn setup_summary<'a>(state: &'a State, owner: &'a Accessibility) -> Element<'a, Message> {
    let count = state.snapshot.setup_issues.len() + state.snapshot.setup_unverified.len();
    let summary = if state.snapshot.setup_issues.is_empty() {
        "Internet routing needs setup verification"
    } else {
        "Internet routing needs system setup"
    };
    row![
        readable(
            state,
            "setup-summary",
            format!("{summary}. {count} setup checks need attention."),
            false,
            text(summary).size(14).wrapping(text::Wrapping::WordOrGlyph),
        ),
        action_button(
            state,
            owner,
            "setup-details",
            if state.setup_details_open {
                "Hide technical details"
            } else {
                "Show technical details"
            },
            Action::ToggleSetupDetails,
            false,
        ),
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center)
    .wrap()
    .into()
}

fn setup_details<'a>(state: &'a State, owner: &'a Accessibility) -> Element<'a, Message> {
    let mut body = column![
        text("Internet routing setup").size(18),
        action_button(
            state,
            owner,
            "setup-details-close",
            "Back to routing",
            Action::ToggleSetupDetails,
            false,
        ),
        note(if cfg!(target_os = "linux") {
            "Ask your system administrator to review the Linux VPN installation: Centeral's helper and authorization policy, network tools and DNS setup."
        } else {
            "Review the internet-routing setup requirements for this device with your system administrator. The checks below show what is missing or still needs verification."
        }),
    ].spacing(8);
    if !state.snapshot.setup_issues.is_empty() {
        body = body
            .push(rule::horizontal(1))
            .push(text("Technical details · Setup required").size(14));
        for (index, issue) in state.snapshot.setup_issues.iter().enumerate() {
            body = body.push(readable(
                state,
                &format!("setup-issue-{index}"),
                issue.clone(),
                false,
                note(issue),
            ));
        }
    }
    if !state.snapshot.setup_unverified.is_empty() {
        body = body
            .push(rule::horizontal(1))
            .push(text("Technical details · Verification pending").size(14));
        for (index, issue) in state.snapshot.setup_unverified.iter().enumerate() {
            body = body.push(readable(
                state,
                &format!("setup-unverified-{index}"),
                issue.clone(),
                false,
                note(issue),
            ));
        }
    }
    panel(body)
}

fn client_status(state: &State) -> &'static str {
    if connection_request_pending(state) {
        "Requesting connection…"
    } else if state.snapshot.loading {
        "Checking internet routing…"
    } else {
        match state.snapshot.client {
            ClientPhase::Idle => "Not connected",
            ClientPhase::Connecting => "Connecting to device…",
            ClientPhase::WaitingForApproval => "Waiting for the other device's approval",
            ClientPhase::Configuring => "Configuring internet routing…",
            ClientPhase::Connected => "Routing through the approved device",
            ClientPhase::Stopping => "Stopping internet routing…",
            ClientPhase::Suspended => "Connection suspended",
            ClientPhase::CleanupPending => "Routing cleanup required",
            ClientPhase::Failed => "Connection failed",
        }
    }
}

fn availability_label(state: &State, exit: &super::core::ExitIdentity) -> &'static str {
    let now = std::time::Instant::now();
    let selected = state.selected_exit.as_ref() == Some(exit);
    let availability = if selected {
        state.snapshot.availability(exit, now)
    } else {
        state
            .discovery_result()
            .and_then(|wave| wave.known(exit, now))
            .unwrap_or_else(|| state.snapshot.availability(exit, now))
    };
    match availability {
        centeral_sdk::vpn::HostAvailability::Accepting => "Connected · Internet sharing on",
        centeral_sdk::vpn::HostAvailability::NotAccepting => "Connected · Not accepting requests",
        centeral_sdk::vpn::HostAvailability::Unknown => "Connected · Status unknown",
    }
}
fn client_card<'a>(state: &'a State, owner: &'a Accessibility) -> Element<'a, Message> {
    let pending_request = connection_request_pending(state);
    let operational = pending_request
        || !matches!(
            state.snapshot.client,
            ClientPhase::Idle | ClientPhase::Failed
        );
    let empty = !state.snapshot.loading && state.snapshot.exits.is_empty();
    let heading = row![
        text("Use another device's internet")
            .size(18)
            .wrapping(text::Wrapping::WordOrGlyph),
        action_button(
            state,
            owner,
            "refresh",
            if empty {
                "Refresh"
            } else {
                "Refresh devices and setup"
            },
            Action::Refresh,
            false,
        ),
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center);
    let mut body = column![].spacing(8);
    if operational {
        body = body.push(
            text(
                state
                    .snapshot
                    .selected_exit
                    .as_ref()
                    .map(|exit| display_name(&exit.name))
                    .unwrap_or("Routing device"),
            )
            .size(18)
            .wrapping(text::Wrapping::WordOrGlyph),
        );
    } else {
        body = body.push(heading.wrap());
    }
    if !operational && let Some(exit) = &state.snapshot.selected_exit {
        body = body.push(identity(
            "Routing device",
            &exit.name,
            &exit.account_id,
            &exit.device_id,
        ));
    }
    if let Some(access) = &state.snapshot.active_access {
        body = body.push(note(&format!("Requested scope: {}", access_label(access))));
    }
    if let Some(require_ipv6) = state.snapshot.active_require_ipv6 {
        body = body.push(note(if require_ipv6 {
            "Requested routing: IPv4 and IPv6"
        } else {
            "Requested routing: IPv4 only"
        }));
    }
    if let Some(expires) = state.snapshot.active_expires_at {
        body = body.push(note(&expiry_label(expires)));
    }
    if operational {
        body = body.push(action_button(
            state,
            owner,
            "disconnect",
            if pending_request {
                "Cancel request"
            } else {
                "Stop connection"
            },
            Action::Disconnect,
            false,
        ));
    }
    if operational {
        if let Some(exit) = &state.snapshot.selected_exit {
            body = body.push(
                column![
                    text("Connection details").size(13).style(muted_text_style),
                    text(format!("Account ID\n{}", exit.account_id))
                        .size(12)
                        .wrapping(text::Wrapping::Glyph),
                    text(format!("Device ID\n{}", exit.device_id))
                        .size(12)
                        .wrapping(text::Wrapping::Glyph),
                ]
                .spacing(6),
            );
        }
        body = body.push(
            row![
                text("Other devices").size(16),
                action_button(state, owner, "refresh", "Refresh", Action::Refresh, false),
            ]
            .spacing(8)
            .align_y(iced::Alignment::Center)
            .wrap(),
        );
    }
    let alternatives = state
        .snapshot
        .exits
        .iter()
        .filter(|exit| {
            !operational
                || !state.snapshot.selected_exit.as_ref().is_some_and(|active| {
                    active.account_id == exit.account_id && active.device_id == exit.device_id
                })
        })
        .collect::<Vec<_>>();
    if state.snapshot.loading {
        body = body.push(note("Checking connected devices…"));
    } else if operational && alternatives.is_empty() {
        body = body.push(note("No other connected devices"));
    } else if !operational && state.snapshot.exits.is_empty() {
        body = body.push(
            row![
                column![
                    text("No connected devices").size(14),
                    note("Connect a device, then return and refresh."),
                ]
                .spacing(4)
                .width(Length::Fill),
                action_button(
                    state,
                    owner,
                    "open-devices",
                    "Open Devices",
                    Action::OpenDevices,
                    true
                ),
            ]
            .spacing(8)
            .align_y(iced::Alignment::Center),
        );
    }
    let can_check_own_devices = !operational && !state.snapshot.discovery_targets.is_empty();
    if !alternatives.is_empty() {
        body = body.push(note(if can_check_own_devices {
            "Choose a device to check its current status and review a request. The other device still needs to approve."
        } else {
            "Select a device to check Internet sharing. Status received here expires quickly and may lag behind the device. Each request still needs approval."
        }));
    }
    if can_check_own_devices {
        let wave = state.discovery_result();
        let label = if state.checking_devices() {
            "Checking devices…"
        } else if wave.is_some_and(|wave| wave.next() > 0) {
            "Check next devices"
        } else {
            "Check my devices"
        };
        body = body.push(action_button(
            state,
            owner,
            "check-own-devices",
            label,
            Action::CheckOwnDevices,
            false,
        ));
        if let Some(wave) = wave {
            if wave.checked() == 0 {
                body = body.push(note(
                    "Sharing status could not be checked. Refresh devices and try again.",
                ));
            } else {
                body = body.push(note(&format!(
                    "Device checks: {} of {}",
                    wave.start + wave.checked(),
                    wave.total
                )));
                let status = wave.first_accepting(std::time::Instant::now()).map_or_else(
                    || "No fresh accepting status in this check".to_owned(),
                    |exit| {
                        format!(
                            "Accepting requests · {} · Device {}",
                            display_name(&exit.name),
                            short_id(&exit.device_id)
                        )
                    },
                );
                body = body.push(note(&status));
            }
        }
    }
    for exit in alternatives {
        let selected = state.selected_exit.as_ref().is_some_and(|selected| {
            selected.account_id == exit.account_id && selected.device_id == exit.device_id
        });
        let label = format!(
            "{}{}",
            display_name(&exit.name),
            if selected { " · Selected" } else { "" }
        );
        let key = format!("select-exit:{}:{}", exit.account_id, exit.device_id);
        let action = Action::SelectExit(exit.clone());
        let message = action_enabled(state, &action).then(|| state.action(action.clone()));
        let content = button(
            column![
                text(label.clone())
                    .size(15)
                    .wrapping(text::Wrapping::WordOrGlyph),
                text(availability_label(state, exit))
                    .size(12)
                    .wrapping(text::Wrapping::WordOrGlyph),
                text(format!(
                    "Account {} · Device {}",
                    short_id(&exit.account_id),
                    short_id(&exit.device_id)
                ))
                .size(12)
                .wrapping(text::Wrapping::WordOrGlyph),
            ]
            .spacing(4),
        )
        .padding(12)
        .width(Length::Fill)
        .style(subtle_button_style)
        .on_press_maybe(message);
        body = body.push(control(
            state,
            owner,
            &key,
            format!(
                "{label}. {}. Account {}. Device {}.",
                availability_label(state, exit),
                exit.account_id,
                exit.device_id
            ),
            Some(action),
            content,
        ));
    }
    if state.selected_exit.is_some() {
        body = body.push(note("Review the device, routing limits and access before requesting a connection. The other device must approve."));
        body = body.push(action_button(
            state,
            owner,
            "review-connect",
            "Review connection",
            Action::ReviewConnect,
            true,
        ));
    }
    task_section(body)
}

fn host_card<'a>(state: &'a State, owner: &'a Accessibility) -> Element<'a, Message> {
    let pending_request = hosting_request_pending(state);
    let idle = !pending_request
        && state.snapshot.host == HostPhase::Disabled
        && state.snapshot.host_enable_ipv6.is_none();
    let status = if pending_request {
        "Starting hosting…"
    } else if state.snapshot.loading {
        "Checking hosting status…"
    } else {
        match state.snapshot.host {
            HostPhase::Disabled => "Not accepting requests",
            HostPhase::Listening => "Ready to review connection requests",
            HostPhase::Preparing => "Preparing the approved connection…",
            HostPhase::Active => "Sharing internet with an approved device",
            HostPhase::CleanupPending => "Host cleanup required",
            HostPhase::Blocked => "Hosting is unavailable",
        }
    };
    let mut header = row![
        column![
            text("Share this device's internet")
                .size(18)
                .wrapping(text::Wrapping::WordOrGlyph),
            readable(
                state,
                "host-status",
                status.into(),
                true,
                text(status).size(14)
            ),
        ]
        .spacing(4)
        .width(Length::Shrink)
    ];
    if !idle {
        let stop = if pending_request {
            "Cancel and stop hosting"
        } else {
            "Stop sharing internet"
        };
        header = header.push(action_button(
            state,
            owner,
            "host-stop",
            stop,
            Action::StopHosting,
            false,
        ));
    }
    let mut body = column![
        header.spacing(12).align_y(iced::Alignment::Center).wrap(),
        note("Starting hosting allows requests. Each device needs your explicit approval, with a limited duration and access scope."),
    ].spacing(10);
    if idle {
        body = body.push(
            row![
                action_button(
                    state,
                    owner,
                    "host-ipv4",
                    if !state.host_ipv6_draft {
                        "IPv4 only · Selected"
                    } else {
                        "IPv4 only"
                    },
                    Action::SetHostIpv6(false),
                    false
                ),
                action_button(
                    state,
                    owner,
                    "host-ipv6",
                    if state.host_ipv6_draft {
                        "Offer IPv4 and IPv6 · Selected"
                    } else {
                        "Offer IPv4 and IPv6"
                    },
                    Action::SetHostIpv6(true),
                    false
                ),
            ]
            .spacing(8)
            .wrap(),
        );
        if state.host_ipv6_draft {
            body = body.push(note("Dual-stack hosting requires configured IPv6 support on this host. IPv4-only clients decline this offer. DNS still uses the configured IPv4 resolvers."));
        }
        body = body.push(action_button(
            state,
            owner,
            "host-start",
            "Start accepting requests",
            Action::StartHosting,
            false,
        ));
    } else if state.snapshot.host == HostPhase::Listening
        && let Some(enable_ipv6) = state.snapshot.host_enable_ipv6
    {
        body = body.push(note(if enable_ipv6 {
            "Offering IPv4 and IPv6 · IPv4-only clients decline this offer."
        } else {
            "Offering IPv4 only."
        }));
    }
    if let Some(grant) = &state.snapshot.host_grant {
        if state.snapshot.host == HostPhase::Active
            && let Some(enable_ipv6) = state.snapshot.host_enable_ipv6
        {
            body = body.push(note(if enable_ipv6 {
                "Approved routing: IPv4 and IPv6"
            } else {
                "Approved routing: IPv4 only"
            }));
        }
        body = body.push(identity(
            "Approved device",
            "Routing permission",
            &grant.request.account_id,
            &grant.request.device_id,
        ));
        body = body.push(note(&format!(
            "Approved scope: {}",
            access_label(&grant.access)
        )));
        body = body.push(note(&expiry_label(grant.expires_at_unix_seconds)));
        if let Some(dns) = &grant.dns_service {
            let resolvers = dns
                .resolver_addresses
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            body = body.push(note(&format!(
                "Approved DNS: {resolvers} · TCP and UDP port 53"
            )));
        }
    }
    if !state.snapshot.requests.is_empty() {
        body = body
            .push(rule::horizontal(1))
            .push(text("Requests awaiting review").size(16));
    }
    for request in &state.snapshot.requests {
        body = body.push(request_card(state, owner, request));
    }
    task_section(body)
}

fn request_card<'a>(
    state: &'a State,
    owner: &'a Accessibility,
    request: &'a HostRequest,
) -> Element<'a, Message> {
    column![
        note(&format!(
            "Device {} · Account {}",
            short_id(&request.device_id),
            short_id(&request.account_id)
        )),
        action_button(
            state,
            owner,
            &format!("review-host:{}", request.session_id),
            "Review access request",
            Action::ReviewHost(request.clone()),
            false
        ),
        action_button(
            state,
            owner,
            &format!("reject-host:{}", request.session_id),
            "Decline request",
            Action::Reject(request.clone()),
            false
        ),
    ]
    .spacing(8)
    .into()
}

fn review_body<'a>(
    state: &'a State,
    owner: &'a Accessibility,
    review: &'a Review,
) -> Element<'a, Message> {
    let (heading, name, account, device) = match review {
        Review::Connect { exit, .. } => (
            "Route through this device?",
            exit.name.as_str(),
            exit.account_id.as_str(),
            exit.device_id.as_str(),
        ),
        Review::Host { request, .. } => (
            "Allow this device to route through you?",
            "Requesting device",
            request.account_id.as_str(),
            request.device_id.as_str(),
        ),
    };
    let mut body = column![
        text(heading).size(18),
        readable(
            state,
            "review-identity",
            format!(
                "{heading} {}. Account {account}. Device {device}.",
                display_name(name)
            ),
            false,
            identity("Verify the destination and account", name, account, device)
        ),
        note(
            "Internet routing requires compatible host setup and approval on the selected device."
        ),
    ]
    .spacing(10);
    if matches!(review, Review::Connect { .. }) && !review_live(state) {
        body = body.push(note(
            "The selected device or DNS offer changed. Cancel and review the connection again.",
        ));
    }
    let system_dns = matches!(
        review,
        Review::Connect {
            system_dns: Some(_),
            ..
        }
    );
    if let Review::Connect {
        system_dns: Some(dns),
        ..
    } = review
    {
        let scope = format!(
            "Use the selected exit device's Android system DNS for this IPv4 internet connection. Tunnel DNS address {}.",
            dns.offer.endpoint,
        );
        body = body.push(readable(state, "review-system-dns", scope.clone(), false, note(&scope)))
            .push(note("IPv6 traffic is blocked while routing. Centeral's own device connections use the underlying network."));
    } else if let Review::Connect { require_ipv6, .. } = review {
        body = body
            .push(text("Routing addresses").size(16))
            .push(
                row![
                    action_button(
                        state,
                        owner,
                        "client-ipv4",
                        if !require_ipv6 {
                            "IPv4 only · Selected"
                        } else {
                            "IPv4 only"
                        },
                        Action::SetClientIpv6(false),
                        false
                    ),
                    action_button(
                        state,
                        owner,
                        "client-ipv6",
                        if *require_ipv6 {
                            "Require IPv6 as well as IPv4 · Selected"
                        } else {
                            "Require IPv6 as well as IPv4"
                        },
                        Action::SetClientIpv6(true),
                        false
                    ),
                ]
                .spacing(8)
                .wrap(),
            )
            .push(note(if *require_ipv6 {
                "The exit device must approve both IPv4 and IPv6."
            } else {
                "The exit device must approve IPv4 only. IPv6 traffic is blocked while routing."
            }));
        body = body.push(note(
            "Centeral's own device connections use the underlying network.",
        ));
    } else {
        body = body.push(note(if matches!(review, Review::Host { enable_ipv6: true, .. }) {
            "This approval offers IPv4 and IPv6. IPv4-only clients decline this offer. DNS still uses the configured IPv4 resolvers."
        } else {
            "Connections route IPv4; the connecting device blocks IPv6 while routing. Centeral's own device connections use the underlying network."
        }));
    }
    if !system_dns {
        body = body.push(column![
            rule::horizontal(1),
            text("Access scope").size(16),
            action_button(state, owner, "access-internet", if !state.allow_private { "Internet only · Selected" } else { "Internet only" }, Action::SetPrivate(false), false),
            action_button(state, owner, "access-private", if state.allow_private { "Internet and private networks · Selected" } else { "Internet and private networks" }, Action::SetPrivate(true), false),
            note(if state.allow_private { "This also permits access to private networks reachable through the routing device. Only approve this when you intend to share that access." } else { "Private network destinations are excluded from this permission." }),
        ].spacing(10));
    }
    body = body.push(
        column![
            text("Permission duration").size(16),
            row![
                action_button(
                    state,
                    owner,
                    "duration-15",
                    if state.duration_minutes == 15 {
                        "15 minutes · Selected"
                    } else {
                        "15 minutes"
                    },
                    Action::SetDuration(15),
                    false
                ),
                action_button(
                    state,
                    owner,
                    "duration-60",
                    if state.duration_minutes == 60 {
                        "60 minutes · Selected"
                    } else {
                        "60 minutes"
                    },
                    Action::SetDuration(60),
                    false
                ),
            ]
            .spacing(8),
        ]
        .spacing(10),
    );
    if let Review::Host { dns: Some(dns), .. } = review {
        let resolvers = dns
            .capability
            .resolver_addresses
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        body = body
            .push(rule::horizontal(1))
            .push(text("DNS service permission").size(16));
        body = body.push(readable(
            state,
            "review-dns-scope",
            format!("DNS resolvers, TCP and UDP port 53: {resolvers}"),
            false,
            text(format!(
                "Configured resolvers · TCP and UDP port 53\n{resolvers}"
            ))
            .size(13)
            .wrapping(text::Wrapping::WordOrGlyph),
        ));
        body = body.push(note("Approval requires permission to use these configured DNS resolvers. This is separate from access to private networks. Cancel or decline if you do not want to grant it."));
        body = body.push(action_button(
            state,
            owner,
            "dns-deny",
            if state.allow_dns {
                "Do not allow DNS"
            } else {
                "Do not allow DNS · Selected"
            },
            Action::SetDns(false),
            false,
        ));
        body = body.push(action_button(
            state,
            owner,
            "dns-allow",
            if state.allow_dns {
                "Allow DNS through these resolvers · Selected"
            } else {
                "Allow DNS through these resolvers"
            },
            Action::SetDns(true),
            false,
        ));
        if state.snapshot.host_dns.as_ref() != Some(dns) {
            body = body.push(note("DNS configuration changed. Cancel and review this request again before approving it."));
        }
    }
    body = body.push(note(match review {
        Review::Connect { .. } => "A request is sent only after you confirm below. The other device must approve before internet routing starts.",
        Review::Host { .. } => "Approval applies only to this device, scope, and duration. Stop sharing at any time to end the hosted connection.",
    }));
    panel(body)
}

fn identity<'a>(heading: &str, name: &str, account: &str, device: &str) -> Element<'a, Message> {
    column![
        text(heading.to_owned()).size(13).style(muted_text_style),
        text(display_name(name).to_owned())
            .size(16)
            .wrapping(text::Wrapping::WordOrGlyph),
        text(format!("Account ID\n{account}"))
            .size(12)
            .wrapping(text::Wrapping::Glyph),
        text(format!("Device ID\n{device}"))
            .size(12)
            .wrapping(text::Wrapping::Glyph),
    ]
    .spacing(6)
    .into()
}

fn action_button<'a>(
    state: &State,
    owner: &Accessibility,
    key: &str,
    label: &str,
    action: Action,
    primary: bool,
) -> Element<'a, Message> {
    let message = action_enabled(state, &action).then(|| state.action(action.clone()));
    let content = button(
        text(label.to_owned())
            .size(14)
            .wrapping(text::Wrapping::WordOrGlyph),
    )
    .padding([9, 12])
    .on_press_maybe(message)
    .style(move |theme, status| {
        if primary {
            primary_button_style(theme, status)
        } else {
            subtle_button_style(theme, status)
        }
    });
    control(state, owner, key, label.to_owned(), Some(action), content)
}

fn panel<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(content)
        .padding(12)
        .width(Length::Fill)
        .style(elevated_surface_style)
        .into()
}
fn task_section<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    let content: Element<'a, Message> = content.into();
    column![rule::horizontal(1), content]
        .spacing(12)
        .width(Length::Fill)
        .into()
}
fn note<'a>(value: &str) -> Element<'a, Message> {
    text(value.to_owned())
        .size(13)
        .wrapping(text::Wrapping::WordOrGlyph)
        .style(muted_text_style)
        .into()
}
fn display_name(value: &str) -> &str {
    if value.trim().is_empty() {
        "Unnamed device"
    } else {
        value
    }
}
fn short_id(value: &str) -> &str {
    value.get(..12).unwrap_or(value)
}

fn access_label(access: &Access) -> &'static str {
    match access {
        Access::InternetOnly => "Internet only",
        Access::InternetAndPrivateNetworks => "Internet and private networks",
    }
}

fn expiry_label(expires: u64) -> String {
    let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
        return "Permission expiry cannot be checked until the system clock is available.".into();
    };
    let seconds = expires.saturating_sub(now.as_secs());
    if seconds == 0 {
        "Permission has expired.".into()
    } else {
        format!(
            "Permission expires in {} min {} sec.",
            seconds / 60,
            seconds % 60
        )
    }
}
