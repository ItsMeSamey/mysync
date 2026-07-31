//! Iced application: state, messages, boot, update, view, subscription.

use iced::widget::{Space, button, column, container, row, scrollable, text, text_input};
use iced::{Border, Color, Element, Length, Shadow, Subscription, Task, Theme, Vector};

use std::sync::Arc;

use crate::account;
use crate::engine;
use crate::net;

// ── Screen ───────────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub enum Screen {
    Welcome,
    Dashboard,
}

// ── State ────────────────────────────────────────────────────────────────────

pub struct State {
    pub screen: Screen,
    pub status: String,
    pub public_key: String,
    pub engine: engine::Engine,
    pub base_path: std::path::PathBuf,
    pub ipc_port: Option<u16>,
    pub swarm: Option<Arc<net::Swarm>>,
    pub peers: Vec<PeerEntry>,
    pub topic_input: String,
    pub joined_topics: Vec<String>,
    pub tab: Tab,
    // Entries
    pub entry_name_input: String,
    pub entry_app_input: String,
    // Groups
    pub group_name_input: String,
    pub group_member_input: String,
    pub group_entry_input: String,
    // Tunnels
    pub tunnel_name_input: String,
    pub tunnel_host_input: String,
    pub tunnel_port_input: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Tab {
    Overview,
    Entries,
    Groups,
    Topics,
    Tunnels,
}

pub struct PeerEntry {
    pub public_key: String,
}

// ── Message ──────────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub enum Message {
    CreateAccount,
    AccountCreated(Result<peeroxide::KeyPair, String>),
    DeleteAccount,
    SwarmStarted(Result<Arc<net::Swarm>, String>),
    ServiceStarted(Result<u16, String>),
    JoinTopic,
    TopicJoined(Result<String, String>),
    LeaveTopic(String),
    TopicLeft(Result<String, String>),
    TopicInputChanged(String),
    PollNetwork,
    TabChanged(Tab),
    // Entries
    EntryNameChanged(String),
    EntryAppChanged(String),
    CreateEntry,
    EntryCreated(Result<crate::core::EntryMeta, String>),
    // Groups
    GroupNameChanged(String),
    GroupMemberChanged(String),
    GroupEntryChanged(String),
    SaveGroupPolicy(crate::engine::group::AccessMode),
    CreateGroup,
    GroupCreated(Result<crate::engine::group::GroupInfo, String>),
    TunnelNameChanged(String),
    TunnelHostChanged(String),
    TunnelPortChanged(String),
    CreateTunnel(centeral_core::tunnel::Transport),
}

// ── Boot ─────────────────────────────────────────────────────────────────────

pub fn boot() -> (State, Task<Message>) {
    let base = directories::BaseDirs::new()
        .map(|d| d.data_dir().join("centeral"))
        .unwrap_or_else(|| std::path::PathBuf::from("./data"));

    let (screen, pubkey, maybe_kp) = if let Some(kp) = account::load_keypair() {
        (Screen::Dashboard, account::public_key_hex(&kp), Some(kp))
    } else {
        (Screen::Welcome, String::new(), None)
    };

    let state = State {
        screen,
        status: String::new(),
        public_key: pubkey,
        engine: engine::Engine::new(base.clone()),
        base_path: base.clone(),
        ipc_port: None,
        swarm: None,
        peers: Vec::new(),
        topic_input: String::new(),
        joined_topics: Vec::new(),
        tab: Tab::Overview,
        entry_name_input: String::new(),
        entry_app_input: String::new(),
        group_name_input: String::new(),
        group_member_input: String::new(),
        group_entry_input: String::new(),
        tunnel_name_input: String::new(),
        tunnel_host_input: "127.0.0.1".into(),
        tunnel_port_input: String::new(),
    };

    let mut tasks = vec![Task::perform(
        crate::service::start(base),
        Message::ServiceStarted,
    )];
    if let Some(kp) = maybe_kp {
        tasks.push(Task::perform(start_swarm(kp), Message::SwarmStarted));
    }

    (state, Task::batch(tasks))
}

async fn start_swarm(kp: peeroxide::KeyPair) -> Result<Arc<net::Swarm>, String> {
    net::start(kp).await
}

async fn do_join_topic(swarm: Arc<net::Swarm>, topic: String) -> Result<String, String> {
    net::join_topic(&swarm.handle, topic.as_bytes()).await?;
    Ok(topic)
}

async fn do_leave_topic(swarm: Arc<net::Swarm>, topic: String) -> Result<String, String> {
    net::leave_topic(&swarm.handle, topic.as_bytes()).await?;
    Ok(topic)
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

async fn create_entry_core(
    cores_path: std::path::PathBuf,
    name: String,
    app: String,
) -> Result<crate::core::EntryMeta, String> {
    tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("start core worker: {e}"))?;
        runtime.block_on(async move {
            let directory = format!("entry-{}", hex::encode(rand::random::<[u8; 16]>()));
            let temporary_path = cores_path.join(directory);
            let mut log = centeral_core::log::CoreLog::create(&temporary_path)
                .await
                .map_err(|e| e.to_string())?;
            let meta = crate::core::EntryMeta {
                id: hex::encode(log.key()),
                name,
                app: if app.is_empty() {
                    "general".into()
                } else {
                    app
                },
                schema_version: 1,
                created_at: unix_millis(),
            };
            log.append(&serde_json::to_vec(&meta).map_err(|e| e.to_string())?)
                .await
                .map_err(|e| e.to_string())?;
            drop(log);
            std::fs::rename(
                temporary_path,
                cores_path.join(format!("entry-{}", meta.id)),
            )
            .map_err(|e| format!("finalize entry core: {e}"))?;
            Ok(meta)
        })
    })
    .await
    .map_err(|e| format!("core worker stopped: {e}"))?
}

pub(crate) async fn create_group_core(
    cores_path: std::path::PathBuf,
    name: String,
) -> Result<crate::engine::group::GroupInfo, String> {
    tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("start core worker: {e}"))?;
        runtime.block_on(async move {
            let directory = format!("group-{}", hex::encode(rand::random::<[u8; 16]>()));
            let temporary_path = cores_path.join(directory);
            let mut log = centeral_core::log::CoreLog::create(&temporary_path)
                .await
                .map_err(|e| e.to_string())?;
            let group =
                crate::engine::group::GroupInfo::with_id(&name, crate::core::GroupId(log.key()));
            log.append(&serde_json::to_vec(&group).map_err(|e| e.to_string())?)
                .await
                .map_err(|e| e.to_string())?;
            drop(log);
            std::fs::rename(
                temporary_path,
                cores_path.join(format!("group-{}", hex::encode(group.id.0))),
            )
            .map_err(|e| format!("finalize group core: {e}"))?;
            Ok(group)
        })
    })
    .await
    .map_err(|e| format!("core worker stopped: {e}"))?
}

// ── Update ───────────────────────────────────────────────────────────────────

pub fn update(state: &mut State, msg: Message) -> Task<Message> {
    match msg {
        // ── Account ──────────────────────────────────────────────────────
        Message::CreateAccount => {
            state.status = "Generating keypair...".into();
            Task::perform(
                async { account::create_account().map_err(|e| e.to_string()) },
                Message::AccountCreated,
            )
        }
        Message::AccountCreated(result) => match result {
            Ok(kp) => {
                state.public_key = account::public_key_hex(&kp);
                state.screen = Screen::Dashboard;
                state.status = "Account created! Starting swarm...".into();
                Task::perform(start_swarm(kp), Message::SwarmStarted)
            }
            Err(e) => {
                state.status = format!("Failed: {e}");
                Task::none()
            }
        },
        Message::DeleteAccount => {
            let _ = account::delete_account();
            state.screen = Screen::Welcome;
            state.public_key.clear();
            state.peers.clear();
            state.swarm = None;
            state.engine.swarm = None;
            state.joined_topics.clear();
            state.status = "Account deleted.".into();
            Task::none()
        }

        // ── Swarm ────────────────────────────────────────────────────────
        Message::SwarmStarted(result) => match result {
            Ok(swarm) => {
                state.swarm = Some(swarm);
                state.engine.swarm = state.swarm.clone();
                state.status = "Connected to HyperDHT.".into();
                Task::none()
            }
            Err(e) => {
                state.status = format!("Swarm failed: {e}");
                Task::none()
            }
        },
        Message::ServiceStarted(result) => {
            match result {
                Ok(port) => {
                    state.ipc_port = Some(port);
                    state.status = format!("App service ready on local port {port}.");
                }
                Err(error) => state.status = format!("App service failed: {error}"),
            }
            Task::none()
        }
        Message::JoinTopic => {
            let topic = state.topic_input.trim().to_string();
            if topic.is_empty() {
                state.status = "Enter a topic name.".into();
                return Task::none();
            }
            state.status = format!("Joining \"{topic}\"...");
            if let Some(ref swarm) = state.swarm {
                Task::perform(do_join_topic(swarm.clone(), topic), Message::TopicJoined)
            } else {
                state.status = "Swarm not started.".into();
                Task::none()
            }
        }
        Message::TopicJoined(result) => match result {
            Ok(topic) => {
                state.status = format!("Joined \"{topic}\".");
                state.joined_topics.push(topic);
                state.topic_input.clear();
                Task::none()
            }
            Err(e) => {
                state.status = format!("Join failed: {e}");
                Task::none()
            }
        },
        Message::LeaveTopic(topic) => {
            state.status = format!("Leaving \"{topic}\"...");
            if let Some(ref swarm) = state.swarm {
                Task::perform(do_leave_topic(swarm.clone(), topic), Message::TopicLeft)
            } else {
                Task::none()
            }
        }
        Message::TopicLeft(result) => match result {
            Ok(topic) => {
                state.status = format!("Left \"{topic}\".");
                state.joined_topics.retain(|t| t != &topic);
                Task::none()
            }
            Err(e) => {
                state.status = format!("Leave failed: {e}");
                Task::none()
            }
        },
        Message::TopicInputChanged(val) => {
            state.topic_input = val;
            Task::none()
        }
        Message::PollNetwork => {
            if let Some(swarm) = &state.swarm {
                for key in swarm.poll_connections() {
                    let public_key = hex::encode(key);
                    if !state.peers.iter().any(|peer| peer.public_key == public_key) {
                        state.peers.push(PeerEntry { public_key });
                        state.status = "Encrypted peer connection ready.".into();
                    }
                }
            }
            for entry in crate::service::load_entries(&state.base_path) {
                if !state
                    .engine
                    .entries
                    .iter()
                    .any(|existing| existing.meta.id == entry.public_key)
                {
                    let _ = state.engine.add_entry(crate::core::EntryMeta {
                        id: entry.public_key,
                        name: entry.display_name,
                        app: entry.namespace,
                        schema_version: 1,
                        created_at: unix_millis(),
                    });
                }
            }
            Task::none()
        }

        // ── Tab navigation ───────────────────────────────────────────────
        Message::TabChanged(tab) => {
            state.tab = tab;
            Task::none()
        }

        // ── Entries ──────────────────────────────────────────────────────
        Message::EntryNameChanged(val) => {
            state.entry_name_input = val;
            Task::none()
        }
        Message::EntryAppChanged(val) => {
            state.entry_app_input = val;
            Task::none()
        }
        Message::CreateEntry => {
            let name = state.entry_name_input.trim().to_string();
            let app = state.entry_app_input.trim().to_string();
            if name.is_empty() {
                state.status = "Enter an entry name.".into();
                return Task::none();
            }
            state.status = format!("Creating entry \"{name}\"...");
            Task::perform(
                create_entry_core(state.engine.cores_path(), name, app),
                Message::EntryCreated,
            )
        }
        Message::EntryCreated(result) => match result {
            Ok(meta) => {
                let label = meta.name.clone();
                let result = state.engine.add_entry(meta);
                state.status = match result {
                    Ok(()) => format!("Entry \"{label}\" created on Hypercore."),
                    Err(error) => format!("Entry created, registry failed: {error}"),
                };
                state.entry_name_input.clear();
                state.entry_app_input.clear();
                Task::none()
            }
            Err(e) => {
                state.status = format!("Entry failed: {e}");
                Task::none()
            }
        },

        // ── Groups ───────────────────────────────────────────────────────
        Message::GroupNameChanged(val) => {
            state.group_name_input = val;
            Task::none()
        }
        Message::GroupMemberChanged(value) => {
            state.group_member_input = value;
            Task::none()
        }
        Message::GroupEntryChanged(value) => {
            state.group_entry_input = value;
            Task::none()
        }
        Message::SaveGroupPolicy(access) => {
            match state.engine.update_latest_group(
                &state.group_member_input,
                &state.group_entry_input,
                access,
            ) {
                Ok(group) => {
                    state.status = format!("Policy saved for \"{group}\".");
                    state.group_member_input.clear();
                    state.group_entry_input.clear();
                }
                Err(error) => state.status = format!("Policy failed: {error}"),
            }
            Task::none()
        }
        Message::CreateGroup => {
            let name = state.group_name_input.trim().to_string();
            if name.is_empty() {
                state.status = "Enter a group name.".into();
                return Task::none();
            }
            state.status = format!("Creating group \"{name}\"...");
            Task::perform(
                create_group_core(state.engine.cores_path(), name),
                Message::GroupCreated,
            )
        }
        Message::GroupCreated(result) => match result {
            Ok(group) => {
                let name = group.name.clone();
                state.status = match state.engine.add_group(group) {
                    Ok(()) => format!("Group \"{name}\" created on Hypercore."),
                    Err(error) => format!("Group created, registry failed: {error}"),
                };
                state.group_name_input.clear();
                Task::none()
            }
            Err(error) => {
                state.status = format!("Group failed: {error}");
                Task::none()
            }
        },
        Message::TunnelNameChanged(value) => {
            state.tunnel_name_input = value;
            Task::none()
        }
        Message::TunnelHostChanged(value) => {
            state.tunnel_host_input = value;
            Task::none()
        }
        Message::TunnelPortChanged(value) => {
            state.tunnel_port_input = value;
            Task::none()
        }
        Message::CreateTunnel(transport) => {
            let port = state.tunnel_port_input.trim().parse::<u16>();
            match port
                .map_err(|_| "port must be between 1 and 65535".to_string())
                .and_then(|port| {
                    centeral_core::tunnel::TunnelRequest::new(
                        state.tunnel_name_input.trim(),
                        transport,
                        state.tunnel_host_input.trim(),
                        port,
                    )
                    .map_err(|e| e.to_string())
                })
                .and_then(|tunnel| state.engine.add_tunnel(tunnel))
            {
                Ok(()) => {
                    state.status = "Tunnel service registered.".into();
                    state.tunnel_name_input.clear();
                    state.tunnel_port_input.clear();
                }
                Err(error) => state.status = format!("Tunnel failed: {error}"),
            }
            Task::none()
        }
    }
}

// ── Styling ──────────────────────────────────────────────────────────────────

fn card_style(theme: &Theme) -> container::Style {
    let pal = theme.extended_palette();
    container::Style {
        background: Some(pal.background.base.color.into()),
        border: Border {
            radius: 12.0.into(),
            width: 1.0,
            color: pal.background.strong.color,
        },
        shadow: Shadow {
            offset: Vector::new(0.0, 2.0),
            blur_radius: 8.0,
            color: Color::BLACK.scale_alpha(0.25),
        },
        ..container::Style::default()
    }
}

fn bar_style(theme: &Theme) -> container::Style {
    let pal = theme.extended_palette();
    container::Style {
        background: Some(pal.background.strong.color.into()),
        ..container::Style::default()
    }
}

fn status_badge(status: &str) -> Element<'_, Message> {
    if status.is_empty() {
        return column![].into();
    }
    let (bg, fg) = if status.contains("fail") || status.contains("delet") {
        (
            Color::from_rgba(0.7, 0.15, 0.15, 0.2),
            Color::from_rgb(1.0, 0.4, 0.4),
        )
    } else if status.contains("Connect") || status.contains("created") || status.contains("Joined")
    {
        (
            Color::from_rgba(0.15, 0.6, 0.15, 0.2),
            Color::from_rgb(0.3, 1.0, 0.3),
        )
    } else {
        (
            Color::from_rgba(0.3, 0.3, 0.5, 0.2),
            Color::from_rgb(0.6, 0.6, 0.9),
        )
    };
    container(text(status).size(12).color(fg))
        .padding([4, 10])
        .style(move |_theme: &Theme| container::Style {
            background: Some(bg.into()),
            border: Border {
                radius: 20.0.into(),
                width: 0.0,
                color: Color::TRANSPARENT,
            },
            ..container::Style::default()
        })
        .into()
}

// ── View ─────────────────────────────────────────────────────────────────────

pub fn view(state: &State) -> Element<'_, Message> {
    match state.screen {
        Screen::Welcome => view_welcome(),
        Screen::Dashboard => view_dashboard(state),
    }
}

// ── Welcome ──────────────────────────────────────────────────────────────────

fn view_welcome() -> Element<'static, Message> {
    let logo = container(
        text("C")
            .size(48)
            .font(iced::Font::MONOSPACE)
            .color(Color::from_rgb(0.3, 0.7, 1.0)),
    )
    .width(80)
    .height(80)
    .style(|theme: &Theme| {
        let pal = theme.extended_palette();
        container::Style {
            background: Some(pal.background.strong.color.into()),
            border: Border {
                radius: 40.0.into(),
                width: 2.0,
                color: Color::from_rgba(0.3, 0.7, 1.0, 0.4),
            },
            ..container::Style::default()
        }
    });

    let title = text("Centeral")
        .size(36)
        .color(Color::from_rgb(0.95, 0.95, 1.0));
    let subtitle = text("P2P Identity & Data Sharing over HyperDHT")
        .size(14)
        .color(Color::from_rgb(0.5, 0.5, 0.65));

    let create_btn = button(
        text("Create Account")
            .size(16)
            .color(Color::from_rgb(1.0, 1.0, 1.0)),
    )
    .style(button::primary)
    .padding([12, 32])
    .on_press(Message::CreateAccount);

    let body = container(
        column![logo, title, subtitle, create_btn]
            .spacing(16)
            .align_x(iced::alignment::Horizontal::Center),
    )
    .padding(40)
    .width(380)
    .style(card_style);

    container(body)
        .width(Length::Fill)
        .height(Length::Fill)
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .into()
}

// ── Dashboard ────────────────────────────────────────────────────────────────

fn view_dashboard(state: &State) -> Element<'_, Message> {
    column![
        view_header(state),
        view_tabs(state),
        view_tab_content(state),
        view_footer(state),
    ]
    .spacing(0)
    .into()
}

fn view_header(state: &State) -> Element<'_, Message> {
    let title = text("Centeral")
        .size(18)
        .color(Color::from_rgb(0.95, 0.95, 1.0));
    let swarm_status = if state.swarm.is_some() {
        text("● Connected")
            .size(12)
            .color(Color::from_rgb(0.3, 1.0, 0.3))
    } else {
        text("● Offline")
            .size(12)
            .color(Color::from_rgb(0.5, 0.5, 0.5))
    };
    let pk_short = if state.public_key.len() > 12 {
        format!("{}…", &state.public_key[..12])
    } else {
        state.public_key.clone()
    };
    let pk_badge = container(
        text(pk_short)
            .size(11)
            .font(iced::Font::MONOSPACE)
            .color(Color::from_rgb(0.4, 0.7, 0.4)),
    )
    .padding([4, 10])
    .style(|theme: &Theme| {
        let pal = theme.extended_palette();
        container::Style {
            background: Some(pal.background.base.color.into()),
            border: Border {
                radius: 6.0.into(),
                width: 1.0,
                color: Color::from_rgba(0.3, 0.7, 0.3, 0.3),
            },
            ..container::Style::default()
        }
    });
    let del_btn = button(text("✕").size(12))
        .style(button::text)
        .on_press(Message::DeleteAccount);

    container(
        row![
            title,
            swarm_status,
            Space::new().width(Length::Fill),
            pk_badge,
            del_btn
        ]
        .spacing(12)
        .align_y(iced::alignment::Vertical::Center),
    )
    .padding([12, 20])
    .style(bar_style)
    .width(Length::Fill)
    .into()
}

fn view_tabs(state: &State) -> Element<'_, Message> {
    let tabs = ["Overview", "Entries", "Groups", "Topics", "Tunnels"];
    let current = match state.tab {
        Tab::Overview => "Overview",
        Tab::Entries => "Entries",
        Tab::Groups => "Groups",
        Tab::Topics => "Topics",
        Tab::Tunnels => "Tunnels",
    };
    let mut row = row![].spacing(4).padding([8, 20]);
    for tab in tabs {
        let is_active = tab == current;
        let btn = button(text(tab).size(13))
            .style(if is_active {
                button::primary
            } else {
                button::text
            })
            .padding([6, 14])
            .on_press(Message::TabChanged(match tab {
                "Overview" => Tab::Overview,
                "Entries" => Tab::Entries,
                "Groups" => Tab::Groups,
                "Topics" => Tab::Topics,
                "Tunnels" => Tab::Tunnels,
                _ => Tab::Overview,
            }));
        row = row.push(btn);
    }
    row.into()
}

fn view_tab_content(state: &State) -> Element<'_, Message> {
    match state.tab {
        Tab::Overview => view_overview_tab(state),
        Tab::Entries => view_entries_tab(state),
        Tab::Groups => view_groups_tab(state),
        Tab::Topics => view_topics_tab(state),
        Tab::Tunnels => view_tunnels_tab(state),
    }
}

fn stat_card(label: &str, count: usize) -> container::Container<'_, Message> {
    container(
        column![
            text(count.to_string())
                .size(28)
                .color(Color::from_rgb(0.3, 0.7, 1.0)),
            text(label).size(13).color(Color::from_rgb(0.6, 0.6, 0.7)),
        ]
        .spacing(4)
        .align_x(iced::alignment::Horizontal::Center),
    )
    .padding(20)
    .width(Length::Fill)
    .style(card_style)
}

fn view_overview_tab(state: &State) -> Element<'_, Message> {
    let entries_count = state.engine.entries.len();
    let groups_count = state.engine.groups.len();
    let peers_count = state.peers.len();
    let tunnels_count = state.engine.tunnels.len();

    scrollable(
        column![
            row![
                stat_card("Entries", entries_count),
                stat_card("Groups", groups_count),
                stat_card("Peers", peers_count),
                stat_card("Tunnels", tunnels_count),
            ]
            .spacing(12),
            Space::new().height(16),
            text("Recent Activity")
                .size(14)
                .color(Color::from_rgb(0.6, 0.6, 0.7)),
            text("No recent activity yet.")
                .size(13)
                .color(Color::from_rgb(0.5, 0.5, 0.6)),
        ]
        .spacing(8)
        .padding(20),
    )
    .into()
}

fn view_entries_tab(state: &State) -> Element<'_, Message> {
    let name_input = text_input("Entry name…", &state.entry_name_input)
        .on_input(Message::EntryNameChanged)
        .padding(10)
        .size(14)
        .width(200);
    let app_input = text_input("App namespace (optional)", &state.entry_app_input)
        .on_input(Message::EntryAppChanged)
        .padding(10)
        .size(14)
        .width(200);
    let create_btn = button(
        text("Create Entry")
            .size(13)
            .color(Color::from_rgb(1.0, 1.0, 1.0)),
    )
    .style(button::primary)
    .padding([8, 16])
    .on_press(Message::CreateEntry);

    let entries_list: Element<'_, Message> = if state.engine.entries.is_empty() {
        text("No entries yet.")
            .size(13)
            .color(Color::from_rgb(0.5, 0.5, 0.6))
            .into()
    } else {
        let mut col = column![].spacing(6);
        for entry in &state.engine.entries {
            col = col.push(
                container(
                    row![
                        text(&entry.meta.name)
                            .size(14)
                            .color(Color::from_rgb(0.85, 0.85, 0.95)),
                        Space::new().width(Length::Fill),
                        text(&entry.meta.app)
                            .size(11)
                            .color(Color::from_rgb(0.5, 0.5, 0.6)),
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                )
                .padding([8, 12])
                .width(Length::Fill)
                .style(|theme: &Theme| {
                    let pal = theme.extended_palette();
                    container::Style {
                        background: Some(pal.background.base.color.into()),
                        border: Border {
                            radius: 8.0.into(),
                            width: 1.0,
                            color: pal.background.strong.color,
                        },
                        ..container::Style::default()
                    }
                }),
            );
        }
        scrollable(col).height(300).into()
    };

    container(
        column![
            row![name_input, app_input, create_btn]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center),
            Space::new().height(16),
            text("Your Entries")
                .size(14)
                .color(Color::from_rgb(0.6, 0.6, 0.7)),
            entries_list,
        ]
        .spacing(8)
        .padding(20),
    )
    .into()
}

fn view_groups_tab(state: &State) -> Element<'_, Message> {
    let name_input = text_input("Group name…", &state.group_name_input)
        .on_input(Message::GroupNameChanged)
        .padding(10)
        .size(14)
        .width(250);
    let create_btn = button(
        text("Create Group")
            .size(13)
            .color(Color::from_rgb(1.0, 1.0, 1.0)),
    )
    .style(button::primary)
    .padding([8, 16])
    .on_press(Message::CreateGroup);
    let member_input = text_input("Member public key (64 hex)", &state.group_member_input)
        .on_input(Message::GroupMemberChanged)
        .padding(10)
        .size(13)
        .width(250);
    let entry_input = text_input("Entry key (64 hex)", &state.group_entry_input)
        .on_input(Message::GroupEntryChanged)
        .padding(10)
        .size(13)
        .width(250);
    let read_only = button(text("Grant RO").size(12))
        .style(button::secondary)
        .padding([8, 12])
        .on_press(Message::SaveGroupPolicy(
            crate::engine::group::AccessMode::ReadOnly,
        ));
    let read_write = button(text("Grant RW").size(12))
        .style(button::primary)
        .padding([8, 12])
        .on_press(Message::SaveGroupPolicy(
            crate::engine::group::AccessMode::ReadWrite,
        ));

    let groups_list: Element<'_, Message> = if state.engine.groups.is_empty() {
        text("No groups yet.")
            .size(13)
            .color(Color::from_rgb(0.5, 0.5, 0.6))
            .into()
    } else {
        let mut col = column![].spacing(6);
        for group in &state.engine.groups {
            col = col.push(
                container(
                    row![
                        text(&group.name)
                            .size(14)
                            .color(Color::from_rgb(0.85, 0.85, 0.95)),
                        Space::new().width(Length::Fill),
                        text(format!(
                            "{} members · {} shares",
                            group.members.len(),
                            group.shares.len()
                        ))
                        .size(11)
                        .color(Color::from_rgb(0.5, 0.5, 0.6)),
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                )
                .padding([8, 12])
                .width(Length::Fill)
                .style(|theme: &Theme| {
                    let pal = theme.extended_palette();
                    container::Style {
                        background: Some(pal.background.base.color.into()),
                        border: Border {
                            radius: 8.0.into(),
                            width: 1.0,
                            color: pal.background.strong.color,
                        },
                        ..container::Style::default()
                    }
                }),
            );
        }
        scrollable(col).height(300).into()
    };

    container(
        column![
            row![name_input, create_btn]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center),
            Space::new().height(16),
            text("Your Groups")
                .size(14)
                .color(Color::from_rgb(0.6, 0.6, 0.7)),
            groups_list,
            Space::new().height(16),
            text("Policy editor · applies to newest group")
                .size(14)
                .color(Color::from_rgb(0.6, 0.6, 0.7)),
            text("Add a member, share an entry, or fill both fields in one operation.")
                .size(12)
                .color(Color::from_rgb(0.5, 0.5, 0.6)),
            row![member_input, entry_input].spacing(8),
            row![read_only, read_write].spacing(8),
        ]
        .spacing(8)
        .padding(20),
    )
    .into()
}

fn view_topics_tab(state: &State) -> Element<'_, Message> {
    let topic_input = text_input("Enter topic name…", &state.topic_input)
        .on_input(Message::TopicInputChanged)
        .padding(10)
        .size(14)
        .width(250);
    let join_btn = button(text("Join").size(14).color(Color::from_rgb(1.0, 1.0, 1.0)))
        .style(button::primary)
        .padding([8, 18])
        .on_press(Message::JoinTopic);

    let topics_body: Element<'_, Message> = if state.joined_topics.is_empty() {
        text("No topics joined.")
            .size(13)
            .color(Color::from_rgb(0.5, 0.5, 0.6))
            .into()
    } else {
        let mut list = column![].spacing(6);
        for t in &state.joined_topics {
            list = list.push(
                container(
                    row![
                        text(t).size(14).color(Color::from_rgb(0.85, 0.85, 0.95)),
                        Space::new().width(Length::Fill),
                        button(text("Leave").size(11))
                            .style(button::text)
                            .on_press(Message::LeaveTopic(t.clone())),
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                )
                .padding([8, 12])
                .width(Length::Fill)
                .style(|theme: &Theme| {
                    let pal = theme.extended_palette();
                    container::Style {
                        background: Some(pal.background.base.color.into()),
                        border: Border {
                            radius: 8.0.into(),
                            width: 1.0,
                            color: pal.background.strong.color,
                        },
                        ..container::Style::default()
                    }
                }),
            );
        }
        list.into()
    };

    let peers_list: Element<'_, Message> = if state.peers.is_empty() {
        column![].into()
    } else {
        let mut list = column![
            text("Peers:")
                .size(14)
                .color(Color::from_rgb(0.6, 0.6, 0.7))
        ];
        for p in &state.peers {
            let short = if p.public_key.len() > 16 {
                format!("{}…", &p.public_key[..16])
            } else {
                p.public_key.clone()
            };
            list = list.push(
                text(short)
                    .size(12)
                    .font(iced::Font::MONOSPACE)
                    .color(Color::from_rgb(0.7, 0.7, 0.8)),
            );
        }
        list.into()
    };

    container(
        column![
            row![topic_input, join_btn]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center),
            Space::new().height(16),
            text("Joined Topics")
                .size(14)
                .color(Color::from_rgb(0.6, 0.6, 0.7)),
            topics_body,
            Space::new().height(16),
            peers_list,
        ]
        .spacing(8)
        .padding(20),
    )
    .into()
}

fn view_tunnels_tab(state: &State) -> Element<'_, Message> {
    let service = text_input("Service name (for example ssh)", &state.tunnel_name_input)
        .on_input(Message::TunnelNameChanged)
        .padding(10)
        .size(13)
        .width(220);
    let host = text_input("Target host", &state.tunnel_host_input)
        .on_input(Message::TunnelHostChanged)
        .padding(10)
        .size(13)
        .width(180);
    let port = text_input("Port", &state.tunnel_port_input)
        .on_input(Message::TunnelPortChanged)
        .padding(10)
        .size(13)
        .width(100);
    let tcp = button(text("Expose TCP").size(12))
        .style(button::primary)
        .padding([8, 12])
        .on_press(Message::CreateTunnel(centeral_core::tunnel::Transport::Tcp));
    let udp = button(text("Expose UDP").size(12))
        .style(button::secondary)
        .padding([8, 12])
        .on_press(Message::CreateTunnel(centeral_core::tunnel::Transport::Udp));

    let mut services = column![].spacing(6);
    for tunnel in &state.engine.tunnels {
        services = services.push(
            container(
                row![
                    text(&tunnel.service)
                        .size(14)
                        .color(Color::from_rgb(0.85, 0.85, 0.95)),
                    Space::new().width(Length::Fill),
                    text(format!(
                        "{:?} · {}:{}",
                        tunnel.transport, tunnel.host, tunnel.port
                    ))
                    .size(11)
                    .font(iced::Font::MONOSPACE)
                    .color(Color::from_rgb(0.5, 0.6, 0.65)),
                ]
                .align_y(iced::alignment::Vertical::Center),
            )
            .padding([8, 12])
            .width(Length::Fill)
            .style(card_style),
        );
    }
    let services: Element<'_, Message> = if state.engine.tunnels.is_empty() {
        text("No tunnel services registered.")
            .size(13)
            .color(Color::from_rgb(0.5, 0.5, 0.6))
            .into()
    } else {
        services.into()
    };

    container(
        column![
            text("Encrypted UDX service tunnels")
                .size(14)
                .color(Color::from_rgb(0.7, 0.75, 0.8)),
            text("TCP supports SSH and remote-view streams. UDP preserves datagram boundaries.")
                .size(12)
                .color(Color::from_rgb(0.5, 0.5, 0.6)),
            row![service, host, port, tcp, udp]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center),
            Space::new().height(12),
            services,
        ]
        .spacing(8)
        .padding(20),
    )
    .into()
}

fn view_footer(state: &State) -> Element<'_, Message> {
    container(
        row![
            status_badge(&state.status),
            Space::new().width(Length::Fill)
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Center),
    )
    .padding([10, 20])
    .style(bar_style)
    .width(Length::Fill)
    .into()
}

// ── Theme & Subscription ────────────────────────────────────────────────────

pub fn theme(_state: &State) -> Theme {
    Theme::Dark
}

pub fn subscription(state: &State) -> Subscription<Message> {
    if state.swarm.is_some() || state.ipc_port.is_some() {
        iced::time::every(std::time::Duration::from_millis(250)).map(|_| Message::PollNetwork)
    } else {
        Subscription::none()
    }
}
