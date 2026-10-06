use centeral_sdk::Client;
use centeral_sdk::protocol::Event;
use centeral_sdk::protocol::GroupRecord;
use centeralsync_core::{AvailableSet, SyncEngine, SyncReport, SyncSet};
use futures::{SinkExt, StreamExt};
use iced::theme::Palette;
use iced::widget::{
    Space, button, checkbox, column, container, row, rule, scrollable, text, text_input,
};
use iced::{Border, Color, Element, Length, Shadow, Subscription, Task, Theme, Vector};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct SystemAppearance {
    dark: bool,
    accent: Color,
}

pub struct State {
    sets: Vec<SyncSet>,
    groups: Vec<GroupRecord>,
    available: Vec<AvailableSet>,
    selected: Option<String>,
    creating: bool,
    pending_attach: Option<AvailableSet>,
    draft_name: String,
    draft_groups: BTreeSet<String>,
    busy: bool,
    online: bool,
    notice: Option<String>,
    form_error: Option<String>,
    system_dark: bool,
    accent: Color,
    width: f32,
}

#[derive(Clone, Debug)]
pub enum Message {
    Loaded(Result<Loaded, String>),
    Select(String),
    Add,
    CancelAdd,
    DraftName(String),
    ToggleGroup(String, bool),
    ChooseFolder,
    Attach(AvailableSet),
    FolderChosen(Option<PathBuf>),
    Sync(String),
    SyncAll,
    Synced(Result<SyncOutcome, String>),
    Remove(String),
    Removed(Result<Loaded, String>),
    Refresh,
    Tick,
    SystemAppearance(SystemAppearance),
    Resized(f32),
    OpenFolder(PathBuf),
    FolderOpened(Result<(), String>),
}

#[derive(Clone, Debug)]
pub struct Loaded {
    sets: Vec<SyncSet>,
    groups: Vec<GroupRecord>,
    available: Vec<AvailableSet>,
    online: bool,
    error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SyncOutcome {
    loaded: Loaded,
    report: SyncReport,
    error: Option<String>,
}

pub fn boot() -> (State, Task<Message>) {
    (
        State {
            sets: Vec::new(),
            groups: Vec::new(),
            available: Vec::new(),
            selected: None,
            creating: false,
            pending_attach: None,
            draft_name: String::new(),
            draft_groups: BTreeSet::new(),
            busy: true,
            online: false,
            notice: None,
            form_error: None,
            system_dark: true,
            accent: Theme::Dark.palette().primary,
            width: 1180.0,
        },
        Task::perform(load(), Message::Loaded),
    )
}

pub fn update(state: &mut State, message: Message) -> Task<Message> {
    if state.busy
        && matches!(
            &message,
            Message::Add
                | Message::ChooseFolder
                | Message::Attach(_)
                | Message::Sync(_)
                | Message::Remove(_)
                | Message::Refresh
                | Message::CancelAdd
                | Message::DraftName(_)
                | Message::ToggleGroup(_, _)
        )
    {
        return Task::none();
    }
    match message {
        Message::Loaded(result) | Message::Removed(result) => {
            state.busy = false;
            match result {
                Ok(loaded) => apply_loaded(state, loaded),
                Err(error) => state.notice = Some(error),
            }
        }
        Message::Select(id) => {
            state.selected = Some(id);
            state.creating = false;
        }
        Message::Add => {
            state.creating = true;
            state.pending_attach = None;
            state.draft_name.clear();
            state.draft_groups.clear();
            state.form_error = None;
        }
        Message::CancelAdd => {
            state.creating = false;
            state.pending_attach = None;
            state.form_error = None;
        }
        Message::DraftName(name) => state.draft_name = name,
        Message::ToggleGroup(id, selected) => {
            if selected {
                state.draft_groups.insert(id);
            } else {
                state.draft_groups.remove(&id);
            }
        }
        Message::ChooseFolder => {
            state.busy = true;
            state.form_error = None;
            return Task::perform(pick_folder(), Message::FolderChosen);
        }
        Message::Attach(available) => {
            state.busy = true;
            state.pending_attach = Some(available.clone());
            state.draft_name = available.name;
            state.draft_groups.clear();
            state.creating = true;
            state.form_error = None;
            return Task::perform(pick_folder(), Message::FolderChosen);
        }
        Message::FolderChosen(Some(path)) => {
            state.busy = true;
            let name = state.draft_name.clone();
            let groups = state.draft_groups.iter().cloned().collect();
            let attach = state.pending_attach.clone();
            return Task::perform(
                create_or_attach(path, name, groups, attach),
                Message::Synced,
            );
        }
        Message::FolderChosen(None) => {
            state.busy = false;
        }
        Message::Sync(id) => {
            state.busy = true;
            return Task::perform(sync_one(id), Message::Synced);
        }
        Message::SyncAll | Message::Tick => {
            if state.busy || state.sets.is_empty() {
                return Task::none();
            }
            state.busy = true;
            return Task::perform(sync_all(), Message::Synced);
        }
        Message::Synced(result) => {
            state.busy = false;
            match result {
                Ok(outcome) => {
                    let changed = outcome.report.changed();
                    let conflicts = outcome.report.conflicts;
                    let preserved = outcome.report.preserved_local;
                    let failure = outcome
                        .error
                        .clone()
                        .or_else(|| outcome.loaded.error.clone());
                    apply_loaded(state, outcome.loaded);
                    state.creating = false;
                    state.pending_attach = None;
                    state.notice = failure.or_else(|| {
                        Some(if conflicts > 0 {
                            format!("Synced {changed} changes · resolved {conflicts} conflicts")
                        } else if changed > 0 {
                            format!("Synced {changed} changes")
                        } else {
                            "Everything is current".into()
                        })
                    });
                    if !preserved.is_empty() {
                        let status = state.notice.take().unwrap_or_default();
                        state.notice = Some(format!(
                            "{status} · kept {} prior copies for review. Open folder and show hidden files: {}",
                            preserved.len(),
                            preserved.join(", ")
                        ));
                    }
                }
                Err(error) => {
                    state.online = !error.contains("not running") && !error.contains("signed in");
                    state.form_error = state.creating.then_some(error.clone());
                    state.notice = Some(error);
                }
            }
        }
        Message::Remove(id) => {
            state.busy = true;
            state.selected = None;
            return Task::perform(remove(id), Message::Removed);
        }
        Message::Refresh => {
            state.busy = true;
            return Task::perform(load(), Message::Loaded);
        }
        Message::SystemAppearance(appearance) => {
            state.system_dark = appearance.dark;
            state.accent = appearance.accent;
        }
        Message::Resized(width) => state.width = width,
        Message::OpenFolder(path) => {
            return Task::perform(open_folder(path), Message::FolderOpened);
        }
        Message::FolderOpened(Err(error)) => state.notice = Some(error),
        Message::FolderOpened(Ok(())) => {}
    }
    Task::none()
}

fn apply_loaded(state: &mut State, loaded: Loaded) {
    state.online = loaded.online;
    state.groups = loaded.groups;
    state.available = loaded.available;
    state.sets = loaded.sets;
    state.notice = loaded.error;
    if state
        .selected
        .as_ref()
        .is_none_or(|id| !state.sets.iter().any(|set| &set.id == id))
    {
        state.selected = state.sets.first().map(|set| set.id.clone());
    }
}

pub fn view(state: &State) -> Element<'_, Message> {
    let current_theme = theme(state);
    let identity = row![
        row![logo(state.accent), text("CenteralSync").size(18)].spacing(10),
        Space::new().width(Length::Fill),
        text(if state.online {
            "Centeral ready"
        } else {
            "Centeral offline"
        })
        .size(12)
        .color(if state.online {
            readable_neutral_text(&current_theme, state.accent)
        } else {
            readable_neutral_text(&current_theme, current_theme.palette().danger)
        }),
    ]
    .align_y(iced::Alignment::Center)
    .spacing(12);
    let actions = row![
        button(text("Sync now").size(13))
            .style(button::secondary)
            .on_press_maybe((!state.busy && !state.sets.is_empty()).then_some(Message::SyncAll)),
        button(text("Add folder").size(13))
            .style(move |theme, status| {
                if state.online {
                    primary_button_style(theme, status)
                } else {
                    button::secondary(theme, status)
                }
            })
            .on_press_maybe((!state.busy).then_some(Message::Add)),
    ]
    .align_y(iced::Alignment::Center)
    .spacing(12);
    let header_content: Element<'_, Message> = if state.width < 850.0 {
        column![identity, actions].spacing(12).into()
    } else {
        row![identity.width(Length::Fill), actions]
            .spacing(12)
            .align_y(iced::Alignment::Center)
            .into()
    };
    let header = container(header_content)
        .padding([12, 16])
        .style(floating_bar);

    let detail = if state.creating {
        create_view(state)
    } else if let Some(set) = selected_set(state) {
        detail_view(state, set, &current_theme)
    } else {
        empty_view(state, &current_theme)
    };
    let body: Element<'_, Message> = if state.sets.is_empty() && state.available.is_empty() {
        detail
    } else if state.width < 850.0 {
        column![sidebar(state, &current_theme), detail]
            .spacing(16)
            .height(Length::Fill)
            .width(Length::Fill)
            .into()
    } else {
        row![sidebar(state, &current_theme), detail]
            .spacing(24)
            .height(Length::Fill)
            .width(Length::Fill)
            .into()
    };

    container(column![header, body].spacing(20))
        .padding(20)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(canvas)
        .into()
}

fn sidebar<'a>(state: &'a State, current_theme: &Theme) -> Element<'a, Message> {
    let palette = current_theme.extended_palette();
    let muted = muted_color(state, current_theme, palette.background.base.color);
    let selected_muted = muted_color(state, current_theme, palette.background.strong.color);
    let mut list = column![section_label("SYNC SPACES")].spacing(6);
    for set in &state.sets {
        let selected = state.selected.as_deref() == Some(&set.id) && !state.creating;
        let initial = set.name.chars().next().unwrap_or('S').to_string();
        let item = button(
            row![
                container(text(initial).size(13))
                    .width(32)
                    .height(32)
                    .center_x(32)
                    .center_y(32)
                    .style(move |theme| monogram(theme, selected)),
                column![
                    text(&set.name).size(14),
                    text(short_path(&set.local_root))
                        .size(11)
                        .color(if selected { selected_muted } else { muted })
                ]
                .spacing(2),
                Space::new().width(Length::Fill),
                text(if set.enabled { "↕" } else { "—" }).color(state.accent),
            ]
            .align_y(iced::Alignment::Center)
            .spacing(10),
        )
        .width(Length::Fill)
        .padding(9)
        .style(move |theme, status| nav_button(theme, status, selected))
        .on_press(Message::Select(set.id.clone()));
        list = list.push(item);
    }
    if !state.available.is_empty() {
        list = list
            .push(Space::new().height(14))
            .push(section_label("AVAILABLE"));
        for available in &state.available {
            list = list.push(
                button(
                    row![
                        text("＋").color(state.accent),
                        text(&available.name).size(13),
                        Space::new().width(Length::Fill),
                        text("Attach").size(11).color(muted),
                    ]
                    .spacing(9),
                )
                .padding(9)
                .width(Length::Fill)
                .style(button::text)
                .on_press_maybe((!state.busy).then(|| Message::Attach(available.clone()))),
            );
        }
    }
    container(scrollable(list).height(Length::Fill))
        .width(if state.width < 850.0 {
            Length::Fill
        } else {
            300.into()
        })
        .height(if state.width < 850.0 {
            120.into()
        } else {
            Length::Fill
        })
        .padding([8, 4])
        .into()
}

fn detail_view<'a>(
    state: &'a State,
    set: &'a SyncSet,
    current_theme: &Theme,
) -> Element<'a, Message> {
    let palette = current_theme.extended_palette();
    let muted = muted_color(state, current_theme, palette.background.weak.color);
    let notice_muted = muted_color(state, current_theme, palette.background.strong.color);
    let groups = set
        .group_ids
        .iter()
        .filter_map(|id| state.groups.iter().find(|group| &group.id == id))
        .map(|group| group.name.as_str())
        .collect::<Vec<_>>();
    let audience = if set.group_ids.is_empty() {
        "Your linked devices".to_string()
    } else if groups.is_empty() {
        format!("Devices + {} selected groups", set.group_ids.len())
    } else {
        format!("Devices + {}", groups.join(", "))
    };
    let last_sync = set
        .last_sync_ms
        .map(relative_time)
        .unwrap_or_else(|| "Not synced yet".into());
    let hero = row![
        container(text("↕").size(28).color(state.accent))
            .width(60)
            .height(60)
            .center_x(60)
            .center_y(60)
            .style(accent_well),
        column![
            text(&set.name).size(28),
            text(set.local_root.display().to_string())
                .size(12)
                .color(muted)
        ]
        .spacing(5)
        .width(Length::Fill),
        Space::new().width(Length::Fill),
        button(text(if state.busy { "Working…" } else { "Sync" }))
            .style(primary_button_style)
            .on_press_maybe((!state.busy).then(|| Message::Sync(set.id.clone()))),
    ]
    .align_y(iced::Alignment::Center)
    .spacing(16);
    let metrics: Element<'_, Message> = if state.width < 850.0 {
        column![
            metric("AUDIENCE", audience),
            metric("LAST SYNC", last_sync),
            metric("MODE", "Two-way"),
        ]
        .spacing(16)
        .into()
    } else {
        row![
            metric("AUDIENCE", audience),
            metric("LAST SYNC", last_sync),
            metric("MODE", "Two-way"),
        ]
        .spacing(36)
        .into()
    };
    let notice: Element<'_, Message> = state.notice.as_ref().map_or_else(
        || Space::new().height(0).into(),
        |notice| {
            container(text(notice).size(12).color(notice_muted))
                .padding([10, 12])
                .style(soft_surface)
                .into()
        },
    );
    let content = column![
        hero,
        Space::new().height(18),
        rule::horizontal(1),
        Space::new().height(18),
        metrics,
        Space::new().height(22),
        notice,
        text(if set.preserved_copies.is_empty() { String::new() } else { format!("{} prior copies recorded for review. Show hidden files in this folder to inspect .centeralsync-preserved-* directories.", set.preserved_copies.len()) }).size(12),
        button("Open folder").style(button::secondary).on_press(Message::OpenFolder(set.local_root.clone())),
        Space::new().height(18),
        row![
            text("Downloads are verified before replacing your files.")
                .size(11)
                .color(muted),
            Space::new().width(Length::Fill),
            button(text("Remove from this device").size(12))
                .style(button::danger)
                .on_press_maybe((!state.busy).then(|| Message::Remove(set.id.clone()))),
        ]
        .align_y(iced::Alignment::Center),
    ]
    .spacing(8);
    container(scrollable(content))
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(28)
        .style(raised_surface)
        .into()
}

fn create_view(state: &State) -> Element<'_, Message> {
    let current_theme = theme(state);
    let title = if state.pending_attach.is_some() {
        "Attach sync space"
    } else {
        "New sync space"
    };
    let mut groups = column![section_label("SHARE WITH")].spacing(8);
    groups = groups.push(
        row![
            text("Your linked devices").size(13),
            Space::new().width(Length::Fill),
            text("Always")
                .size(11)
                .color(readable_neutral_text(&current_theme, state.accent)),
        ]
        .align_y(iced::Alignment::Center),
    );
    for group in &state.groups {
        groups = groups.push(
            checkbox(state.draft_groups.contains(&group.id))
                .label(group.name.clone())
                .on_toggle_maybe((!state.busy).then(|| {
                    let id = group.id.clone();
                    move |selected| Message::ToggleGroup(id.clone(), selected)
                })),
        );
    }
    let error: Element<'_, Message> = state.form_error.as_ref().map_or_else(
        || Space::new().height(0).into(),
        |error| {
            text(error)
                .size(12)
                .color(readable_neutral_text(
                    &current_theme,
                    current_theme.palette().danger,
                ))
                .into()
        },
    );
    let content = column![
        text(title).size(28),
        text_input("Name (optional)", &state.draft_name)
            .style(name_input_style)
            .on_input(Message::DraftName)
            .padding(12),
        groups,
        error,
        Space::new().height(10),
        row![
            button(text("Cancel"))
                .style(button::text)
                .on_press_maybe((!state.busy).then_some(Message::CancelAdd)),
            Space::new().width(Length::Fill),
            button(text("Choose folder…"))
                .style(primary_button_style)
                .on_press_maybe((!state.busy).then_some(Message::ChooseFolder)),
        ],
    ]
    .spacing(18)
    .max_width(620);
    container(scrollable(content))
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(32)
        .style(raised_surface)
        .into()
}

fn empty_view<'a>(state: &'a State, current_theme: &Theme) -> Element<'a, Message> {
    let muted = muted_color(
        state,
        current_theme,
        current_theme.extended_palette().background.weak.color,
    );
    let (title, description, primary_label, primary_action, secondary_label, secondary_action) =
        if state.online {
            (
                "Choose what stays together",
                "Pick a folder, then share it with your devices or a group.",
                "Add a folder",
                Message::Add,
                "Check Centeral again",
                Message::Refresh,
            )
        } else {
            (
                "Connect to Centeral",
                "Open Centeral and sign in, then check again. You can choose a local folder now and sync it later.",
                "Check Centeral again",
                Message::Refresh,
                "Choose a folder for later",
                Message::Add,
            )
        };
    container(
        scrollable(
            column![
                text("↕").size(42).color(state.accent),
                text(title).size(26),
                text(description).size(13).color(muted),
                text(state.notice.as_deref().unwrap_or_default()).size(12),
                button(text(primary_label))
                    .style(primary_button_style)
                    .on_press_maybe((!state.busy).then_some(primary_action)),
                button(text(secondary_label).size(12))
                    .style(button::secondary)
                    .on_press_maybe((!state.busy).then_some(secondary_action)),
            ]
            .align_x(iced::Alignment::Center)
            .spacing(13)
            .max_width(460),
        )
        .height(Length::Shrink),
    )
    .padding(24)
    .width(Length::Fill)
    .height(Length::Fill)
    .center_x(Length::Fill)
    .center_y(Length::Fill)
    .style(raised_surface)
    .into()
}

fn selected_set(state: &State) -> Option<&SyncSet> {
    state
        .selected
        .as_ref()
        .and_then(|id| state.sets.iter().find(|set| &set.id == id))
}

fn logo(accent: Color) -> Element<'static, Message> {
    container(text("↕").size(18).color(accent))
        .width(30)
        .height(30)
        .center_x(30)
        .center_y(30)
        .style(accent_well)
        .into()
}

fn section_label(label: &str) -> Element<'_, Message> {
    text(label).size(10).into()
}

fn metric<'a>(label: &'a str, value: impl Into<String>) -> Element<'a, Message> {
    column![text(label).size(10), text(value.into()).size(14)]
        .spacing(5)
        .into()
}

fn short_path(path: &std::path::Path) -> String {
    let value = path.display().to_string();
    if value.chars().count() > 28 {
        format!(
            "…{}",
            value
                .chars()
                .rev()
                .take(27)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>()
        )
    } else {
        value
    }
}

fn relative_time(timestamp_ms: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let seconds = now.saturating_sub(timestamp_ms) / 1_000;
    match seconds {
        0..=10 => "Just now".into(),
        11..=59 => format!("{seconds}s ago"),
        60..=3_599 => format!("{}m ago", seconds / 60),
        _ => format!("{}h ago", seconds / 3_600),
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

fn readable_neutral_text(theme: &Theme, color: Color) -> Color {
    // Strong is the darkest current neutral surface in light mode and the
    // lightest in dark mode. Readability here also covers base and weak.
    readable_text(
        theme.extended_palette().background.strong.color,
        color,
        theme.palette().text,
    )
}

fn readable_text(background: Color, requested: Color, fallback: Color) -> Color {
    // Keep a readable system accent; otherwise retain its hue while moving
    // toward the theme text. The small margin tolerates 8-bit pixel rounding.
    if requested.relative_contrast(background) >= 4.6 {
        return requested;
    }
    for step in 1..=20 {
        let candidate = iced::theme::palette::mix(requested, fallback, step as f32 / 20.0);
        if candidate.relative_contrast(background) >= 4.6 {
            return candidate;
        }
    }
    fallback
}

fn name_input_style(theme: &Theme, status: text_input::Status) -> text_input::Style {
    let mut style = text_input::default(theme, status);
    if status != text_input::Status::Disabled
        && let iced::Background::Color(background) = style.background
    {
        style.placeholder = readable_text(background, style.placeholder, theme.palette().text);
    }
    style
}

fn muted_color(state: &State, theme: &Theme, background: Color) -> Color {
    let requested = if state.system_dark {
        Color::from_rgb8(157, 165, 174)
    } else {
        Color::from_rgb8(83, 91, 99)
    };
    // Muted labels appear on base, raised, and selected/notice surfaces.
    // Preserve their existing tone wherever that actual surface is readable.
    readable_text(background, requested, theme.palette().text)
}

fn canvas(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(theme.extended_palette().background.base.color.into()),
        text_color: Some(theme.palette().text),
        ..Default::default()
    }
}

fn floating_bar(theme: &Theme) -> container::Style {
    let palette = theme.extended_palette();
    container::Style {
        background: Some(palette.background.weak.color.into()),
        text_color: Some(theme.palette().text),
        border: Border {
            radius: 12.into(),
            ..Default::default()
        },
        shadow: Shadow {
            color: Color::BLACK.scale_alpha(if theme.palette().background.r < 0.5 {
                0.34
            } else {
                0.12
            }),
            offset: Vector::new(0.0, 5.0),
            blur_radius: 18.0,
        },
        ..Default::default()
    }
}

fn raised_surface(theme: &Theme) -> container::Style {
    let palette = theme.extended_palette();
    container::Style {
        background: Some(palette.background.weak.color.into()),
        text_color: Some(theme.palette().text),
        border: Border {
            radius: 14.into(),
            ..Default::default()
        },
        shadow: Shadow {
            color: Color::BLACK.scale_alpha(if theme.palette().background.r < 0.5 {
                0.30
            } else {
                0.10
            }),
            offset: Vector::new(0.0, 7.0),
            blur_radius: 24.0,
        },
        ..Default::default()
    }
}

fn soft_surface(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(theme.extended_palette().background.strong.color.into()),
        border: Border {
            radius: 8.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn accent_well(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(theme.palette().primary.scale_alpha(0.12).into()),
        border: Border {
            radius: 12.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn monogram(theme: &Theme, selected: bool) -> container::Style {
    container::Style {
        background: Some(if selected {
            theme.palette().primary.scale_alpha(0.16).into()
        } else {
            theme.extended_palette().background.strong.color.into()
        }),
        text_color: Some(if selected {
            theme.palette().primary
        } else {
            theme.palette().text
        }),
        border: Border {
            radius: 9.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn nav_button(theme: &Theme, status: button::Status, selected: bool) -> button::Style {
    let mut style = button::text(theme, status);
    if selected {
        style.background = Some(theme.extended_palette().background.strong.color.into());
        style.text_color = theme.palette().text;
        style.border.radius = 10.into();
    }
    style
}

pub fn theme(state: &State) -> Theme {
    let base = if state.system_dark {
        Theme::Dark.palette()
    } else {
        Theme::Light.palette()
    };
    Theme::custom(
        if state.system_dark {
            "System Dark"
        } else {
            "System Light"
        },
        Palette {
            primary: state.accent,
            ..base
        },
    )
}

pub fn subscription(_state: &State) -> Subscription<Message> {
    Subscription::batch([
        iced::time::every(Duration::from_secs(5)).map(|_| Message::Tick),
        Subscription::run(system_preference_stream),
        Subscription::run(provider_event_stream),
        iced::window::resize_events().map(|(_, size)| Message::Resized(size.width)),
    ])
}

fn system_preference_stream() -> impl futures::Stream<Item = Message> {
    mundy::Preferences::stream(mundy::Interest::All).map(|preferences| {
        let accent = preferences
            .accent_color
            .0
            .map_or(Theme::Dark.palette().primary, |color| {
                Color::from_rgba(color.red as f32, color.green as f32, color.blue as f32, 1.0)
            });
        Message::SystemAppearance(SystemAppearance {
            dark: preferences.color_scheme.is_dark(),
            accent,
        })
    })
}

fn provider_event_stream() -> impl futures::Stream<Item = Message> {
    iced::stream::channel(8, async |mut output| {
        loop {
            let Ok(client) = Client::connect(centeralsync_core::APP_ID).await else {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            };
            if client
                .register_app("CenteralSync", Vec::new())
                .await
                .is_err()
            {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            let Ok(events) = client.event_client().await else {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            };
            let mut sequence = 0;
            while let Ok(batch) = events
                .wait_events(sequence, 256, Duration::from_secs(30))
                .await
            {
                if let Some(last) = batch.last() {
                    sequence = last.sequence;
                }
                if batch.iter().any(|record| {
                    matches!(
                        &record.event,
                        Event::ResourceChanged(resource)
                            if resource.key.app_id == centeralsync_core::APP_ID
                    )
                }) && output.send(Message::SyncAll).await.is_err()
                {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
}

fn join_distinct_errors(errors: impl IntoIterator<Item = String>) -> Option<String> {
    let mut distinct = Vec::new();
    for error in errors {
        if !distinct.contains(&error) {
            distinct.push(error);
        }
    }
    (!distinct.is_empty()).then(|| distinct.join("; "))
}

async fn load() -> Result<Loaded, String> {
    let engine = SyncEngine::open_default().map_err(|error| error.to_string())?;
    let sets = engine.sets().to_vec();
    match (SyncEngine::groups().await, engine.available_sets().await) {
        (Ok(groups), Ok(available)) => Ok(Loaded {
            sets,
            groups,
            available,
            online: true,
            error: None,
        }),
        (groups, available) => {
            let error = join_distinct_errors(
                groups
                    .as_ref()
                    .err()
                    .into_iter()
                    .chain(available.as_ref().err())
                    .map(ToString::to_string),
            );
            Ok(Loaded {
                sets,
                groups: groups.unwrap_or_default(),
                available: available.unwrap_or_default(),
                online: false,
                error,
            })
        }
    }
}

async fn pick_folder() -> Option<PathBuf> {
    rfd::AsyncFileDialog::new()
        .set_title("Choose a folder to synchronize")
        .pick_folder()
        .await
        .map(|handle| handle.path().to_path_buf())
}

async fn create_or_attach(
    path: PathBuf,
    name: String,
    groups: Vec<String>,
    attach: Option<AvailableSet>,
) -> Result<SyncOutcome, String> {
    let mut engine = SyncEngine::open_default().map_err(|error| error.to_string())?;
    let set = if let Some(available) = attach {
        engine
            .attach_set(available.id, name, path, groups)
            .map_err(|error| error.to_string())?
    } else {
        engine
            .add_set(name, path, groups)
            .map_err(|error| error.to_string())?
    };
    let result = engine
        .sync(&set.id)
        .await
        .map_err(|error| error.to_string());
    let loaded = load().await?;
    let (report, error) = match result {
        Ok(report) => (report, None),
        Err(error) => (SyncReport::default(), Some(error)),
    };
    Ok(SyncOutcome {
        loaded,
        report,
        error,
    })
}

async fn sync_one(id: String) -> Result<SyncOutcome, String> {
    let mut engine = SyncEngine::open_default().map_err(|error| error.to_string())?;
    let result = engine.sync(&id).await.map_err(|error| error.to_string());
    let (report, error) = match result {
        Ok(report) => (report, None),
        Err(error) => (SyncReport::default(), Some(error)),
    };
    Ok(SyncOutcome {
        loaded: load().await?,
        report,
        error,
    })
}

async fn sync_all() -> Result<SyncOutcome, String> {
    let mut engine = SyncEngine::open_default().map_err(|error| error.to_string())?;
    let ids = engine
        .sets()
        .iter()
        .filter(|set| set.enabled)
        .map(|set| set.id.clone())
        .collect::<Vec<_>>();
    let mut report = SyncReport::default();
    let mut errors = Vec::new();
    for id in ids {
        let current = match engine.sync(&id).await {
            Ok(report) => report,
            Err(error) => {
                errors.push(format!("{id}: {error}"));
                continue;
            }
        };
        report.uploaded += current.uploaded;
        report.downloaded += current.downloaded;
        report.deleted_local += current.deleted_local;
        report.deleted_remote += current.deleted_remote;
        report.conflicts += current.conflicts;
        report.preserved_local.extend(current.preserved_local);
    }
    Ok(SyncOutcome {
        loaded: load().await?,
        report,
        error: (!errors.is_empty()).then(|| errors.join("; ")),
    })
}

async fn remove(id: String) -> Result<Loaded, String> {
    let mut engine = SyncEngine::open_default().map_err(|error| error.to_string())?;
    engine.remove_set(&id).map_err(|error| error.to_string())?;
    load().await
}

async fn open_folder(path: PathBuf) -> Result<(), String> {
    let path = path.canonicalize().map_err(|error| error.to_string())?;
    #[cfg(target_os = "windows")]
    let command = "explorer";
    #[cfg(target_os = "macos")]
    let command = "open";
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let command = "xdg-open";
    let status = tokio::process::Command::new(command)
        .arg(path)
        .status()
        .await
        .map_err(|error| format!("Cannot open folder: {error}"))?;
    if !status.success() {
        return Err(format!("Folder opener returned {status}"));
    }
    Ok(())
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

    #[test]
    fn muted_labels_are_readable_on_their_actual_neutral_surfaces() {
        let original_dark = Color::from_rgb8(0x9d, 0xa5, 0xae);
        let captured_dark_surface = Color::from_rgb8(0x43, 0x47, 0x4e);
        // The 13 px dark empty-state description was only 3.745:1.
        assert!(quantized_text_contrast(original_dark, captured_dark_surface) < 4.5);

        let (mut state, _) = boot();
        for dark in [false, true] {
            state.system_dark = dark;
            let current_theme = theme(&state);
            let palette = current_theme.extended_palette();
            let requested = if dark {
                original_dark
            } else {
                Color::from_rgb8(0x53, 0x5b, 0x63)
            };
            // Base backs sidebar labels; weak backs descriptions and paths;
            // strong backs selected sidebar items and the detail notice.
            for surface in [
                palette.background.base.color,
                palette.background.weak.color,
                palette.background.strong.color,
            ] {
                let corrected = muted_color(&state, &current_theme, surface);
                assert!(quantized_text_contrast(corrected, surface) >= 4.5);
                if requested.relative_contrast(surface) >= 4.6 {
                    assert_eq!(corrected, requested);
                }
            }
            let raised = palette.background.weak.color;
            let corrected = muted_color(&state, &current_theme, raised);
            if dark {
                assert_eq!(raised.into_rgba8(), captured_dark_surface.into_rgba8());
                assert_ne!(corrected, requested);
            } else {
                // The existing light description already passed at 5.127:1.
                assert_eq!(corrected, requested);
            }
        }
    }

    #[test]
    fn enabled_status_text_and_placeholders_are_readable_in_system_themes() {
        let (mut state, _) = boot();
        for dark in [false, true] {
            state.system_dark = dark;
            for accent in [
                Color::from_rgb8(0, 120, 215),
                Color::from_rgb8(255, 230, 0),
                Color::from_rgb8(20, 30, 45),
            ] {
                state.accent = accent;
                let theme = theme(&state);
                let palette = theme.extended_palette();
                for requested in [accent, theme.palette().danger] {
                    let color = readable_neutral_text(&theme, requested);
                    for surface in [
                        palette.background.base,
                        palette.background.weak,
                        palette.background.strong,
                    ] {
                        assert!(color.relative_contrast(surface.color) >= 4.5);
                    }
                }
                for status in [
                    text_input::Status::Active,
                    text_input::Status::Hovered,
                    text_input::Status::Focused { is_hovered: false },
                ] {
                    let original = text_input::default(&theme, status);
                    let style = name_input_style(&theme, status);
                    let iced::Background::Color(background) = style.background else {
                        panic!("default input is a solid surface")
                    };
                    assert!(style.placeholder.relative_contrast(background) >= 4.5);
                    assert_eq!(
                        style,
                        text_input::Style {
                            placeholder: style.placeholder,
                            ..original
                        }
                    );
                }
                assert_eq!(
                    name_input_style(&theme, text_input::Status::Disabled),
                    text_input::default(&theme, text_input::Status::Disabled)
                );
                assert_eq!(theme.palette().primary, accent);
            }
        }
    }

    #[test]
    fn same_provider_failure_is_presented_once() {
        let failure = centeralsync_core::Error::CenteralUnavailable.to_string();
        assert_eq!(
            join_distinct_errors([failure.clone(), failure.clone()]),
            Some(failure)
        );
    }

    #[test]
    fn distinct_discovery_failures_remain_visible() {
        assert_eq!(
            join_distinct_errors([
                "groups could not be loaded".into(),
                "shared folders could not be loaded".into(),
            ]),
            Some("groups could not be loaded; shared folders could not be loaded".into())
        );
        assert_eq!(join_distinct_errors([]), None);
    }

    #[test]
    fn offline_folder_choice_remains_available_for_later_sync() {
        let (mut state, _) = boot();
        state.busy = false;
        assert!(!state.online);
        let _ = update(&mut state, Message::Add);
        assert!(state.creating);
        assert!(state.form_error.is_none());
        let _ = update(&mut state, Message::CancelAdd);
        assert!(!state.creating);
    }

    #[test]
    fn busy_operation_preserves_existing_selection_and_add_draft() {
        let (mut state, _) = boot();
        state.selected = Some("existing".into());
        state.creating = true;
        state.draft_name = "unsaved".into();
        let _ = update(&mut state, Message::Remove("existing".into()));
        let _ = update(&mut state, Message::Add);
        let _ = update(&mut state, Message::DraftName("stale".into()));
        assert_eq!(state.selected.as_deref(), Some("existing"));
        assert_eq!(state.draft_name, "unsaved");
        assert!(state.creating);
    }

    #[test]
    fn failed_first_sync_keeps_saved_space_visible_for_retry() {
        let (mut state, _) = boot();
        state.creating = true;
        let set = SyncSet {
            id: "a".repeat(32),
            name: "saved".into(),
            local_root: PathBuf::from("folder"),
            group_ids: vec![],
            enabled: true,
            last_sync_ms: None,
            preserved_copies: vec![],
        };
        let _ = update(
            &mut state,
            Message::Synced(Ok(SyncOutcome {
                loaded: Loaded {
                    sets: vec![set.clone()],
                    groups: vec![],
                    available: vec![],
                    online: false,
                    error: None,
                },
                report: SyncReport::default(),
                error: Some("offline; retry".into()),
            })),
        );
        assert!(!state.busy);
        assert!(!state.creating);
        assert_eq!(state.selected.as_deref(), Some(set.id.as_str()));
        assert_eq!(state.notice.as_deref(), Some("offline; retry"));
    }
}
