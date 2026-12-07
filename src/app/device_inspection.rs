//! Transient Devices inspection and its observed presentation. No backend owner.
use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Presentation {
    #[default]
    Unknown,
    Compact,
    Wide(u16),
}

impl Presentation {
    pub(super) fn observed(width: f32) -> Self {
        if width.is_finite() && width >= 1040.0 {
            // Keep the minimum wide split; give some extra window width to
            // the device names without growing the list past its reading width.
            let extra = ((width - 1040.0) * 0.30).round().min(72.0) as u16;
            Self::Wide(280 + extra)
        } else {
            Self::Compact
        }
    }
}

pub(super) fn wide(state: &State) -> bool {
    matches!(state.device_presentation, Presentation::Wide(_))
}

/// A stale-device panel still blocks its compact background until dismissed.
pub(super) fn blocks_background(state: &State) -> bool {
    state.modal.is_some() || (state.device_inspection.is_some() && !wide(state))
}

/// Visibility/binding authority is distinct from candidate validity and readiness.
pub(super) fn active_binding(state: &State) -> Option<&DeviceDetailsBinding> {
    if state.navigation_open
        || state.closing_window.is_some()
        || state.logging_out
        || feature_cleanup_pending(state)
        || exit_release_pending(state)
        || removal_close_pending(state)
    {
        return None;
    }
    match state.modal.as_ref() {
        Some(Modal::DeviceDetails(binding))
            if binding.origin == Tab::Account && state.tab == Tab::Account =>
        {
            Some(binding)
        }
        Some(_) => None,
        None => state.device_inspection.as_ref().filter(|binding| {
            binding.origin == Tab::Overview
                && state.tab == Tab::Overview
                && binding.account_id == state.public_key
                && binding.generation == state.feature_generation
        }),
    }
}

pub(super) fn enter(state: &mut State, binding: DeviceDetailsBinding) {
    if binding.origin == Tab::Overview {
        state.modal = None;
        state.device_inspection = Some(binding);
    } else {
        state.device_inspection = None;
        state.modal = Some(Modal::DeviceDetails(binding));
    }
}

pub(super) fn navigates(message: &Message) -> bool {
    matches!(
        message,
        Message::TabChanged(_)
            | Message::ReviewRequests
            | Message::PrimaryAction
            | Message::ToggleNavigation
    ) || matches!(message, Message::OpenModal(modal) if !matches!(modal, Modal::DeviceDetails(_)))
}

/// The production application factory creates one Iced window and never opens
/// another. Its deferred boot runs after font readiness, when Opened may be past.
/// Resize/Open observations win over this asynchronous initial reply.
pub(super) fn observe_initial_window() -> Task<Message> {
    iced::window::latest()
        .and_then(iced::window::size)
        .map(|size| Message::InitialWindowSize(size.width))
}

pub(super) fn window_event(event: (iced::window::Id, iced::window::Event)) -> Option<Message> {
    match event.1 {
        iced::window::Event::Opened { size, .. } | iced::window::Event::Resized(size) => {
            Some(Message::Resized(size.width))
        }
        _ => None,
    }
}

/// Page keys follow the focused pane; chrome focus never scrolls the inspector.
pub(super) fn page_focused(
    state: &State,
    binding: &DeviceDetailsBinding,
    down: bool,
) -> Task<Message> {
    use iced::advanced::widget::{
        Id,
        operation::{self, Focusable, Outcome},
    };
    struct FocusedPane {
        binding: DeviceDetailsBinding,
        list: bool,
        down: bool,
        focused: bool,
    }
    impl operation::Operation<Message> for FocusedPane {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn operation::Operation<Message>)) {
            visit(self);
        }
        fn focusable(&mut self, _: Option<&Id>, _: Rectangle, focus: &mut dyn Focusable) {
            self.focused |= focus.is_focused();
        }
        fn finish(&self) -> Outcome<Message> {
            if self.focused {
                Outcome::Some(Message::PageDeviceInspection {
                    binding: self.binding.clone(),
                    list: self.list,
                    down: self.down,
                })
            } else {
                Outcome::None
            }
        }
    }
    if active_binding(state) != Some(binding) {
        return Task::none();
    }
    Task::batch(
        [
            (true, "device-inspection-list-scope"),
            (false, "device-inspection-detail-scope"),
        ]
        .map(|(list, id)| {
            iced::advanced::widget::operate(operation::scope(
                Id::from(id),
                FocusedPane {
                    binding: binding.clone(),
                    list,
                    down,
                    focused: false,
                },
            ))
        }),
    )
}

/// Keep the detail at one tree path across resize. Only the two empty chrome
/// slots change contents; compact background controls are a separate inert layer.
pub(super) fn view<'a>(state: &'a State, binding: &DeviceDetailsBinding) -> Element<'a, Message> {
    let wide = wide(state);
    let background = if wide {
        Space::new().width(Length::Fill).height(Length::Fill).into()
    } else {
        keyboard::inert(responsive(move |size| {
            view_shell(state, size.width < COMPACT_WIDTH)
        }))
    };
    let sidebar = if wide {
        view_sidebar(state)
    } else {
        Space::new().width(0).height(Length::Fill).into()
    };
    let header = if wide {
        view_page_header(state, false)
    } else {
        Space::new().height(0).into()
    };
    let notices = if wide {
        let (keys, notices) = page_notices(state).into_iter().unzip();
        let notices = Element::new(ManagementRows {
            account: &state.public_key,
            tab: Tab::Overview,
            keys,
            content: iced::widget::Column::from_vec(notices)
                .spacing(8)
                .width(Length::Fill)
                .into(),
        });
        container(scrollable(notices).id("device-workspace-notices"))
            .max_height(112)
            .width(Length::Fill)
            .into()
    } else {
        Space::new().height(0).into()
    };
    let feature_notice = if wide {
        view_feature_notice(state)
    } else {
        Space::new().height(0).into()
    };
    let feedback = if wide {
        view_dashboard_status(state)
    } else {
        Space::new().height(0).into()
    };
    let list = if wide {
        device_browser_list(state, binding)
    } else {
        Space::new().width(0).height(Length::Fill).into()
    };
    let pane = modal_content_layout(state, &Modal::DeviceDetails(binding.clone()), wide);
    let list_width = match state.device_presentation {
        Presentation::Wide(width) => width,
        _ => 0,
    };
    let panes = iced::widget::Row::from_vec(vec![
        container(list)
            .id("device-inspection-list-scope")
            .width(f32::from(list_width))
            .height(Length::Fill)
            .into(),
        container(opaque(pane))
            .id("device-inspection-detail-scope")
            .width(Length::Fill)
            .height(Length::Fill)
            .center_y(Length::Fill)
            .into(),
    ])
    .spacing(if wide { 16 } else { 0 })
    .width(Length::Fill)
    .height(Length::Fill);
    let canvas = iced::widget::Column::from_vec(vec![
        header,
        feature_notice,
        notices,
        panes.into(),
        feedback,
    ])
    .spacing(if wide { 8 } else { 0 })
    .width(Length::Fill)
    .height(Length::Fill);
    let canvas = container(canvas)
        .width(Length::Fill)
        .height(Length::Fill)
        .max_width(if wide { f32::INFINITY } else { 560.0 })
        .max_height(if wide { f32::INFINITY } else { 600.0 });
    let workspace = container(canvas)
        .padding(if wide { 24 } else { 20 })
        .width(Length::Fill)
        .height(Length::Fill)
        .center_x(Length::Fill)
        .center_y(Length::Fill);
    let shell = iced::widget::Row::from_vec(vec![sidebar, workspace.into()])
        .width(Length::Fill)
        .height(Length::Fill);
    let shell = container(shell)
        .id(if wide {
            "management-modal"
        } else {
            "device-inspection-host"
        })
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |theme| {
            if wide {
                container::Style::default()
            } else {
                modal_overlay_style(theme)
            }
        });
    let host = mouse_area(shell);
    let host = if !wide && state.closing_window.is_none() {
        host.on_press(Message::CloseModal)
    } else {
        host
    };
    iced::widget::Stack::from_vec(vec![background, host.into()])
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}
