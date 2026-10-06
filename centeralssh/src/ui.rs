use centeral_sdk::protocol::GroupRecord;
use centeralssh_core::{HostRecord, ServiceConfig, SshEngine};
use futures::StreamExt;
use iced::theme::Palette;
use iced::widget::{
    Space, button, checkbox, column, container, row, rule, scrollable, text, text_input,
};
use iced::{Border, Color, Element, Length, Shadow, Subscription, Task, Theme, Vector};
use std::collections::BTreeSet;
use std::time::Duration;

pub struct State {
    hosts: Vec<HostRecord>,
    services: Vec<ServiceConfig>,
    groups: Vec<GroupRecord>,
    selected: Option<(String, String, String)>,
    creating: bool,
    name: String,
    selected_groups: BTreeSet<String>,
    draft_service_id: String,
    busy: bool,
    online: bool,
    error: Option<String>,
    notice: Option<String>,
    dark: bool,
    accent: Color,
    width: f32,
}

#[derive(Clone, Debug)]
pub enum Message {
    Loaded(Result<Loaded, String>),
    Select(usize),
    Add,
    Cancel,
    Name(String),
    ToggleGroup(String, bool),
    Save,
    Saved(Result<Loaded, String>),
    Connect(usize),
    Connected(Result<String, String>),
    Remove(String),
    Refresh,
    Appearance(bool, Color),
    Resized(f32),
}

#[derive(Clone, Debug)]
pub struct Loaded {
    hosts: Vec<HostRecord>,
    services: Vec<ServiceConfig>,
    groups: Vec<GroupRecord>,
    online: bool,
}

pub fn boot() -> (State, Task<Message>) {
    (
        State {
            hosts: vec![],
            services: vec![],
            groups: vec![],
            selected: None,
            creating: false,
            name: String::new(),
            selected_groups: BTreeSet::new(),
            draft_service_id: String::new(),
            busy: true,
            online: false,
            error: None,
            notice: None,
            dark: true,
            accent: Theme::Dark.palette().primary,
            width: 1080.0,
        },
        Task::perform(load(true), Message::Loaded),
    )
}

pub fn update(state: &mut State, message: Message) -> Task<Message> {
    match message {
        Message::Loaded(result) => finish_load(state, result, false),
        Message::Saved(result) => finish_load(state, result, true),
        Message::Select(index) => {
            state.selected = state.hosts.get(index).map(host_key);
            state.creating = false;
        }
        Message::Add => {
            if state.busy {
                return Task::none();
            }
            state.creating = true;
            state.error = None;
            state.name.clear();
            state.selected_groups.clear();
            state.draft_service_id = SshEngine::new_service_id();
        }
        Message::Cancel => {
            if state.busy {
                return Task::none();
            }
            state.creating = false;
            state.error = None;
        }
        Message::Name(value) => {
            if !state.busy {
                state.name = value;
            }
        }
        Message::ToggleGroup(id, yes) => {
            if state.busy {
                return Task::none();
            }
            if yes {
                state.selected_groups.insert(id);
            } else {
                state.selected_groups.remove(&id);
            }
        }
        Message::Save => {
            if state.busy {
                return Task::none();
            }
            state.busy = true;
            state.error = None;
            return Task::perform(
                save(
                    state.draft_service_id.clone(),
                    state.name.clone(),
                    state.selected_groups.iter().cloned().collect(),
                ),
                Message::Saved,
            );
        }
        Message::Connect(index) => {
            if state.busy {
                return Task::none();
            }
            let Some(host) = state.hosts.get(index).cloned() else {
                return Task::none();
            };
            state.busy = true;
            state.error = None;
            return Task::perform(connect(host), Message::Connected);
        }
        Message::Connected(result) => {
            state.busy = false;
            match result {
                Ok(message) => state.notice = Some(message),
                Err(error) => state.error = Some(error),
            }
        }
        Message::Remove(id) => {
            if state.busy {
                return Task::none();
            }
            state.busy = true;
            state.error = None;
            return Task::perform(remove(id), Message::Saved);
        }
        Message::Refresh => {
            if !state.busy {
                state.busy = true;
                return Task::perform(load(false), Message::Loaded);
            }
        }
        Message::Resized(width) => state.width = width,
        Message::Appearance(dark, accent) => {
            state.dark = dark;
            state.accent = accent;
        }
    }
    Task::none()
}

pub fn view(state: &State) -> Element<'_, Message> {
    let compact = state.width < 800.0;
    let identity = row![logo_mark(state.accent, 28.0), text("CenteralSSH").size(18)]
        .spacing(10)
        .align_y(iced::Alignment::Center);
    let connection = text(if state.online {
        "Centeral ready"
    } else {
        "Centeral offline"
    })
    .size(11)
    .style(move |theme| {
        if state.online {
            text::Style {
                color: Some(state.accent),
            }
        } else {
            danger_text_style(theme)
        }
    });
    let actions = row![
        connection.width(if compact {
            Length::Fill
        } else {
            Length::Shrink
        }),
        button(text("Refresh").size(12))
            .style(button::text)
            .on_press(Message::Refresh),
        button(text("Expose Shell").size(12))
            .style(primary_button_style)
            .on_press_maybe((!state.busy && state.online).then_some(Message::Add)),
    ]
    .spacing(10)
    .align_y(iced::Alignment::Center);
    let header: Element<'_, Message> = if compact {
        column![identity, actions]
            .spacing(10)
            .width(Length::Fill)
            .into()
    } else {
        row![identity, Space::new().width(Length::Fill), actions]
            .spacing(10)
            .align_y(iced::Alignment::Center)
            .into()
    };
    let top = container(header)
        .padding([12, 16])
        .width(Length::Fill)
        .style(floating);

    let mut host_list = column![text("AVAILABLE HOSTS").size(10)]
        .spacing(6)
        .width(Length::Fill);
    for (index, host) in state.hosts.iter().enumerate() {
        let active = state.selected.as_ref() == Some(&host_key(host)) && !state.creating;
        host_list = host_list.push(
            button(
                row![
                    container(text(host.name.chars().next().unwrap_or('S').to_string()).size(12))
                        .width(32)
                        .height(32)
                        .center_x(32)
                        .center_y(32)
                        .style(accent_well),
                    column![
                        text(&host.name).size(13),
                        text(&host.device_name).size(11).color(muted(state))
                    ]
                    .spacing(2)
                    .width(Length::Fill),
                    text("›").color(state.accent)
                ]
                .spacing(9)
                .align_y(iced::Alignment::Center),
            )
            .padding(9)
            .width(Length::Fill)
            .style(move |t, s| nav_style(t, s, active))
            .on_press(Message::Select(index)),
        );
    }
    let sidebar = container(scrollable(host_list).height(Length::Fill))
        .width(if compact { Length::Fill } else { 220.into() })
        .height(if compact { 130.into() } else { Length::Fill })
        .padding([10, 6])
        .style(sidebar_style);
    let detail = if state.creating {
        create_view(state)
    } else if let Some(index) = state
        .selected
        .as_ref()
        .and_then(|key| state.hosts.iter().position(|host| &host_key(host) == key))
    {
        host_view(state, index)
    } else {
        home_view(state)
    };
    let body: Element<'_, Message> = if state.hosts.is_empty() {
        detail
    } else if compact {
        column![sidebar, detail]
            .spacing(12)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    } else {
        row![sidebar, detail]
            .spacing(12)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    };
    let status: Element<'_, Message> = if let Some(error) = &state.error {
        text(error)
            .size(12)
            .style(danger_text_style)
            .width(Length::Fill)
            .into()
    } else if let Some(notice) = &state.notice {
        text(notice).size(12).width(Length::Fill).into()
    } else {
        Space::new().height(0).into()
    };
    let status: Element<'_, Message> = if !state.online && !state.busy {
        column![
            text("Open Centeral and sign in, then Refresh.")
                .size(12)
                .width(Length::Fill),
            status,
        ]
        .spacing(4)
        .width(Length::Fill)
        .into()
    } else {
        status
    };
    // Long failures remain readable without displacing the detail/actions below the window.
    let status = container(scrollable(status).height(Length::Shrink))
        .height(Length::Shrink)
        .max_height(64)
        .width(Length::Fill);
    container(column![top, status, body].spacing(8))
        .padding(12)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(canvas)
        .into()
}

fn finish_load(state: &mut State, result: Result<Loaded, String>, close_editor: bool) {
    state.busy = false;
    match result {
        Ok(data) => {
            state.hosts = data.hosts;
            state.services = data.services;
            state.groups = data.groups;
            state.online = data.online;
            if close_editor {
                state.creating = false;
            }
            state.error = None;
            if state
                .selected
                .as_ref()
                .is_some_and(|key| !state.hosts.iter().any(|host| &host_key(host) == key))
            {
                state.selected = None;
            }
        }
        Err(error) => {
            state.online = false;
            state.error = Some(error);
        }
    }
}

fn home_view(state: &State) -> Element<'_, Message> {
    let mut local = column![text("THIS DEVICE").size(10)].spacing(10);
    if state.services.is_empty() {
        local = local.push(text("Nothing exposed").size(14));
    }
    for service in &state.services {
        local = local.push(
            row![
                column![
                    text(&service.name).size(14),
                    text(if service.enabled {
                        "Command shell · no terminal job control"
                    } else {
                        "Removal pending · retry to confirm"
                    })
                    .size(11)
                    .color(muted(state))
                ]
                .spacing(3)
                .width(Length::Fill),
                button(text("Remove").size(11))
                    .style(button::danger)
                    .on_press_maybe((!state.busy).then(|| Message::Remove(service.id.clone())))
            ]
            .align_y(iced::Alignment::Center),
        );
    }
    let empty_hosts: Element<'_, Message> = if state.hosts.is_empty() {
        text("No remote shells").size(12).color(muted(state)).into()
    } else {
        Space::new().height(0).into()
    };
    container(
        scrollable(
            column![
                text("Shells, without a VPN").size(27),
                text("Linked devices are trusted. Groups use Centeral access rules.")
                    .size(12)
                    .color(muted(state)),
                rule::horizontal(1),
                empty_hosts,
                local
            ]
            .spacing(18)
            .width(Length::Fill),
        )
        .height(Length::Fill),
    )
    .padding(if state.width < 800.0 { 16 } else { 28 })
    .width(Length::Fill)
    .height(Length::Fill)
    .style(raised)
    .into()
}

fn host_view(state: &State, index: usize) -> Element<'_, Message> {
    let Some(host) = state.hosts.get(index) else {
        return home_view(state);
    };
    let audience = if host.group_ids.is_empty() {
        "Linked device"
    } else {
        "Shared access"
    };
    let error: Element<'_, Message> = state.error.as_ref().map_or_else(
        || Space::new().height(0).into(),
        |error| text(error).size(12).style(danger_text_style).into(),
    );
    let content = column![
        text(&host.name).size(29),
        text(&host.device_name).size(13).color(muted(state)),
        Space::new().height(8),
        rule::horizontal(1),
        row![metric("SESSION", "Command shell"), metric("ROUTE", audience)].spacing(46),
        text("Command streams only. Interactive job control and full-screen terminal apps are unavailable.")
            .size(12).color(muted(state)),
        error,
    ].spacing(15).width(Length::Fill);
    let action = button(text(if state.busy {
        "Opening…"
    } else {
        "Open terminal"
    }))
    .style(primary_button_style)
    .on_press_maybe((!state.busy).then_some(Message::Connect(index)));
    container(column![scrollable(content).height(Length::Fill), action].spacing(15))
        .padding(if state.width < 800.0 { 16 } else { 30 })
        .width(Length::Fill)
        .height(Length::Fill)
        .style(raised)
        .into()
}

fn create_view(state: &State) -> Element<'_, Message> {
    let mut groups = column![
        text("ACCESS").size(10),
        row![
            text("Your devices").size(13),
            Space::new().width(Length::Fill),
            text("Always").size(11).color(state.accent)
        ]
    ]
    .spacing(9);
    for group in &state.groups {
        groups = groups.push(
            checkbox(state.selected_groups.contains(&group.id))
                .label(group.name.clone())
                .on_toggle_maybe((!state.busy).then(|| {
                    let id = group.id.clone();
                    move |v| Message::ToggleGroup(id.clone(), v)
                })),
        );
    }
    let error: Element<'_, Message> = state.error.as_ref().map_or_else(
        || Space::new().height(0).into(),
        |error| text(error).size(12).style(danger_text_style).into(),
    );
    let fields = column![
        text("Expose this system shell").size(27),
        text("Centeral-authenticated devices receive this app's system shell directly. No username or password.")
            .size(12).color(muted(state)),
        text_input("Name (optional)", &state.name)
            .on_input_maybe((!state.busy).then_some(Message::Name)).padding(11),
        groups,
        error,
    ].spacing(15).width(Length::Fill);
    let actions = row![
        button(text("Cancel"))
            .style(button::text)
            .on_press_maybe((!state.busy).then_some(Message::Cancel)),
        Space::new().width(Length::Fill),
        button(text("Expose"))
            .style(primary_button_style)
            .on_press_maybe((!state.busy && state.online).then_some(Message::Save)),
    ];
    container(
        column![scrollable(fields).height(Length::Fill), actions]
            .spacing(15)
            .max_width(620),
    )
    .padding(if state.width < 800.0 { 16 } else { 30 })
    .width(Length::Fill)
    .height(Length::Fill)
    .style(raised)
    .into()
}

fn metric<'a>(label: &'a str, value: &'a str) -> Element<'a, Message> {
    column![text(label).size(10), text(value).size(14)]
        .spacing(4)
        .into()
}
fn danger_text_style(theme: &Theme) -> text::Style {
    let palette = theme.palette();
    // Keep the theme's danger hue while giving small text contrast on every neutral surface.
    let amount = if theme.extended_palette().is_dark {
        0.10
    } else {
        0.15
    };
    text::Style {
        color: Some(Color::from_rgb(
            palette.danger.r + (palette.text.r - palette.danger.r) * amount,
            palette.danger.g + (palette.text.g - palette.danger.g) * amount,
            palette.danger.b + (palette.text.b - palette.danger.b) * amount,
        )),
    }
}

fn muted(state: &State) -> Color {
    if state.dark {
        Color::from_rgb8(0x92, 0x95, 0x9d)
    } else {
        Color::from_rgb8(0x63, 0x67, 0x70)
    }
}

#[derive(Clone, Copy)]
struct UiTones {
    canvas: Color,
    surface: Color,
    raised: Color,
    soft: Color,
    pressed: Color,
    text: Color,
    line: Color,
}

fn ui_tones(theme: &Theme) -> UiTones {
    if theme.extended_palette().is_dark {
        UiTones {
            canvas: Color::from_rgb8(0x11, 0x12, 0x14),
            surface: Color::from_rgb8(0x18, 0x19, 0x1c),
            raised: Color::from_rgb8(0x1d, 0x1f, 0x23),
            soft: Color::from_rgb8(0x23, 0x25, 0x2a),
            pressed: Color::from_rgb8(0x2a, 0x2d, 0x33),
            text: Color::from_rgb8(0xe7, 0xe8, 0xeb),
            line: Color::from_rgb8(0x2b, 0x2e, 0x34),
        }
    } else {
        UiTones {
            canvas: Color::from_rgb8(0xee, 0xf0, 0xf3),
            surface: Color::from_rgb8(0xf8, 0xf9, 0xfb),
            raised: Color::WHITE,
            soft: Color::from_rgb8(0xf0, 0xf2, 0xf5),
            pressed: Color::from_rgb8(0xe6, 0xe9, 0xee),
            text: Color::from_rgb8(0x24, 0x27, 0x2d),
            line: Color::from_rgb8(0xd9, 0xdd, 0xe4),
        }
    }
}

fn primary_button_style(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = button::primary(theme, status);
    if status != button::Status::Disabled
        && let Some(iced::Background::Color(background)) = style.background
        && quantized_text_contrast(style.text_color, background) < 4.6
    {
        // Keep the system accent and the actual active/hovered fill unchanged.
        // Opaque black or white always reaches at least sqrt(21), about 4.58:1;
        // some middle-luminance fills cannot reach 4.6 with foreground alone.
        style.text_color = if quantized_text_contrast(Color::BLACK, background)
            > quantized_text_contrast(Color::WHITE, background)
        {
            Color::BLACK
        } else {
            Color::WHITE
        };
    }
    style
}

fn quantized_text_contrast(foreground: Color, background: Color) -> f32 {
    // Test the colors that the opaque primary button will produce in 8-bit RGB.
    let pixel = |color: Color| {
        Color::from_rgb8(
            (color.r * 255.0).round() as u8,
            (color.g * 255.0).round() as u8,
            (color.b * 255.0).round() as u8,
        )
    };
    pixel(foreground).relative_contrast(pixel(background))
}

fn canvas(t: &Theme) -> container::Style {
    let tones = ui_tones(t);
    container::Style {
        background: Some(tones.canvas.into()),
        text_color: Some(tones.text),
        ..Default::default()
    }
}
fn floating(t: &Theme) -> container::Style {
    let tones = ui_tones(t);
    container::Style {
        background: Some(tones.surface.into()),
        text_color: Some(tones.text),
        border: Border {
            radius: 10.into(),
            width: 1.0,
            color: tones.line,
        },
        shadow: Shadow {
            color: shadow_color(t, 0.12),
            offset: Vector::new(0.0, 5.0),
            blur_radius: 18.0,
        },
        ..Default::default()
    }
}
fn raised(t: &Theme) -> container::Style {
    let tones = ui_tones(t);
    container::Style {
        background: Some(tones.raised.into()),
        text_color: Some(tones.text),
        border: Border {
            radius: 12.into(),
            width: 1.0,
            color: tones.line,
        },
        shadow: Shadow {
            color: shadow_color(t, 0.14),
            offset: Vector::new(0.0, 5.0),
            blur_radius: 16.0,
        },
        ..Default::default()
    }
}
fn accent_well(t: &Theme) -> container::Style {
    container::Style {
        background: Some(t.palette().primary.scale_alpha(0.08).into()),
        border: Border {
            radius: 8.into(),
            width: 1.0,
            color: t.palette().primary.scale_alpha(0.35),
        },
        ..Default::default()
    }
}
fn nav_style(t: &Theme, s: button::Status, active: bool) -> button::Style {
    let tones = ui_tones(t);
    let hovered = matches!(s, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: (active || hovered)
            .then(|| if hovered { tones.pressed } else { tones.soft }.into()),
        text_color: if active || hovered {
            tones.text
        } else {
            muted_from_theme(t)
        },
        border: Border {
            radius: 8.into(),
            width: f32::from(active),
            color: tones.line,
        },
        shadow: Shadow {
            color: shadow_color(t, if active { 0.12 } else { 0.0 }),
            offset: Vector::new(0.0, 2.0),
            blur_radius: 5.0,
        },
        ..Default::default()
    }
}

fn sidebar_style(theme: &Theme) -> container::Style {
    let tones = ui_tones(theme);
    container::Style {
        background: Some(tones.surface.into()),
        text_color: Some(tones.text),
        border: Border {
            width: 1.0,
            color: tones.line,
            ..Default::default()
        },
        shadow: Shadow {
            color: shadow_color(theme, 0.14),
            offset: Vector::new(5.0, 0.0),
            blur_radius: 18.0,
        },
        ..Default::default()
    }
}

fn shadow_color(theme: &Theme, alpha: f32) -> Color {
    if theme.extended_palette().is_dark {
        Color::BLACK.scale_alpha(alpha)
    } else {
        theme.palette().text.scale_alpha(alpha)
    }
}

fn muted_from_theme(theme: &Theme) -> Color {
    if theme.extended_palette().is_dark {
        Color::from_rgb8(0x92, 0x95, 0x9d)
    } else {
        Color::from_rgb8(0x63, 0x67, 0x70)
    }
}

fn logo_mark(accent: Color, size: f32) -> Element<'static, Message> {
    container(
        row![
            container(Space::new())
                .width(size * 0.2)
                .height(size * 0.2)
                .style(move |_| dot_style(accent)),
            Space::new().width(size * 0.12),
            container(Space::new())
                .width(size * 0.29)
                .height(size * 0.29)
                .style(move |_| dot_style(accent))
        ]
        .align_y(iced::Alignment::Center),
    )
    .width(size)
    .height(size)
    .center_x(size)
    .center_y(size)
    .style(move |_| container::Style {
        background: Some(accent.scale_alpha(0.04).into()),
        border: Border {
            radius: (size * 0.27).into(),
            width: 1.0,
            color: accent.scale_alpha(0.45),
        },
        ..Default::default()
    })
    .into()
}

fn dot_style(accent: Color) -> container::Style {
    container::Style {
        background: Some(accent.into()),
        border: Border {
            radius: 99.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

pub fn theme(state: &State) -> Theme {
    let base = if state.dark {
        Palette {
            background: Color::from_rgb8(0x11, 0x12, 0x14),
            text: Color::from_rgb8(0xe7, 0xe8, 0xeb),
            primary: state.accent,
            success: Color::from_rgb8(0x7d, 0xb8, 0x8b),
            warning: Color::from_rgb8(0xd4, 0x9a, 0x55),
            danger: Color::from_rgb8(0xd9, 0x6f, 0x76),
        }
    } else {
        Palette {
            background: Color::from_rgb8(0xee, 0xf0, 0xf3),
            text: Color::from_rgb8(0x24, 0x27, 0x2d),
            primary: state.accent,
            success: Color::from_rgb8(0x48, 0x7c, 0x56),
            warning: Color::from_rgb8(0x9a, 0x69, 0x24),
            danger: Color::from_rgb8(0xb5, 0x4f, 0x58),
        }
    };
    Theme::custom(
        if state.dark {
            "System Dark"
        } else {
            "System Light"
        },
        base,
    )
}
pub fn subscription(_: &State) -> Subscription<Message> {
    Subscription::batch([
        iced::time::every(Duration::from_secs(8)).map(|_| Message::Refresh),
        Subscription::run(appearance_stream),
        iced::window::resize_events().map(|(_, size)| Message::Resized(size.width)),
    ])
}
fn appearance_stream() -> impl futures::Stream<Item = Message> {
    mundy::Preferences::stream(mundy::Interest::All).map(|p| {
        let a = p.accent_color.0.map_or(Theme::Dark.palette().primary, |c| {
            Color::from_rgba(c.red as f32, c.green as f32, c.blue as f32, 1.0)
        });
        Message::Appearance(p.color_scheme.is_dark(), a)
    })
}

async fn load(restore_services: bool) -> Result<Loaded, String> {
    let mut engine = SshEngine::open_default().map_err(|e| e.to_string())?;
    if restore_services && engine.services().iter().any(|service| service.enabled) {
        let port = crate::shell::ensure_server().await?;
        engine
            .retarget_services("127.0.0.1", port)
            .await
            .map_err(|error| error.to_string())?;
    }
    let services = engine.services().to_vec();
    if restore_services {
        engine
            .publish_all()
            .await
            .map_err(|error| format!("Could not publish shells: {error}"))?;
    }
    let groups = engine
        .groups()
        .await
        .map_err(|error| format!("Could not load access groups: {error}"))?;
    let hosts = engine
        .discover()
        .await
        .map_err(|error| format!("Could not discover shells: {error}"))?;
    Ok(Loaded {
        hosts,
        services,
        groups,
        online: true,
    })
}
async fn save(id: String, name: String, groups: Vec<String>) -> Result<Loaded, String> {
    let port = crate::shell::ensure_server().await?;
    let mut e = SshEngine::open_default().map_err(|x| x.to_string())?;
    e.retarget_services("127.0.0.1", port)
        .await
        .map_err(|error| error.to_string())?;
    e.add_or_update_service(&id, name, "127.0.0.1", port, groups)
        .await
        .map_err(|x| x.to_string())?;
    e.publish_all().await.map_err(|x| x.to_string())?;
    load(false).await
}
async fn remove(id: String) -> Result<Loaded, String> {
    let mut e = SshEngine::open_default().map_err(|x| x.to_string())?;
    e.remove_service(&id).await.map_err(|x| x.to_string())?;
    load(false).await
}
async fn connect(host: HostRecord) -> Result<String, String> {
    launch_terminal(&host.service_id)?;
    Ok(format!("Requested a terminal for {}", host.name))
}

fn host_key(host: &HostRecord) -> (String, String, String) {
    (
        host.account_id.clone(),
        host.device_id.clone(),
        host.service_id.clone(),
    )
}

#[cfg(any(test, all(not(target_os = "windows"), not(target_os = "macos"))))]
const LINUX_TERMINALS: &[(&str, &[&str])] = &[
    ("x-terminal-emulator", &["-e"]),
    ("kitty", &["--"]),
    ("foot", &["--"]),
    ("alacritty", &["-e"]),
    ("konsole", &["--separate", "-e"]),
    ("xfce4-terminal", &["--disable-server", "-x"]),
    ("gnome-terminal", &["--"]),
    ("xterm", &["-e"]),
];

#[cfg(any(test, target_os = "windows"))]
fn terminal_child_command(executable: &std::path::Path, service_id: &str) -> std::process::Command {
    let mut command = std::process::Command::new(executable);
    command.args(["connect", "--", service_id]);
    command
}

#[cfg(any(test, all(not(target_os = "windows"), not(target_os = "macos"))))]
fn try_linux_terminal<T>(
    executable: &std::path::Path,
    service_id: &str,
    mut spawn: impl FnMut(std::process::Command) -> std::io::Result<T>,
) -> Result<T, String> {
    let mut failures = Vec::new();
    for (program, prefix) in LINUX_TERMINALS {
        // Direct argv, inherited environment, and no single-instance/daemon mode:
        // the terminal receives the caller's private XDG/Wayland/DBus environment.
        let mut command = std::process::Command::new(program);
        command
            .args(*prefix)
            .arg(executable)
            .args(["connect", "--", service_id]);
        match spawn(command) {
            Ok(child) => return Ok(child),
            Err(error) => failures.push(format!("{program}: {error}")),
        }
    }
    Err(format!(
        "Could not open a terminal. Install Kitty, Foot, Alacritty, Konsole, XFCE Terminal, GNOME Terminal or xterm. {}",
        failures.join("; ")
    ))
}

#[cfg(any(test, target_os = "macos"))]
fn quote_shell_argument(argument: &str) -> String {
    format!("'{}'", argument.replace('\'', "'\"'\"'"))
}

#[cfg(any(test, target_os = "macos"))]
fn applescript_string(value: &str) -> String {
    let mut result = String::from("\"");
    for character in value.chars() {
        match character {
            '\\' => result.push_str("\\\\"),
            '"' => result.push_str("\\\""),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            other => result.push(other),
        }
    }
    result.push('"');
    result
}

#[cfg(any(test, target_os = "macos"))]
fn macos_terminal_script(executable: &std::path::Path, service_id: &str) -> Result<String, String> {
    let executable = executable
        .to_str()
        .ok_or("Could not open a terminal: executable path is not valid UTF-8")?;
    let shell_command = format!(
        "{} connect -- {}",
        quote_shell_argument(executable),
        quote_shell_argument(service_id),
    );
    Ok(format!(
        "tell application \"Terminal\" to do script {}",
        applescript_string(&shell_command)
    ))
}

fn reap_terminal(child: std::process::Child) -> Result<(), String> {
    // Keep ownership even if the reaper thread cannot be created. Only this newly
    // spawned child may be stopped in that exceptional case; no process-name signals.
    let child = std::sync::Arc::new(std::sync::Mutex::new(Some(child)));
    let reaper_child = child.clone();
    match std::thread::Builder::new()
        .name("centeralssh-terminal-reaper".into())
        .spawn(move || {
            let child = reaper_child
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(mut child) = child {
                match child.wait() {
                    Ok(status) if status.success() => {}
                    Ok(status) => eprintln!("centeralssh: terminal launcher exited with {status}"),
                    Err(error) => {
                        eprintln!("centeralssh: could not reap terminal launcher: {error}")
                    }
                }
            }
        }) {
        Ok(_) => Ok(()),
        Err(error) => {
            if let Some(mut child) = child
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                let _ = child.kill();
                let _ = child.wait();
            }
            Err(format!("Could not monitor the new terminal: {error}"))
        }
    }
}

fn launch_terminal(service_id: &str) -> Result<(), String> {
    if service_id.is_empty() || service_id.contains('\0') {
        return Err("Could not open a terminal: invalid service identity".into());
    }
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    #[cfg(target_os = "windows")]
    let child = {
        use std::os::windows::process::CommandExt;
        // This app is a console-subsystem binary. A dedicated native console
        // avoids requiring Windows Terminal or parsing its semicolon command syntax.
        terminal_child_command(&executable, service_id)
            .creation_flags(0x0000_0010) // CREATE_NEW_CONSOLE
            .spawn()
            .map_err(|error| format!("Could not open a terminal: {error}"))?
    };
    #[cfg(target_os = "macos")]
    let child = std::process::Command::new("osascript")
        .args(["-e", &macos_terminal_script(&executable, service_id)?])
        .spawn()
        .map_err(|error| format!("Could not open a terminal: {error}"))?;
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let child = try_linux_terminal(&executable, service_id, |mut command| command.spawn())?;
    reap_terminal(child)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_labels_fix_default_active_and_hovered_contrast() {
        let theme = Theme::Light;
        for status in [button::Status::Active, button::Status::Hovered] {
            let original = button::primary(&theme, status);
            let Some(iced::Background::Color(background)) = original.background else {
                panic!("primary button has a solid background")
            };
            // Actual fallback colors: #FAFAFE on #5865F2 / #6B75FF.
            assert!(quantized_text_contrast(original.text_color, background) < 4.5);
            let corrected = primary_button_style(&theme, status);
            assert!(quantized_text_contrast(corrected.text_color, background) >= 4.5);
        }
    }

    #[test]
    fn primary_labels_preserve_system_surfaces_and_disabled_style() {
        for mut palette in [iced::theme::Palette::LIGHT, iced::theme::Palette::DARK] {
            for accent in [
                Color::from_rgb8(0x58, 0x65, 0xf2),
                Color::from_rgb8(0x00, 0x78, 0xd7),
                Color::from_rgb8(0xff, 0xe6, 0x00),
                Color::from_rgb8(0x14, 0x1e, 0x2d),
                Color::from_rgb8(0x8f, 0x6b, 0x80),
                Color::from_rgb8(0xff, 0x00, 0xff),
                Color::from_rgb8(0x00, 0xff, 0xff),
                Color::BLACK,
                Color::WHITE,
            ] {
                palette.primary = accent;
                let theme = Theme::custom("Primary contrast regression", palette);
                for status in [
                    button::Status::Active,
                    button::Status::Hovered,
                    button::Status::Pressed,
                ] {
                    let original = button::primary(&theme, status);
                    let corrected = primary_button_style(&theme, status);
                    let Some(iced::Background::Color(background)) = original.background else {
                        panic!("primary button has a solid background")
                    };
                    assert_eq!(background.a, 1.0);
                    assert!(quantized_text_contrast(corrected.text_color, background) >= 4.5);
                    assert_eq!(
                        corrected,
                        button::Style {
                            text_color: corrected.text_color,
                            ..original
                        }
                    );
                    if quantized_text_contrast(original.text_color, background) >= 4.6 {
                        assert_eq!(corrected.text_color, original.text_color);
                    }
                }
                assert_eq!(
                    primary_button_style(&theme, button::Status::Disabled),
                    button::primary(&theme, button::Status::Disabled)
                );
                assert_eq!(theme.palette().primary, accent);
            }
        }
    }

    #[test]
    fn primary_contrast_accounts_for_pixel_rounding_and_crossover() {
        let blue = Color::from_rgb8(0x58, 0x65, 0xf2);
        let near_white = Color::from_rgb(0.989_233_2, 0.989_233_2, 0.989_233_2);
        assert!(near_white.relative_contrast(blue) > 4.5);
        assert!(quantized_text_contrast(near_white, blue) < 4.5);
        let windows_blue = Color::from_rgb8(0x00, 0x78, 0xd7);
        assert!(quantized_text_contrast(Color::WHITE, windows_blue) < 4.5);
        assert!(quantized_text_contrast(Color::BLACK, windows_blue) >= 4.5);
        let crossover = Color::from_rgb8(0x8f, 0x6b, 0x80);
        let best = quantized_text_contrast(Color::BLACK, crossover)
            .max(quantized_text_contrast(Color::WHITE, crossover));
        assert!(best >= 4.5);
        assert!(best < 4.6, "foreground alone cannot always reach 4.6");
    }

    fn loaded() -> Loaded {
        Loaded {
            hosts: vec![],
            services: vec![],
            groups: vec![],
            online: true,
        }
    }

    #[test]
    fn background_refresh_does_not_close_the_expose_form() {
        let (mut state, _) = boot();
        let _ = update(&mut state, Message::Loaded(Ok(loaded())));
        let _ = update(&mut state, Message::Add);
        assert!(state.creating);

        let _ = update(&mut state, Message::Loaded(Ok(loaded())));
        assert!(state.creating);
    }

    #[test]
    fn successful_save_closes_the_expose_form() {
        let (mut state, _) = boot();
        let _ = update(&mut state, Message::Loaded(Ok(loaded())));
        let _ = update(&mut state, Message::Add);

        let _ = update(&mut state, Message::Saved(Ok(loaded())));
        assert!(!state.creating);
    }

    fn host(id: &str, name: &str) -> HostRecord {
        HostRecord {
            service_id: id.into(),
            name: name.into(),
            account_id: "account".into(),
            device_id: "device".into(),
            device_name: "Remote".into(),
            tunnel_id: id.into(),
            active: true,
            updated_at: 0,
            group_ids: vec![],
        }
    }

    #[test]
    fn refresh_preserves_host_identity_when_sort_order_changes() {
        let (mut state, _) = boot();
        let mut data = loaded();
        data.hosts = vec![host("a", "Zulu")];
        let _ = update(&mut state, Message::Loaded(Ok(data.clone())));
        let _ = update(&mut state, Message::Select(0));
        data.hosts.insert(0, host("b", "Alpha"));
        let _ = update(&mut state, Message::Loaded(Ok(data)));
        assert_eq!(state.selected, Some(host_key(&host("a", "Zulu"))));
    }

    #[test]
    fn busy_mutations_cannot_replace_an_inflight_operation() {
        let (mut state, _) = boot();
        let _ = update(&mut state, Message::Add);
        assert!(!state.creating);
        let _ = update(&mut state, Message::Loaded(Ok(loaded())));
        let _ = update(&mut state, Message::Add);
        let id = state.draft_service_id.clone();
        let _ = update(&mut state, Message::Save);
        let _ = update(&mut state, Message::Add);
        let _ = update(&mut state, Message::Cancel);
        assert!(state.busy);
        assert!(state.creating);
        assert_eq!(state.draft_service_id, id);
        let _ = update(
            &mut state,
            Message::Saved(Err("publication uncertain".into())),
        );
        assert_eq!(state.draft_service_id, id);
        assert!(state.creating);
        assert_eq!(state.error.as_deref(), Some("publication uncertain"));
    }
}

#[cfg(test)]
mod terminal_tests {
    use super::*;

    #[test]
    fn linux_falls_back_with_literal_executable_and_service_arguments() {
        let executable = std::path::Path::new("app with '$() spaces");
        let service = "-option; $(printf injected) \"quoted\"";
        let mut tried = Vec::new();
        let selected = try_linux_terminal(executable, service, |command| {
            let program = command.get_program().to_string_lossy().into_owned();
            tried.push(program.clone());
            if program != "kitty" {
                return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
            }
            let arguments = command.get_args().collect::<Vec<_>>();
            assert_eq!(
                arguments,
                vec![
                    std::ffi::OsStr::new("--"),
                    executable.as_os_str(),
                    std::ffi::OsStr::new("connect"),
                    std::ffi::OsStr::new("--"),
                    std::ffi::OsStr::new(service),
                ]
            );
            assert_eq!(
                command.get_envs().count(),
                0,
                "must inherit private caller environment"
            );
            Ok(program)
        })
        .unwrap();
        assert_eq!(selected, "kitty");
        assert_eq!(tried, ["x-terminal-emulator", "kitty"]);
    }

    #[test]
    fn no_linux_terminal_reports_actionable_attempts() {
        let error = try_linux_terminal::<()>(std::path::Path::new("app"), "host", |_| {
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        })
        .unwrap_err();
        assert!(error.contains("Install Kitty"));
        for (program, _) in LINUX_TERMINALS {
            assert!(error.contains(program));
        }
    }

    #[test]
    fn native_console_argv_never_interprets_an_opaque_service() {
        let executable = std::path::Path::new("app with spaces");
        let service = "id; new-tab cmd.exe \"quoted\"";
        let command = terminal_child_command(executable, service);
        assert_eq!(command.get_program(), executable.as_os_str());
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![
                std::ffi::OsStr::new("connect"),
                std::ffi::OsStr::new("--"),
                std::ffi::OsStr::new(service),
            ]
        );
    }

    #[test]
    fn applescript_string_escapes_backslashes_quotes_and_control_lines() {
        assert_eq!(
            applescript_string("slash\\ quote\" LF\n CR\r tab\t"),
            "\"slash\\\\ quote\\\" LF\\n CR\\r tab\\t\""
        );
        let script = macos_terminal_script(
            std::path::Path::new("App's \"$HOME\"\\path"),
            "id'; printf injected; #\nnext",
        )
        .unwrap();
        assert!(script.starts_with("tell application \"Terminal\" to do script \""));
        assert!(!script.contains('\n'));
        assert!(script.contains(" connect -- "));
    }

    #[cfg(unix)]
    #[test]
    fn shell_quoted_arguments_round_trip_without_expansion_or_extra_commands() {
        let executable = "App's \"$HOME\"\\path";
        let service = "id'; printf injected; #$(printf also_injected)\nnext";
        let script = format!(
            "set -- {} connect -- {}; printf '%s\\0' \"$@\"",
            quote_shell_argument(executable),
            quote_shell_argument(service)
        );
        let output = std::process::Command::new("sh")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(output.status.success());
        let fields = output.stdout.split(|byte| *byte == 0).collect::<Vec<_>>();
        assert_eq!(
            fields,
            [
                executable.as_bytes(),
                b"connect",
                b"--",
                service.as_bytes(),
                b""
            ]
        );
    }

    #[cfg(unix)]
    struct ScratchDirectory(std::path::PathBuf);

    #[cfg(unix)]
    impl ScratchDirectory {
        fn new() -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::path::PathBuf::from(format!(
                ".tmp/ssh-terminal-launch-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(path.join("bin")).unwrap();
            Self(path)
        }
    }

    #[cfg(unix)]
    impl Drop for ScratchDirectory {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn fallback_process_receives_private_xdg_wayland_dbus_and_literal_argv() {
        use std::os::unix::fs::PermissionsExt;
        let directory = ScratchDirectory::new();
        let terminal = directory.0.join("bin/kitty");
        std::fs::write(
            &terminal,
            "#!/bin/sh\nprintf '%s\\0' \"$XDG_RUNTIME_DIR\" \"$XDG_CONFIG_HOME\" \"$WAYLAND_DISPLAY\" \"$DBUS_SESSION_BUS_ADDRESS\" \"$@\" > \"$CENTERALSSH_LAUNCH_PROBE\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&terminal, std::fs::Permissions::from_mode(0o700)).unwrap();
        let output_path = directory.0.join("argv");
        let executable = std::path::Path::new("App with $() 'quotes");
        let service = "id; printf injected\nliteral";
        let mut child = try_linux_terminal(executable, service, |mut command| {
            command
                .env("PATH", directory.0.join("bin"))
                .env("XDG_RUNTIME_DIR", "owned-runtime")
                .env("XDG_CONFIG_HOME", "owned-config")
                .env("WAYLAND_DISPLAY", "owned-wayland")
                .env("DBUS_SESSION_BUS_ADDRESS", "owned-dbus")
                .env("CENTERALSSH_LAUNCH_PROBE", &output_path)
                .spawn()
        })
        .unwrap();
        assert!(child.wait().unwrap().success());
        let output = std::fs::read(output_path).unwrap();
        let fields = output.split(|byte| *byte == 0).collect::<Vec<_>>();
        assert_eq!(
            fields,
            [
                b"owned-runtime".as_slice(),
                b"owned-config",
                b"owned-wayland",
                b"owned-dbus",
                b"--",
                executable.as_os_str().as_encoded_bytes(),
                b"connect",
                b"--",
                service.as_bytes(),
                b"",
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn exited_owned_terminal_child_is_reaped_without_blocking_the_caller() {
        let child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let id = child.id();
        reap_terminal(child).unwrap();
        let process = std::path::PathBuf::from(std::path::MAIN_SEPARATOR.to_string())
            .join("proc")
            .join(id.to_string());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while process.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !process.exists(),
            "owned exited child must not remain a zombie"
        );
    }
}
