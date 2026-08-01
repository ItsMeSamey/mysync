//! Native management interface for the Centeral provider.

use centeral_sdk::protocol::{
    ConnectionPolicy, ConnectionStatus, DeviceRecord, GroupRecord, GroupRole, ResourceKind, Target,
    TunnelTransport,
};
use futures::StreamExt;
use iced::widget::{
    Space, button, column, container, mouse_area, opaque, responsive, row, rule, scrollable, stack,
    svg, text, text_input,
};
use iced::{
    Border, Color, Element, Length, Shadow, Subscription, Task, Theme, Vector, alignment,
    theme::Palette,
};
use std::sync::Arc;

use crate::{account, net, service};

const UI_APP_ID: &str = "com.centeral.ui";
const CONTENT_WIDTH: f32 = 1180.0;

#[derive(Clone, Debug)]
pub enum Screen {
    Welcome,
    Dashboard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Overview,
    Apps,
    People,
    Tunnels,
    Devices,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeMode {
    System,
    Light,
    Dark,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Modal {
    Account,
    Connect,
    CreateGroup,
    ExposeTunnel,
    AddDevice,
    JoinDevice,
    RestoreAccount,
}

#[derive(Clone, Debug)]
pub struct SystemAppearance {
    dark: bool,
    accent: Color,
}

pub struct State {
    pub screen: Screen,
    pub public_key: String,
    pub base_path: std::path::PathBuf,
    pub ipc_port: Option<u16>,
    pub swarm: Option<Arc<net::Swarm>>,
    pub peer_keys: Vec<String>,
    pub snapshot: service::UiSnapshot,
    pub tab: Tab,
    pub modal: Option<Modal>,
    pub theme_mode: ThemeMode,
    pub system_dark: bool,
    pub accent: Color,
    pub status: Option<(String, bool)>,
    pub selected_app: Option<String>,
    pub selected_social: Option<SocialSelection>,
    pub selected_tunnel: Option<(String, String)>,
    pub app_search: String,
    pub peer_key_input: String,
    pub peer_name_input: String,
    pub group_name_input: String,
    pub tunnel_name_input: String,
    pub tunnel_host_input: String,
    pub tunnel_port_input: String,
    pub tunnel_transport: TunnelTransport,
    pub device_name_input: String,
    pub invite_code_input: String,
    pub restore_seed_input: String,
    pub current_invite: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SocialSelection {
    Group(String),
    Person(String),
}

#[derive(Clone, Debug)]
pub enum Message {
    CreateAccount,
    AccountCreated(Result<peeroxide::KeyPair, String>),
    AccountRestored(Result<peeroxide::KeyPair, String>),
    SwarmStarted(Result<Arc<net::Swarm>, String>),
    ServiceStarted(Result<u16, String>),
    Poll,
    SystemAppearance(SystemAppearance),
    TabChanged(Tab),
    ThemeChanged(ThemeMode),
    OpenModal(Modal),
    CloseModal,
    AccountPressed,
    PrimaryAction,
    AppSearchChanged(String),
    SelectApp(String),
    SelectSocial(SocialSelection),
    SelectTunnel(String, String),
    PeerKeyChanged(String),
    PeerNameChanged(String),
    GroupNameChanged(String),
    TunnelNameChanged(String),
    TunnelHostChanged(String),
    TunnelPortChanged(String),
    CycleTunnelTransport,
    DeviceNameChanged(String),
    InviteCodeChanged(String),
    RestoreSeedChanged(String),
    ConnectAccount,
    CreateGroup,
    ExposeTunnel,
    CreateDeviceInvite,
    JoinDevice,
    RestoreAccount,
    SetConnectionPolicy(ConnectionPolicy),
    SetGroupRole(String, String, GroupRole),
    SetGroupMember(String, String, bool),
    SetResourceShare(String, String, String, bool),
    SetTunnelAccess(String, String, Target, bool),
    DeleteApp(String),
    DeleteGroup(String),
    DisconnectAccount(String),
    CloseTunnel(String, String),
    RevokeDevice(String),
    AsyncFinished(Result<String, String>),
}

pub fn boot() -> (State, Task<Message>) {
    let base_path = directories::BaseDirs::new()
        .map(|dirs| dirs.data_dir().join("centeral"))
        .unwrap_or_else(|| std::path::PathBuf::from("./data"));
    let (screen, public_key, keypair) = match account::load_keypair() {
        Some(keypair) => (
            Screen::Dashboard,
            account::public_key_hex(&keypair),
            Some(keypair),
        ),
        None => (Screen::Welcome, String::new(), None),
    };
    let snapshot = service::load_ui_snapshot(&base_path);
    let state = State {
        screen,
        public_key,
        base_path: base_path.clone(),
        ipc_port: None,
        swarm: None,
        peer_keys: Vec::new(),
        selected_app: snapshot.apps.first().map(|app| app.id.clone()),
        selected_social: snapshot
            .groups
            .first()
            .map(|group| SocialSelection::Group(group.id.clone()))
            .or_else(|| {
                snapshot
                    .people
                    .first()
                    .map(|person| SocialSelection::Person(person.public_key.clone()))
            }),
        selected_tunnel: snapshot
            .tunnels
            .first()
            .map(|tunnel| (tunnel.owner_app.clone(), tunnel.id.clone())),
        snapshot,
        tab: Tab::Overview,
        modal: None,
        theme_mode: ThemeMode::System,
        system_dark: true,
        accent: Theme::Dark.palette().primary,
        status: None,
        app_search: String::new(),
        peer_key_input: String::new(),
        peer_name_input: String::new(),
        group_name_input: String::new(),
        tunnel_name_input: String::new(),
        tunnel_host_input: "127.0.0.1".into(),
        tunnel_port_input: String::new(),
        tunnel_transport: TunnelTransport::Tcp,
        device_name_input: String::new(),
        invite_code_input: String::new(),
        restore_seed_input: String::new(),
        current_invite: None,
    };

    let mut tasks = Vec::new();
    if let Some(keypair) = keypair {
        tasks.push(Task::perform(
            async move { net::start(keypair).await },
            Message::SwarmStarted,
        ));
    }
    (state, Task::batch(tasks))
}

pub fn update(state: &mut State, message: Message) -> Task<Message> {
    match message {
        Message::CreateAccount => Task::perform(
            async { account::create_account().map_err(|error| error.to_string()) },
            Message::AccountCreated,
        ),
        Message::AccountCreated(result) => match result {
            Ok(keypair) => {
                state.public_key = account::public_key_hex(&keypair);
                state.screen = Screen::Dashboard;
                state.status = Some(("Account created".into(), true));
                Task::perform(
                    async move { net::start(keypair).await },
                    Message::SwarmStarted,
                )
            }
            Err(error) => {
                state.status = Some((error, false));
                Task::none()
            }
        },
        Message::AccountRestored(result) => match result {
            Ok(keypair) => {
                state.public_key = account::public_key_hex(&keypair);
                state.screen = Screen::Dashboard;
                state.modal = None;
                state.status = Some(("Account restored".into(), true));
                Task::perform(
                    async move { net::start(keypair).await },
                    Message::SwarmStarted,
                )
            }
            Err(error) => {
                state.status = Some((error, false));
                Task::none()
            }
        },
        Message::SwarmStarted(result) => match result {
            Ok(swarm) => {
                state.swarm = Some(swarm.clone());
                Task::perform(
                    service::start(state.base_path.clone(), Some(swarm)),
                    Message::ServiceStarted,
                )
            }
            Err(error) => {
                state.status = Some((format!("HyperDHT: {error}"), false));
                Task::perform(
                    service::start(state.base_path.clone(), None),
                    Message::ServiceStarted,
                )
            }
        },
        Message::ServiceStarted(result) => {
            match result {
                Ok(port) => state.ipc_port = Some(port),
                Err(error) => state.status = Some((format!("Local provider: {error}"), false)),
            }
            Task::none()
        }
        Message::Poll => {
            state.snapshot = service::load_ui_snapshot(&state.base_path);
            if let Some(swarm) = &state.swarm {
                for key in swarm.connected_keys() {
                    let key = hex::encode(key);
                    if !state.peer_keys.contains(&key) {
                        state.peer_keys.push(key);
                    }
                }
            }
            normalize_selections(state);
            Task::none()
        }
        Message::SystemAppearance(appearance) => {
            state.system_dark = appearance.dark;
            state.accent = accessible_accent(appearance.accent, appearance.dark);
            Task::none()
        }
        Message::TabChanged(tab) => {
            state.tab = tab;
            Task::none()
        }
        Message::ThemeChanged(mode) => {
            state.theme_mode = mode;
            Task::none()
        }
        Message::OpenModal(modal) => {
            if modal == Modal::AddDevice {
                state.current_invite = None;
            }
            state.modal = Some(modal);
            Task::none()
        }
        Message::CloseModal => {
            state.modal = None;
            Task::none()
        }
        Message::AccountPressed => {
            state.modal = Some(Modal::Account);
            Task::none()
        }
        Message::PrimaryAction => {
            match state.tab {
                Tab::Overview | Tab::Apps => {}
                Tab::People => state.modal = Some(Modal::Connect),
                Tab::Tunnels => state.modal = Some(Modal::ExposeTunnel),
                Tab::Devices => state.modal = Some(Modal::AddDevice),
            }
            Task::none()
        }
        Message::AppSearchChanged(value) => {
            state.app_search = value;
            Task::none()
        }
        Message::SelectApp(id) => {
            state.selected_app = Some(id);
            Task::none()
        }
        Message::SelectSocial(selection) => {
            state.selected_social = Some(selection);
            Task::none()
        }
        Message::SelectTunnel(app, id) => {
            state.selected_tunnel = Some((app, id));
            Task::none()
        }
        Message::PeerKeyChanged(value) => input(&mut state.peer_key_input, value),
        Message::PeerNameChanged(value) => input(&mut state.peer_name_input, value),
        Message::GroupNameChanged(value) => input(&mut state.group_name_input, value),
        Message::TunnelNameChanged(value) => input(&mut state.tunnel_name_input, value),
        Message::TunnelHostChanged(value) => input(&mut state.tunnel_host_input, value),
        Message::TunnelPortChanged(value) => input(&mut state.tunnel_port_input, value),
        Message::DeviceNameChanged(value) => input(&mut state.device_name_input, value),
        Message::InviteCodeChanged(value) => input(&mut state.invite_code_input, value),
        Message::RestoreSeedChanged(value) => input(&mut state.restore_seed_input, value),
        Message::CycleTunnelTransport => {
            state.tunnel_transport = match state.tunnel_transport {
                TunnelTransport::Tcp => TunnelTransport::Udp,
                TunnelTransport::Udp => TunnelTransport::Tcp,
            };
            Task::none()
        }
        Message::ConnectAccount => {
            let public_key = state.peer_key_input.trim().to_string();
            let name = state.peer_name_input.trim().to_string();
            if public_key.is_empty() {
                return validation_error(state, "A public key is required");
            }
            Task::perform(connect_account(public_key, name), Message::AsyncFinished)
        }
        Message::CreateGroup => {
            let name = state.group_name_input.trim().to_string();
            if name.is_empty() {
                return validation_error(state, "A group name is required");
            }
            Task::perform(create_group(name), Message::AsyncFinished)
        }
        Message::ExposeTunnel => {
            let name = state.tunnel_name_input.trim().to_string();
            let host = state.tunnel_host_input.trim().to_string();
            let Ok(port) = state.tunnel_port_input.trim().parse::<u16>() else {
                return validation_error(state, "Port must be between 1 and 65535");
            };
            if name.is_empty() || host.is_empty() {
                return validation_error(state, "Service name and host are required");
            }
            let transport = state.tunnel_transport;
            Task::perform(
                expose_tunnel(name, host, port, transport),
                Message::AsyncFinished,
            )
        }
        Message::CreateDeviceInvite => Task::perform(create_device_invite(), |result| {
            Message::AsyncFinished(result.map(|code| format!("INVITE:{code}")))
        }),
        Message::JoinDevice => {
            let code = state.invite_code_input.trim().to_string();
            let name = state.device_name_input.trim().to_string();
            if code.is_empty() || name.is_empty() {
                return validation_error(state, "Invite code and device name are required");
            }
            Task::perform(join_device(code, name), Message::AsyncFinished)
        }
        Message::RestoreAccount => {
            let seed = state.restore_seed_input.trim().to_string();
            Task::perform(
                async move { account::restore_from_seed_hex(&seed) },
                Message::AccountRestored,
            )
        }
        Message::SetConnectionPolicy(policy) => {
            Task::perform(set_connection_policy(policy), Message::AsyncFinished)
        }
        Message::SetGroupRole(group_id, public_key, role) => Task::perform(
            set_group_role(group_id, public_key, role),
            Message::AsyncFinished,
        ),
        Message::SetGroupMember(group_id, public_key, add) => Task::perform(
            set_group_member(group_id, public_key, add),
            Message::AsyncFinished,
        ),
        Message::SetResourceShare(app_id, resource_id, group_id, share) => Task::perform(
            set_resource_share(app_id, resource_id, group_id, share),
            Message::AsyncFinished,
        ),
        Message::SetTunnelAccess(owner_app, tunnel_id, target, allowed) => Task::perform(
            set_tunnel_access(owner_app, tunnel_id, target, allowed),
            Message::AsyncFinished,
        ),
        Message::DeleteApp(app_id) => Task::perform(delete_app(app_id), Message::AsyncFinished),
        Message::DeleteGroup(group_id) => {
            Task::perform(delete_group(group_id), Message::AsyncFinished)
        }
        Message::DisconnectAccount(public_key) => {
            Task::perform(disconnect_account(public_key), Message::AsyncFinished)
        }
        Message::CloseTunnel(owner_app, tunnel_id) => {
            Task::perform(close_tunnel(owner_app, tunnel_id), Message::AsyncFinished)
        }
        Message::RevokeDevice(device_id) => {
            Task::perform(revoke_device(device_id), Message::AsyncFinished)
        }
        Message::AsyncFinished(result) => {
            match result {
                Ok(message) => {
                    if let Some(code) = message.strip_prefix("INVITE:") {
                        state.current_invite = Some(code.into());
                    } else {
                        state.modal = None;
                    }
                    state.status = Some((
                        message
                            .strip_prefix("INVITE:")
                            .map_or(message.clone(), |_| "Device invite ready".into()),
                        true,
                    ));
                    state.snapshot = service::load_ui_snapshot(&state.base_path);
                    state.peer_key_input.clear();
                    state.peer_name_input.clear();
                    state.group_name_input.clear();
                    state.tunnel_name_input.clear();
                    state.tunnel_port_input.clear();
                    state.invite_code_input.clear();
                }
                Err(error) => state.status = Some((error, false)),
            }
            Task::none()
        }
    }
}

fn input(field: &mut String, value: String) -> Task<Message> {
    *field = value;
    Task::none()
}

fn validation_error(state: &mut State, message: &str) -> Task<Message> {
    state.status = Some((message.into(), false));
    Task::none()
}

fn normalize_selections(state: &mut State) {
    if state
        .selected_app
        .as_ref()
        .is_none_or(|selected| !state.snapshot.apps.iter().any(|app| app.id == *selected))
    {
        state.selected_app = state.snapshot.apps.first().map(|app| app.id.clone());
    }
    if state.selected_tunnel.as_ref().is_none_or(|(owner, id)| {
        !state
            .snapshot
            .tunnels
            .iter()
            .any(|tunnel| tunnel.owner_app == *owner && tunnel.id == *id)
    }) {
        state.selected_tunnel = state
            .snapshot
            .tunnels
            .first()
            .map(|tunnel| (tunnel.owner_app.clone(), tunnel.id.clone()));
    }
    let social_exists = match state.selected_social.as_ref() {
        Some(SocialSelection::Group(id)) => {
            state.snapshot.groups.iter().any(|group| group.id == *id)
        }
        Some(SocialSelection::Person(key)) => state
            .snapshot
            .people
            .iter()
            .any(|person| person.public_key == *key),
        None => false,
    };
    if !social_exists {
        state.selected_social = state
            .snapshot
            .groups
            .first()
            .map(|group| SocialSelection::Group(group.id.clone()))
            .or_else(|| {
                state
                    .snapshot
                    .people
                    .first()
                    .map(|person| SocialSelection::Person(person.public_key.clone()))
            });
    }
}

async fn management_client() -> Result<centeral_sdk::Client, String> {
    let client = centeral_sdk::Client::connect(UI_APP_ID)
        .await
        .map_err(|error| error.to_string())?;
    client
        .register_app(
            "Centeral",
            vec!["centeral.management".into(), "centeral.device".into()],
        )
        .await
        .map_err(|error| error.to_string())?;
    Ok(client)
}

async fn connect_account(public_key: String, name: String) -> Result<String, String> {
    management_client()
        .await?
        .connect_account(
            public_key,
            (!name.is_empty()).then_some(format!("Connection requested by {name}")),
        )
        .await
        .map_err(|error| error.to_string())?;
    Ok("Connection request sent".into())
}

async fn create_group(name: String) -> Result<String, String> {
    management_client()
        .await?
        .create_group(name.clone())
        .await
        .map_err(|error| error.to_string())?;
    Ok(format!("{name} created"))
}

async fn expose_tunnel(
    name: String,
    host: String,
    port: u16,
    transport: TunnelTransport,
) -> Result<String, String> {
    let client = management_client().await?;
    let id = format!("manual/{}", hex::encode(rand::random::<[u8; 8]>()));
    client
        .register_tunnel(id, name.clone(), transport, host, port)
        .await
        .map_err(|error| error.to_string())?;
    Ok(format!("{name} exposed"))
}

async fn create_device_invite() -> Result<String, String> {
    management_client()
        .await?
        .create_device_invite(std::time::Duration::from_secs(15 * 60))
        .await
        .map(|invite| invite.code)
        .map_err(|error| error.to_string())
}

async fn join_device(code: String, name: String) -> Result<String, String> {
    let code = code
        .strip_prefix("centeral://device/")
        .unwrap_or(&code)
        .to_string();
    management_client()
        .await?
        .join_device(code, name.clone(), std::env::consts::OS)
        .await
        .map_err(|error| error.to_string())?;
    Ok(format!("{name} linked"))
}

async fn set_connection_policy(policy: ConnectionPolicy) -> Result<String, String> {
    management_client()
        .await?
        .set_connection_policy(policy)
        .await
        .map_err(|error| error.to_string())?;
    Ok(match policy {
        ConnectionPolicy::Open => "Connection mode set to Open",
        ConnectionPolicy::Mutual => "Connection mode set to Restricted",
    }
    .into())
}

async fn set_group_role(
    group_id: String,
    public_key: String,
    role: GroupRole,
) -> Result<String, String> {
    management_client()
        .await?
        .set_group_role(&group_id, &public_key, role)
        .await
        .map_err(|error| error.to_string())?;
    Ok("Member role updated".into())
}

async fn set_group_member(
    group_id: String,
    public_key: String,
    add: bool,
) -> Result<String, String> {
    let client = management_client().await?;
    if add {
        client
            .add_group_member(&group_id, &public_key, GroupRole::Member)
            .await
            .map_err(|error| error.to_string())?;
        Ok("Person added to group".into())
    } else {
        client
            .remove_group_member(&group_id, &public_key)
            .await
            .map_err(|error| error.to_string())?;
        Ok("Person removed from group".into())
    }
}

async fn set_resource_share(
    app_id: String,
    resource_id: String,
    group_id: String,
    share: bool,
) -> Result<String, String> {
    let client = centeral_sdk::Client::connect(app_id)
        .await
        .map_err(|error| error.to_string())?;
    if share {
        client
            .share_resource(&group_id, &resource_id)
            .await
            .map_err(|error| error.to_string())?;
        Ok("Resource shared".into())
    } else {
        client
            .unshare_resource(&group_id, &resource_id)
            .await
            .map_err(|error| error.to_string())?;
        Ok("Resource unshared".into())
    }
}

async fn set_tunnel_access(
    owner_app: String,
    tunnel_id: String,
    target: Target,
    allowed: bool,
) -> Result<String, String> {
    centeral_sdk::Client::connect(owner_app)
        .await
        .map_err(|error| error.to_string())?
        .set_tunnel_access(&tunnel_id, target, allowed)
        .await
        .map_err(|error| error.to_string())?;
    Ok("Tunnel access updated".into())
}

async fn revoke_device(device_id: String) -> Result<String, String> {
    management_client()
        .await?
        .revoke_device(&device_id)
        .await
        .map_err(|error| error.to_string())?;
    Ok("Device revoked".into())
}

async fn delete_app(app_id: String) -> Result<String, String> {
    centeral_sdk::Client::connect(app_id)
        .await
        .map_err(|error| error.to_string())?
        .unregister_app()
        .await
        .map_err(|error| error.to_string())?;
    Ok("App data removed from Centeral".into())
}

async fn delete_group(group_id: String) -> Result<String, String> {
    management_client()
        .await?
        .delete_group(&group_id)
        .await
        .map_err(|error| error.to_string())?;
    Ok("Group deleted".into())
}

async fn disconnect_account(public_key: String) -> Result<String, String> {
    management_client()
        .await?
        .disconnect_account(&public_key)
        .await
        .map_err(|error| error.to_string())?;
    Ok("Connection removed".into())
}

async fn close_tunnel(owner_app: String, tunnel_id: String) -> Result<String, String> {
    centeral_sdk::Client::connect(owner_app)
        .await
        .map_err(|error| error.to_string())?
        .remove_tunnel(&tunnel_id)
        .await
        .map_err(|error| error.to_string())?;
    Ok("Tunnel closed".into())
}

pub fn view(state: &State) -> Element<'_, Message> {
    match state.screen {
        Screen::Welcome => view_welcome(state),
        Screen::Dashboard => view_dashboard(state),
    }
}

fn view_welcome(state: &State) -> Element<'_, Message> {
    let mark = logo_mark(state.accent, 52.0);
    let content = column![
        mark,
        text("Centeral").size(34),
        text("Your private control plane for apps, files, and devices.")
            .size(15)
            .style(text::secondary),
        Space::new().height(16),
        button("Create account")
            .style(button::primary)
            .padding([11, 24])
            .on_press(Message::CreateAccount),
        button("Restore from secret key")
            .style(button::secondary)
            .padding([10, 20])
            .on_press(Message::OpenModal(Modal::RestoreAccount)),
        button("Connect to an existing device")
            .style(button::text)
            .padding([10, 20])
            .on_press(Message::OpenModal(Modal::JoinDevice)),
    ]
    .spacing(12)
    .align_x(alignment::Horizontal::Center);
    let base = container(content)
        .width(Length::Fill)
        .height(Length::Fill)
        .center_x(Length::Fill)
        .center_y(Length::Fill);
    with_modal(state, base.into())
}

fn view_dashboard(state: &State) -> Element<'_, Message> {
    let shell = container(
        column![
            view_topbar(state),
            rule::horizontal(1),
            view_navigation(state),
            rule::horizontal(1),
            responsive(move |size| view_page(state, size.width < 760.0)),
        ]
        .spacing(0),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .max_width(CONTENT_WIDTH)
    .center_x(Length::Fill)
    .padding([0, 16]);
    with_modal(state, shell.into())
}

fn view_topbar(state: &State) -> Element<'_, Message> {
    let identity = short_key(if state.public_key.is_empty() {
        &state.snapshot.local_public_key
    } else {
        &state.public_key
    });
    let theme_switch = row![
        theme_button("◐", ThemeMode::System, state.theme_mode),
        theme_button("☼", ThemeMode::Light, state.theme_mode),
        theme_button("◒", ThemeMode::Dark, state.theme_mode),
    ]
    .spacing(2);
    let account = button(
        row![
            text(identity).size(12).style(text::secondary),
            circle_label(initials(&state.public_key), 28.0)
        ]
        .spacing(9)
        .align_y(alignment::Vertical::Center),
    )
    .style(button::text)
    .padding([4, 8])
    .on_press(Message::AccountPressed);
    row![
        logo_mark(state.accent, 28.0),
        text("Centeral").size(17),
        Space::new().width(Length::Fill),
        theme_switch,
        account,
    ]
    .spacing(11)
    .padding([16, 0])
    .align_y(alignment::Vertical::Center)
    .into()
}

fn view_navigation(state: &State) -> Element<'_, Message> {
    let mut tabs = row![].spacing(2);
    for (tab, label) in [
        (Tab::Overview, "Overview"),
        (Tab::Apps, "Apps"),
        (Tab::People, "People"),
        (Tab::Tunnels, "Tunnels"),
        (Tab::Devices, "Devices"),
    ] {
        tabs = tabs.push(
            button(label)
                .style(if tab == state.tab {
                    button::secondary
                } else {
                    button::text
                })
                .padding([8, 12])
                .on_press(Message::TabChanged(tab)),
        );
    }
    let mut navigation = row![
        scrollable(tabs).direction(scrollable::Direction::Horizontal(
            scrollable::Scrollbar::default()
        )),
        Space::new().width(Length::Fill),
    ];
    if let Some(label) = primary_action_label(state.tab) {
        navigation = navigation.push(
            button(label)
                .style(button::primary)
                .padding([9, 14])
                .on_press(Message::PrimaryAction),
        );
    }
    navigation
        .spacing(12)
        .padding([8, 0])
        .align_y(alignment::Vertical::Center)
        .into()
}

fn primary_action_label(tab: Tab) -> Option<&'static str> {
    match tab {
        Tab::Overview | Tab::Apps => None,
        Tab::People => Some("Connect"),
        Tab::Tunnels => Some("Expose Service"),
        Tab::Devices => Some("Add Device"),
    }
}

fn view_page(state: &State, compact: bool) -> Element<'_, Message> {
    let body = match state.tab {
        Tab::Overview => view_overview(state, compact),
        Tab::Apps => view_apps(state, compact),
        Tab::People => view_people(state, compact),
        Tab::Tunnels => view_tunnels(state, compact),
        Tab::Devices => view_devices(state, compact),
    };
    let mut page = column![body].spacing(12).padding([24, 0]);
    if let Some((message, success)) = &state.status {
        page = page.push(
            container(text(message).size(12).style(if *success {
                text::secondary
            } else {
                text::danger
            }))
            .padding([10, 12])
            .style(move |theme: &Theme| toast_style(theme, *success)),
        );
    }
    scrollable(page).height(Length::Fill).into()
}

fn view_overview(state: &State, compact: bool) -> Element<'_, Message> {
    let stats: Element<'_, Message> = if compact {
        column![
            row![
                stat("Apps", state.snapshot.apps.len()),
                stat("Groups", state.snapshot.groups.len())
            ]
            .spacing(24),
            row![
                stat("Connections", connected_count(state)),
                stat("Tunnels", state.snapshot.tunnels.len())
            ]
            .spacing(24),
        ]
        .spacing(20)
        .into()
    } else {
        row![
            stat("Apps", state.snapshot.apps.len()),
            stat("Groups", state.snapshot.groups.len()),
            stat("Connections", connected_count(state)),
            stat("Tunnels", state.snapshot.tunnels.len()),
        ]
        .spacing(24)
        .into()
    };
    let connectivity = column![
        section_label("Connection"),
        text(if state.swarm.is_some() {
            "Ready for direct peer connections"
        } else {
            "Starting peer transport"
        })
        .size(16),
        text("HyperDHT discovery · Noise-encrypted UDX transport")
            .size(11)
            .style(text::secondary),
        Space::new().height(8),
        key_value_row(
            "Connected accounts",
            connected_count(state).to_string(),
            false,
        ),
        key_value_row(
            "Active peer paths",
            state.peer_keys.len().to_string(),
            false,
        ),
        key_value_row(
            "Requests waiting",
            state.snapshot.connection_requests.len().to_string(),
            false,
        ),
    ]
    .spacing(0);
    let provider = column![
        section_label("Local provider"),
        text("One shared connection for every registered app").size(16),
        text("Apps communicate through authenticated local IPC; they never open their own DHT sessions.")
            .size(11)
            .style(text::secondary),
        Space::new().height(8),
        key_value_row(
            "IPC endpoint",
            state
                .ipc_port
                .map_or_else(|| "Starting".into(), |port| format!("127.0.0.1:{port}")),
            false,
        ),
        key_value_row("Registered apps", state.snapshot.apps.len().to_string(), false),
        key_value_row("Managed resources", state.snapshot.resources.len().to_string(), false),
    ]
    .spacing(0);
    let middle: Element<'_, Message> = if compact {
        column![connectivity, rule::horizontal(1), provider]
            .spacing(24)
            .into()
    } else {
        row![
            container(connectivity).width(Length::Fill),
            container(provider).width(Length::Fill)
        ]
        .spacing(48)
        .align_y(alignment::Vertical::Top)
        .into()
    };
    column![
        stats,
        Space::new().height(8),
        middle,
        Space::new().height(8),
        section_label("Recent activity"),
        activity_row(
            "↻",
            "Provider state refreshed",
            "All application namespaces",
            "now"
        ),
        activity_row(
            "◇",
            "Devices available",
            format!(
                "{} linked devices",
                state
                    .snapshot
                    .devices
                    .iter()
                    .filter(|device| !device.revoked)
                    .count()
            ),
            "now"
        ),
        activity_row(
            "⇄",
            "Peer transport",
            format!("{} encrypted paths", state.peer_keys.len()),
            "now"
        ),
    ]
    .spacing(12)
    .into()
}

fn view_apps(state: &State, compact: bool) -> Element<'_, Message> {
    let search = text_input("Search apps…", &state.app_search)
        .on_input(Message::AppSearchChanged)
        .padding(10);
    let query = state.app_search.to_lowercase();
    let mut list = column![search].spacing(4);
    for app in state.snapshot.apps.iter().filter(|app| {
        query.is_empty()
            || app.id.to_lowercase().contains(&query)
            || app.display_name.to_lowercase().contains(&query)
    }) {
        let resource_count = state
            .snapshot
            .resources
            .iter()
            .filter(|resource| resource.key.app_id == app.id)
            .count();
        list = list.push(list_button(
            initials(&app.display_name),
            app.display_name.clone(),
            format!("{} · {resource_count} resources", app.id),
            state.selected_app.as_deref() == Some(&app.id),
            Message::SelectApp(app.id.clone()),
        ));
    }
    if state.snapshot.apps.is_empty() {
        list = list.push(empty("No apps have registered yet."));
    }
    let detail = state
        .selected_app
        .as_ref()
        .and_then(|id| state.snapshot.apps.iter().find(|app| app.id == *id))
        .map_or_else(|| empty("Select an app."), |app| app_detail(state, app));
    split_layout(list.into(), detail, compact)
}

fn app_detail<'a>(
    state: &'a State,
    app: &'a centeral_sdk::protocol::AppRecord,
) -> Element<'a, Message> {
    let resources: Vec<_> = state
        .snapshot
        .resources
        .iter()
        .filter(|resource| resource.key.app_id == app.id)
        .collect();
    let drive_count = resources
        .iter()
        .filter(|resource| resource.kind == ResourceKind::Hyperdrive)
        .count();
    let mut resource_list = column![section_label("Resources & drives")].spacing(4);
    if resources.is_empty() {
        resource_list = resource_list.push(empty("This app has not registered any resources."));
    }
    for resource in &resources {
        let shared_count = state
            .snapshot
            .groups
            .iter()
            .filter(|group| group.resources.contains(&resource.key))
            .count();
        resource_list = resource_list.push(
            row![
                circle_label(resource_kind_initial(resource.kind).into(), 32.0),
                column![
                    text(&resource.display_name).size(13),
                    text(format!(
                        "{} · {} · key {}",
                        kind_name(resource.kind),
                        if shared_count == 0 {
                            "Private".into()
                        } else {
                            format!("Shared with {shared_count} groups")
                        },
                        short_key(&resource.public_key),
                    ))
                    .size(11)
                    .style(text::secondary),
                ]
                .spacing(2)
                .width(Length::Fill),
            ]
            .spacing(12)
            .padding([10, 0])
            .align_y(alignment::Vertical::Center),
        );
    }
    let mut shared = column![section_label("Group sharing")].spacing(6);
    if resources.is_empty() {
        shared = shared.push(empty("Register a resource before sharing."));
    } else if state.snapshot.groups.is_empty() {
        shared = shared.push(empty("Create a group to share these resources."));
    } else {
        for resource in &resources {
            shared = shared.push(text(&resource.display_name).size(12));
            for group in &state.snapshot.groups {
                let is_shared = group.resources.contains(&resource.key);
                shared = shared.push(access_row(
                    group.name.clone(),
                    format!("{} members", group.members.len()),
                    is_shared,
                    Message::SetResourceShare(
                        app.id.clone(),
                        resource.key.resource_id.clone(),
                        group.id.clone(),
                        !is_shared,
                    ),
                ));
            }
        }
    }
    column![
        detail_hero(
            initials(&app.display_name),
            app.display_name.clone(),
            app.id.clone(),
        ),
        meta_grid(
            ("Protocols", app.protocols.len().to_string()),
            ("Resources", resources.len().to_string()),
            ("Hyperdrives", drive_count.to_string()),
            ("Provider", "Local IPC".into()),
        ),
        Space::new().height(8),
        resource_list,
        Space::new().height(8),
        shared,
        Space::new().height(12),
        row![
            button("Remove app and local data")
                .style(button::danger)
                .on_press(Message::DeleteApp(app.id.clone())),
        ],
    ]
    .spacing(16)
    .into()
}

fn view_people(state: &State, compact: bool) -> Element<'_, Message> {
    let mut items: Vec<(u64, SocialSelection, String, String)> = Vec::new();
    for group in &state.snapshot.groups {
        items.push((
            group.created_at,
            SocialSelection::Group(group.id.clone()),
            group.name.clone(),
            format!("{} members", group.members.len()),
        ));
    }
    for person in &state.snapshot.people {
        items.push((
            person.connected_at.unwrap_or_default(),
            SocialSelection::Person(person.public_key.clone()),
            person
                .display_name
                .clone()
                .unwrap_or_else(|| short_key(&person.public_key)),
            format!("{:?}", person.status),
        ));
    }
    items.sort_by_key(|item| std::cmp::Reverse(item.0));
    let mut list = column![
        row![
            section_label("People & groups"),
            Space::new().width(Length::Fill),
            button("+ Group")
                .style(button::text)
                .on_press(Message::OpenModal(Modal::CreateGroup))
        ]
        .align_y(alignment::Vertical::Center)
    ]
    .spacing(4);
    for (_, selection, name, subtitle) in items {
        list = list.push(list_button(
            initials(&name),
            name,
            subtitle,
            state.selected_social.as_ref() == Some(&selection),
            Message::SelectSocial(selection),
        ));
    }
    if state.snapshot.groups.is_empty() && state.snapshot.people.is_empty() {
        list = list.push(empty("No people or groups yet."));
    }
    let detail = match state.selected_social.as_ref() {
        Some(SocialSelection::Group(id)) => state
            .snapshot
            .groups
            .iter()
            .find(|group| group.id == *id)
            .map_or_else(
                || empty("Select a person or group."),
                |group| group_detail(state, group),
            ),
        Some(SocialSelection::Person(key)) => state
            .snapshot
            .people
            .iter()
            .find(|person| person.public_key == *key)
            .map_or_else(|| empty("Select a person or group."), person_detail),
        None => empty("Select a person or group."),
    };
    split_layout(list.into(), detail, compact)
}

fn group_detail<'a>(state: &'a State, group: &'a GroupRecord) -> Element<'a, Message> {
    let mut members = column![section_label("Members")].spacing(0);
    for member in &group.members {
        let is_local = member.public_key == state.snapshot.local_public_key;
        let mut roles = row![
            role_button(group, member, GroupRole::Admin, "Admin", is_local),
            role_button(group, member, GroupRole::Member, "Member", is_local),
            role_button(group, member, GroupRole::Spectator, "Spectator", is_local),
        ]
        .spacing(2);
        if !is_local {
            roles = roles.push(
                button("Remove")
                    .style(button::text)
                    .padding([6, 9])
                    .on_press(Message::SetGroupMember(
                        group.id.clone(),
                        member.public_key.clone(),
                        false,
                    )),
            );
        }
        members = members.push(
            column![
                text(if is_local {
                    "You".into()
                } else {
                    short_key(&member.public_key)
                })
                .size(13),
                text(short_key(&member.public_key))
                    .size(11)
                    .style(text::secondary),
                roles
            ]
            .spacing(7)
            .padding([12, 0]),
        );
        members = members.push(rule::horizontal(1));
    }
    let mut available = column![section_label("Add connected people")].spacing(0);
    let mut available_count = 0;
    for person in &state.snapshot.people {
        if person.status != ConnectionStatus::Connected
            || group
                .members
                .iter()
                .any(|member| member.public_key == person.public_key)
        {
            continue;
        }
        available_count += 1;
        available = available.push(
            row![
                text(
                    person
                        .display_name
                        .clone()
                        .unwrap_or_else(|| short_key(&person.public_key))
                )
                .size(13)
                .width(Length::Fill),
                button("Add")
                    .style(button::text)
                    .on_press(Message::SetGroupMember(
                        group.id.clone(),
                        person.public_key.clone(),
                        true
                    ))
            ]
            .padding([10, 0])
            .align_y(alignment::Vertical::Center),
        );
    }
    if available_count == 0 {
        available = available.push(empty("Everyone connected is already a member."));
    }
    column![
        detail_hero(
            initials(&group.name),
            group.name.clone(),
            format!("{} shared resources", group.resources.len())
        ),
        members,
        Space::new().height(8),
        available,
        Space::new().height(12),
        button("Delete group")
            .style(button::danger)
            .on_press(Message::DeleteGroup(group.id.clone()))
    ]
    .spacing(16)
    .into()
}

fn role_button(
    group: &GroupRecord,
    member: &centeral_sdk::protocol::GroupMember,
    role: GroupRole,
    label: &'static str,
    disabled: bool,
) -> Element<'static, Message> {
    let button = button(label)
        .style(if member.role == role {
            button::secondary
        } else {
            button::text
        })
        .padding([6, 9]);
    if disabled {
        button.into()
    } else {
        button
            .on_press(Message::SetGroupRole(
                group.id.clone(),
                member.public_key.clone(),
                role,
            ))
            .into()
    }
}

fn person_detail(person: &centeral_sdk::protocol::AccountRecord) -> Element<'_, Message> {
    let name = person
        .display_name
        .as_deref()
        .map_or_else(|| short_key(&person.public_key), str::to_string);
    column![
        detail_hero(initials(&name), name, short_key(&person.public_key)),
        meta_grid(
            ("Status", format!("{:?}", person.status)),
            (
                "Connected",
                person
                    .connected_at
                    .map_or_else(|| "Pending".into(), relative_time)
            ),
            ("Transport", "HyperDHT / UDX".into()),
            ("Encryption", "Noise secret stream".into())
        ),
        section_label("Shared groups"),
        empty("Group membership is managed from each group."),
        Space::new().height(12),
        button("Remove connection")
            .style(button::danger)
            .on_press(Message::DisconnectAccount(person.public_key.clone()))
    ]
    .spacing(16)
    .into()
}

fn view_tunnels(state: &State, compact: bool) -> Element<'_, Message> {
    let mut list = column![
        section_label("Exposed services"),
        text("Only explicitly allowed people and groups can request a tunnel.")
            .size(11)
            .style(text::secondary)
    ]
    .spacing(6);
    for tunnel in &state.snapshot.tunnels {
        list = list.push(list_button(
            initials(&tunnel.display_name),
            tunnel.display_name.clone(),
            format!(
                "{} · {}:{} · {} access grants",
                transport_name(tunnel.transport),
                tunnel.host,
                tunnel.port,
                tunnel.allowed.len()
            ),
            state.selected_tunnel.as_ref() == Some(&(tunnel.owner_app.clone(), tunnel.id.clone())),
            Message::SelectTunnel(tunnel.owner_app.clone(), tunnel.id.clone()),
        ));
    }
    if state.snapshot.tunnels.is_empty() {
        list = list.push(empty("No services are exposed."));
    }
    let detail = state
        .selected_tunnel
        .as_ref()
        .and_then(|(owner, id)| {
            state
                .snapshot
                .tunnels
                .iter()
                .find(|tunnel| tunnel.owner_app == *owner && tunnel.id == *id)
        })
        .map_or_else(
            || empty("Select a tunnel."),
            |tunnel| tunnel_detail(state, tunnel),
        );
    split_layout(list.into(), detail, compact)
}

fn tunnel_detail<'a>(
    state: &'a State,
    tunnel: &'a centeral_sdk::protocol::TunnelRecord,
) -> Element<'a, Message> {
    let mut access = column![section_label("Access")].spacing(0);
    if state.snapshot.people.is_empty() && state.snapshot.groups.is_empty() {
        access = access.push(empty("No connected accounts or groups."));
    }
    for person in &state.snapshot.people {
        if person.status != ConnectionStatus::Connected {
            continue;
        }
        let target = Target::Account {
            public_key: person.public_key.clone(),
        };
        let allowed = tunnel.allowed.contains(&target);
        access = access.push(access_row(
            person
                .display_name
                .as_deref()
                .map_or_else(|| short_key(&person.public_key), str::to_string),
            short_key(&person.public_key),
            allowed,
            Message::SetTunnelAccess(
                tunnel.owner_app.clone(),
                tunnel.id.clone(),
                target,
                !allowed,
            ),
        ));
    }
    for group in &state.snapshot.groups {
        let target = Target::Group {
            group_id: group.id.clone(),
        };
        let allowed = tunnel.allowed.contains(&target);
        access = access.push(access_row(
            group.name.clone(),
            format!("{} members", group.members.len()),
            allowed,
            Message::SetTunnelAccess(
                tunnel.owner_app.clone(),
                tunnel.id.clone(),
                target,
                !allowed,
            ),
        ));
    }
    column![
        detail_hero(
            initials(&tunnel.display_name),
            tunnel.display_name.clone(),
            format!("{} tunnel", transport_name(tunnel.transport))
        ),
        meta_grid(
            ("Protocol", transport_name(tunnel.transport).into()),
            ("Target", format!("{}:{}", tunnel.host, tunnel.port)),
            ("Created by", tunnel.owner_app.clone()),
            ("Access grants", tunnel.allowed.len().to_string())
        ),
        text("Allowed peers request this service by its tunnel ID through Centeral. The provider verifies access, opens the encrypted path, and bridges it to the local target below.")
            .size(11)
            .style(text::secondary),
        container(text(format!("Tunnel ID  {}", tunnel.id)).font(iced::Font::MONOSPACE).size(12))
            .padding([10, 12])
            .width(Length::Fill)
            .style(surface_style),
        access,
        Space::new().height(12),
        button("Close tunnel")
            .style(button::danger)
            .on_press(Message::CloseTunnel(tunnel.owner_app.clone(), tunnel.id.clone()))
    ]
    .spacing(16)
    .into()
}

fn view_devices(state: &State, compact: bool) -> Element<'_, Message> {
    let account = column![
        section_label("Account & transport"),
        text("Connection details").size(17),
        text("Centeral keeps one encrypted transport for every application on this device.")
            .size(11)
            .style(text::secondary),
        Space::new().height(8),
        key_value_row(
            "Account key",
            short_key(&state.snapshot.local_public_key),
            false
        ),
        key_value_row(
            "HyperDHT",
            if state.swarm.is_some() {
                "Ready"
            } else {
                "Starting"
            },
            false,
        ),
        key_value_row(
            "Encrypted peer paths",
            state.peer_keys.len().to_string(),
            false
        ),
        key_value_row(
            "Local provider",
            state
                .ipc_port
                .map_or_else(|| "Starting".into(), |port| format!("127.0.0.1:{port}")),
            false,
        ),
    ]
    .spacing(8);
    let mut devices = column![
        section_label("Linked devices"),
        text("Each device is independently revocable. Remove a device to end its account access.")
            .size(11)
            .style(text::secondary)
    ]
    .spacing(4);
    for device in state
        .snapshot
        .devices
        .iter()
        .filter(|device| !device.revoked)
    {
        devices = devices.push(device_row(device));
    }
    if state.snapshot.devices.iter().all(|device| device.revoked) {
        devices = devices.push(empty("No linked devices."));
    }
    if compact {
        column![account, Space::new().height(16), devices]
            .spacing(8)
            .into()
    } else {
        row![
            container(account).width(Length::FillPortion(2)),
            container(devices).width(Length::FillPortion(3))
        ]
        .spacing(40)
        .align_y(alignment::Vertical::Top)
        .into()
    }
}

fn device_row(device: &DeviceRecord) -> Element<'_, Message> {
    let action: Element<'_, Message> = if device.current {
        text("Current").size(12).style(text::secondary).into()
    } else {
        button("Remove")
            .style(button::text)
            .on_press(Message::RevokeDevice(device.id.clone()))
            .into()
    };
    row![
        circle_label(initials(&device.name), 34.0),
        column![
            text(format!(
                "{}{}",
                device.name,
                if device.current {
                    " · This Device"
                } else {
                    ""
                }
            ))
            .size(13),
            text(format!(
                "{} · seen {}",
                device.platform,
                relative_time(device.last_seen_at)
            ))
            .size(11)
            .style(text::secondary)
        ]
        .spacing(2)
        .width(Length::Fill),
        action
    ]
    .spacing(12)
    .padding([12, 8])
    .align_y(alignment::Vertical::Center)
    .into()
}

fn with_modal<'a>(state: &'a State, base: Element<'a, Message>) -> Element<'a, Message> {
    let Some(modal) = state.modal.as_ref() else {
        return base;
    };
    let overlay = mouse_area(
        container(opaque(modal_content(state, modal)))
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .padding(20)
            .style(modal_overlay_style),
    )
    .on_press(Message::CloseModal);
    stack![base, overlay].into()
}

fn modal_content<'a>(state: &'a State, modal: &Modal) -> Element<'a, Message> {
    let (title, body, primary) = match modal {
        Modal::Account => (
            "Account",
            account_modal(state),
            button("Done")
                .style(button::primary)
                .on_press(Message::CloseModal),
        ),
        Modal::Connect => (
            "Connect Request",
            column![
                field(
                    "Public key",
                    text_input("32-byte Ed25519 key", &state.peer_key_input)
                        .on_input(Message::PeerKeyChanged)
                ),
                field(
                    "Display name · optional",
                    text_input("Alice", &state.peer_name_input).on_input(Message::PeerNameChanged)
                ),
                text("Restricted mode connects only when both accounts request each other.")
                    .size(11)
                    .style(text::secondary)
            ]
            .spacing(12)
            .into(),
            button("Send")
                .style(button::primary)
                .on_press(Message::ConnectAccount),
        ),
        Modal::CreateGroup => (
            "Create Group",
            column![
                field(
                    "Group name",
                    text_input("Family", &state.group_name_input)
                        .on_input(Message::GroupNameChanged)
                ),
                text("You become the first Admin. Add connected people after creation.")
                    .size(11)
                    .style(text::secondary)
            ]
            .spacing(12)
            .into(),
            button("Create")
                .style(button::primary)
                .on_press(Message::CreateGroup),
        ),
        Modal::ExposeTunnel => (
            "Expose Service",
            column![
                field(
                    "Service name",
                    text_input("Secure shell", &state.tunnel_name_input)
                        .on_input(Message::TunnelNameChanged)
                ),
                field(
                    "Target host",
                    text_input("127.0.0.1", &state.tunnel_host_input)
                        .on_input(Message::TunnelHostChanged)
                ),
                row![
                    field(
                        "Protocol",
                        button(transport_name(state.tunnel_transport))
                            .style(button::secondary)
                            .width(Length::Fill)
                            .on_press(Message::CycleTunnelTransport)
                    ),
                    field(
                        "Port",
                        text_input("22", &state.tunnel_port_input)
                            .on_input(Message::TunnelPortChanged)
                    )
                ]
                .spacing(12),
                text("No listener is opened until an authorized peer requests this service.")
                    .size(11)
                    .style(text::secondary)
            ]
            .spacing(12)
            .into(),
            button("Create")
                .style(button::primary)
                .on_press(Message::ExposeTunnel),
        ),
        Modal::AddDevice => (
            "Add Device",
            add_device_modal(state),
            if state.current_invite.is_some() {
                button("Done")
                    .style(button::primary)
                    .on_press(Message::CloseModal)
            } else {
                button("Create Invite")
                    .style(button::primary)
                    .on_press(Message::CreateDeviceInvite)
            },
        ),
        Modal::JoinDevice => (
            if matches!(state.screen, Screen::Welcome) {
                "Connect to a Device"
            } else {
                "Join Account"
            },
            column![
                field(
                    "Pairing code or scanned QR payload",
                    text_input("CNT-XXXX-XXXX-XXXX-XXXX-XXXX", &state.invite_code_input)
                        .on_input(Message::InviteCodeChanged)
                ),
                field(
                    "This device name",
                    text_input("Work laptop", &state.device_name_input)
                        .on_input(Message::DeviceNameChanged)
                ),
                text("Scan the QR shown on an existing device, or enter its single-use code. Invites expire after 15 minutes.")
                    .size(11)
                    .style(text::secondary)
            ]
            .spacing(12)
            .into(),
            button("Join")
                .style(button::primary)
                .on_press(Message::JoinDevice),
        ),
        Modal::RestoreAccount => (
            "Restore Account",
            column![
                field(
                    "Secret seed",
                    text_input("64 hexadecimal characters", &state.restore_seed_input)
                        .on_input(Message::RestoreSeedChanged)
                        .secure(true)
                ),
                text("Restoration is only allowed when no account already exists.")
                    .size(11)
                    .style(text::secondary)
            ]
            .spacing(12)
            .into(),
            button("Restore")
                .style(button::primary)
                .on_press(Message::RestoreAccount),
        ),
    };
    let content = column![
        text(title).size(18),
        rule::horizontal(1),
        body,
        rule::horizontal(1),
        row![
            Space::new().width(Length::Fill),
            button("Cancel")
                .style(button::text)
                .on_press(Message::CloseModal),
            primary
        ]
        .spacing(8)
        .align_y(alignment::Vertical::Center)
    ]
    .spacing(18);
    mouse_area(container(content).padding(24).width(440).style(modal_style)).into()
}

fn account_modal(state: &State) -> Element<'_, Message> {
    let policy = state.snapshot.connection_policy;
    column![
        detail_hero(
            initials(&state.snapshot.local_public_key),
            short_key(&state.snapshot.local_public_key),
            "Your public account key".into()
        ),
        section_label("Connection privacy"),
        row![
            column![
                text("Connection mode").size(13),
                text("Open accepts requests. Restricted requires mutual intent.")
                    .size(11)
                    .style(text::secondary)
            ]
            .spacing(2)
            .width(Length::Fill),
            row![
                policy_button("Open", ConnectionPolicy::Open, policy),
                policy_button("Restricted", ConnectionPolicy::Mutual, policy)
            ]
            .spacing(2)
        ]
        .align_y(alignment::Vertical::Center)
    ]
    .spacing(16)
    .into()
}

fn add_device_modal(state: &State) -> Element<'_, Message> {
    if let Some(code) = &state.current_invite {
        let qr: Element<'_, Message> = match invite_qr(code) {
            Some(handle) => container(svg(handle).width(196).height(196))
                .padding(12)
                .style(qr_style)
                .into(),
            None => empty("Could not render the QR code."),
        };
        column![
            text("Use this code on the new device. It expires in 15 minutes.")
                .size(12)
                .style(text::secondary),
            container(qr).width(Length::Fill).center_x(Length::Fill),
            container(text(code).font(iced::Font::MONOSPACE).size(16))
                .width(Length::Fill)
                .padding(18)
                .center_x(Length::Fill)
                .style(surface_style),
            text("The code can be used once. Creating another invite invalidates nothing already linked.")
                .size(11)
                .style(text::secondary)
        ]
        .spacing(14)
        .into()
    } else {
        column![
            text("Create a short-lived pairing QR and code, then open ‘Connect to an existing device’ on the new device.")
                .size(12)
                .style(text::secondary),
            text("Each linked device receives an independent identity and can be revoked without rotating the account key.")
                .size(11)
                .style(text::secondary)
        ]
        .spacing(10)
        .into()
    }
}

fn invite_qr(code: &str) -> Option<svg::Handle> {
    let payload = format!("centeral://device/{code}");
    let code = qrcode::QrCode::new(payload.as_bytes()).ok()?;
    let image = code
        .render::<qrcode::render::svg::Color<'_>>()
        .min_dimensions(320, 320)
        .build();
    Some(svg::Handle::from_memory(image.into_bytes()))
}

fn split_layout<'a>(
    list: Element<'a, Message>,
    detail: Element<'a, Message>,
    compact: bool,
) -> Element<'a, Message> {
    if compact {
        column![list, rule::horizontal(1), detail]
            .spacing(22)
            .into()
    } else {
        row![
            container(list).width(Length::FillPortion(2)),
            container(detail).width(Length::FillPortion(3))
        ]
        .spacing(40)
        .align_y(alignment::Vertical::Top)
        .into()
    }
}

fn stat(label: &'static str, value: usize) -> Element<'static, Message> {
    column![
        text(format!("{value:02}")).size(27),
        text(label.to_uppercase()).size(10).style(text::secondary)
    ]
    .spacing(3)
    .width(Length::Fill)
    .into()
}

fn section_label(label: &str) -> Element<'_, Message> {
    text(label.to_uppercase())
        .size(11)
        .style(text::secondary)
        .into()
}

fn key_value_row<'a>(
    label: impl Into<String>,
    value: impl Into<String>,
    success: bool,
) -> Element<'a, Message> {
    let value = value.into();
    row![
        text(label.into()).size(13).width(Length::Fill),
        if success {
            text(value).size(12).style(text::success)
        } else {
            text(value).size(12).style(text::secondary)
        }
    ]
    .padding([12, 0])
    .align_y(alignment::Vertical::Center)
    .into()
}

fn activity_row<'a>(
    icon: &'a str,
    name: impl Into<String>,
    subtitle: impl Into<String>,
    when: &'a str,
) -> Element<'a, Message> {
    row![
        circle_label(icon.into(), 32.0),
        column![
            text(name.into()).size(13),
            text(subtitle.into()).size(11).style(text::secondary)
        ]
        .spacing(2)
        .width(Length::Fill),
        text(when).size(11).style(text::secondary)
    ]
    .spacing(12)
    .padding([9, 8])
    .align_y(alignment::Vertical::Center)
    .into()
}

fn list_button(
    icon: String,
    name: String,
    subtitle: String,
    selected: bool,
    message: Message,
) -> Element<'static, Message> {
    button(
        row![
            circle_label(icon, 32.0),
            column![
                text(name).size(13),
                text(subtitle).size(11).style(text::secondary)
            ]
            .spacing(2)
            .width(Length::Fill)
        ]
        .spacing(12)
        .align_y(alignment::Vertical::Center),
    )
    .style(if selected {
        button::secondary
    } else {
        button::text
    })
    .padding(9)
    .width(Length::Fill)
    .on_press(message)
    .into()
}

fn detail_hero(icon: String, name: String, subtitle: String) -> Element<'static, Message> {
    row![
        circle_label(icon, 42.0),
        column![
            text(name).size(17),
            text(subtitle).size(11).style(text::secondary)
        ]
        .spacing(3)
    ]
    .spacing(12)
    .align_y(alignment::Vertical::Center)
    .into()
}

fn meta_grid<'a>(
    first: (&'a str, String),
    second: (&'a str, String),
    third: (&'a str, String),
    fourth: (&'a str, String),
) -> Element<'a, Message> {
    column![
        row![meta(first.0, first.1), meta(second.0, second.1)].spacing(20),
        row![meta(third.0, third.1), meta(fourth.0, fourth.1)].spacing(20)
    ]
    .spacing(16)
    .into()
}

fn meta(label: &str, value: String) -> Element<'_, Message> {
    column![
        text(label.to_uppercase()).size(10).style(text::secondary),
        text(value).size(13)
    ]
    .spacing(4)
    .width(Length::Fill)
    .into()
}

fn access_row(
    name: String,
    subtitle: String,
    allowed: bool,
    message: Message,
) -> Element<'static, Message> {
    row![
        column![
            text(name).size(13),
            text(subtitle).size(11).style(text::secondary)
        ]
        .spacing(2)
        .width(Length::Fill),
        button(if allowed {
            "Revoke access"
        } else {
            "Grant access"
        })
        .style(if allowed {
            button::text
        } else {
            button::secondary
        })
        .on_press(message)
    ]
    .padding([10, 0])
    .align_y(alignment::Vertical::Center)
    .into()
}

fn field<'a>(label: &'a str, control: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    column![text(label).size(11).style(text::secondary), control.into()]
        .spacing(6)
        .width(Length::Fill)
        .into()
}

fn empty(message: &str) -> Element<'_, Message> {
    container(text(message).size(12).style(text::secondary))
        .padding([12, 0])
        .into()
}

fn circle_label(label: String, size: f32) -> Element<'static, Message> {
    container(text(label).size(if size > 40.0 { 11 } else { 10 }))
        .width(size)
        .height(size)
        .center_x(size)
        .center_y(size)
        .style(accent_surface_style)
        .into()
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
        .align_y(alignment::Vertical::Center),
    )
    .width(size)
    .height(size)
    .center_x(size)
    .center_y(size)
    .style(move |_| container::Style {
        background: Some(accent.scale_alpha(0.10).into()),
        border: Border {
            radius: (size * 0.27).into(),
            width: 1.0,
            color: accent,
        },
        ..Default::default()
    })
    .into()
}

fn theme_button(
    label: &'static str,
    mode: ThemeMode,
    selected: ThemeMode,
) -> Element<'static, Message> {
    button(label)
        .style(if mode == selected {
            button::secondary
        } else {
            button::text
        })
        .padding([5, 8])
        .on_press(Message::ThemeChanged(mode))
        .into()
}

fn policy_button(
    label: &'static str,
    value: ConnectionPolicy,
    selected: ConnectionPolicy,
) -> Element<'static, Message> {
    button(label)
        .style(if value == selected {
            button::secondary
        } else {
            button::text
        })
        .padding([6, 9])
        .on_press(Message::SetConnectionPolicy(value))
        .into()
}

fn surface_style(theme: &Theme) -> container::Style {
    let palette = theme.extended_palette();
    container::Style {
        background: Some(palette.background.weak.color.into()),
        border: Border {
            radius: 12.into(),
            width: 1.0,
            color: palette.background.strong.color,
        },
        ..Default::default()
    }
}

fn accent_surface_style(theme: &Theme) -> container::Style {
    let palette = theme.extended_palette();
    container::Style {
        text_color: Some(palette.primary.base.color),
        background: Some(palette.primary.weak.color.into()),
        border: Border {
            radius: 10.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn modal_style(theme: &Theme) -> container::Style {
    let palette = theme.extended_palette();
    container::Style {
        background: Some(palette.background.base.color.into()),
        border: Border {
            radius: 12.into(),
            width: 1.0,
            color: palette.background.strong.color,
        },
        shadow: Shadow {
            offset: Vector::new(0.0, 12.0),
            blur_radius: 36.0,
            color: Color::BLACK.scale_alpha(0.35),
        },
        ..Default::default()
    }
}

fn modal_overlay_style(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(theme.palette().text.scale_alpha(0.38).into()),
        ..Default::default()
    }
}

fn toast_style(theme: &Theme, success: bool) -> container::Style {
    let palette = theme.extended_palette();
    container::Style {
        background: None,
        border: Border {
            radius: 0.into(),
            width: if success { 0.0 } else { 1.0 },
            color: palette.danger.base.color,
        },
        ..Default::default()
    }
}

fn qr_style(_: &Theme) -> container::Style {
    container::Style {
        background: Some(Color::WHITE.into()),
        border: Border {
            radius: 8.into(),
            width: 1.0,
            color: Color::BLACK.scale_alpha(0.15),
        },
        shadow: Shadow {
            offset: Vector::new(0.0, 5.0),
            blur_radius: 16.0,
            color: Color::BLACK.scale_alpha(0.14),
        },
        ..Default::default()
    }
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

fn kind_name(kind: ResourceKind) -> &'static str {
    match kind {
        ResourceKind::KeyValue => "Key-value",
        ResourceKind::AppendOnlyLog => "Append-only log",
        ResourceKind::Hyperdrive => "Hyperdrive",
        ResourceKind::BlobStore => "Blob store",
    }
}

fn resource_kind_initial(kind: ResourceKind) -> &'static str {
    match kind {
        ResourceKind::KeyValue => "KV",
        ResourceKind::AppendOnlyLog => "LOG",
        ResourceKind::Hyperdrive => "HD",
        ResourceKind::BlobStore => "B",
    }
}

fn transport_name(transport: TunnelTransport) -> &'static str {
    match transport {
        TunnelTransport::Tcp => "TCP",
        TunnelTransport::Udp => "UDP",
    }
}

fn connected_count(state: &State) -> usize {
    state
        .snapshot
        .people
        .iter()
        .filter(|person| person.status == ConnectionStatus::Connected)
        .count()
}

fn short_key(key: &str) -> String {
    if key.len() > 12 {
        format!("{}…{}", &key[..6], &key[key.len() - 4..])
    } else if key.is_empty() {
        "Unavailable".into()
    } else {
        key.into()
    }
}

fn initials(value: &str) -> String {
    value
        .split(|character: char| !character.is_alphanumeric())
        .filter_map(|part| part.chars().next())
        .take(2)
        .collect::<String>()
        .to_uppercase()
        .chars()
        .take(2)
        .collect::<String>()
        .pipe(|value| {
            if value.is_empty() {
                "•".into()
            } else {
                value
            }
        })
}

trait Pipe: Sized {
    fn pipe<T>(self, function: impl FnOnce(Self) -> T) -> T {
        function(self)
    }
}
impl<T> Pipe for T {}

fn relative_time(timestamp: u64) -> String {
    let seconds = unix_millis().saturating_sub(timestamp) / 1_000;
    if seconds < 60 {
        "now".into()
    } else if seconds < 3_600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h ago", seconds / 3_600)
    } else {
        format!("{}d ago", seconds / 86_400)
    }
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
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

fn accessible_accent(color: Color, dark: bool) -> Color {
    let luminance = 0.2126 * color.r + 0.7152 * color.g + 0.0722 * color.b;
    if dark && luminance < 0.35 {
        Color::from_rgb(
            (color.r + 0.38).min(1.0),
            (color.g + 0.38).min(1.0),
            (color.b + 0.38).min(1.0),
        )
    } else if !dark && luminance > 0.72 {
        Color::from_rgb(color.r * 0.62, color.g * 0.62, color.b * 0.62)
    } else {
        color
    }
}

pub fn theme(state: &State) -> Theme {
    let dark = match state.theme_mode {
        ThemeMode::System => state.system_dark,
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
    };
    let accent = accessible_accent(state.accent, dark);
    let base = if dark {
        Theme::Dark.palette()
    } else {
        Theme::Light.palette()
    };
    Theme::custom(
        if dark { "System Dark" } else { "System Light" },
        Palette {
            primary: accent,
            ..base
        },
    )
}

pub fn subscription(state: &State) -> Subscription<Message> {
    let polling = if state.ipc_port.is_some() || state.swarm.is_some() {
        iced::time::every(std::time::Duration::from_millis(750)).map(|_| Message::Poll)
    } else {
        Subscription::none()
    };
    Subscription::batch([polling, Subscription::run(system_preference_stream)])
}
