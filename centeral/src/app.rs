//! Native management interface for the Centeral provider.

use centeral_sdk::protocol::{
    ConnectionPolicy, ConnectionStatus, DeviceInvite as ProtocolDeviceInvite, DeviceRecord,
    GroupRecord, GroupRole, ResourceKind, Target, TunnelTransport,
};
use futures::{SinkExt, StreamExt};
use iced::widget::{
    Space, button, column, container, mouse_area, opaque, qr_code, responsive, row, rule,
    scrollable, stack, svg, text, text_input,
};
use iced::{
    Border, Color, Element, Length, Shadow, Subscription, Task, Theme, Vector, alignment,
    theme::Palette,
};
use sha2::{Digest, Sha256};
use std::sync::{Arc, OnceLock};

use centeral::{account, net, service};

const UI_APP_ID: &str = "com.centeral.ui";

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
    Account,
}

impl Tab {
    const ALL: [Self; 5] = [
        Self::Overview,
        Self::Apps,
        Self::People,
        Self::Tunnels,
        Self::Account,
    ];

    const fn index(self) -> usize {
        match self {
            Self::Overview => 0,
            Self::Apps => 1,
            Self::People => 2,
            Self::Tunnels => 3,
            Self::Account => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeMode {
    System,
    Light,
    Dark,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Modal {
    Connect,
    CreateGroup,
    ExposeTunnel,
    AddDevice,
    JoinDevice,
    RestoreAccount,
    ExportSecret,
    ConfirmDestructive,
    ConfirmLogout,
}

#[derive(Clone, Debug)]
pub struct SystemAppearance {
    dark: bool,
    high_contrast: bool,
    reduced_motion: bool,
    accent: Color,
}

pub struct DeviceInvite {
    payload: String,
    code: String,
    expires_at: u64,
    qr: Option<qr_code::Data>,
}

impl DeviceInvite {
    fn from_protocol(invite: ProtocolDeviceInvite) -> Result<Self, String> {
        let payload = invite
            .pairing_payload()
            .map_err(|error| error.to_string())?;
        let qr = qr_code::Data::new(payload.as_bytes()).ok();
        Ok(Self {
            payload,
            code: invite.code,
            expires_at: invite.expires_at,
            qr,
        })
    }

    fn expired(&self) -> bool {
        self.expires_at <= unix_millis()
    }

    fn usable(&self, peer_network_ready: bool) -> bool {
        peer_network_ready && !self.expired()
    }

    fn remaining_label(&self) -> String {
        let seconds = self
            .expires_at
            .saturating_sub(unix_millis())
            .div_ceil(1_000);
        if seconds == 0 {
            "Expired".into()
        } else if seconds >= 60 {
            format!("Expires in {}m {:02}s", seconds / 60, seconds % 60)
        } else {
            format!("Expires in {seconds}s")
        }
    }
}

pub struct State {
    pub screen: Screen,
    pub public_key: String,
    pub base_path: std::path::PathBuf,
    pub data_root: std::path::PathBuf,
    pub ipc_port: Option<u16>,
    pub service_runtime: Option<service::ServiceRuntime>,
    pub service_starting: bool,
    pub swarm: Option<Arc<net::Swarm>>,
    pub swarm_starting: bool,
    pub pending_operation: Option<&'static str>,
    pub pending_destructive: Option<DestructiveAction>,
    pub peer_keys: Vec<String>,
    pub snapshot: service::UiSnapshot,
    pub tab: Tab,
    pub navigation_open: bool,
    pub page_transition: f32,
    pub navigation_transition: f32,
    pub hovered_navigation: Option<Tab>,
    pub navigation_highlights: [f32; 5],
    pub modal: Option<Modal>,
    pub modal_error: Option<String>,
    pub theme_mode: ThemeMode,
    pub system_dark: bool,
    pub high_contrast: bool,
    pub reduced_motion: bool,
    pub accent: Color,
    pub status: Option<(String, bool)>,
    pub selected_app: Option<String>,
    pub selected_social: Option<SocialSelection>,
    pub selected_tunnel: Option<(String, String)>,
    pub app_search: String,
    pub account_search: String,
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
    pub current_invite: Option<DeviceInvite>,
    pub exported_secret: Option<String>,
    pub sensitive_clipboard_hash: Option<[u8; 32]>,
    pub sensitive_clipboard_generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SocialSelection {
    Group(String),
    Person(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DestructiveAction {
    DeleteApp(String),
    DeleteGroup(String),
    DisconnectAccount(String),
    CloseTunnel(String, String),
    RevokeDevice(String),
}

#[derive(Clone, Debug)]
pub enum Message {
    CreateAccount,
    AccountCreated(Result<peeroxide::KeyPair, String>),
    AccountRestored(Result<peeroxide::KeyPair, String>),
    DeviceJoined(Result<peeroxide::KeyPair, String>),
    SwarmStarted(Result<Arc<net::Swarm>, String>),
    ServiceStarted(Result<service::ServiceRuntime, String>),
    RetryRuntime,
    Poll,
    PeerPoll,
    SystemAppearance(SystemAppearance),
    AnimationTick,
    NavigationHovered(Option<Tab>),
    TabChanged(Tab),
    ThemeChanged(ThemeMode),
    ToggleNavigation,
    OpenModal(Modal),
    CloseModal,
    PrimaryAction,
    AppSearchChanged(String),
    AccountSearchChanged(String),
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
    DeviceInviteCreated(Result<ProtocolDeviceInvite, String>),
    JoinDevice,
    RestoreAccount,
    RevealSecret,
    CopySecret,
    SecretClipboardExpiry {
        expected_hash: [u8; 32],
        generation: u64,
    },
    SecretClipboardContents {
        expected_hash: [u8; 32],
        generation: u64,
        current: Option<String>,
    },
    WindowCloseRequested(iced::window::Id),
    SensitiveClipboardShutdownContents {
        window: iced::window::Id,
        expected_hash: [u8; 32],
        generation: u64,
        current: Option<String>,
    },
    CopyPairingCapability(String),
    CopyText(String),
    SetConnectionPolicy(ConnectionPolicy),
    SetGroupRole(String, String, GroupRole),
    SetGroupMember(String, String, bool),
    SetResourceShare(String, String, String, bool),
    SetTunnelAccess(String, String, Target, bool),
    RequestDestructive(DestructiveAction),
    ConfirmDestructive,
    RespondConnection(String, bool),
    RespondDevicePairing(String, bool),
    Logout,
    LoggedOut(Result<(), String>),
    AsyncFinished(Result<String, String>),
}

async fn start_account_swarm(
    account: peeroxide::KeyPair,
    base_path: std::path::PathBuf,
) -> Result<Arc<net::Swarm>, String> {
    account::ensure_device_identity(&base_path)?;
    let account_public_key = account.public_key;
    let transport = account::load_device_identity(&base_path)?;
    let swarm = net::start_for_account(transport, account_public_key).await?;
    if swarm.local_public_key() != account_public_key {
        swarm.connect_account(account_public_key).await?;
    }
    Ok(swarm)
}

pub fn boot() -> (State, Task<Message>) {
    let appearance = mundy::Preferences::once_blocking(
        mundy::Interest::All,
        std::time::Duration::from_millis(150),
    )
    .map(system_appearance)
    .unwrap_or_else(default_system_appearance);
    let data_root = directories::BaseDirs::new()
        .map(|dirs| dirs.data_dir().join("centeral"))
        .unwrap_or_else(|| std::path::PathBuf::from("./data"));
    let (screen, public_key, keypair, account_error) = match account::load_keypair() {
        Ok(Some(keypair)) => (
            Screen::Dashboard,
            account::public_key_hex(&keypair),
            Some(keypair),
            None,
        ),
        Ok(None) => (Screen::Welcome, String::new(), None, None),
        Err(error) => (Screen::Welcome, String::new(), None, Some(error)),
    };
    let base_path = account_data_path(&data_root, &public_key);
    let snapshot = service::load_ui_snapshot(&base_path);
    let state = State {
        screen,
        public_key,
        base_path: base_path.clone(),
        data_root,
        ipc_port: None,
        service_runtime: None,
        service_starting: false,
        swarm: None,
        swarm_starting: keypair.is_some(),
        pending_operation: None,
        pending_destructive: None,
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
        navigation_open: false,
        page_transition: 1.0,
        navigation_transition: 1.0,
        hovered_navigation: None,
        navigation_highlights: [1.0, 0.0, 0.0, 0.0, 0.0],
        modal: None,
        modal_error: None,
        theme_mode: ThemeMode::System,
        system_dark: appearance.dark,
        high_contrast: appearance.high_contrast,
        reduced_motion: appearance.reduced_motion,
        accent: appearance.accent,
        status: account_error.map(|error| (format!("Account: {error}"), false)),
        app_search: String::new(),
        account_search: String::new(),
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
        exported_secret: None,
        sensitive_clipboard_hash: None,
        sensitive_clipboard_generation: 0,
    };

    let mut tasks = Vec::new();
    if let Some(keypair) = keypair {
        let swarm_base_path = base_path;
        tasks.push(Task::perform(
            start_account_swarm(keypair, swarm_base_path),
            Message::SwarmStarted,
        ));
    }
    (state, Task::batch(tasks))
}

pub fn update(state: &mut State, message: Message) -> Task<Message> {
    match message {
        Message::CreateAccount => {
            if state.pending_operation.is_some() {
                return Task::none();
            }
            state.pending_operation = Some("Creating account");
            state.status = None;
            Task::perform(
                async { account::create_account().map_err(|error| error.to_string()) },
                Message::AccountCreated,
            )
        }
        Message::AccountCreated(result) => match result {
            Ok(keypair) => {
                state.pending_operation = None;
                state.public_key = account::public_key_hex(&keypair);
                state.base_path = account_data_path(&state.data_root, &state.public_key);
                state.snapshot = service::load_ui_snapshot(&state.base_path);
                state.screen = Screen::Dashboard;
                state.status = Some(("Account created. Connecting provider…".into(), true));
                state.swarm_starting = true;
                let swarm_base_path = state.base_path.clone();
                Task::perform(
                    start_account_swarm(keypair, swarm_base_path),
                    Message::SwarmStarted,
                )
            }
            Err(error) => {
                state.pending_operation = None;
                state.status = Some((error, false));
                Task::none()
            }
        },
        Message::AccountRestored(result) => match result {
            Ok(keypair) => {
                state.pending_operation = None;
                let public_key = account::public_key_hex(&keypair);
                let base_path = account_data_path(&state.data_root, &public_key);
                state.public_key = public_key;
                state.base_path = base_path.clone();
                state.snapshot = service::load_ui_snapshot(&base_path);
                state.screen = Screen::Dashboard;
                state.modal = None;
                state.modal_error = None;
                state.restore_seed_input.clear();
                if let Err(error) = account::ensure_device_identity(&base_path) {
                    state.status = Some((
                        format!("Account restored, but peer identity setup failed: {error}"),
                        false,
                    ));
                    state.service_starting = true;
                    return Task::perform(service::start(base_path, None), Message::ServiceStarted);
                }
                state.status = Some(("Account restored. Connecting provider…".into(), true));
                state.swarm_starting = true;
                Task::perform(
                    start_account_swarm(keypair, base_path),
                    Message::SwarmStarted,
                )
            }
            Err(error) => {
                state.pending_operation = None;
                validation_error(state, &error)
            }
        },
        Message::DeviceJoined(result) => match result {
            Ok(keypair) => {
                state.pending_operation = None;
                discard_pairing_capability(&mut state.invite_code_input);
                state.public_key = account::public_key_hex(&keypair);
                state.base_path = account_data_path(&state.data_root, &state.public_key);
                state.snapshot = service::load_ui_snapshot(&state.base_path);
                state.screen = Screen::Dashboard;
                state.modal = None;
                state.modal_error = None;
                state.status = Some(("Device linked. Connecting provider…".into(), true));
                state.swarm_starting = true;
                let swarm_base_path = state.base_path.clone();
                Task::perform(
                    start_account_swarm(keypair, swarm_base_path),
                    Message::SwarmStarted,
                )
            }
            Err(error) => {
                state.pending_operation = None;
                validation_error(state, &error)
            }
        },
        Message::SwarmStarted(result) => match result {
            Ok(swarm) => {
                state.swarm_starting = false;
                state.swarm = Some(swarm.clone());
                state.peer_keys = swarm
                    .connected_keys()
                    .into_iter()
                    .map(hex::encode)
                    .collect();
                // A provider started without networking cannot be upgraded in-place.
                // Restart it once the swarm recovers so app traffic immediately gains
                // peer replication again.
                state.service_runtime = None;
                state.ipc_port = None;
                state.service_starting = true;
                state.status = Some(("Peer network ready. Starting local provider…".into(), true));
                Task::perform(
                    service::start(state.base_path.clone(), Some(swarm)),
                    Message::ServiceStarted,
                )
            }
            Err(error) => {
                state.swarm_starting = false;
                state.status = Some((format!("Peer network unavailable: {error}"), false));
                if state.service_runtime.is_none() && !state.service_starting {
                    state.service_starting = true;
                    Task::perform(
                        service::start(state.base_path.clone(), None),
                        Message::ServiceStarted,
                    )
                } else {
                    Task::none()
                }
            }
        },
        Message::ServiceStarted(result) => {
            state.service_starting = false;
            match result {
                Ok(runtime) => {
                    state.ipc_port = Some(runtime.port());
                    state.service_runtime = Some(runtime);
                    state.status = Some((
                        if state.swarm.is_some() {
                            "Centeral is ready".into()
                        } else {
                            "Local provider ready; peer network will keep retrying".into()
                        },
                        true,
                    ));
                    Task::none()
                }
                Err(error) => {
                    state.ipc_port = None;
                    state.service_runtime = None;
                    if state.swarm.take().is_some() {
                        state.peer_keys.clear();
                        state.service_starting = true;
                        state.status = Some((
                            format!(
                                "Peer-enabled provider failed: {error}. Restoring local provider…"
                            ),
                            false,
                        ));
                        Task::perform(
                            service::start(state.base_path.clone(), None),
                            Message::ServiceStarted,
                        )
                    } else {
                        state.status =
                            Some((format!("Local provider unavailable: {error}"), false));
                        Task::none()
                    }
                }
            }
        }
        Message::RetryRuntime => {
            if !matches!(state.screen, Screen::Dashboard) {
                return Task::none();
            }
            if state.swarm.is_none() && !state.swarm_starting && !state.service_starting {
                state.swarm_starting = true;
                state.status = Some(("Reconnecting peer network…".into(), true));
                let base_path = state.base_path.clone();
                return Task::perform(
                    async move {
                        let keypair = account::load_keypair()?
                            .ok_or_else(|| "account credential is not available".to_string())?;
                        start_account_swarm(keypair, base_path).await
                    },
                    Message::SwarmStarted,
                );
            }
            if state.service_runtime.is_none() && !state.service_starting {
                state.service_starting = true;
                state.status = Some(("Restarting local provider…".into(), true));
                return Task::perform(
                    service::start(state.base_path.clone(), state.swarm.clone()),
                    Message::ServiceStarted,
                );
            }
            Task::none()
        }
        Message::Poll => {
            state.snapshot = service::load_ui_snapshot(&state.base_path);
            if let Some(swarm) = &state.swarm {
                state.peer_keys = swarm
                    .connected_keys()
                    .into_iter()
                    .map(hex::encode)
                    .collect();
            } else {
                state.peer_keys.clear();
            }
            normalize_selections(state);
            Task::none()
        }
        Message::PeerPoll => {
            state.snapshot = service::load_ui_snapshot(&state.base_path);
            if let Some(swarm) = &state.swarm {
                state.peer_keys = swarm
                    .connected_keys()
                    .into_iter()
                    .map(hex::encode)
                    .collect();
            } else {
                state.peer_keys.clear();
            }
            normalize_selections(state);
            Task::none()
        }
        Message::SystemAppearance(appearance) => {
            state.system_dark = appearance.dark;
            state.high_contrast = appearance.high_contrast;
            state.reduced_motion = appearance.reduced_motion;
            state.accent = appearance.accent;
            if state.reduced_motion {
                state.page_transition = 1.0;
                state.navigation_transition = 1.0;
                sync_navigation_highlights(state);
            }
            Task::none()
        }
        Message::AnimationTick => {
            state.page_transition = (state.page_transition + 0.14).min(1.0);
            state.navigation_transition = (state.navigation_transition + 0.16).min(1.0);
            for tab in Tab::ALL {
                let target = if state.tab == tab || state.hovered_navigation == Some(tab) {
                    1.0
                } else {
                    0.0
                };
                let highlight = &mut state.navigation_highlights[tab.index()];
                *highlight += (target - *highlight) * 0.22;
                if (*highlight - target).abs() < 0.01 {
                    *highlight = target;
                }
            }
            Task::none()
        }
        Message::NavigationHovered(tab) => {
            state.hovered_navigation = tab;
            if state.reduced_motion {
                sync_navigation_highlights(state);
            }
            Task::none()
        }
        Message::TabChanged(tab) => {
            state.tab = tab;
            state.navigation_open = false;
            state.page_transition = if state.reduced_motion { 1.0 } else { 0.0 };
            if state.reduced_motion {
                sync_navigation_highlights(state);
            }
            Task::none()
        }
        Message::ThemeChanged(mode) => {
            state.theme_mode = mode;
            Task::none()
        }
        Message::ToggleNavigation => {
            state.navigation_open = !state.navigation_open;
            if state.navigation_open {
                state.navigation_transition = if state.reduced_motion { 1.0 } else { 0.0 };
            }
            Task::none()
        }
        Message::OpenModal(modal) => {
            if state.pending_operation.is_some() {
                return Task::none();
            }
            if modal == Modal::AddDevice {
                state.current_invite = None;
            }
            if modal == Modal::JoinDevice {
                discard_pairing_capability(&mut state.invite_code_input);
            }
            if modal == Modal::RestoreAccount {
                state.restore_seed_input.clear();
            }
            if modal == Modal::ExportSecret {
                state.exported_secret = None;
            }
            state.modal_error = None;
            state.modal = Some(modal);
            Task::none()
        }
        Message::CloseModal => {
            state.modal = None;
            state.modal_error = None;
            state.pending_destructive = None;
            state.current_invite = None;
            discard_pairing_capability(&mut state.invite_code_input);
            state.restore_seed_input.clear();
            state.exported_secret = None;
            Task::none()
        }
        Message::PrimaryAction => {
            if state.pending_operation.is_some() {
                return Task::none();
            }
            match state.tab {
                Tab::Overview | Tab::Apps => {}
                Tab::People => return update(state, Message::OpenModal(Modal::Connect)),
                Tab::Tunnels => return update(state, Message::OpenModal(Modal::ExposeTunnel)),
                Tab::Account => return update(state, Message::OpenModal(Modal::AddDevice)),
            }
            Task::none()
        }
        Message::AppSearchChanged(value) => {
            state.app_search = value;
            Task::none()
        }
        Message::AccountSearchChanged(value) => {
            state.account_search = value;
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
        Message::PeerKeyChanged(value) => modal_input(state, InputField::PeerKey, value),
        Message::PeerNameChanged(value) => modal_input(state, InputField::PeerName, value),
        Message::GroupNameChanged(value) => modal_input(state, InputField::GroupName, value),
        Message::TunnelNameChanged(value) => modal_input(state, InputField::TunnelName, value),
        Message::TunnelHostChanged(value) => modal_input(state, InputField::TunnelHost, value),
        Message::TunnelPortChanged(value) => modal_input(state, InputField::TunnelPort, value),
        Message::DeviceNameChanged(value) => modal_input(state, InputField::DeviceName, value),
        Message::InviteCodeChanged(value) => modal_input(state, InputField::InviteCode, value),
        Message::RestoreSeedChanged(value) => modal_input(state, InputField::RestoreSeed, value),
        Message::CycleTunnelTransport => {
            state.tunnel_transport = match state.tunnel_transport {
                TunnelTransport::Tcp => TunnelTransport::Udp,
                TunnelTransport::Udp => TunnelTransport::Tcp,
            };
            Task::none()
        }
        Message::ConnectAccount => {
            let public_key = state.peer_key_input.trim().to_string();
            let name = optional_name(&state.peer_name_input, "Peer");
            if public_key.is_empty() {
                return validation_error(state, "A public key is required");
            }
            begin_management_operation(
                state,
                "Sending connection request",
                Task::perform(connect_account(public_key, name), Message::AsyncFinished),
            )
        }
        Message::CreateGroup => {
            let name = optional_name(&state.group_name_input, "Group");
            begin_management_operation(
                state,
                "Creating group",
                Task::perform(create_group(name), Message::AsyncFinished),
            )
        }
        Message::ExposeTunnel => {
            let name = optional_name(&state.tunnel_name_input, "Service");
            let host = state.tunnel_host_input.trim().to_string();
            let Ok(port) = state.tunnel_port_input.trim().parse::<u16>() else {
                return validation_error(state, "Port must be between 1 and 65535");
            };
            if host.is_empty() {
                return validation_error(state, "Target host is required");
            }
            let transport = state.tunnel_transport;
            begin_management_operation(
                state,
                "Exposing service",
                Task::perform(
                    expose_tunnel(name, host, port, transport),
                    Message::AsyncFinished,
                ),
            )
        }
        Message::CreateDeviceInvite => {
            if !peer_network_ready(state) {
                return validation_error(
                    state,
                    "Peer networking must be online before creating a device invite",
                );
            }
            state.pending_operation = Some("Creating device invite");
            state.modal_error = None;
            Task::perform(create_device_invite(), Message::DeviceInviteCreated)
        }
        Message::DeviceInviteCreated(result) => {
            state.pending_operation = None;
            if state.modal != Some(Modal::AddDevice) {
                return Task::none();
            }
            match result.and_then(DeviceInvite::from_protocol) {
                Ok(invite) => {
                    state.modal_error = None;
                    state.current_invite = Some(invite);
                }
                Err(error) => state.modal_error = Some(error),
            }
            Task::none()
        }
        Message::JoinDevice => {
            if state.pending_operation.is_some() {
                return Task::none();
            }
            let code = state.invite_code_input.trim().to_string();
            let name = optional_name(&state.device_name_input, "Device");
            if code.is_empty() {
                return validation_error(state, "Pairing code is required");
            }
            state.pending_operation = Some("Linking device");
            Task::perform(
                join_device(code, name, state.data_root.clone()),
                Message::DeviceJoined,
            )
        }
        Message::RestoreAccount => {
            if state.pending_operation.is_some() {
                return Task::none();
            }
            let seed = state.restore_seed_input.trim().to_string();
            state.pending_operation = Some("Restoring account");
            Task::perform(
                async move { account::restore_from_seed_hex(&seed) },
                Message::AccountRestored,
            )
        }
        Message::RevealSecret => {
            match account::export_seed_hex() {
                Ok(secret) => {
                    state.exported_secret = Some(secret);
                    state.modal_error = None;
                }
                Err(error) => state.modal_error = Some(error),
            }
            Task::none()
        }
        Message::CopySecret => {
            let Some(secret) = state.exported_secret.clone() else {
                return Task::none();
            };
            state.status = Some((
                "Recovery key copied; clipboard will clear in one minute".into(),
                true,
            ));
            let expected_hash = secret_hash(&secret);
            let generation = state.sensitive_clipboard_generation.wrapping_add(1);
            state.sensitive_clipboard_generation = generation;
            state.sensitive_clipboard_hash = Some(expected_hash);
            Task::batch([
                iced::clipboard::write(secret),
                Task::perform(
                    async move {
                        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                        (expected_hash, generation)
                    },
                    |(expected_hash, generation)| Message::SecretClipboardExpiry {
                        expected_hash,
                        generation,
                    },
                ),
            ])
        }
        Message::SecretClipboardExpiry {
            expected_hash,
            generation,
        } => {
            if !sensitive_clipboard_is_current(
                state.sensitive_clipboard_hash,
                state.sensitive_clipboard_generation,
                &expected_hash,
                generation,
            ) {
                return Task::none();
            }
            iced::clipboard::read().map(move |current| Message::SecretClipboardContents {
                expected_hash,
                generation,
                current,
            })
        }
        Message::SecretClipboardContents {
            expected_hash,
            generation,
            current,
        } => {
            if !sensitive_clipboard_is_current(
                state.sensitive_clipboard_hash,
                state.sensitive_clipboard_generation,
                &expected_hash,
                generation,
            ) {
                return Task::none();
            }
            state.sensitive_clipboard_hash = None;
            if clipboard_still_contains_secret(current.as_deref(), &expected_hash) {
                iced::clipboard::write(String::new())
            } else {
                Task::none()
            }
        }
        Message::WindowCloseRequested(window) => close_after_sensitive_clipboard_cleanup(
            window,
            state
                .sensitive_clipboard_hash
                .map(|hash| (hash, state.sensitive_clipboard_generation)),
        ),
        Message::SensitiveClipboardShutdownContents {
            window,
            expected_hash,
            generation,
            current,
        } => {
            if !sensitive_clipboard_is_current(
                state.sensitive_clipboard_hash,
                state.sensitive_clipboard_generation,
                &expected_hash,
                generation,
            ) {
                return close_after_sensitive_clipboard_cleanup(
                    window,
                    state
                        .sensitive_clipboard_hash
                        .map(|hash| (hash, state.sensitive_clipboard_generation)),
                );
            }
            state.sensitive_clipboard_hash = None;
            let close = iced::window::close(window);
            if clipboard_still_contains_secret(current.as_deref(), &expected_hash) {
                iced::clipboard::write(String::new()).chain(close)
            } else {
                close
            }
        }
        Message::CopyPairingCapability(value) => {
            state.status = Some((
                "Pairing capability copied; clipboard will clear in one minute".into(),
                true,
            ));
            let expected_hash = secret_hash(&value);
            let generation = state.sensitive_clipboard_generation.wrapping_add(1);
            state.sensitive_clipboard_generation = generation;
            state.sensitive_clipboard_hash = Some(expected_hash);
            Task::batch([
                iced::clipboard::write(value),
                Task::perform(
                    async move {
                        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                        (expected_hash, generation)
                    },
                    |(expected_hash, generation)| Message::SecretClipboardExpiry {
                        expected_hash,
                        generation,
                    },
                ),
            ])
        }
        Message::CopyText(value) => {
            state.status = Some(("Copied to clipboard".into(), true));
            iced::clipboard::write(value)
        }
        Message::SetConnectionPolicy(policy) => begin_management_operation(
            state,
            "Updating connection policy",
            Task::perform(set_connection_policy(policy), Message::AsyncFinished),
        ),
        Message::SetGroupRole(group_id, public_key, role) => begin_management_operation(
            state,
            "Updating group role",
            Task::perform(
                set_group_role(group_id, public_key, role),
                Message::AsyncFinished,
            ),
        ),
        Message::SetGroupMember(group_id, public_key, add) => begin_management_operation(
            state,
            "Updating group membership",
            Task::perform(
                set_group_member(group_id, public_key, add),
                Message::AsyncFinished,
            ),
        ),
        Message::SetResourceShare(app_id, resource_id, group_id, share) => {
            begin_management_operation(
                state,
                "Updating resource access",
                Task::perform(
                    set_resource_share(app_id, resource_id, group_id, share),
                    Message::AsyncFinished,
                ),
            )
        }
        Message::SetTunnelAccess(owner_app, tunnel_id, target, allowed) => {
            begin_management_operation(
                state,
                "Updating tunnel access",
                Task::perform(
                    set_tunnel_access(owner_app, tunnel_id, target, allowed),
                    Message::AsyncFinished,
                ),
            )
        }
        Message::RequestDestructive(action) => {
            if state.pending_operation.is_some() {
                return Task::none();
            }
            state.pending_destructive = Some(action);
            state.modal_error = None;
            state.modal = Some(Modal::ConfirmDestructive);
            Task::none()
        }
        Message::ConfirmDestructive => {
            let Some(action) = state.pending_destructive.take() else {
                state.modal = None;
                return Task::none();
            };
            state.modal = None;
            let (label, task) = match action {
                DestructiveAction::DeleteApp(app_id) => (
                    "Removing app",
                    Task::perform(delete_app(app_id), Message::AsyncFinished),
                ),
                DestructiveAction::DeleteGroup(group_id) => (
                    "Deleting group",
                    Task::perform(delete_group(group_id), Message::AsyncFinished),
                ),
                DestructiveAction::DisconnectAccount(public_key) => (
                    "Removing connection",
                    Task::perform(disconnect_account(public_key), Message::AsyncFinished),
                ),
                DestructiveAction::CloseTunnel(owner_app, tunnel_id) => (
                    "Closing tunnel",
                    Task::perform(close_tunnel(owner_app, tunnel_id), Message::AsyncFinished),
                ),
                DestructiveAction::RevokeDevice(device_id) => (
                    "Revoking device",
                    Task::perform(revoke_device(device_id), Message::AsyncFinished),
                ),
            };
            begin_management_operation(state, label, task)
        }
        Message::RespondConnection(request_id, accept) => begin_management_operation(
            state,
            "Responding to connection request",
            Task::perform(
                respond_connection(request_id, accept),
                Message::AsyncFinished,
            ),
        ),
        Message::RespondDevicePairing(request_id, accept) => begin_management_operation(
            state,
            "Responding to device request",
            Task::perform(
                respond_device_pairing(request_id, accept),
                Message::AsyncFinished,
            ),
        ),
        Message::Logout => {
            if state.pending_operation.is_some() {
                return Task::none();
            }
            state.pending_operation = Some("Logging out");
            Task::perform(async { account::logout() }, Message::LoggedOut)
        }
        Message::LoggedOut(result) => match result {
            Ok(()) => {
                state.modal = None;
                state.modal_error = None;
                state.service_runtime = None;
                state.service_starting = false;
                state.swarm = None;
                state.swarm_starting = false;
                state.pending_operation = None;
                state.pending_destructive = None;
                state.ipc_port = None;
                state.peer_keys.clear();
                state.public_key.clear();
                state.base_path = account_data_path(&state.data_root, "");
                state.snapshot = service::load_ui_snapshot(&state.base_path);
                state.screen = Screen::Welcome;
                state.status = None;
                Task::none()
            }
            Err(error) => {
                state.pending_operation = None;
                state.modal_error = Some(error);
                Task::none()
            }
        },
        Message::AsyncFinished(result) => {
            state.pending_operation = None;
            match result {
                Ok(message) => {
                    state.modal_error = None;
                    state.modal = None;
                    state.status = Some((message, true));
                    state.snapshot = service::load_ui_snapshot(&state.base_path);
                    state.peer_key_input.clear();
                    state.peer_name_input.clear();
                    state.group_name_input.clear();
                    state.tunnel_name_input.clear();
                    state.tunnel_port_input.clear();
                    state.invite_code_input.clear();
                }
                Err(error) => {
                    if state.modal.is_some() {
                        state.modal_error = Some(error);
                    } else {
                        state.status = Some((error, false));
                    }
                }
            }
            Task::none()
        }
    }
}

fn account_data_path(root: &std::path::Path, public_key: &str) -> std::path::PathBuf {
    let account = if public_key.is_empty() {
        "signed-out"
    } else {
        public_key
    };
    root.join("accounts").join(account)
}

enum InputField {
    PeerKey,
    PeerName,
    GroupName,
    TunnelName,
    TunnelHost,
    TunnelPort,
    DeviceName,
    InviteCode,
    RestoreSeed,
}

fn modal_input(state: &mut State, field: InputField, value: String) -> Task<Message> {
    state.modal_error = None;
    match field {
        InputField::PeerKey => state.peer_key_input = value,
        InputField::PeerName => state.peer_name_input = value,
        InputField::GroupName => state.group_name_input = value,
        InputField::TunnelName => state.tunnel_name_input = value,
        InputField::TunnelHost => state.tunnel_host_input = value,
        InputField::TunnelPort => state.tunnel_port_input = value,
        InputField::DeviceName => state.device_name_input = value,
        InputField::InviteCode => state.invite_code_input = value,
        InputField::RestoreSeed => state.restore_seed_input = value,
    }
    Task::none()
}

fn validation_error(state: &mut State, message: &str) -> Task<Message> {
    if state.modal.is_some() {
        state.modal_error = Some(message.into());
    } else {
        state.status = Some((message.into(), false));
    }
    Task::none()
}

fn begin_management_operation(
    state: &mut State,
    label: &'static str,
    task: Task<Message>,
) -> Task<Message> {
    if state.pending_operation.is_some() {
        return Task::none();
    }
    if state.service_runtime.is_none() {
        return validation_error(
            state,
            "The local provider is still starting. Try again in a moment.",
        );
    }
    state.pending_operation = Some(label);
    state.modal_error = None;
    task
}

fn optional_name(value: &str, prefix: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        format!(
            "{prefix} {}",
            hex::encode(rand::random::<[u8; 2]>()).to_uppercase()
        )
    } else {
        value.into()
    }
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

async fn create_device_invite() -> Result<ProtocolDeviceInvite, String> {
    management_client()
        .await?
        .create_device_invite(std::time::Duration::from_secs(15 * 60))
        .await
        .map_err(|error| error.to_string())
}

async fn join_device(
    payload: String,
    name: String,
    data_root: std::path::PathBuf,
) -> Result<peeroxide::KeyPair, String> {
    let name = if name.trim().is_empty() {
        std::env::var("HOSTNAME").unwrap_or_else(|_| "Desktop".into())
    } else {
        name
    };
    service::join_device_over_network(&payload, &name, std::env::consts::OS, &data_root).await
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

async fn respond_connection(request_id: String, accept: bool) -> Result<String, String> {
    management_client()
        .await?
        .respond_to_connection(&request_id, accept)
        .await
        .map_err(|error| error.to_string())?;
    Ok(if accept {
        "Connection accepted"
    } else {
        "Request declined"
    }
    .into())
}

async fn respond_device_pairing(request_id: String, accept: bool) -> Result<String, String> {
    management_client()
        .await?
        .respond_to_device_pairing(&request_id, accept)
        .await
        .map_err(|error| error.to_string())?;
    Ok(if accept {
        "Device approved"
    } else {
        "Device request declined"
    }
    .into())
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
    let ready_for_account_action = state.pending_operation.is_none();
    let mut content = column![
        mark,
        text("Centeral").size(34),
        text("Connect your apps, files, and devices privately.")
            .size(15)
            .style(muted_text_style),
        Space::new().height(16),
        button("Create account")
            .style(primary_button_style)
            .padding([11, 24])
            .on_press_maybe(ready_for_account_action.then_some(Message::CreateAccount)),
        button("Restore from secret key")
            .style(subtle_button_style)
            .padding([10, 20])
            .on_press_maybe(
                ready_for_account_action.then_some(Message::OpenModal(Modal::RestoreAccount))
            ),
        button("Connect to an existing device")
            .style(button::text)
            .padding([10, 20])
            .on_press_maybe(
                ready_for_account_action.then_some(Message::OpenModal(Modal::JoinDevice))
            ),
    ]
    .spacing(12)
    .align_x(alignment::Horizontal::Center);
    if let Some(label) = state.pending_operation {
        content = content.push(
            row![
                text("●").size(10).style(text::secondary),
                text(label).size(12)
            ]
            .spacing(8)
            .align_y(alignment::Vertical::Center),
        );
    }
    let content = if let Some((message, success)) = &state.status {
        content.push(
            container(text(message).size(12).style(if *success {
                muted_text_style
            } else {
                text::danger
            }))
            .padding([10, 12])
            .style(move |theme: &Theme| toast_style(theme, *success)),
        )
    } else {
        content
    };
    let base = container(content)
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(24)
        .center_x(Length::Fill)
        .center_y(Length::Fill);
    with_modal(state, base.into())
}

fn view_dashboard(state: &State) -> Element<'_, Message> {
    with_modal(
        state,
        responsive(move |size| view_shell(state, size.width < 680.0)).into(),
    )
}

fn view_shell(state: &State, compact: bool) -> Element<'_, Message> {
    let workspace = column![
        if compact {
            view_topbar(state, true)
        } else {
            Space::new().height(0).into()
        },
        container(column![view_page_header(state), view_page(state, compact)].spacing(8))
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(if compact { 8 } else { 12 }),
    ]
    .spacing(0)
    .width(Length::Fill)
    .height(Length::Fill);
    let base: Element<'_, Message> = if compact {
        container(workspace)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    } else {
        row![view_sidebar(state), workspace]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    };
    if compact && state.navigation_open {
        let scrim = mouse_area(
            container(Space::new())
                .width(Length::Fill)
                .height(Length::Fill)
                .style(modal_overlay_style),
        )
        .on_press(Message::ToggleNavigation);
        let progress = ease_out(state.navigation_transition);
        let panel = container(view_navigation_panel(state))
            .width(240.0 + 40.0 * progress)
            .height(Length::Fill)
            .padding(16)
            .style(sidebar_style);
        stack![base, scrim, panel].into()
    } else {
        base
    }
}

fn view_topbar(state: &State, compact: bool) -> Element<'_, Message> {
    let identity = short_key(if state.public_key.is_empty() {
        &state.snapshot.local_public_key
    } else {
        &state.public_key
    });
    let account = button(
        row![
            if compact {
                text("").size(1)
            } else {
                text(identity).size(12).style(muted_text_style)
            },
            circle_label(initials(&state.public_key), 28.0)
        ]
        .spacing(if compact { 0 } else { 9 })
        .align_y(alignment::Vertical::Center),
    )
    .style(move |theme, status| account_button_style(theme, status, state.tab == Tab::Account))
    .padding([4, 8])
    .on_press(Message::TabChanged(Tab::Account));
    let brand: Element<'_, Message> = if compact {
        button(row![logo_mark(state.accent, 28.0), text("Centeral").size(17)].spacing(10))
            .style(button::text)
            .padding(4)
            .on_press(Message::ToggleNavigation)
            .into()
    } else {
        row![logo_mark(state.accent, 28.0), text("Centeral").size(17)]
            .spacing(10)
            .align_y(alignment::Vertical::Center)
            .into()
    };
    let edges = row![brand, Space::new().width(Length::Fill), account]
        .spacing(10)
        .align_y(alignment::Vertical::Center);
    container(edges)
        .width(Length::Fill)
        .padding([10, 16])
        .style(topbar_style)
        .into()
}

fn view_sidebar(state: &State) -> Element<'_, Message> {
    let mut navigation = column![
        row![logo_mark(state.accent, 30.0), text("Centeral").size(15)]
            .spacing(8)
            .align_y(alignment::Vertical::Center),
        Space::new().height(8),
    ]
    .spacing(5);
    for (tab, label) in [
        (Tab::Overview, "Overview"),
        (Tab::Apps, "Apps"),
        (Tab::People, "People"),
        (Tab::Tunnels, "Tunnels"),
    ] {
        navigation = navigation.push(navigation_button(state, tab, label));
    }
    navigation = navigation
        .push(Space::new().height(Length::Fill))
        .push(navigation_button(state, Tab::Account, "Account"));
    container(navigation)
        .width(220)
        .height(Length::Fill)
        .padding([10, 6])
        .style(sidebar_style)
        .into()
}

fn navigation_button<'a>(state: &State, tab: Tab, label: &'a str) -> Element<'a, Message> {
    let selected = tab == state.tab;
    let highlight = state.navigation_highlights[tab.index()];
    let control = button(
        row![
            container(tab_icon(tab, highlight)).width(22).center_x(22),
            text(label).size(13)
        ]
        .spacing(8)
        .align_y(alignment::Vertical::Center),
    )
    .style(move |theme, status| {
        animated_navigation_button_style(theme, status, highlight, selected)
    })
    .padding([8, 9])
    .width(Length::Fill)
    .on_press(Message::TabChanged(tab));
    mouse_area(control)
        .on_enter(Message::NavigationHovered(Some(tab)))
        .on_exit(Message::NavigationHovered(None))
        .into()
}

fn tab_icon(tab: Tab, highlight: f32) -> Element<'static, Message> {
    static OVERVIEW: OnceLock<svg::Handle> = OnceLock::new();
    static APPS: OnceLock<svg::Handle> = OnceLock::new();
    static PEOPLE: OnceLock<svg::Handle> = OnceLock::new();
    static TUNNELS: OnceLock<svg::Handle> = OnceLock::new();
    static ACCOUNT: OnceLock<svg::Handle> = OnceLock::new();
    let (slot, source): (&OnceLock<svg::Handle>, &'static [u8]) = match tab {
        Tab::Overview => (&OVERVIEW, br#"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 24 24'><path fill='none' stroke='black' stroke-width='1.8' stroke-linecap='round' stroke-linejoin='round' d='M3.5 10.5 12 3.5l8.5 7v9h-6v-5h-5v5h-6z'/></svg>"#),
        Tab::Apps => (&APPS, br#"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 24 24'><g fill='none' stroke='black' stroke-width='1.8'><rect x='3.5' y='3.5' width='6.5' height='6.5' rx='1.2'/><rect x='14' y='3.5' width='6.5' height='6.5' rx='1.2'/><rect x='3.5' y='14' width='6.5' height='6.5' rx='1.2'/><rect x='14' y='14' width='6.5' height='6.5' rx='1.2'/></g></svg>"#),
        Tab::People => (&PEOPLE, br#"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 24 24'><g fill='none' stroke='black' stroke-width='1.8' stroke-linecap='round'><circle cx='9' cy='8' r='3.2'/><path d='M3.5 19.5c.4-4 2.4-6 5.5-6s5.1 2 5.5 6'/><circle cx='17.3' cy='9.2' r='2.3'/><path d='M15.7 14.2c2.8-.4 4.5 1.2 4.8 4.1'/></g></svg>"#),
        Tab::Tunnels => (&TUNNELS, br#"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 24 24'><g fill='none' stroke='black' stroke-width='1.8' stroke-linecap='round' stroke-linejoin='round'><path d='M4 8h13'/><path d='m14 4 4 4-4 4'/><path d='M20 16H7'/><path d='m10 12-4 4 4 4'/></g></svg>"#),
        Tab::Account => (&ACCOUNT, br#"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 24 24'><g fill='none' stroke='black' stroke-width='1.8'><circle cx='12' cy='8' r='3.5'/><path stroke-linecap='round' d='M5 20c.5-4.5 2.8-6.8 7-6.8s6.5 2.3 7 6.8'/></g></svg>"#),
    };
    let handle = slot
        .get_or_init(|| svg::Handle::from_memory(source))
        .clone();
    svg(handle)
        .width(16)
        .height(16)
        .style(move |theme, _| {
            let tones = ui_tones(theme);
            svg::Style {
                color: Some(mix_color(
                    tones.muted,
                    tones.text,
                    highlight.clamp(0.0, 1.0),
                )),
            }
        })
        .into()
}

fn view_page_header(state: &State) -> Element<'_, Message> {
    let title = match state.tab {
        Tab::Overview => "Overview",
        Tab::Apps => "Apps",
        Tab::People => "People",
        Tab::Tunnels => "Tunnels",
        Tab::Account => "Account",
    };
    let action: Element<'_, Message> = if let Some(label) = primary_action_label(state.tab) {
        button(label)
            .style(primary_button_style)
            .padding([9, 13])
            .on_press(Message::PrimaryAction)
            .into()
    } else {
        Space::new().width(0).into()
    };
    row![
        text(title).size(18),
        Space::new().width(Length::Fill),
        action
    ]
    .align_y(alignment::Vertical::Center)
    .into()
}

fn view_navigation_panel(state: &State) -> Element<'_, Message> {
    let mut items = column![
        row![logo_mark(state.accent, 28.0), text("Centeral").size(17)]
            .spacing(10)
            .align_y(alignment::Vertical::Center),
        Space::new().height(12),
    ]
    .spacing(4);
    for (tab, label) in [
        (Tab::Overview, "Overview"),
        (Tab::Apps, "Apps"),
        (Tab::People, "People"),
        (Tab::Tunnels, "Tunnels"),
        (Tab::Account, "Account"),
    ] {
        items = items.push(navigation_button(state, tab, label));
    }
    items.into()
}

fn primary_action_label(tab: Tab) -> Option<&'static str> {
    match tab {
        Tab::Overview | Tab::Apps => None,
        Tab::People => Some("Connect"),
        Tab::Tunnels => Some("Expose Service"),
        Tab::Account => Some("Add Device"),
    }
}

fn view_page(state: &State, compact: bool) -> Element<'_, Message> {
    let body = match state.tab {
        Tab::Overview => view_overview(state, compact),
        Tab::Apps => view_apps(state, compact),
        Tab::People => view_people(state, compact),
        Tab::Tunnels => view_tunnels(state, compact),
        Tab::Account => view_account(state, compact),
    };
    let progress = ease_out(state.page_transition);
    let mut page = column![]
        .spacing(12)
        .padding([18.0 + 8.0 * (1.0 - progress), 0.0]);
    if let Some(health) = runtime_health_banner(state) {
        page = page.push(health);
    }
    if let Some(label) = state.pending_operation {
        page = page.push(
            container(
                row![
                    text("●").size(10).style(text::secondary),
                    text(label).size(12)
                ]
                .spacing(8)
                .align_y(alignment::Vertical::Center),
            )
            .padding([8, 12])
            .style(surface_style),
        );
    }
    page = page.push(body);
    if let Some((message, success)) = &state.status {
        page = page.push(
            container(text(message).size(12).style(if *success {
                muted_text_style
            } else {
                text::danger
            }))
            .padding([10, 12])
            .style(move |theme: &Theme| toast_style(theme, *success)),
        );
    }
    scrollable(page).height(Length::Fill).into()
}

fn runtime_component_status(ready: bool, starting: bool) -> &'static str {
    if ready {
        "Ready"
    } else if starting {
        "Starting"
    } else {
        "Offline"
    }
}

fn runtime_health_banner(state: &State) -> Option<Element<'_, Message>> {
    let (title, detail) = match (
        state.swarm.is_some(),
        state.service_runtime.is_some(),
        state.swarm_starting,
        state.service_starting,
    ) {
        (true, true, _, _) => return None,
        (false, true, true, _) => (
            "Peer network reconnecting",
            "Local apps remain available while peer synchronization reconnects.",
        ),
        (false, true, false, _) => (
            "Peer network offline",
            "Local apps remain available. Centeral will keep retrying peer synchronization.",
        ),
        (true, false, _, true) => (
            "Local provider starting",
            "Peer networking is ready. App access will resume when the local provider is listening.",
        ),
        (true, false, _, false) => (
            "Local provider unavailable",
            "Apps cannot reach Centeral until the local provider is restarted.",
        ),
        (false, false, true, _) | (false, false, _, true) => (
            "Centeral is starting",
            "Restoring the local provider and peer network.",
        ),
        (false, false, false, false) => (
            "Centeral is offline",
            "The local provider and peer network are unavailable. Retry now or check the status message below.",
        ),
    };
    Some(
        container(
            row![
                column![
                    text(title).size(13),
                    text(detail).size(11).style(muted_text_style)
                ]
                .spacing(3)
                .width(Length::Fill),
                button("Retry now")
                    .style(subtle_button_style)
                    .padding([7, 10])
                    .on_press_maybe(
                        (!state.swarm_starting && !state.service_starting)
                            .then_some(Message::RetryRuntime)
                    ),
            ]
            .spacing(14)
            .align_y(alignment::Vertical::Center),
        )
        .padding([11, 12])
        .width(Length::Fill)
        .style(runtime_banner_style)
        .into(),
    )
}

fn view_overview(state: &State, compact: bool) -> Element<'_, Message> {
    let stats_content: Element<'_, Message> = if compact {
        column![
            row![
                stat("Apps", state.snapshot.apps.len()),
                stat("Groups", state.snapshot.groups.len())
            ]
            .spacing(0),
            row![
                stat("Connections", connected_count(state)),
                stat("Tunnels", state.snapshot.tunnels.len())
            ]
            .spacing(0),
        ]
        .spacing(0)
        .into()
    } else {
        row![
            stat("Apps", state.snapshot.apps.len()),
            stat("Groups", state.snapshot.groups.len()),
            stat("Connections", connected_count(state)),
            stat("Tunnels", state.snapshot.tunnels.len()),
        ]
        .spacing(0)
        .into()
    };
    let stats = container(stats_content)
        .width(Length::Fill)
        .style(elevated_surface_style);
    let connectivity = column![
        section_label("Connection"),
        key_value_row(
            "HyperDHT",
            runtime_component_status(state.swarm.is_some(), state.swarm_starting),
            false,
        ),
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
        section_label("Provider"),
        key_value_row(
            "IPC endpoint",
            state.ipc_port.map_or_else(
                || runtime_component_status(false, state.service_starting).into(),
                |port| format!("127.0.0.1:{port}"),
            ),
            false,
        ),
        key_value_row(
            "Registered apps",
            state.snapshot.apps.len().to_string(),
            false
        ),
        key_value_row(
            "Managed resources",
            state.snapshot.resources.len().to_string(),
            false
        ),
    ]
    .spacing(0);
    let middle: Element<'_, Message> = if compact {
        column![
            container(connectivity)
                .padding(16)
                .style(elevated_surface_style),
            container(provider)
                .padding(16)
                .style(elevated_surface_style)
        ]
        .spacing(10)
        .into()
    } else {
        row![
            container(connectivity)
                .width(Length::Fill)
                .padding(16)
                .style(elevated_surface_style),
            container(provider)
                .width(Length::Fill)
                .padding(16)
                .style(elevated_surface_style)
        ]
        .spacing(10)
        .align_y(alignment::Vertical::Top)
        .into()
    };
    column![stats, middle].spacing(10).into()
}

fn view_apps(state: &State, compact: bool) -> Element<'_, Message> {
    let drives = state
        .snapshot
        .resources
        .iter()
        .filter(|resource| resource.kind == ResourceKind::Hyperdrive)
        .collect::<Vec<_>>();
    let mut drive_list = column![
        text(format!("HYPERDRIVES · {}", drives.len()))
            .size(11)
            .style(muted_text_style)
    ]
    .spacing(2);
    for drive in drives {
        drive_list = drive_list.push(
            row![
                circle_label("HD".into(), 32.0),
                column![
                    text(&drive.display_name).size(13),
                    text(format!(
                        "{} · {}",
                        drive.key.app_id,
                        short_key(&drive.public_key)
                    ))
                    .size(11)
                    .style(muted_text_style),
                ]
                .spacing(2),
            ]
            .spacing(10)
            .padding([8, 0])
            .align_y(alignment::Vertical::Center),
        );
    }
    let search = text_input("Search apps…", &state.app_search)
        .style(text_input_style)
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
    column![
        drive_list,
        rule::horizontal(1),
        split_layout(list.into(), detail, compact)
    ]
    .spacing(16)
    .into()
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
                    .style(muted_text_style),
                ]
                .spacing(2)
                .width(Length::Fill),
            ]
            .spacing(12)
            .padding([10, 0])
            .align_y(alignment::Vertical::Center),
        );
    }
    let mut shared = column![section_label("Sharing")].spacing(6);
    if resources.is_empty() {
        shared = shared.push(empty("No resources."));
    } else {
        let device_count = state
            .snapshot
            .devices
            .iter()
            .filter(|device| !device.revoked)
            .count();
        shared = shared.push(implicit_access_row(
            "Your devices".into(),
            format!("{device_count} linked"),
        ));
        for resource in &resources {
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
                    state.pending_operation.is_none(),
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
                .on_press(Message::RequestDestructive(DestructiveAction::DeleteApp(
                    app.id.clone()
                ))),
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
            .map_or_else(
                || empty("Select a person or group."),
                |person| person_detail(state, person),
            ),
        None => empty("Select a person or group."),
    };
    split_layout(list.into(), detail, compact)
}

fn group_detail<'a>(state: &'a State, group: &'a GroupRecord) -> Element<'a, Message> {
    let mut members = column![section_label("Members")].spacing(0);
    for member in &group.members {
        let is_local = member.public_key == state.snapshot.local_public_key;
        let mut roles = row![
            role_button(
                group,
                member,
                GroupRole::Admin,
                "Admin",
                is_local || state.pending_operation.is_some()
            ),
            role_button(
                group,
                member,
                GroupRole::Member,
                "Member",
                is_local || state.pending_operation.is_some()
            ),
            role_button(
                group,
                member,
                GroupRole::Spectator,
                "Spectator",
                is_local || state.pending_operation.is_some()
            ),
        ]
        .spacing(2);
        if !is_local {
            roles = roles.push(
                button("Remove")
                    .style(button::text)
                    .padding([6, 9])
                    .on_press_maybe(state.pending_operation.is_none().then(|| {
                        Message::SetGroupMember(group.id.clone(), member.public_key.clone(), false)
                    })),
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
                    .style(muted_text_style),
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
                button("Add").style(button::text).on_press_maybe(
                    state
                        .pending_operation
                        .is_none()
                        .then(|| Message::SetGroupMember(
                            group.id.clone(),
                            person.public_key.clone(),
                            true
                        ))
                )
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
        button("Delete group").style(button::danger).on_press_maybe(
            state
                .pending_operation
                .is_none()
                .then(
                    || Message::RequestDestructive(DestructiveAction::DeleteGroup(
                        group.id.clone()
                    ))
                )
        )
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
            selected_button_style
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

fn person_detail<'a>(
    state: &'a State,
    person: &'a centeral_sdk::protocol::AccountRecord,
) -> Element<'a, Message> {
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
            .on_press_maybe(state.pending_operation.is_none().then(
                || Message::RequestDestructive(DestructiveAction::DisconnectAccount(
                    person.public_key.clone()
                ))
            ))
    ]
    .spacing(16)
    .into()
}

fn view_tunnels(state: &State, compact: bool) -> Element<'_, Message> {
    let mut list = column![section_label("Exposed services"),].spacing(6);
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
    for device in state
        .snapshot
        .devices
        .iter()
        .filter(|device| !device.revoked && !device.current)
    {
        access = access.push(implicit_access_row(
            device.name.clone(),
            "Your device".into(),
        ));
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
            state.pending_operation.is_none(),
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
            state.pending_operation.is_none(),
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
        container(
            text(format!("Tunnel ID  {}", wrapped_key(&tunnel.id)))
                .font(iced::Font::MONOSPACE)
                .size(12)
        )
        .padding([10, 12])
        .width(Length::Fill)
        .style(surface_style),
        access,
        Space::new().height(12),
        button("Close tunnel")
            .style(button::danger)
            .on_press(Message::RequestDestructive(DestructiveAction::CloseTunnel(
                tunnel.owner_app.clone(),
                tunnel.id.clone(),
            )))
    ]
    .spacing(16)
    .into()
}

fn view_account(state: &State, compact: bool) -> Element<'_, Message> {
    let policy = state.snapshot.connection_policy;
    let account = column![
        section_label("Public ID"),
        container(
            row![
                text(wrapped_key(&state.snapshot.local_public_key))
                    .font(iced::Font::MONOSPACE)
                    .size(11)
                    .width(Length::Fill),
                button("Copy")
                    .style(subtle_button_style)
                    .on_press(Message::CopyText(state.snapshot.local_public_key.clone())),
            ]
            .spacing(10)
            .align_y(alignment::Vertical::Center)
        )
        .padding(12)
        .style(surface_style),
        button("Export secret recovery key")
            .style(button::text)
            .on_press(Message::OpenModal(Modal::ExportSecret)),
        Space::new().height(12),
        section_label("Appearance"),
        row![
            theme_button("System", ThemeMode::System, state.theme_mode),
            theme_button("Light", ThemeMode::Light, state.theme_mode),
            theme_button("Dark", ThemeMode::Dark, state.theme_mode),
        ]
        .spacing(4),
        Space::new().height(12),
        section_label("Connections"),
        row![
            policy_button(
                "Open",
                ConnectionPolicy::Open,
                policy,
                state.pending_operation.is_none()
            ),
            policy_button(
                "Restricted",
                ConnectionPolicy::Mutual,
                policy,
                state.pending_operation.is_none()
            ),
        ]
        .spacing(4),
        Space::new().height(12),
        section_label("Provider"),
        key_value_row(
            "HyperDHT",
            runtime_component_status(state.swarm.is_some(), state.swarm_starting),
            false,
        ),
        key_value_row(
            "Encrypted peer paths",
            state.peer_keys.len().to_string(),
            false
        ),
        key_value_row(
            "Local provider",
            state.ipc_port.map_or_else(
                || runtime_component_status(false, state.service_starting).into(),
                |port| format!("127.0.0.1:{port}"),
            ),
            false,
        ),
        Space::new().height(12),
        button("Log out").style(button::danger).on_press_maybe(
            state
                .pending_operation
                .is_none()
                .then_some(Message::OpenModal(Modal::ConfirmLogout))
        ),
    ]
    .spacing(8);
    let mut devices = column![section_label("Linked devices"),].spacing(4);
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
    let requests = connection_requests_view(state);
    let right = column![
        requests,
        container(devices).padding(16).style(elevated_surface_style)
    ]
    .spacing(16);
    if compact {
        column![
            container(account).padding(16).style(elevated_surface_style),
            right
        ]
        .spacing(16)
        .into()
    } else {
        row![
            container(account)
                .width(Length::FillPortion(2))
                .padding(16)
                .style(elevated_surface_style),
            container(right).width(Length::FillPortion(3))
        ]
        .spacing(18)
        .align_y(alignment::Vertical::Top)
        .into()
    }
}

fn connection_requests_view(state: &State) -> Element<'_, Message> {
    let query = state.account_search.trim().to_lowercase();
    let mut requests = column![
        row![
            section_label("Connection requests"),
            Space::new().width(Length::Fill),
            text(
                (state
                    .snapshot
                    .connection_requests
                    .iter()
                    .filter(|request| request.incoming)
                    .count()
                    + state.snapshot.device_pairing_requests.len())
                .to_string()
            )
            .size(11)
            .style(muted_text_style),
        ],
        text_input("Search requests…", &state.account_search)
            .style(text_input_style)
            .on_input(Message::AccountSearchChanged)
            .padding(9),
    ]
    .spacing(8);
    let mut visible = 0;
    for request in state
        .snapshot
        .device_pairing_requests
        .iter()
        .filter(|request| {
            query.is_empty()
                || request.device_name.to_lowercase().contains(&query)
                || request.platform.to_lowercase().contains(&query)
        })
    {
        visible += 1;
        requests = requests.push(
            row![
                circle_label(initials(&request.device_name), 32.0),
                column![
                    text(&request.device_name).size(13),
                    text(format!("{} · New device", request.platform))
                        .size(11)
                        .style(muted_text_style),
                ]
                .spacing(2)
                .width(Length::Fill),
                button("Decline").style(button::text).on_press_maybe(
                    state
                        .pending_operation
                        .is_none()
                        .then(|| Message::RespondDevicePairing(request.id.clone(), false))
                ),
                button("Approve")
                    .style(primary_button_style)
                    .on_press_maybe(
                        state
                            .pending_operation
                            .is_none()
                            .then(|| Message::RespondDevicePairing(request.id.clone(), true))
                    ),
            ]
            .spacing(8)
            .padding([8, 0])
            .align_y(alignment::Vertical::Center),
        );
    }
    for request in state
        .snapshot
        .connection_requests
        .iter()
        .filter(|request| request.incoming)
        .filter(|request| {
            query.is_empty()
                || request.public_key.to_lowercase().contains(&query)
                || request
                    .message
                    .as_deref()
                    .is_some_and(|message| message.to_lowercase().contains(&query))
        })
    {
        visible += 1;
        requests = requests.push(
            row![
                circle_label(initials(&request.public_key), 32.0),
                column![
                    text(short_key(&request.public_key)).size(13),
                    text(request.message.as_deref().unwrap_or("Incoming request"))
                        .size(11)
                        .style(muted_text_style),
                ]
                .spacing(2)
                .width(Length::Fill),
                button("Decline").style(button::text).on_press_maybe(
                    state
                        .pending_operation
                        .is_none()
                        .then(|| Message::RespondConnection(request.id.clone(), false))
                ),
                button("Accept").style(primary_button_style).on_press_maybe(
                    state
                        .pending_operation
                        .is_none()
                        .then(|| Message::RespondConnection(request.id.clone(), true))
                ),
            ]
            .spacing(8)
            .padding([8, 0])
            .align_y(alignment::Vertical::Center),
        );
    }
    if visible == 0 {
        requests = requests.push(empty(if query.is_empty() {
            "No requests."
        } else {
            "No matches."
        }));
    }
    container(requests)
        .padding(16)
        .style(elevated_surface_style)
        .into()
}

fn device_row(device: &DeviceRecord) -> Element<'_, Message> {
    let action: Element<'_, Message> = if device.current {
        text("Current").size(12).style(muted_text_style).into()
    } else {
        button("Remove")
            .style(button::text)
            .on_press(Message::RequestDestructive(
                DestructiveAction::RevokeDevice(device.id.clone()),
            ))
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
            .style(muted_text_style)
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

fn destructive_confirmation(
    action: Option<&DestructiveAction>,
) -> (&'static str, &'static str, &'static str) {
    match action {
        Some(DestructiveAction::DeleteApp(_)) => (
            "Remove app?",
            "Its registration, resources, and provider-owned tunnels will be removed.",
            "Remove app",
        ),
        Some(DestructiveAction::DeleteGroup(_)) => (
            "Delete group?",
            "Group membership and group-based access grants will be removed.",
            "Delete group",
        ),
        Some(DestructiveAction::DisconnectAccount(_)) => (
            "Remove connection?",
            "Peer access and sessions associated with this account will be closed.",
            "Remove connection",
        ),
        Some(DestructiveAction::CloseTunnel(_, _)) => (
            "Close tunnel?",
            "New traffic will stop and active sessions using this tunnel may be disconnected.",
            "Close tunnel",
        ),
        Some(DestructiveAction::RevokeDevice(_)) => (
            "Revoke device?",
            "The device will lose account access and must be paired again to return.",
            "Revoke device",
        ),
        None => (
            "Confirm action",
            "The selected item is no longer available.",
            "Confirm",
        ),
    }
}

fn modal_content<'a>(state: &'a State, modal: &Modal) -> Element<'a, Message> {
    let (title, body, primary) = match modal {
        Modal::Connect => (
            "Connect Request",
            column![
                field(
                    "Public key",
                    text_input("32-byte Ed25519 key", &state.peer_key_input)
                        .style(text_input_style)
                        .on_input(Message::PeerKeyChanged)
                ),
                field(
                    "Display name · optional",
                    text_input("Alice", &state.peer_name_input)
                        .style(text_input_style)
                        .on_input(Message::PeerNameChanged)
                )
            ]
            .spacing(12)
            .into(),
            button("Send").style(primary_button_style).on_press_maybe(
                state
                    .pending_operation
                    .is_none()
                    .then_some(Message::ConnectAccount),
            ),
        ),
        Modal::CreateGroup => (
            "Create Group",
            column![field(
                "Group name · optional",
                text_input("Family", &state.group_name_input)
                    .style(text_input_style)
                    .on_input(Message::GroupNameChanged)
            )]
            .spacing(12)
            .into(),
            button("Create").style(primary_button_style).on_press_maybe(
                state
                    .pending_operation
                    .is_none()
                    .then_some(Message::CreateGroup),
            ),
        ),
        Modal::ExposeTunnel => (
            "Expose Service",
            column![
                field(
                    "Service name · optional",
                    text_input("Secure shell", &state.tunnel_name_input)
                        .style(text_input_style)
                        .on_input(Message::TunnelNameChanged)
                ),
                field(
                    "Target host",
                    text_input("127.0.0.1", &state.tunnel_host_input)
                        .style(text_input_style)
                        .on_input(Message::TunnelHostChanged)
                ),
                row![
                    field(
                        "Protocol",
                        button(transport_name(state.tunnel_transport))
                            .style(subtle_button_style)
                            .width(Length::Fill)
                            .on_press(Message::CycleTunnelTransport)
                    ),
                    field(
                        "Port",
                        text_input("22", &state.tunnel_port_input)
                            .style(text_input_style)
                            .on_input(Message::TunnelPortChanged)
                    )
                ]
                .spacing(12)
            ]
            .spacing(12)
            .into(),
            button("Create").style(primary_button_style).on_press_maybe(
                state
                    .pending_operation
                    .is_none()
                    .then_some(Message::ExposeTunnel),
            ),
        ),
        Modal::AddDevice => {
            let network_ready = peer_network_ready(state);
            let active_invite = state
                .current_invite
                .as_ref()
                .is_some_and(|invite| invite.usable(network_ready));
            let can_create = state.pending_operation.is_none() && network_ready;
            (
                "Add Device",
                add_device_modal(state),
                if active_invite || (state.current_invite.is_some() && !network_ready) {
                    button("Done")
                        .style(primary_button_style)
                        .on_press(Message::CloseModal)
                } else {
                    button(if state.current_invite.is_some() {
                        "Create new invite"
                    } else {
                        "Create invite"
                    })
                    .style(primary_button_style)
                    .on_press_maybe(can_create.then_some(Message::CreateDeviceInvite))
                },
            )
        }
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
                        .style(text_input_style)
                        .on_input(Message::InviteCodeChanged)
                ),
                field(
                    "Device name · optional",
                    text_input("Work laptop", &state.device_name_input)
                        .style(text_input_style)
                        .on_input(Message::DeviceNameChanged)
                )
            ]
            .spacing(12)
            .into(),
            button("Join").style(primary_button_style).on_press_maybe(
                state
                    .pending_operation
                    .is_none()
                    .then_some(Message::JoinDevice),
            ),
        ),
        Modal::RestoreAccount => (
            "Restore Account",
            column![field(
                "Secret seed",
                text_input("64 hexadecimal characters", &state.restore_seed_input)
                    .style(text_input_style)
                    .on_input(Message::RestoreSeedChanged)
                    .secure(true)
            )]
            .spacing(12)
            .into(),
            button("Restore")
                .style(primary_button_style)
                .on_press_maybe(
                    state
                        .pending_operation
                        .is_none()
                        .then_some(Message::RestoreAccount),
                ),
        ),
        Modal::ExportSecret => (
            "Secret recovery key",
            export_secret_modal(state),
            if state.exported_secret.is_some() {
                button("Copy secret")
                    .style(primary_button_style)
                    .on_press(Message::CopySecret)
            } else {
                button("Reveal")
                    .style(primary_button_style)
                    .on_press(Message::RevealSecret)
            },
        ),
        Modal::ConfirmDestructive => {
            let (title, detail, action_label) =
                destructive_confirmation(state.pending_destructive.as_ref());
            (
                title,
                column![
                    text(detail).size(12).style(muted_text_style),
                    text("This action is applied immediately and may disconnect active sessions.")
                        .size(11)
                        .style(muted_text_style),
                ]
                .spacing(8)
                .into(),
                button(action_label).style(button::danger).on_press_maybe(
                    state
                        .pending_operation
                        .is_none()
                        .then_some(Message::ConfirmDestructive),
                ),
            )
        }
        Modal::ConfirmLogout => (
            "Log out?",
            text("Local data stays on this device.")
                .size(12)
                .style(muted_text_style)
                .into(),
            button("Log out")
                .style(button::danger)
                .on_press_maybe(state.pending_operation.is_none().then_some(Message::Logout)),
        ),
    };
    let mut modal_body = column![body].spacing(12);
    if let Some(error) = &state.modal_error {
        modal_body = modal_body.push(
            container(text(error).size(12))
                .padding([8, 10])
                .width(Length::Fill)
                .style(inline_error_style),
        );
    }
    let footer = row![
        Space::new().width(Length::Fill),
        button("Cancel")
            .style(button::text)
            .on_press(Message::CloseModal),
        primary
    ]
    .spacing(8)
    .align_y(alignment::Vertical::Center);
    // Reserve the action row even when an error or translated text is long.
    let content = column![
        text(title).size(18),
        rule::horizontal(1),
        scrollable(modal_body).height(Length::Fill),
        rule::horizontal(1),
        footer
    ]
    .spacing(12);
    let panel = container(content)
        .padding(16)
        .width(440)
        .height(Length::Fill)
        .max_height(600)
        .style(modal_style);
    mouse_area(panel).into()
}

fn export_secret_modal(state: &State) -> Element<'_, Message> {
    if let Some(secret) = &state.exported_secret {
        column![
            container(
                text(wrapped_key(secret))
                    .font(iced::Font::MONOSPACE)
                    .size(12)
                    .width(Length::Fill)
            )
            .padding(12)
            .style(surface_style),
            text("Anyone with this key controls the account.")
                .size(11)
                .style(text::danger),
        ]
        .spacing(10)
        .into()
    } else {
        text("Keep it offline. Never share it as your connection ID.")
            .size(12)
            .style(muted_text_style)
            .into()
    }
}

fn add_device_modal(state: &State) -> Element<'_, Message> {
    let network_ready = peer_network_ready(state);
    if let Some(invite) = &state.current_invite {
        if !network_ready {
            return column![
                text("Peer networking is offline.").size(12),
                text(invite.remaining_label()).size(11).style(if invite.expired() {
                    text::danger
                } else {
                    muted_text_style
                }),
                text(
                    "This invite is not usable until peer networking recovers. Its code and QR are hidden while offline.",
                )
                .size(11)
                .style(muted_text_style),
            ]
            .spacing(8)
            .into();
        }
        let qr: Element<'_, Message> = match &invite.qr {
            Some(data) => container(qr_code(data).total_size(120))
                .padding(8)
                .style(qr_style)
                .into(),
            None => empty("Could not render the QR code."),
        };
        let expired = invite.expired();
        column![
            container(qr).width(Length::Fill).center_x(Length::Fill),
            container(text(&invite.code).font(iced::Font::MONOSPACE).size(15))
                .width(Length::Fill)
                .padding(14)
                .center_x(Length::Fill)
                .style(surface_style),
            row![
                text(invite.remaining_label()).size(11).style(if expired {
                    text::danger
                } else {
                    muted_text_style
                }),
                Space::new().width(Length::Fill),
                text("Single use").size(11).style(muted_text_style),
            ]
            .align_y(alignment::Vertical::Center),
            row![
                button("Copy code")
                    .style(subtle_button_style)
                    .on_press_maybe(
                        (!expired).then(|| { Message::CopyPairingCapability(invite.code.clone()) })
                    ),
                button("Copy invite")
                    .style(subtle_button_style)
                    .on_press_maybe(
                        (!expired)
                            .then(|| { Message::CopyPairingCapability(invite.payload.clone()) })
                    ),
            ]
            .spacing(8),
            if expired {
                text("This invite has expired. Create a new one before pairing.")
                    .size(11)
                    .style(text::danger)
            } else {
                text(
                    "Scan the QR for direct endpoint hints, or enter the code on the other device.",
                )
                .size(11)
                .style(muted_text_style)
            },
        ]
        .spacing(8)
        .into()
    } else if !network_ready {
        column![
            text("Peer networking is not ready yet.").size(12),
            text("Device invites are only created when the peer network is online, so every displayed QR is immediately usable.")
                .size(11)
                .style(muted_text_style),
        ]
        .spacing(8)
        .into()
    } else {
        column![
            text("Create a single-use invite for another device.").size(12),
            text("It expires after 15 minutes and includes authenticated direct endpoint hints plus DHT fallback.")
                .size(11)
                .style(muted_text_style),
        ]
        .spacing(8)
        .into()
    }
}

fn split_layout<'a>(
    list: Element<'a, Message>,
    detail: Element<'a, Message>,
    compact: bool,
) -> Element<'a, Message> {
    if compact {
        column![
            container(list).padding(14).style(elevated_surface_style),
            container(detail).padding(14).style(elevated_surface_style)
        ]
        .spacing(16)
        .into()
    } else {
        row![
            container(list)
                .width(Length::FillPortion(2))
                .padding(16)
                .style(elevated_surface_style),
            container(detail)
                .width(Length::FillPortion(3))
                .padding(16)
                .style(elevated_surface_style)
        ]
        .spacing(16)
        .align_y(alignment::Vertical::Top)
        .into()
    }
}

fn stat(label: &'static str, value: usize) -> Element<'static, Message> {
    container(
        column![
            text(format!("{value:02}")).size(24),
            text(label.to_uppercase()).size(10).style(muted_text_style)
        ]
        .spacing(4),
    )
    .padding([12, 14])
    .width(Length::Fill)
    .into()
}

fn section_label(label: &str) -> Element<'_, Message> {
    text(label.to_uppercase())
        .size(11)
        .style(muted_text_style)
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
            text(value).size(12).style(muted_text_style)
        }
    ]
    .padding([12, 0])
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
                text(subtitle).size(11).style(muted_text_style)
            ]
            .spacing(2)
            .width(Length::Fill)
        ]
        .spacing(12)
        .align_y(alignment::Vertical::Center),
    )
    .style(if selected {
        selected_button_style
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
            text(subtitle).size(11).style(muted_text_style)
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
        text(label.to_uppercase()).size(10).style(muted_text_style),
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
    enabled: bool,
) -> Element<'static, Message> {
    row![
        column![
            text(name).size(13),
            text(subtitle).size(11).style(muted_text_style)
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
            subtle_button_style
        })
        .on_press_maybe(enabled.then_some(message))
    ]
    .padding([10, 0])
    .align_y(alignment::Vertical::Center)
    .into()
}

fn implicit_access_row(name: String, subtitle: String) -> Element<'static, Message> {
    row![
        column![
            text(name).size(13),
            text(subtitle).size(11).style(muted_text_style)
        ]
        .spacing(2)
        .width(Length::Fill),
        text("Automatic").size(11).style(muted_text_style),
    ]
    .padding([10, 0])
    .align_y(alignment::Vertical::Center)
    .into()
}

fn field<'a>(label: &'a str, control: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    column![text(label).size(11).style(muted_text_style), control.into()]
        .spacing(6)
        .width(Length::Fill)
        .into()
}

fn empty(message: &str) -> Element<'_, Message> {
    container(text(message).size(12).style(muted_text_style))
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

fn theme_button(
    label: &'static str,
    mode: ThemeMode,
    selected: ThemeMode,
) -> Element<'static, Message> {
    button(label)
        .style(if mode == selected {
            selected_button_style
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
    enabled: bool,
) -> Element<'static, Message> {
    button(label)
        .style(if value == selected {
            selected_button_style
        } else {
            button::text
        })
        .padding([6, 9])
        .on_press_maybe(enabled.then_some(Message::SetConnectionPolicy(value)))
        .into()
}

#[derive(Clone, Copy)]
struct UiTones {
    surface: Color,
    raised: Color,
    soft: Color,
    text: Color,
    muted: Color,
    line: Color,
}

fn ui_tones(theme: &Theme) -> UiTones {
    let palette = theme.extended_palette();
    let canvas = palette.background.base.color;
    let text = palette.background.base.text;
    // Keep normal text above 4.5:1 on the neutral canvas and raised surfaces.
    let muted = mix_color(text, canvas, if palette.is_dark { 0.25 } else { 0.38 });
    let line = mix_color(text, canvas, if palette.is_dark { 0.80 } else { 0.84 });
    UiTones {
        surface: palette.background.weakest.color,
        raised: palette.background.weaker.color,
        soft: palette.background.weak.color,
        text,
        muted,
        line,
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

fn text_input_style(theme: &Theme, status: text_input::Status) -> text_input::Style {
    let mut style = text_input::default(theme, status);
    if !matches!(status, text_input::Status::Disabled) {
        style.placeholder = ui_tones(theme).muted;
    }
    style
}

fn muted_text_style(theme: &Theme) -> text::Style {
    text::Style {
        color: Some(ui_tones(theme).muted),
    }
}

fn surface_style(theme: &Theme) -> container::Style {
    let tones = ui_tones(theme);
    container::Style {
        background: Some(tones.surface.into()),
        border: Border {
            radius: 8.into(),
            width: 1.0,
            color: tones.line,
        },
        ..Default::default()
    }
}

fn selected_button_style(theme: &Theme, status: button::Status) -> button::Style {
    let palette = theme.extended_palette();
    let tones = ui_tones(theme);
    let background = match status {
        button::Status::Hovered | button::Status::Pressed => palette.primary.weak.color,
        button::Status::Active | button::Status::Disabled => tones.surface,
    };
    button::Style {
        background: Some(background.into()),
        text_color: tones.text,
        border: Border {
            radius: 6.into(),
            width: 1.0,
            color: palette.primary.base.color.scale_alpha(0.35),
        },
        ..Default::default()
    }
}

fn animated_navigation_button_style(
    theme: &Theme,
    status: button::Status,
    highlight: f32,
    selected: bool,
) -> button::Style {
    let palette = theme.extended_palette();
    let tones = ui_tones(theme);
    let interaction = match status {
        button::Status::Hovered | button::Status::Pressed => 0.16,
        button::Status::Active | button::Status::Disabled => 0.0,
    };
    let progress = (highlight + interaction).min(1.0);
    let selected_strength = if selected { 0.22 } else { 0.0 };
    let background = mix_color(
        tones.surface,
        palette.primary.weak.color,
        (progress * 0.24).max(selected_strength),
    );
    button::Style {
        background: (progress > 0.01 || selected).then(|| background.into()),
        text_color: mix_color(tones.muted, tones.text, progress),
        border: Border {
            radius: 7.into(),
            width: 0.0,
            color: Color::TRANSPARENT,
        },
        ..Default::default()
    }
}

fn mix_color(from: Color, to: Color, amount: f32) -> Color {
    let amount = amount.clamp(0.0, 1.0);
    Color {
        r: from.r + (to.r - from.r) * amount,
        g: from.g + (to.g - from.g) * amount,
        b: from.b + (to.b - from.b) * amount,
        a: from.a + (to.a - from.a) * amount,
    }
}

fn subtle_button_style(theme: &Theme, status: button::Status) -> button::Style {
    let tones = ui_tones(theme);
    let color = match status {
        button::Status::Hovered | button::Status::Pressed => tones.soft,
        button::Status::Active | button::Status::Disabled => tones.surface,
    };
    button::Style {
        background: Some(color.into()),
        text_color: tones.text,
        border: Border {
            radius: 6.into(),
            width: 1.0,
            color: tones.line,
        },
        ..Default::default()
    }
}

fn account_button_style(theme: &Theme, status: button::Status, active: bool) -> button::Style {
    let palette = theme.extended_palette();
    let tones = ui_tones(theme);
    let background = match status {
        button::Status::Hovered | button::Status::Pressed => tones.soft,
        button::Status::Active | button::Status::Disabled => tones.surface,
    };
    button::Style {
        background: Some(background.into()),
        text_color: if active { tones.text } else { tones.muted },
        border: Border {
            radius: 7.into(),
            width: f32::from(active),
            color: palette.primary.base.color.scale_alpha(0.28),
        },
        ..Default::default()
    }
}

fn topbar_style(theme: &Theme) -> container::Style {
    let tones = ui_tones(theme);
    container::Style {
        background: Some(tones.surface.into()),
        border: Border {
            radius: 0.into(),
            width: 1.0,
            color: tones.line,
        },
        ..Default::default()
    }
}

fn elevated_surface_style(theme: &Theme) -> container::Style {
    let tones = ui_tones(theme);
    container::Style {
        background: Some(tones.surface.into()),
        border: Border {
            radius: 8.into(),
            width: 1.0,
            color: tones.line,
        },
        ..Default::default()
    }
}

fn sidebar_style(theme: &Theme) -> container::Style {
    let tones = ui_tones(theme);
    container::Style {
        background: Some(tones.surface.into()),
        border: Border {
            width: 1.0,
            color: tones.line,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn inline_error_style(theme: &Theme) -> container::Style {
    let palette = theme.extended_palette();
    container::Style {
        text_color: Some(palette.danger.weak.text),
        background: Some(palette.danger.weak.color.into()),
        border: Border {
            radius: 6.into(),
            width: 1.0,
            color: palette.danger.base.color,
        },
        ..Default::default()
    }
}

fn accent_surface_style(theme: &Theme) -> container::Style {
    let palette = theme.extended_palette();
    container::Style {
        text_color: Some(palette.primary.base.color),
        background: Some(palette.background.strong.color.into()),
        border: Border {
            radius: 10.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn modal_style(theme: &Theme) -> container::Style {
    let tones = ui_tones(theme);
    container::Style {
        background: Some(tones.raised.into()),
        border: Border {
            radius: 10.into(),
            width: 1.0,
            color: tones.line,
        },
        shadow: Shadow {
            offset: Vector::new(0.0, 8.0),
            blur_radius: 24.0,
            color: shadow_color(theme, 0.18),
        },
        ..Default::default()
    }
}

fn modal_overlay_style(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(shadow_color(theme, 0.42).into()),
        ..Default::default()
    }
}

fn runtime_banner_style(theme: &Theme) -> container::Style {
    let palette = theme.extended_palette();
    let tones = ui_tones(theme);
    container::Style {
        background: Some(tones.surface.into()),
        border: Border {
            color: palette.warning.base.color.scale_alpha(0.28),
            width: 1.0,
            radius: 8.0.into(),
        },
        ..container::Style::default()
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

fn qr_style(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Color::WHITE.into()),
        border: Border {
            radius: 6.into(),
            width: 1.0,
            color: Color::BLACK.scale_alpha(0.14),
        },
        shadow: Shadow {
            offset: Vector::new(0.0, 3.0),
            blur_radius: 10.0,
            color: shadow_color(theme, 0.10),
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

fn ease_out(value: f32) -> f32 {
    1.0 - (1.0 - value.clamp(0.0, 1.0)).powi(3)
}

fn peer_network_ready(state: &State) -> bool {
    state.swarm.is_some() && state.service_runtime.is_some()
}

fn sync_navigation_highlights(state: &mut State) {
    for tab in Tab::ALL {
        state.navigation_highlights[tab.index()] =
            f32::from(state.tab == tab || state.hovered_navigation == Some(tab));
    }
}

fn default_system_appearance() -> SystemAppearance {
    SystemAppearance {
        dark: false,
        high_contrast: false,
        reduced_motion: false,
        accent: Theme::Light.palette().primary,
    }
}

fn system_appearance(preferences: mundy::Preferences) -> SystemAppearance {
    let dark = preferences.color_scheme.is_dark();
    let fallback_accent = if dark {
        Theme::Dark.palette().primary
    } else {
        Theme::Light.palette().primary
    };
    let accent = preferences.accent_color.0.map_or(fallback_accent, |color| {
        Color::from_rgba(color.red as f32, color.green as f32, color.blue as f32, 1.0)
    });
    SystemAppearance {
        dark,
        high_contrast: matches!(
            preferences.contrast,
            mundy::Contrast::More | mundy::Contrast::Custom
        ),
        reduced_motion: preferences.reduced_motion.is_reduce(),
        accent,
    }
}

fn system_preference_stream() -> impl futures::Stream<Item = Message> {
    mundy::Preferences::stream(mundy::Interest::All)
        .map(system_appearance)
        .map(Message::SystemAppearance)
}

fn provider_event_stream() -> impl futures::Stream<Item = Message> {
    iced::stream::channel(8, async |mut output| {
        loop {
            let Ok(client) = management_client().await else {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                continue;
            };
            let mut sequence = 0;
            while let Ok(events) = client
                .wait_events(sequence, 256, std::time::Duration::from_secs(30))
                .await
            {
                if let Some(last) = events.last() {
                    sequence = last.sequence;
                    if output.send(Message::Poll).await.is_err() {
                        return;
                    }
                }
            }
        }
    })
}

pub fn theme(state: &State) -> Theme {
    let dark = match state.theme_mode {
        ThemeMode::System => state.system_dark,
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
    };
    // Start from Iced's neutral system-facing palette instead of carrying a
    // separate Centeral color scheme. The XDG portal (via Mundy) supplies the
    // tone, accent, contrast and motion preferences used across GTK, Qt and
    // COSMIC sessions.
    let mut base = if dark { Palette::DARK } else { Palette::LIGHT };
    base.primary = state.accent;
    if state.high_contrast {
        base.background = if dark { Color::BLACK } else { Color::WHITE };
        base.text = if dark { Color::WHITE } else { Color::BLACK };
    }
    Theme::custom(if dark { "System Dark" } else { "System Light" }, base)
}

pub fn subscription(state: &State) -> Subscription<Message> {
    let provider_events = if state.ipc_port.is_some() || state.swarm.is_some() {
        Subscription::run(provider_event_stream)
    } else {
        Subscription::none()
    };
    let navigation_highlight_animating = Tab::ALL.into_iter().any(|tab| {
        let target = if state.tab == tab || state.hovered_navigation == Some(tab) {
            1.0
        } else {
            0.0
        };
        (state.navigation_highlights[tab.index()] - target).abs() >= 0.01
    });
    let animation = if !state.reduced_motion
        && (state.page_transition < 1.0
            || (state.navigation_open && state.navigation_transition < 1.0)
            || navigation_highlight_animating)
    {
        iced::time::every(std::time::Duration::from_millis(16)).map(|_| Message::AnimationTick)
    } else {
        Subscription::none()
    };
    let live_refresh = if matches!(state.screen, Screen::Dashboard) {
        iced::time::every(std::time::Duration::from_secs(2)).map(|_| Message::PeerPoll)
    } else {
        Subscription::none()
    };
    let runtime_retry = if matches!(state.screen, Screen::Dashboard)
        && ((state.swarm.is_none() && !state.swarm_starting && !state.service_starting)
            || (state.service_runtime.is_none() && !state.service_starting))
    {
        iced::time::every(std::time::Duration::from_secs(5)).map(|_| Message::RetryRuntime)
    } else {
        Subscription::none()
    };
    let close_requests = iced::window::close_requests().map(Message::WindowCloseRequested);
    let modal_keyboard = if state.modal.is_some() {
        iced::event::listen_with(modal_key_event)
    } else {
        Subscription::none()
    };
    Subscription::batch([
        provider_events,
        live_refresh,
        runtime_retry,
        animation,
        close_requests,
        modal_keyboard,
        Subscription::run(system_preference_stream),
    ])
}

fn modal_key_event(
    event: iced::Event,
    _status: iced::event::Status,
    _window: iced::window::Id,
) -> Option<Message> {
    // Focused text inputs capture Escape; modal dismissal must also receive it.
    match event {
        iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
            key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
            ..
        }) => Some(Message::CloseModal),
        _ => None,
    }
}

fn discard_pairing_capability(code: &mut String) {
    code.clear();
}

fn secret_hash(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}

fn clipboard_still_contains_secret(current: Option<&str>, expected_hash: &[u8; 32]) -> bool {
    current.is_some_and(|value| secret_hash(value) == *expected_hash)
}

fn sensitive_clipboard_is_current(
    active_hash: Option<[u8; 32]>,
    active_generation: u64,
    expected_hash: &[u8; 32],
    expected_generation: u64,
) -> bool {
    active_hash == Some(*expected_hash) && active_generation == expected_generation
}

fn close_after_sensitive_clipboard_cleanup(
    window: iced::window::Id,
    expected: Option<([u8; 32], u64)>,
) -> Task<Message> {
    match expected {
        Some((expected_hash, generation)) => iced::clipboard::read().map(move |current| {
            Message::SensitiveClipboardShutdownContents {
                window,
                expected_hash,
                generation,
                current,
            }
        }),
        None => iced::window::close(window),
    }
}

fn wrapped_key(value: &str) -> String {
    value
        .as_bytes()
        .chunks(8)
        .map(|chunk| String::from_utf8_lossy(chunk))
        .collect::<Vec<_>>()
        .join("\u{2009}")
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

    fn empty_state() -> State {
        State {
            screen: Screen::Welcome,
            public_key: String::new(),
            base_path: std::path::PathBuf::new(),
            data_root: std::path::PathBuf::new(),
            ipc_port: None,
            service_runtime: None,
            service_starting: false,
            swarm: None,
            swarm_starting: false,
            pending_operation: None,
            pending_destructive: None,
            peer_keys: Vec::new(),
            snapshot: service::UiSnapshot::default(),
            tab: Tab::Overview,
            navigation_open: false,
            page_transition: 1.0,
            navigation_transition: 1.0,
            hovered_navigation: None,
            navigation_highlights: [0.0; 5],
            modal: None,
            modal_error: None,
            theme_mode: ThemeMode::System,
            system_dark: false,
            high_contrast: false,
            reduced_motion: true,
            accent: Color::BLACK,
            status: None,
            selected_app: None,
            selected_social: None,
            selected_tunnel: None,
            app_search: String::new(),
            account_search: String::new(),
            peer_key_input: String::new(),
            peer_name_input: String::new(),
            group_name_input: String::new(),
            tunnel_name_input: String::new(),
            tunnel_host_input: String::new(),
            tunnel_port_input: String::new(),
            tunnel_transport: TunnelTransport::Tcp,
            device_name_input: String::new(),
            invite_code_input: String::new(),
            restore_seed_input: String::new(),
            current_invite: None,
            exported_secret: None,
            sensitive_clipboard_hash: None,
            sensitive_clipboard_generation: 0,
        }
    }

    fn test_invite() -> ProtocolDeviceInvite {
        ProtocolDeviceInvite {
            account_public_key: "aa".repeat(32),
            device_public_key: "bb".repeat(32),
            code: "CNT-AAAA-BBBB-CCCC-DDDD-EEEE".into(),
            expires_at: unix_millis() + 60_000,
            endpoints: Vec::new(),
        }
    }

    #[test]
    fn closed_invite_dialog_discards_late_completion() {
        for result in [Ok(test_invite()), Err("late failure".into())] {
            let mut state = empty_state();
            state.modal = Some(Modal::AddDevice);
            state.pending_operation = Some("Creating device invite");
            let _ = update(&mut state, Message::CloseModal);
            let _ = update(&mut state, Message::DeviceInviteCreated(result));
            assert!(state.current_invite.is_none());
            assert!(state.modal_error.is_none());
            assert!(state.pending_operation.is_none());
        }
    }

    #[test]
    fn visible_invite_dialog_accepts_completion_then_discards_on_close() {
        let mut state = empty_state();
        state.modal = Some(Modal::AddDevice);
        let _ = update(&mut state, Message::DeviceInviteCreated(Ok(test_invite())));
        assert!(state.current_invite.is_some());
        let _ = update(&mut state, Message::CloseModal);
        assert!(state.current_invite.is_none());
    }

    #[test]
    fn dismissed_account_operation_failure_stays_visible_without_restoring_credentials() {
        for screen in [Screen::Welcome, Screen::Dashboard] {
            for (modal, pending, completion) in [
                (
                    Modal::JoinDevice,
                    "Linking device",
                    Message::DeviceJoined(Err("synthetic account failure".into())),
                ),
                (
                    Modal::RestoreAccount,
                    "Restoring account",
                    Message::AccountRestored(Err("synthetic account failure".into())),
                ),
            ] {
                let mut state = empty_state();
                state.screen = screen.clone();
                state.modal = Some(modal);
                state.pending_operation = Some(pending);
                state.status = Some(("previous success".into(), true));
                state.invite_code_input = "synthetic pairing capability".into();
                state.restore_seed_input = "synthetic recovery input".into();
                state.exported_secret = Some("synthetic exported secret".into());

                let _ = update(&mut state, Message::CloseModal);
                assert!(state.modal.is_none());
                assert_eq!(state.pending_operation, Some(pending));
                assert!(state.invite_code_input.is_empty());
                assert!(state.restore_seed_input.is_empty());
                assert!(state.exported_secret.is_none());

                let _ = update(&mut state, completion);
                assert!(state.pending_operation.is_none());
                assert!(state.modal.is_none());
                assert!(state.modal_error.is_none());
                assert_eq!(
                    state.status,
                    Some(("synthetic account failure".into(), false))
                );
                assert!(state.invite_code_input.is_empty());
                assert!(state.restore_seed_input.is_empty());
                assert!(state.exported_secret.is_none());
            }
        }
    }

    #[test]
    fn clipboard_update_ignores_an_older_copy_of_identical_text() {
        let mut state = empty_state();
        state.exported_secret = Some("synthetic-recovery-key".into());
        let _ = update(&mut state, Message::CopySecret);
        let expected_hash = state.sensitive_clipboard_hash.unwrap();
        let generation = state.sensitive_clipboard_generation;
        let _ = update(&mut state, Message::CopySecret);
        assert_ne!(state.sensitive_clipboard_generation, generation);
        let expiry = update(
            &mut state,
            Message::SecretClipboardExpiry {
                expected_hash,
                generation,
            },
        );
        assert_eq!(expiry.units(), 0);
        let read = update(
            &mut state,
            Message::SecretClipboardContents {
                expected_hash,
                generation,
                current: Some("synthetic-recovery-key".into()),
            },
        );
        assert_eq!(read.units(), 0);
        assert_eq!(state.sensitive_clipboard_hash, Some(expected_hash));
    }

    #[test]
    fn blank_optional_names_receive_readable_fallbacks() {
        assert!(optional_name("", "Group").starts_with("Group "));
        assert_eq!(optional_name("  Family  ", "Group"), "Family");
    }

    #[test]
    fn pairing_invite_precomputes_qr_data_and_keeps_expiry_metadata() {
        let expires_at = unix_millis() + 60_000;
        let invite = DeviceInvite::from_protocol(ProtocolDeviceInvite {
            account_public_key: "aa".repeat(32),
            device_public_key: "bb".repeat(32),
            code: "CNT-AAAA-BBBB-CCCC-DDDD-EEEE".into(),
            expires_at,
            endpoints: vec!["127.0.0.1:4242".into()],
        })
        .unwrap();
        assert!(invite.qr.is_some());
        assert_eq!(invite.expires_at, expires_at);
        assert!(!invite.expired());
        assert!(invite.usable(true));
        assert!(!invite.usable(false));
        assert!(invite.payload.contains("centeral_device_invite"));
    }

    #[test]
    fn pairing_capability_is_discarded_when_join_ui_exits() {
        let mut code = "CNT-AAAA-BBBB-CCCC-DDDD-EEEE".to_string();
        discard_pairing_capability(&mut code);
        assert!(code.is_empty());
    }

    #[test]
    fn secret_clipboard_expiry_never_overwrites_newer_contents() {
        let expected_hash = secret_hash("secret");
        assert!(clipboard_still_contains_secret(
            Some("secret"),
            &expected_hash
        ));
        assert!(!clipboard_still_contains_secret(
            Some("newer"),
            &expected_hash
        ));
        assert!(!clipboard_still_contains_secret(None, &expected_hash));
        assert!(sensitive_clipboard_is_current(
            Some(expected_hash),
            2,
            &expected_hash,
            2
        ));
        assert!(!sensitive_clipboard_is_current(
            Some(expected_hash),
            2,
            &expected_hash,
            1
        ));
    }

    #[test]
    fn only_contextual_tabs_expose_primary_actions() {
        assert_eq!(primary_action_label(Tab::Overview), None);
        assert_eq!(primary_action_label(Tab::Apps), None);
        assert_eq!(primary_action_label(Tab::Account), Some("Add Device"));
    }

    #[test]
    fn primary_actions_reset_stale_modal_state() {
        for tab in [Tab::People, Tab::Tunnels, Tab::Account] {
            let mut state = empty_state();
            state.tab = tab;
            state.modal_error = Some("previous failure".into());
            state.current_invite = Some(DeviceInvite::from_protocol(test_invite()).unwrap());
            let _ = update(&mut state, Message::PrimaryAction);
            assert!(state.modal_error.is_none());
            if tab == Tab::Account {
                assert!(state.current_invite.is_none());
            }
        }
    }
}
