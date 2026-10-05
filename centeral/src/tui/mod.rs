//! Terminal management client for desktop Centeral installations.

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use centeral_sdk::{
    Client,
    protocol::{ConnectionPolicy, ConnectionStatus, Target, TunnelTransport},
};
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyModifiers,
        MouseButton, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use peeroxide::KeyPair;
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    symbols::border,
    text::{Line, Span, Text},
    widgets::{Block, Clear, List, ListItem, Padding, Paragraph, StatefulWidget, Wrap},
};

use crate::{account, net, service};

const APP_ID: &str = "com.centeral.tui";
const REFRESH: Duration = Duration::from_millis(700);
const RUNTIME_RETRY: Duration = Duration::from_secs(5);
const FRAME: Duration = Duration::from_millis(70);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Overview,
    Apps,
    People,
    Tunnels,
    Account,
}

impl Page {
    const ALL: [Self; 5] = [
        Self::Overview,
        Self::Apps,
        Self::People,
        Self::Tunnels,
        Self::Account,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Apps => "Apps",
            Self::People => "People",
            Self::Tunnels => "Tunnels",
            Self::Account => "Account",
        }
    }

    const fn glyph(self) -> &'static str {
        match self {
            Self::Overview => "⌂",
            Self::Apps => "▦",
            Self::People => "♙",
            Self::Tunnels => "⇄",
            Self::Account => "●",
        }
    }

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

#[derive(Clone, Debug)]
enum FormKind {
    Restore,
    JoinDevice,
    Connect,
    Group,
    GroupMember,
    ResourceShare,
    Tunnel,
    TunnelAccess,
}

#[derive(Clone, Debug)]
struct Form {
    kind: FormKind,
    title: &'static str,
    labels: Vec<&'static str>,
    values: Vec<String>,
    active: usize,
    error: Option<String>,
}

#[derive(Clone, Debug)]
enum DeleteAction {
    App(String),
    Group(String),
    Person(String),
    Tunnel(String, String),
    Device(String),
    Logout,
}

#[derive(Clone, Debug)]
enum Overlay {
    Help,
    Form(Form),
    Confirm {
        title: String,
        detail: String,
        action: DeleteAction,
    },
    Secret(String),
    Invite(String),
}

#[derive(Clone, Debug)]
enum SocialRow {
    Request(usize),
    Group(usize),
    Person(usize),
}

#[derive(Clone, Debug)]
enum AccountRow {
    Pairing(usize),
    Device(usize),
}

struct Model {
    page: Page,
    selected: [usize; 5],
    snapshot: service::UiSnapshot,
    base_path: PathBuf,
    public_key: String,
    provider_online: bool,
    dht_online: bool,
    connected_paths: usize,
    overlay: Option<Overlay>,
    search: String,
    searching: bool,
    toast: Option<(String, Instant, bool)>,
    tick: u64,
    transition: u8,
    terminal_size: Rect,
    should_quit: bool,
}

impl Model {
    fn new() -> Self {
        Self {
            page: Page::Overview,
            selected: [0; 5],
            snapshot: service::UiSnapshot::default(),
            base_path: PathBuf::new(),
            public_key: String::new(),
            provider_online: false,
            dht_online: false,
            connected_paths: 0,
            overlay: None,
            search: String::new(),
            searching: false,
            toast: None,
            tick: 0,
            transition: 0,
            terminal_size: Rect::default(),
            should_quit: false,
        }
    }

    fn set_page(&mut self, page: Page) {
        self.page = page;
        self.search.clear();
        self.searching = false;
        self.transition = 0;
    }

    fn selection(&self) -> usize {
        self.selected[self.page.index()]
    }

    fn set_selection(&mut self, value: usize) {
        self.selected[self.page.index()] = value;
    }

    fn list_len(&self) -> usize {
        match self.page {
            Page::Overview => 0,
            Page::Apps => self.filtered_apps().len(),
            Page::People => self.social_rows().len(),
            Page::Tunnels => self.filtered_tunnels().len(),
            Page::Account => self.account_rows().len(),
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self.list_len();
        if len == 0 {
            return;
        }
        let current = self.selection().min(len - 1) as isize;
        self.set_selection((current + delta).clamp(0, len as isize - 1) as usize);
    }

    fn normalize(&mut self) {
        let len = self.list_len();
        if len == 0 {
            self.set_selection(0);
        } else if self.selection() >= len {
            self.set_selection(len - 1);
        }
    }

    fn filtered_apps(&self) -> Vec<usize> {
        let query = self.search.to_lowercase();
        self.snapshot
            .apps
            .iter()
            .enumerate()
            .filter_map(|(index, app)| {
                (query.is_empty()
                    || app.id.to_lowercase().contains(&query)
                    || app.display_name.to_lowercase().contains(&query))
                .then_some(index)
            })
            .collect()
    }

    fn filtered_tunnels(&self) -> Vec<usize> {
        let query = self.search.to_lowercase();
        self.snapshot
            .tunnels
            .iter()
            .enumerate()
            .filter_map(|(index, tunnel)| {
                (query.is_empty()
                    || tunnel.id.to_lowercase().contains(&query)
                    || tunnel.display_name.to_lowercase().contains(&query))
                .then_some(index)
            })
            .collect()
    }

    fn social_rows(&self) -> Vec<SocialRow> {
        let query = self.search.to_lowercase();
        let mut rows = Vec::new();
        for (index, request) in self.snapshot.connection_requests.iter().enumerate() {
            if query.is_empty() || request.public_key.to_lowercase().contains(&query) {
                rows.push(SocialRow::Request(index));
            }
        }
        for (index, group) in self.snapshot.groups.iter().enumerate() {
            if query.is_empty()
                || group.name.to_lowercase().contains(&query)
                || group.id.to_lowercase().contains(&query)
            {
                rows.push(SocialRow::Group(index));
            }
        }
        for (index, person) in self.snapshot.people.iter().enumerate() {
            let name = person.display_name.as_deref().unwrap_or("");
            if query.is_empty()
                || name.to_lowercase().contains(&query)
                || person.public_key.to_lowercase().contains(&query)
            {
                rows.push(SocialRow::Person(index));
            }
        }
        rows
    }

    fn account_rows(&self) -> Vec<AccountRow> {
        let query = self.search.to_lowercase();
        let mut rows = Vec::new();
        for (index, request) in self.snapshot.device_pairing_requests.iter().enumerate() {
            if query.is_empty() || request.device_name.to_lowercase().contains(&query) {
                rows.push(AccountRow::Pairing(index));
            }
        }
        for (index, device) in self.snapshot.devices.iter().enumerate() {
            if query.is_empty()
                || device.name.to_lowercase().contains(&query)
                || device.platform.to_lowercase().contains(&query)
            {
                rows.push(AccountRow::Device(index));
            }
        }
        rows
    }

    fn notice(&mut self, message: impl Into<String>, error: bool) {
        self.toast = Some((message.into(), Instant::now(), error));
    }
}

fn registry_modified(base_path: &Path) -> Option<SystemTime> {
    std::fs::metadata(base_path.join("service").join("registry.json"))
        .and_then(|metadata| metadata.modified())
        .ok()
}

struct Provider {
    runtime: tokio::runtime::Runtime,
    service: Option<service::ServiceRuntime>,
    swarm: Option<Arc<net::Swarm>>,
    pairing_rx: Option<std::sync::mpsc::Receiver<Result<KeyPair, String>>>,
    registry_modified: Option<SystemTime>,
}

impl Provider {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self {
            runtime: tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?,
            service: None,
            swarm: None,
            pairing_rx: None,
            registry_modified: None,
        })
    }

    fn start_or_attach(&mut self, model: &mut Model, keypair: KeyPair) -> Result<(), String> {
        model.public_key = account::public_key_hex(&keypair);
        model.base_path = data_root().join("accounts").join(&model.public_key);
        self.registry_modified = None;
        if self.runtime.block_on(Client::connect(APP_ID)).is_ok() {
            model.provider_online = true;
            model.snapshot =
                service::load_ui_snapshot_with_seed(&model.base_path, &account_seed(&keypair));
            self.registry_modified = registry_modified(&model.base_path);
            return Ok(());
        }
        account::ensure_device_identity(&model.base_path)?;
        let transport = account::load_device_identity(&model.base_path)?;
        let account_key = keypair.public_key;
        let swarm_result = self
            .runtime
            .block_on(net::start_for_account(transport, account_key));
        let swarm = match swarm_result {
            Ok(swarm) => {
                if swarm.local_public_key() != account_key {
                    self.runtime.block_on(swarm.connect_account(account_key))?;
                }
                model.dht_online = true;
                Some(swarm)
            }
            Err(error) => {
                model.notice(format!("DHT unavailable · {error}"), true);
                None
            }
        };
        let running = match self
            .runtime
            .block_on(service::start(model.base_path.clone(), swarm.clone()))
        {
            Ok(running) => running,
            Err(peer_error) if swarm.is_some() => {
                model.dht_online = false;
                self.swarm = None;
                tracing::warn!(
                    %peer_error,
                    "network-enabled provider failed to start; restoring local-only provider"
                );
                self.runtime
                    .block_on(service::start(model.base_path.clone(), None))
                    .map_err(|local_error| {
                        format!(
                            "network provider failed ({peer_error}); local fallback failed ({local_error})"
                        )
                    })?
            }
            Err(error) => return Err(error),
        };
        self.service = Some(running);
        self.swarm = swarm.filter(|_| model.dht_online);
        model.provider_online = true;
        model.snapshot =
            service::load_ui_snapshot_with_seed(&model.base_path, &account_seed(&keypair));
        self.registry_modified = registry_modified(&model.base_path);
        Ok(())
    }

    fn management<T, F, Future>(&self, operation: F) -> Result<T, String>
    where
        F: FnOnce(Client) -> Future,
        Future: std::future::Future<Output = Result<T, String>>,
    {
        self.runtime.block_on(async {
            let client = Client::connect(APP_ID)
                .await
                .map_err(|error| error.to_string())?;
            client
                .register_app(
                    "Centeral TUI",
                    vec!["centeral.management".into(), "centeral.device".into()],
                )
                .await
                .map_err(|error| error.to_string())?;
            operation(client).await
        })
    }

    fn app<T, F, Future>(&self, app_id: String, operation: F) -> Result<T, String>
    where
        F: FnOnce(Client) -> Future,
        Future: std::future::Future<Output = Result<T, String>>,
    {
        self.runtime.block_on(async {
            let client = Client::connect(app_id)
                .await
                .map_err(|error| error.to_string())?;
            operation(client).await
        })
    }

    fn start_pairing(&mut self, payload: String, device_name: String) -> Result<(), String> {
        if self.pairing_rx.is_some() {
            return Err("device pairing is already in progress".into());
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let root = data_root();
        self.runtime.spawn(async move {
            let result = service::join_device_over_network(
                &payload,
                &device_name,
                std::env::consts::OS,
                &root,
            )
            .await;
            let _ = tx.send(result);
        });
        self.pairing_rx = Some(rx);
        Ok(())
    }

    fn poll_pairing(&mut self) -> Option<Result<KeyPair, String>> {
        let result = self.pairing_rx.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Some(Err("device pairing task stopped unexpectedly".into()))
            }
        });
        if result.is_some() {
            self.pairing_rx = None;
        }
        result
    }

    fn retry_runtime(&mut self, model: &mut Model) {
        if model.public_key.is_empty() {
            return;
        }
        let keypair = match account::load_keypair() {
            Ok(Some(keypair)) => keypair,
            Ok(None) => return,
            Err(error) => {
                model.notice(format!("account: {error}"), true);
                return;
            }
        };

        if !model.provider_online {
            match self.start_or_attach(model, keypair) {
                Ok(()) => model.notice("Provider restored", false),
                Err(error) => model.notice(format!("Provider retry failed · {error}"), true),
            }
            return;
        }

        // An externally managed provider owns its own networking lifecycle.
        if self.service.is_none() || self.swarm.is_some() {
            return;
        }
        let transport = match account::load_device_identity(&model.base_path) {
            Ok(transport) => transport,
            Err(error) => {
                model.notice(format!("device identity: {error}"), true);
                return;
            }
        };
        let account_key = keypair.public_key;
        let swarm = match self
            .runtime
            .block_on(net::start_for_account(transport, account_key))
        {
            Ok(swarm) => swarm,
            Err(error) => {
                model.dht_online = false;
                tracing::debug!(%error, "peer network retry failed");
                return;
            }
        };
        if swarm.local_public_key() != account_key
            && let Err(error) = self.runtime.block_on(swarm.connect_account(account_key))
        {
            model.notice(format!("peer reconnect failed · {error}"), true);
            return;
        }

        // Replace our local-only provider with a network-enabled provider. If the
        // network-enabled restart fails, immediately restore local-only service.
        self.service = None;
        match self
            .runtime
            .block_on(service::start(model.base_path.clone(), Some(swarm.clone())))
        {
            Ok(service) => {
                self.service = Some(service);
                self.swarm = Some(swarm);
                model.dht_online = true;
                model.provider_online = true;
                model.notice("Peer network restored", false);
            }
            Err(error) => {
                self.swarm = None;
                model.dht_online = false;
                match self
                    .runtime
                    .block_on(service::start(model.base_path.clone(), None))
                {
                    Ok(service) => {
                        self.service = Some(service);
                        model.provider_online = true;
                        model.notice(format!("Peer network retry failed · {error}"), true);
                    }
                    Err(local_error) => {
                        self.service = None;
                        model.provider_online = false;
                        model.notice(
                            format!(
                                "Provider restart failed · {error}; local fallback: {local_error}"
                            ),
                            true,
                        );
                    }
                }
            }
        }
    }

    fn refresh(&mut self, model: &mut Model) {
        let modified = registry_modified(&model.base_path);
        if modified != self.registry_modified {
            let Ok(Some(keypair)) = account::load_keypair() else {
                return;
            };
            model.snapshot =
                service::load_ui_snapshot_with_seed(&model.base_path, &account_seed(&keypair));
            self.registry_modified = modified;
            model.normalize();
        }
        if let Some(swarm) = &self.swarm {
            model.connected_paths = swarm.connection_count();
            model.dht_online = true;
        }
    }
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture)?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
    }
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut provider = Provider::new()?;
    let mut model = Model::new();
    match account::load_keypair() {
        Ok(Some(keypair)) => {
            if let Err(error) = provider.start_or_attach(&mut model, keypair) {
                model.notice(error, true);
            }
        }
        Ok(None) => {}
        Err(error) => model.notice(format!("account: {error}"), true),
    }

    let _guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    let mut refreshed = Instant::now();
    let mut runtime_retry = Instant::now();

    while !model.should_quit {
        terminal.draw(|frame| draw(frame, &mut model))?;
        if event::poll(FRAME)? {
            match event::read()? {
                Event::Key(key) if key.kind == event::KeyEventKind::Press => {
                    handle_key(key, &mut model, &mut provider)
                }
                Event::Mouse(mouse) => {
                    handle_mouse(mouse.kind, mouse.column, mouse.row, &mut model)
                }
                Event::Resize(_, _) => model.transition = 0,
                _ => {}
            }
        }
        model.tick = model.tick.wrapping_add(1);
        model.transition = model.transition.saturating_add(1).min(12);
        if let Some(result) = provider.poll_pairing() {
            match result {
                Ok(keypair) => match provider.start_or_attach(&mut model, keypair) {
                    Ok(()) => model.notice("Device linked", false),
                    Err(error) => model.notice(error, true),
                },
                Err(error) => model.notice(error, true),
            }
        }
        if model
            .toast
            .as_ref()
            .is_some_and(|(_, at, _)| at.elapsed() > Duration::from_secs(4))
        {
            model.toast = None;
        }
        if model.provider_online && refreshed.elapsed() >= REFRESH {
            provider.refresh(&mut model);
            refreshed = Instant::now();
        }
        if runtime_retry.elapsed() >= RUNTIME_RETRY
            && (!model.provider_online || (provider.service.is_some() && provider.swarm.is_none()))
        {
            provider.retry_runtime(&mut model);
            runtime_retry = Instant::now();
        }
    }
    Ok(())
}

fn handle_key(key: KeyEvent, model: &mut Model, provider: &mut Provider) {
    if model.overlay.is_some() {
        handle_overlay_key(key, model, provider);
        return;
    }
    if model.public_key.is_empty() {
        match key.code {
            KeyCode::Char('c') | KeyCode::Enter => create_account(model, provider),
            KeyCode::Char('r') => open_form(model, FormKind::Restore),
            KeyCode::Char('j') => open_form(model, FormKind::JoinDevice),
            KeyCode::Char('q') | KeyCode::Esc => model.should_quit = true,
            KeyCode::Char('?') => model.overlay = Some(Overlay::Help),
            _ => {}
        }
        return;
    }
    if model.searching {
        match key.code {
            KeyCode::Esc | KeyCode::Enter => model.searching = false,
            KeyCode::Backspace => {
                model.search.pop();
                model.set_selection(0);
            }
            KeyCode::Char(character) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                model.search.push(character);
                model.set_selection(0);
            }
            _ => {}
        }
        return;
    }
    match key.code {
        KeyCode::Char('q') if key.modifiers.is_empty() => model.should_quit = true,
        KeyCode::Char('?') => model.overlay = Some(Overlay::Help),
        KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            provider.retry_runtime(model)
        }
        KeyCode::Char('/') => model.searching = true,
        KeyCode::Char('1') => model.set_page(Page::Overview),
        KeyCode::Char('2') => model.set_page(Page::Apps),
        KeyCode::Char('3') => model.set_page(Page::People),
        KeyCode::Char('4') => model.set_page(Page::Tunnels),
        KeyCode::Char('5') => model.set_page(Page::Account),
        KeyCode::Tab | KeyCode::Char('l') => {
            model.set_page(Page::ALL[(model.page.index() + 1) % Page::ALL.len()])
        }
        KeyCode::BackTab | KeyCode::Char('h') => {
            model.set_page(Page::ALL[(model.page.index() + Page::ALL.len() - 1) % Page::ALL.len()])
        }
        KeyCode::Down | KeyCode::Char('j') => model.move_selection(1),
        KeyCode::Up | KeyCode::Char('k') => model.move_selection(-1),
        KeyCode::Char('n') => match model.page {
            Page::People => open_form(model, FormKind::Connect),
            Page::Tunnels => open_form(model, FormKind::Tunnel),
            Page::Account => create_invite(model, provider),
            _ => {}
        },
        KeyCode::Char('g') if model.page == Page::People => open_form(model, FormKind::Group),
        KeyCode::Char('m') if model.page == Page::People => {
            open_context_form(model, FormKind::GroupMember)
        }
        KeyCode::Char('s') if model.page == Page::Apps => {
            open_context_form(model, FormKind::ResourceShare)
        }
        KeyCode::Char('s') if model.page == Page::Tunnels => {
            open_context_form(model, FormKind::TunnelAccess)
        }
        KeyCode::Char('o') if model.page == Page::Account => toggle_policy(model, provider),
        KeyCode::Char('e') if model.page == Page::Account => reveal_secret(model),
        KeyCode::Char('c') if model.page == Page::Account => {
            let public_key = model.public_key.clone();
            copy_value(&public_key, model);
        }
        KeyCode::Char('x') if model.page == Page::Account => {
            model.overlay = Some(Overlay::Confirm {
                title: "Log out on this device?".into(),
                detail: "Local provider data stays available when you sign back in.".into(),
                action: DeleteAction::Logout,
            })
        }
        KeyCode::Char('a') => respond_selected(model, provider, true),
        KeyCode::Char('r') => respond_selected(model, provider, false),
        KeyCode::Char('d') | KeyCode::Delete => confirm_selected(model),
        _ => {}
    }
}

fn handle_overlay_key(key: KeyEvent, model: &mut Model, provider: &mut Provider) {
    match model.overlay.as_mut() {
        Some(Overlay::Help | Overlay::Secret(_) | Overlay::Invite(_)) => match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => model.overlay = None,
            KeyCode::Char('c') => copy_overlay(model),
            _ => {}
        },
        Some(Overlay::Confirm { action, .. }) => match key.code {
            KeyCode::Esc | KeyCode::Char('n') => model.overlay = None,
            KeyCode::Enter | KeyCode::Char('y') => {
                let action = action.clone();
                model.overlay = None;
                execute_delete(action, model, provider);
            }
            _ => {}
        },
        Some(Overlay::Form(form)) => match key.code {
            KeyCode::Esc => model.overlay = None,
            KeyCode::Tab | KeyCode::Down => form.active = (form.active + 1) % form.values.len(),
            KeyCode::BackTab | KeyCode::Up => {
                form.active = (form.active + form.values.len() - 1) % form.values.len()
            }
            KeyCode::Backspace => {
                form.values[form.active].pop();
                form.error = None;
            }
            KeyCode::Enter => submit_form(model, provider),
            KeyCode::Char(character) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                form.values[form.active].push(character);
                form.error = None;
            }
            _ => {}
        },
        None => {}
    }
}

fn handle_mouse(kind: MouseEventKind, column: u16, row: u16, model: &mut Model) {
    if model.overlay.is_some() {
        return;
    }
    match kind {
        MouseEventKind::ScrollDown => model.move_selection(1),
        MouseEventKind::ScrollUp => model.move_selection(-1),
        MouseEventKind::Down(MouseButton::Left)
            if model.terminal_size.width >= 92 && column < 25 =>
        {
            for (index, y) in [
                6_u16,
                9,
                12,
                15,
                model.terminal_size.height.saturating_sub(4),
            ]
            .into_iter()
            .enumerate()
            {
                if row.abs_diff(y) <= 1 {
                    model.set_page(Page::ALL[index]);
                    break;
                }
            }
        }
        MouseEventKind::Down(MouseButton::Left) if model.terminal_size.width < 92 && row <= 3 => {
            let width = (model.terminal_size.width / 5).max(1);
            model.set_page(Page::ALL[(column / width).min(4) as usize]);
        }
        _ => {}
    }
}

fn open_form(model: &mut Model, kind: FormKind) {
    let (title, labels, values) = match kind {
        FormKind::Restore => (
            "Restore account",
            vec!["32-byte secret seed"],
            vec![String::new()],
        ),
        FormKind::JoinDevice => (
            "Join existing account",
            vec!["Pairing code or invite JSON", "Device name (optional)"],
            vec![String::new(), String::new()],
        ),
        FormKind::Connect => (
            "Connect to account",
            vec!["Public connection ID", "Message (optional)"],
            vec![String::new(), String::new()],
        ),
        FormKind::Group => ("Create group", vec!["Name (optional)"], vec![String::new()]),
        FormKind::GroupMember | FormKind::ResourceShare | FormKind::TunnelAccess => return,
        FormKind::Tunnel => (
            "Expose service",
            vec!["Name (optional)", "Host", "Port", "Protocol (tcp/udp)"],
            vec![
                String::new(),
                "127.0.0.1".into(),
                String::new(),
                "tcp".into(),
            ],
        ),
    };
    model.overlay = Some(Overlay::Form(Form {
        kind,
        title,
        labels,
        values,
        active: 0,
        error: None,
    }));
}

fn open_context_form(model: &mut Model, kind: FormKind) {
    let form = match kind {
        FormKind::GroupMember => {
            let Some(SocialRow::Group(index)) = model.social_rows().get(model.selection()).cloned()
            else {
                return;
            };
            Form {
                kind,
                title: "Manage group member",
                labels: vec![
                    "Group ID",
                    "Member public ID",
                    "Role (admin/member/spectator/remove)",
                ],
                values: vec![
                    model.snapshot.groups[index].id.clone(),
                    String::new(),
                    "member".into(),
                ],
                active: 1,
                error: None,
            }
        }
        FormKind::ResourceShare => {
            let Some(app_index) = model.filtered_apps().get(model.selection()).copied() else {
                return;
            };
            let app = &model.snapshot.apps[app_index];
            let Some(resource) = model
                .snapshot
                .resources
                .iter()
                .find(|resource| resource.key.app_id == app.id)
            else {
                model.notice("This app has no resources", true);
                return;
            };
            Form {
                kind,
                title: "Share resource",
                labels: vec![
                    "App ID",
                    "Resource ID",
                    "Group ID",
                    "Action (share/unshare)",
                ],
                values: vec![
                    app.id.clone(),
                    resource.key.resource_id.clone(),
                    model
                        .snapshot
                        .groups
                        .first()
                        .map(|group| group.id.clone())
                        .unwrap_or_default(),
                    "share".into(),
                ],
                active: 2,
                error: None,
            }
        }
        FormKind::TunnelAccess => {
            let Some(index) = model.filtered_tunnels().get(model.selection()).copied() else {
                return;
            };
            let tunnel = &model.snapshot.tunnels[index];
            Form {
                kind,
                title: "Tunnel access",
                labels: vec![
                    "Owner app",
                    "Tunnel ID",
                    "Target (account/group)",
                    "Target ID",
                    "Action (allow/revoke)",
                ],
                values: vec![
                    tunnel.owner_app.clone(),
                    tunnel.id.clone(),
                    "account".into(),
                    String::new(),
                    "allow".into(),
                ],
                active: 2,
                error: None,
            }
        }
        _ => return,
    };
    model.overlay = Some(Overlay::Form(form));
}

fn submit_form(model: &mut Model, provider: &mut Provider) {
    let Some(Overlay::Form(form)) = model.overlay.as_ref() else {
        return;
    };
    let kind = form.kind.clone();
    let values = form.values.clone();
    let result = match kind {
        FormKind::Restore => account::restore_from_seed_hex(values[0].trim())
            .and_then(|keypair| provider.start_or_attach(model, keypair)),
        FormKind::JoinDevice => {
            let payload = values[0].trim().to_string();
            if payload.is_empty() {
                Err("Pairing code or invite is required".into())
            } else {
                let name = if values[1].trim().is_empty() {
                    std::env::var("HOSTNAME").unwrap_or_else(|_| "Terminal device".into())
                } else {
                    values[1].trim().to_string()
                };
                provider.start_pairing(payload, name).map(|()| {
                    model.notice("Waiting for approval on the existing device", false);
                })
            }
        }
        FormKind::Connect => {
            let public_key = values[0].trim().to_string();
            if public_key.is_empty() {
                Err("Public connection ID is required".into())
            } else {
                let message = (!values[1].trim().is_empty()).then(|| values[1].trim().to_string());
                provider.management(move |client| async move {
                    client
                        .connect_account(public_key, message)
                        .await
                        .map_err(|error| error.to_string())
                })
            }
        }
        FormKind::Group => {
            let name = fallback_name(values[0].trim(), "Group");
            provider.management(move |client| async move {
                client
                    .create_group(name)
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            })
        }
        FormKind::GroupMember => {
            let group_id = values[0].trim().to_string();
            let public_key = values[1].trim().to_string();
            let role = values[2].trim().to_lowercase();
            if public_key.is_empty() {
                Err("Member public ID is required".into())
            } else if role == "remove" {
                provider.management(move |client| async move {
                    client
                        .remove_group_member(&group_id, &public_key)
                        .await
                        .map_err(|error| error.to_string())
                })
            } else {
                let role = match role.as_str() {
                    "admin" => Ok(centeral_sdk::protocol::GroupRole::Admin),
                    "member" => Ok(centeral_sdk::protocol::GroupRole::Member),
                    "spectator" => Ok(centeral_sdk::protocol::GroupRole::Spectator),
                    _ => Err("Role must be admin, member, spectator, or remove".to_string()),
                };
                role.and_then(|role| {
                    provider.management(move |client| async move {
                        let groups = client.groups().await.map_err(|error| error.to_string())?;
                        let exists = groups
                            .iter()
                            .find(|group| group.id == group_id)
                            .is_some_and(|group| {
                                group
                                    .members
                                    .iter()
                                    .any(|member| member.public_key == public_key)
                            });
                        if exists {
                            client.set_group_role(&group_id, &public_key, role).await
                        } else {
                            client.add_group_member(&group_id, &public_key, role).await
                        }
                        .map_err(|error| error.to_string())
                    })
                })
            }
        }
        FormKind::ResourceShare => {
            let app_id = values[0].trim().to_string();
            let resource_id = values[1].trim().to_string();
            let group_id = values[2].trim().to_string();
            let action = values[3].trim().to_lowercase();
            if group_id.is_empty() {
                Err("Group ID is required".into())
            } else if action != "share" && action != "unshare" {
                Err("Action must be share or unshare".into())
            } else {
                provider.app(app_id, move |client| async move {
                    if action == "share" {
                        client.share_resource(&group_id, &resource_id).await
                    } else {
                        client.unshare_resource(&group_id, &resource_id).await
                    }
                    .map_err(|error| error.to_string())
                })
            }
        }
        FormKind::Tunnel => {
            let name = fallback_name(values[0].trim(), "Service");
            let host = values[1].trim().to_string();
            let port = values[2]
                .trim()
                .parse::<u16>()
                .map_err(|_| "Port must be between 1 and 65535".to_string());
            let transport = match values[3].trim().to_lowercase().as_str() {
                "tcp" => Ok(TunnelTransport::Tcp),
                "udp" => Ok(TunnelTransport::Udp),
                _ => Err("Protocol must be tcp or udp".to_string()),
            };
            match (port, transport) {
                (Ok(port), Ok(transport)) if !host.is_empty() => {
                    let id = format!("manual/{}", hex::encode(rand::random::<[u8; 8]>()));
                    provider.management(move |client| async move {
                        client
                            .register_tunnel(id, name, transport, host, port)
                            .await
                            .map(|_| ())
                            .map_err(|error| error.to_string())
                    })
                }
                (Err(error), _) | (_, Err(error)) => Err(error),
                _ => Err("Target host is required".into()),
            }
        }
        FormKind::TunnelAccess => {
            let owner = values[0].trim().to_string();
            let tunnel_id = values[1].trim().to_string();
            let kind = values[2].trim().to_lowercase();
            let target_id = values[3].trim().to_string();
            let action = values[4].trim().to_lowercase();
            let target = match kind.as_str() {
                "account" => Ok(Target::Account {
                    public_key: target_id,
                }),
                "group" => Ok(Target::Group {
                    group_id: target_id,
                }),
                _ => Err("Target must be account or group".to_string()),
            };
            if values[3].trim().is_empty() {
                Err("Target ID is required".into())
            } else if action != "allow" && action != "revoke" {
                Err("Action must be allow or revoke".into())
            } else {
                target.and_then(|target| {
                    provider.app(owner, move |client| async move {
                        client
                            .set_tunnel_access(&tunnel_id, target, action == "allow")
                            .await
                            .map_err(|error| error.to_string())
                    })
                })
            }
        }
    };
    match result {
        Ok(()) => {
            model.overlay = None;
            provider.refresh(model);
            model.notice("Change applied", false);
        }
        Err(error) => {
            if let Some(Overlay::Form(form)) = model.overlay.as_mut() {
                form.error = Some(error);
            }
        }
    }
}

fn create_account(model: &mut Model, provider: &mut Provider) {
    match account::create_account().and_then(|keypair| provider.start_or_attach(model, keypair)) {
        Ok(()) => model.notice("Account ready", false),
        Err(error) => model.notice(error, true),
    }
}

fn create_invite(model: &mut Model, provider: &Provider) {
    if !model.dht_online {
        model.notice(
            "Peer networking must be online before creating a device invite",
            true,
        );
        return;
    }
    let result = provider.management(|client| async move {
        client
            .create_device_invite(Duration::from_secs(15 * 60))
            .await
            .map_err(|error| error.to_string())?
            .pairing_payload()
            .map_err(|error| error.to_string())
    });
    match result {
        Ok(invite) => model.overlay = Some(Overlay::Invite(invite)),
        Err(error) => model.notice(error, true),
    }
}

fn toggle_policy(model: &mut Model, provider: &Provider) {
    let policy = match model.snapshot.connection_policy {
        ConnectionPolicy::Open => ConnectionPolicy::Mutual,
        ConnectionPolicy::Mutual => ConnectionPolicy::Open,
    };
    match provider.management(move |client| async move {
        client
            .set_connection_policy(policy)
            .await
            .map_err(|error| error.to_string())
    }) {
        Ok(()) => {
            model.snapshot.connection_policy = policy;
            model.notice("Connection policy updated", false);
        }
        Err(error) => model.notice(error, true),
    }
}

fn reveal_secret(model: &mut Model) {
    match account::export_seed_hex() {
        Ok(secret) => model.overlay = Some(Overlay::Secret(secret)),
        Err(error) => model.notice(error, true),
    }
}

fn respond_selected(model: &mut Model, provider: &mut Provider, accept: bool) {
    let result = match model.page {
        Page::People => model
            .social_rows()
            .get(model.selection())
            .and_then(|row| {
                if let SocialRow::Request(index) = row {
                    Some(model.snapshot.connection_requests[*index].id.clone())
                } else {
                    None
                }
            })
            .map(|id| {
                provider.management(move |client| async move {
                    client
                        .respond_to_connection(&id, accept)
                        .await
                        .map_err(|error| error.to_string())
                })
            }),
        Page::Account => model
            .account_rows()
            .get(model.selection())
            .and_then(|row| {
                if let AccountRow::Pairing(index) = row {
                    Some(model.snapshot.device_pairing_requests[*index].id.clone())
                } else {
                    None
                }
            })
            .map(|id| {
                provider.management(move |client| async move {
                    client
                        .respond_to_device_pairing(&id, accept)
                        .await
                        .map_err(|error| error.to_string())
                })
            }),
        _ => None,
    };
    if let Some(result) = result {
        match result {
            Ok(()) => {
                provider.refresh(model);
                model.notice(
                    if accept {
                        "Request approved"
                    } else {
                        "Request declined"
                    },
                    false,
                );
            }
            Err(error) => model.notice(error, true),
        }
    }
}

fn confirm_selected(model: &mut Model) {
    let selected = model.selection();
    let choice = match model.page {
        Page::Apps => model.filtered_apps().get(selected).map(|index| {
            let app = &model.snapshot.apps[*index];
            (
                format!("Delete {}?", app.display_name),
                "Resources and tunnels owned by this app will be removed.".into(),
                DeleteAction::App(app.id.clone()),
            )
        }),
        Page::People => model.social_rows().get(selected).and_then(|row| match row {
            SocialRow::Group(index) => {
                let group = &model.snapshot.groups[*index];
                Some((
                    format!("Delete {}?", group.name),
                    "This removes the group for every member.".into(),
                    DeleteAction::Group(group.id.clone()),
                ))
            }
            SocialRow::Person(index) => {
                let person = &model.snapshot.people[*index];
                Some((
                    "Remove connection?".into(),
                    short_key(&person.public_key),
                    DeleteAction::Person(person.public_key.clone()),
                ))
            }
            SocialRow::Request(_) => None,
        }),
        Page::Tunnels => model.filtered_tunnels().get(selected).map(|index| {
            let tunnel = &model.snapshot.tunnels[*index];
            (
                format!("Close {}?", tunnel.display_name),
                format!("{}:{}", tunnel.host, tunnel.port),
                DeleteAction::Tunnel(tunnel.owner_app.clone(), tunnel.id.clone()),
            )
        }),
        Page::Account => model.account_rows().get(selected).and_then(|row| {
            if let AccountRow::Device(index) = row {
                let device = &model.snapshot.devices[*index];
                (!device.current).then(|| {
                    (
                        format!("Revoke {}?", device.name),
                        "This device will lose access to the account.".into(),
                        DeleteAction::Device(device.id.clone()),
                    )
                })
            } else {
                None
            }
        }),
        Page::Overview => None,
    };
    if let Some((title, detail, action)) = choice {
        model.overlay = Some(Overlay::Confirm {
            title,
            detail,
            action,
        });
    }
}

fn execute_delete(action: DeleteAction, model: &mut Model, provider: &mut Provider) {
    let is_logout = matches!(action, DeleteAction::Logout);
    let result = match action {
        DeleteAction::App(id) => provider.app(id, |client| async move {
            client
                .unregister_app()
                .await
                .map_err(|error| error.to_string())
        }),
        DeleteAction::Group(id) => provider.management(move |client| async move {
            client
                .delete_group(&id)
                .await
                .map_err(|error| error.to_string())
        }),
        DeleteAction::Person(key) => provider.management(move |client| async move {
            client
                .disconnect_account(&key)
                .await
                .map_err(|error| error.to_string())
        }),
        DeleteAction::Tunnel(owner, id) => provider.app(owner, move |client| async move {
            client
                .remove_tunnel(&id)
                .await
                .map_err(|error| error.to_string())
        }),
        DeleteAction::Device(id) => provider.management(move |client| async move {
            client
                .revoke_device(&id)
                .await
                .map_err(|error| error.to_string())
        }),
        DeleteAction::Logout => account::logout(),
    };
    match result {
        Ok(()) => {
            if is_logout {
                provider.service = None;
                provider.swarm = None;
                provider.registry_modified = None;
                model.public_key.clear();
                model.snapshot = service::UiSnapshot::default();
                model.provider_online = false;
                model.dht_online = false;
                model.connected_paths = 0;
            } else {
                provider.refresh(model);
            }
            model.notice("Done", false);
        }
        Err(error) => model.notice(error, true),
    }
}

fn copy_overlay(model: &mut Model) {
    match model.overlay.as_ref() {
        Some(Overlay::Secret(_)) => {
            model.notice("Recovery key copy is disabled in terminal mode", true);
        }
        Some(Overlay::Invite(_)) => {
            model.notice("Device invite copy is disabled in terminal mode", true);
        }
        _ => {}
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(a >> 2) as usize] as char);
        out.push(TABLE[(((a & 0x03) << 4) | (b >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b & 0x0f) << 2) | (c >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(c & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn copy_value(value: &str, model: &mut Model) {
    print!("\x1b]52;c;{}\x07", base64_encode(value.as_bytes()));
    let _ = io::stdout().flush();
    model.notice("Copied through terminal clipboard", false);
}

fn draw(frame: &mut Frame<'_>, model: &mut Model) {
    let area = frame.area();
    model.terminal_size = area;
    let palette = Palette::detect();
    frame.render_widget(
        Block::new().style(Style::new().bg(palette.canvas).fg(palette.text)),
        area,
    );
    if model.public_key.is_empty() {
        draw_welcome(frame, area, model, palette);
    } else if area.width >= 92 {
        draw_wide(frame, area, model, palette);
    } else {
        draw_compact(frame, area, model, palette);
    }
    if let Some(overlay) = &model.overlay {
        draw_overlay(frame, area, overlay, palette, model.tick);
    }
    if let Some((message, _, error)) = &model.toast {
        draw_toast(frame, area, message, *error, palette);
    }
}

#[derive(Clone, Copy)]
struct Palette {
    canvas: Color,
    raised: Color,
    elevated: Color,
    shadow: Color,
    text: Color,
    soft: Color,
    faint: Color,
    accent: Color,
    danger: Color,
    ok: Color,
}

impl Palette {
    fn detect() -> Self {
        let light = std::env::var("COLORFGBG")
            .ok()
            .and_then(|value| value.rsplit(';').next()?.parse::<u8>().ok())
            .is_some_and(|bg| bg >= 7 && bg != 8);
        if light {
            Self {
                canvas: Color::Reset,
                raised: Color::Reset,
                elevated: Color::Indexed(254),
                shadow: Color::Reset,
                text: Color::Reset,
                soft: Color::DarkGray,
                faint: Color::Gray,
                accent: Color::Blue,
                danger: Color::Red,
                ok: Color::Green,
            }
        } else {
            Self {
                canvas: Color::Reset,
                raised: Color::Reset,
                elevated: Color::Indexed(236),
                shadow: Color::Reset,
                text: Color::Reset,
                soft: Color::Gray,
                faint: Color::DarkGray,
                accent: Color::LightBlue,
                danger: Color::LightRed,
                ok: Color::LightGreen,
            }
        }
    }
}

fn draw_welcome(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    let width = area.width.min(70);
    let panel = centered(area, width, 20);
    shadow(frame, panel, palette);
    frame.render_widget(
        Block::bordered()
            .border_set(border::ROUNDED)
            .border_style(Style::new().fg(palette.elevated))
            .style(Style::new().bg(palette.raised))
            .padding(Padding::uniform(2)),
        panel,
    );
    let inner = panel.inner(Margin {
        horizontal: 4,
        vertical: 3,
    });
    let pulse = ["◆", "◇", "◈", "◇"][(model.tick as usize / 3) % 4];
    let body = Text::from(vec![
        Line::from(vec![
            Span::styled(pulse, Style::new().fg(palette.accent)),
            Span::styled(
                "  CENTERAL",
                Style::new().fg(palette.text).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::default(),
        Line::styled("PRIVATE P2P CONTROL PLANE", Style::new().fg(palette.faint)),
        Line::default(),
        Line::default(),
        Line::from(vec![
            Span::styled(
                " ENTER ",
                Style::new()
                    .bg(palette.accent)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("  Create account", Style::new().fg(palette.text)),
        ]),
        Line::default(),
        Line::from(vec![
            Span::styled(" R ", Style::new().bg(palette.elevated).fg(palette.text)),
            Span::styled("      Restore from secret", Style::new().fg(palette.soft)),
        ]),
        Line::default(),
        Line::from(vec![
            Span::styled(" J ", Style::new().bg(palette.elevated).fg(palette.text)),
            Span::styled("      Join existing account", Style::new().fg(palette.soft)),
        ]),
        Line::default(),
        Line::styled("? help   q quit", Style::new().fg(palette.faint)),
    ]);
    frame.render_widget(Paragraph::new(body).alignment(Alignment::Left), inner);
}

fn draw_wide(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    let chunks = Layout::horizontal([Constraint::Length(26), Constraint::Min(50)]).split(area);
    draw_sidebar(frame, chunks[0], model, palette);
    draw_workspace(
        frame,
        chunks[1].inner(Margin {
            horizontal: 3,
            vertical: 1,
        }),
        model,
        palette,
    );
}

fn draw_compact(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    let chunks = Layout::vertical([Constraint::Length(4), Constraint::Min(8)]).split(area);
    let widths = [Constraint::Ratio(1, 5); 5];
    let tabs = Layout::horizontal(widths).split(chunks[0]);
    for (page, tab) in Page::ALL.into_iter().zip(tabs.iter()) {
        let style = if page == model.page {
            Style::new()
                .bg(palette.elevated)
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(palette.faint)
        };
        frame.render_widget(
            Paragraph::new(format!(
                "{} {}",
                page.glyph(),
                if area.width > 46 { page.label() } else { "" }
            ))
            .alignment(Alignment::Center)
            .style(style),
            *tab,
        );
    }
    draw_workspace(
        frame,
        chunks[1].inner(Margin {
            horizontal: 2,
            vertical: 1,
        }),
        model,
        palette,
    );
}

fn draw_sidebar(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    frame.render_widget(Block::new().style(Style::new().bg(palette.raised)), area);
    let inner = area.inner(Margin {
        horizontal: 2,
        vertical: 2,
    });
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("◆", Style::new().fg(palette.accent)),
            Span::styled(
                "  Centeral",
                Style::new().fg(palette.text).add_modifier(Modifier::BOLD),
            ),
        ])),
        Rect::new(inner.x, inner.y, inner.width, 2),
    );
    for (index, page) in Page::ALL[..4].iter().enumerate() {
        let y = inner.y + 4 + index as u16 * 3;
        draw_nav_item(
            frame,
            Rect::new(inner.x, y, inner.width, 2),
            *page,
            model,
            palette,
        );
    }
    draw_nav_item(
        frame,
        Rect::new(inner.x, inner.bottom().saturating_sub(3), inner.width, 2),
        Page::Account,
        model,
        palette,
    );
    frame.render_widget(
        Block::new().style(Style::new().bg(palette.shadow)),
        Rect::new(area.right().saturating_sub(1), area.y, 1, area.height),
    );
}

fn draw_nav_item(frame: &mut Frame<'_>, area: Rect, page: Page, model: &Model, palette: Palette) {
    let active = page == model.page;
    let phase = model.transition.min(8) as u16;
    let width = if active {
        area.width.min(8 + phase * 2)
    } else {
        area.width
    };
    let style = if active {
        Style::new()
            .bg(palette.elevated)
            .fg(palette.text)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(palette.soft)
    };
    frame.render_widget(
        Block::new().style(style),
        Rect::new(area.x, area.y, width, area.height),
    );
    frame.render_widget(
        Paragraph::new(format!(" {}  {}", page.glyph(), page.label())).style(style),
        area,
    );
    if active {
        frame.render_widget(
            Block::new().style(Style::new().bg(palette.accent)),
            Rect::new(area.x, area.y, 1, area.height),
        );
    }
}

fn draw_workspace(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    let chunks = Layout::vertical([
        Constraint::Length(4),
        Constraint::Min(8),
        Constraint::Length(2),
    ])
    .split(area);
    let activity = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"][(model.tick as usize) % 10];
    let heading = Line::from(vec![
        Span::styled(
            model.page.label(),
            Style::new().fg(palette.text).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            activity,
            Style::new().fg(if model.provider_online {
                palette.accent
            } else {
                palette.danger
            }),
        ),
    ]);
    frame.render_widget(Paragraph::new(heading), chunks[0]);
    match model.page {
        Page::Overview => draw_overview(frame, chunks[1], model, palette),
        Page::Apps => draw_apps(frame, chunks[1], model, palette),
        Page::People => draw_people(frame, chunks[1], model, palette),
        Page::Tunnels => draw_tunnels(frame, chunks[1], model, palette),
        Page::Account => draw_account(frame, chunks[1], model, palette),
    }
    draw_keybar(frame, chunks[2], model, palette);
}

fn draw_overview(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    let vertical = Layout::vertical([
        Constraint::Length(5),
        Constraint::Length(1),
        Constraint::Min(8),
    ])
    .split(area);
    let stats = Layout::horizontal([Constraint::Ratio(1, 4); 4]).split(vertical[0]);
    for ((value, label), rect) in [
        (model.snapshot.apps.len(), "APPS"),
        (model.snapshot.groups.len(), "GROUPS"),
        (
            model
                .snapshot
                .people
                .iter()
                .filter(|person| person.status == ConnectionStatus::Connected)
                .count(),
            "CONNECTIONS",
        ),
        (model.snapshot.tunnels.len(), "TUNNELS"),
    ]
    .into_iter()
    .zip(stats.iter())
    {
        frame.render_widget(
            Paragraph::new(Text::from(vec![
                Line::styled(
                    format!("{value:02}"),
                    Style::new().fg(palette.text).add_modifier(Modifier::BOLD),
                ),
                Line::styled(label, Style::new().fg(palette.faint)),
            ])),
            *rect,
        );
    }
    let panels = if area.width > 64 {
        Layout::horizontal([Constraint::Ratio(1, 2), Constraint::Ratio(1, 2)]).split(vertical[2])
    } else {
        Layout::vertical([Constraint::Ratio(1, 2), Constraint::Ratio(1, 2)]).split(vertical[2])
    };
    let connection = vec![
        (
            "HyperDHT",
            if model.dht_online {
                "Ready".into()
            } else if model.provider_online {
                "Managed by provider".into()
            } else {
                "Offline".into()
            },
        ),
        (
            "Connected accounts",
            model
                .snapshot
                .people
                .iter()
                .filter(|person| person.status == ConnectionStatus::Connected)
                .count()
                .to_string(),
        ),
        ("Active peer paths", model.connected_paths.to_string()),
        (
            "Requests waiting",
            (model.snapshot.connection_requests.len()
                + model.snapshot.device_pairing_requests.len())
            .to_string(),
        ),
    ];
    let provider = vec![
        (
            "IPC",
            if model.provider_online {
                "Attached".into()
            } else {
                "Unavailable".into()
            },
        ),
        ("Registered apps", model.snapshot.apps.len().to_string()),
        (
            "Managed resources",
            model.snapshot.resources.len().to_string(),
        ),
        (
            "Hyperdrives",
            model
                .snapshot
                .resources
                .iter()
                .filter(|resource| {
                    matches!(
                        resource.kind,
                        centeral_sdk::protocol::ResourceKind::Hyperdrive
                    )
                })
                .count()
                .to_string(),
        ),
    ];
    draw_data_panel(
        frame,
        panels[0].inner(Margin {
            horizontal: 0,
            vertical: 1,
        }),
        "CONNECTION",
        &connection,
        palette,
    );
    draw_data_panel(
        frame,
        panels[1].inner(Margin {
            horizontal: 1,
            vertical: 1,
        }),
        "PROVIDER",
        &provider,
        palette,
    );
}

fn draw_data_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    rows: &[(&str, String)],
    palette: Palette,
) {
    shadow(frame, area, palette);
    frame.render_widget(
        Block::new()
            .style(Style::new().bg(palette.raised))
            .padding(Padding::uniform(1)),
        area,
    );
    let inner = area.inner(Margin {
        horizontal: 2,
        vertical: 1,
    });
    frame.render_widget(
        Paragraph::new(Line::styled(title, Style::new().fg(palette.faint))),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );
    for (index, (label, value)) in rows.iter().enumerate() {
        let y = inner.y + 2 + index as u16 * 2;
        if y >= inner.bottom() {
            break;
        }
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(*label, Style::new().fg(palette.soft)),
                Span::raw(" "),
                Span::styled(value, Style::new().fg(palette.faint)),
            ]))
            .alignment(Alignment::Left),
            Rect::new(inner.x, y, inner.width, 1),
        );
    }
}

fn draw_apps(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    let indices = model.filtered_apps();
    let rows: Vec<ListItem<'_>> = indices
        .iter()
        .map(|index| {
            let app = &model.snapshot.apps[*index];
            ListItem::new(Text::from(vec![
                Line::styled(&app.display_name, Style::new().fg(palette.text)),
                Line::styled(&app.id, Style::new().fg(palette.faint)),
            ]))
        })
        .collect();
    let selected = indices.get(model.selection()).copied();
    draw_master_detail(
        frame,
        area,
        rows,
        model.selection(),
        palette,
        |frame, detail| {
            if let Some(index) = selected {
                let app = &model.snapshot.apps[index];
                let resources: Vec<_> = model
                    .snapshot
                    .resources
                    .iter()
                    .filter(|resource| resource.key.app_id == app.id)
                    .collect();
                let mut lines = vec![
                    Line::styled(
                        &app.display_name,
                        Style::new().fg(palette.text).add_modifier(Modifier::BOLD),
                    ),
                    Line::styled(&app.id, Style::new().fg(palette.faint)),
                    Line::default(),
                    Line::styled(
                        format!("{} RESOURCES", resources.len()),
                        Style::new().fg(palette.faint),
                    ),
                ];
                for resource in resources {
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("  {}", resource_kind(resource.kind)),
                            Style::new().fg(palette.accent),
                        ),
                        Span::styled(
                            format!("  {}", resource.display_name),
                            Style::new().fg(palette.soft),
                        ),
                    ]));
                    lines.push(Line::styled(
                        format!("     {}", short_key(&resource.public_key)),
                        Style::new().fg(palette.faint),
                    ));
                }
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), detail);
            } else {
                empty(frame, detail, "No apps registered", palette);
            }
        },
    );
}

fn draw_people(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    let rows_data = model.social_rows();
    let items: Vec<ListItem<'_>> = rows_data
        .iter()
        .map(|row| match row {
            SocialRow::Request(index) => {
                let request = &model.snapshot.connection_requests[*index];
                ListItem::new(Text::from(vec![
                    Line::styled("Connection request", Style::new().fg(palette.accent)),
                    Line::styled(
                        short_key(&request.public_key),
                        Style::new().fg(palette.faint),
                    ),
                ]))
            }
            SocialRow::Group(index) => {
                let group = &model.snapshot.groups[*index];
                ListItem::new(Text::from(vec![
                    Line::styled(&group.name, Style::new().fg(palette.text)),
                    Line::styled(
                        format!("Group · {} members", group.members.len()),
                        Style::new().fg(palette.faint),
                    ),
                ]))
            }
            SocialRow::Person(index) => {
                let person = &model.snapshot.people[*index];
                ListItem::new(Text::from(vec![
                    Line::styled(
                        person.display_name.as_deref().unwrap_or("Unnamed account"),
                        Style::new().fg(palette.text),
                    ),
                    Line::styled(
                        short_key(&person.public_key),
                        Style::new().fg(palette.faint),
                    ),
                ]))
            }
        })
        .collect();
    let selected = rows_data.get(model.selection()).cloned();
    draw_master_detail(
        frame,
        area,
        items,
        model.selection(),
        palette,
        |frame, detail| match selected {
            Some(SocialRow::Request(index)) => {
                let request = &model.snapshot.connection_requests[index];
                detail_text(
                    frame,
                    detail,
                    "Connection request",
                    &[
                        (&short_key(&request.public_key), palette.soft),
                        ("A accept   R decline", palette.accent),
                    ],
                    palette,
                );
            }
            Some(SocialRow::Group(index)) => {
                let group = &model.snapshot.groups[index];
                let mut lines = vec![
                    Line::styled(
                        &group.name,
                        Style::new().fg(palette.text).add_modifier(Modifier::BOLD),
                    ),
                    Line::styled(&group.id, Style::new().fg(palette.faint)),
                    Line::default(),
                    Line::styled("MEMBERS", Style::new().fg(palette.faint)),
                ];
                for member in &group.members {
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("{:?}", member.role),
                            Style::new().fg(palette.accent),
                        ),
                        Span::styled(
                            format!("  {}", short_key(&member.public_key)),
                            Style::new().fg(palette.soft),
                        ),
                    ]));
                }
                lines.push(Line::default());
                lines.push(Line::styled(
                    format!("{} shared resources", group.resources.len()),
                    Style::new().fg(palette.faint),
                ));
                frame.render_widget(Paragraph::new(lines), detail);
            }
            Some(SocialRow::Person(index)) => {
                let person = &model.snapshot.people[index];
                detail_text(
                    frame,
                    detail,
                    person.display_name.as_deref().unwrap_or("Account"),
                    &[
                        (&short_key(&person.public_key), palette.soft),
                        (&format!("{:?}", person.status), palette.accent),
                    ],
                    palette,
                );
            }
            None => empty(frame, detail, "No people or groups", palette),
        },
    );
}

fn draw_tunnels(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    let indices = model.filtered_tunnels();
    let items: Vec<ListItem<'_>> = indices
        .iter()
        .map(|index| {
            let tunnel = &model.snapshot.tunnels[*index];
            ListItem::new(Text::from(vec![
                Line::styled(&tunnel.display_name, Style::new().fg(palette.text)),
                Line::styled(
                    format!("{:?} · {} targets", tunnel.transport, tunnel.allowed.len()),
                    Style::new().fg(palette.faint),
                ),
            ]))
        })
        .collect();
    let selected = indices.get(model.selection()).copied();
    draw_master_detail(
        frame,
        area,
        items,
        model.selection(),
        palette,
        |frame, detail| {
            if let Some(index) = selected {
                let tunnel = &model.snapshot.tunnels[index];
                let mut lines = vec![
                    Line::styled(
                        &tunnel.display_name,
                        Style::new().fg(palette.text).add_modifier(Modifier::BOLD),
                    ),
                    Line::styled(
                        format!("{:?}  {}:{}", tunnel.transport, tunnel.host, tunnel.port),
                        Style::new().fg(palette.accent),
                    ),
                    Line::styled(
                        format!("by {}", tunnel.owner_app),
                        Style::new().fg(palette.faint),
                    ),
                    Line::default(),
                    Line::styled("EXPOSED TO", Style::new().fg(palette.faint)),
                ];
                if tunnel.allowed.is_empty() {
                    lines.push(Line::styled("  Nobody", Style::new().fg(palette.soft)));
                }
                for target in &tunnel.allowed {
                    lines.push(Line::styled(
                        format!("  {}", target_label(target)),
                        Style::new().fg(palette.soft),
                    ));
                }
                frame.render_widget(Paragraph::new(lines), detail);
            } else {
                empty(frame, detail, "No active tunnels", palette);
            }
        },
    );
}

fn draw_account(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    let vertical = Layout::vertical([Constraint::Length(7), Constraint::Min(7)]).split(area);
    shadow(frame, vertical[0], palette);
    frame.render_widget(
        Block::new()
            .style(Style::new().bg(palette.raised))
            .padding(Padding::uniform(1)),
        vertical[0],
    );
    let policy = match model.snapshot.connection_policy {
        ConnectionPolicy::Open => "OPEN",
        ConnectionPolicy::Mutual => "MUTUAL",
    };
    frame.render_widget(
        Paragraph::new(Text::from(vec![
            Line::styled("PUBLIC CONNECTION ID", Style::new().fg(palette.faint)),
            Line::styled(
                short_key_long(&model.public_key),
                Style::new().fg(palette.text).add_modifier(Modifier::BOLD),
            ),
            Line::from(vec![
                Span::styled("POLICY  ", Style::new().fg(palette.faint)),
                Span::styled(policy, Style::new().fg(palette.accent)),
            ]),
        ])),
        vertical[0].inner(Margin {
            horizontal: 2,
            vertical: 1,
        }),
    );
    let rows_data = model.account_rows();
    let items: Vec<ListItem<'_>> = rows_data
        .iter()
        .map(|row| match row {
            AccountRow::Pairing(index) => {
                let request = &model.snapshot.device_pairing_requests[*index];
                ListItem::new(Text::from(vec![
                    Line::styled(
                        format!("Approve {}?", request.device_name),
                        Style::new().fg(palette.accent),
                    ),
                    Line::styled(&request.platform, Style::new().fg(palette.faint)),
                ]))
            }
            AccountRow::Device(index) => {
                let device = &model.snapshot.devices[*index];
                ListItem::new(Text::from(vec![
                    Line::styled(
                        format!(
                            "{}{}",
                            device.name,
                            if device.current {
                                " · THIS DEVICE"
                            } else {
                                ""
                            }
                        ),
                        Style::new().fg(palette.text),
                    ),
                    Line::styled(
                        format!("{} · {}", device.platform, short_key(&device.id)),
                        Style::new().fg(palette.faint),
                    ),
                ]))
            }
        })
        .collect();
    let selected = rows_data.get(model.selection()).cloned();
    draw_master_detail(
        frame,
        vertical[1].inner(Margin {
            horizontal: 0,
            vertical: 1,
        }),
        items,
        model.selection(),
        palette,
        |frame, detail| match selected {
            Some(AccountRow::Pairing(index)) => {
                let request = &model.snapshot.device_pairing_requests[index];
                detail_text(
                    frame,
                    detail,
                    &request.device_name,
                    &[
                        (&request.platform, palette.soft),
                        ("A approve   R decline", palette.accent),
                    ],
                    palette,
                );
            }
            Some(AccountRow::Device(index)) => {
                let device = &model.snapshot.devices[index];
                detail_text(
                    frame,
                    detail,
                    &device.name,
                    &[
                        (&device.platform, palette.soft),
                        (&short_key_long(&device.id), palette.faint),
                        (
                            if device.current {
                                "Current device"
                            } else {
                                "D revoke"
                            },
                            if device.current {
                                palette.ok
                            } else {
                                palette.danger
                            },
                        ),
                    ],
                    palette,
                );
            }
            None => empty(frame, detail, "No devices", palette),
        },
    );
}

fn draw_master_detail(
    frame: &mut Frame<'_>,
    area: Rect,
    items: Vec<ListItem<'_>>,
    selected: usize,
    palette: Palette,
    detail: impl FnOnce(&mut Frame<'_>, Rect),
) {
    if area.width < 68 {
        let block = Block::new()
            .style(Style::new().bg(palette.raised))
            .padding(Padding::horizontal(1));
        let mut state = ratatui::widgets::ListState::default()
            .with_selected((!items.is_empty()).then_some(selected));
        StatefulWidget::render(
            List::new(items)
                .block(block)
                .highlight_style(
                    Style::new()
                        .bg(palette.elevated)
                        .fg(palette.accent)
                        .add_modifier(Modifier::BOLD),
                )
                .highlight_symbol("▌ "),
            area,
            frame.buffer_mut(),
            &mut state,
        );
    } else {
        let columns = Layout::horizontal([Constraint::Percentage(38), Constraint::Percentage(62)])
            .split(area);
        let mut state = ratatui::widgets::ListState::default()
            .with_selected((!items.is_empty()).then_some(selected));
        StatefulWidget::render(
            List::new(items)
                .block(
                    Block::new()
                        .style(Style::new().bg(palette.raised))
                        .padding(Padding::uniform(1)),
                )
                .highlight_style(
                    Style::new()
                        .bg(palette.elevated)
                        .fg(palette.accent)
                        .add_modifier(Modifier::BOLD),
                )
                .highlight_symbol("▌ "),
            columns[0],
            frame.buffer_mut(),
            &mut state,
        );
        let detail_area = columns[1].inner(Margin {
            horizontal: 3,
            vertical: 1,
        });
        detail(frame, detail_area);
    }
}

fn detail_text(
    frame: &mut Frame<'_>,
    area: Rect,
    heading: &str,
    rows: &[(&str, Color)],
    palette: Palette,
) {
    let mut lines = vec![
        Line::styled(
            heading,
            Style::new().fg(palette.text).add_modifier(Modifier::BOLD),
        ),
        Line::default(),
    ];
    lines.extend(
        rows.iter()
            .map(|(value, color)| Line::styled(*value, Style::new().fg(*color))),
    );
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), area);
}

fn draw_keybar(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    let context = match model.page {
        Page::People => "n connect  g group  m member  a/r respond  d remove",
        Page::Tunnels => "n expose  s access  d close",
        Page::Account => "n device  o policy  c copy ID  e secret  x logout",
        Page::Apps => "s share  d remove",
        Page::Overview => "",
    };
    let left = if model.searching {
        format!("SEARCH  {}█", model.search)
    } else if model.search.is_empty() {
        context.into()
    } else {
        format!("/{0}  ·  {context}", model.search)
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                left,
                Style::new().fg(if model.searching {
                    palette.accent
                } else {
                    palette.faint
                }),
            ),
            Span::styled(
                "    1–5 navigate  / search  ? help  q quit",
                Style::new().fg(palette.faint),
            ),
        ])),
        area,
    );
}

fn draw_overlay(frame: &mut Frame<'_>, area: Rect, overlay: &Overlay, palette: Palette, tick: u64) {
    frame.render_widget(
        Block::new().style(Style::new().bg(Color::Indexed(if is_light(palette) {
            250
        } else {
            232
        }))),
        area,
    );
    let height = match overlay {
        Overlay::Help => 22,
        Overlay::Form(form) => 9 + form.values.len() as u16 * 3,
        Overlay::Confirm { .. } => 11,
        Overlay::Secret(_) | Overlay::Invite(_) => 14,
    };
    let panel = centered(
        area,
        area.width.min(68),
        height.min(area.height.saturating_sub(2)),
    );
    frame.render_widget(Clear, panel);
    shadow(frame, panel, palette);
    frame.render_widget(
        Block::bordered()
            .border_set(border::ROUNDED)
            .border_style(Style::new().fg(palette.faint))
            .style(Style::new().bg(palette.raised))
            .padding(Padding::uniform(1)),
        panel,
    );
    let inner = panel.inner(Margin {
        horizontal: 3,
        vertical: 2,
    });
    match overlay {
        Overlay::Help => {
            let rows = [
                "KEYBOARD",
                "1–5 / Tab   Switch page",
                "j k / ↑ ↓   Select",
                "/            Search current page",
                "n            New contextual action",
                "g            Create group",
                "a / r        Approve / reject request",
                "d            Remove selected item",
                "o            Toggle connection policy",
                "Ctrl-R       Retry provider / peer network",
                "e            Export account secret",
                "q            Quit TUI",
                "",
                "Mouse navigation and scrolling are enabled.",
            ];
            frame.render_widget(
                Paragraph::new(rows.join("\n")).style(Style::new().fg(palette.soft)),
                inner,
            );
        }
        Overlay::Form(form) => {
            frame.render_widget(
                Paragraph::new(form.title)
                    .style(Style::new().fg(palette.text).add_modifier(Modifier::BOLD)),
                Rect::new(inner.x, inner.y, inner.width, 1),
            );
            for (index, (label, value)) in form.labels.iter().zip(&form.values).enumerate() {
                let y = inner.y + 2 + index as u16 * 3;
                frame.render_widget(
                    Paragraph::new(*label).style(Style::new().fg(palette.faint)),
                    Rect::new(inner.x, y, inner.width, 1),
                );
                let cursor = if index == form.active && (tick / 6).is_multiple_of(2) {
                    "█"
                } else {
                    ""
                };
                let content = if matches!(form.kind, FormKind::Restore) && !value.is_empty() {
                    format!(
                        "{}{}",
                        "•".repeat(value.chars().count().min(inner.width as usize - 2)),
                        cursor
                    )
                } else {
                    format!("{value}{cursor}")
                };
                frame.render_widget(
                    Paragraph::new(content).style(
                        Style::new()
                            .bg(if index == form.active {
                                palette.elevated
                            } else {
                                palette.canvas
                            })
                            .fg(palette.text),
                    ),
                    Rect::new(inner.x, y + 1, inner.width, 1),
                );
            }
            if let Some(error) = &form.error {
                frame.render_widget(
                    Paragraph::new(error.as_str()).style(Style::new().fg(palette.danger)),
                    Rect::new(inner.x, inner.bottom().saturating_sub(1), inner.width, 1),
                );
            }
        }
        Overlay::Confirm { title, detail, .. } => {
            frame.render_widget(
                Paragraph::new(Text::from(vec![
                    Line::styled(
                        title,
                        Style::new().fg(palette.text).add_modifier(Modifier::BOLD),
                    ),
                    Line::default(),
                    Line::styled(detail, Style::new().fg(palette.soft)),
                    Line::default(),
                    Line::styled(
                        "Enter / Y confirm    Esc / N cancel",
                        Style::new().fg(palette.danger),
                    ),
                ]))
                .wrap(Wrap { trim: true }),
                inner,
            );
        }
        Overlay::Secret(secret) => draw_code(
            frame,
            inner,
            "SECRET ACCOUNT SEED",
            secret,
            "Clipboard disabled   Enter close",
            palette,
        ),
        Overlay::Invite(invite) => draw_code(
            frame,
            inner,
            "DEVICE INVITE",
            invite,
            "Clipboard disabled   Enter close",
            palette,
        ),
    }
}

fn draw_code(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    value: &str,
    hint: &str,
    palette: Palette,
) {
    frame.render_widget(
        Paragraph::new(Text::from(vec![
            Line::styled(title, Style::new().fg(palette.faint)),
            Line::default(),
            Line::styled(value, Style::new().fg(palette.text)),
            Line::default(),
            Line::styled(hint, Style::new().fg(palette.accent)),
        ]))
        .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_toast(frame: &mut Frame<'_>, area: Rect, message: &str, error: bool, palette: Palette) {
    let width = (message.chars().count() as u16 + 6).clamp(24, area.width.saturating_sub(4));
    let toast = Rect::new(
        area.right().saturating_sub(width + 2),
        area.bottom().saturating_sub(5),
        width,
        3,
    );
    shadow(frame, toast, palette);
    frame.render_widget(
        Paragraph::new(message)
            .style(Style::new().bg(palette.elevated).fg(if error {
                palette.danger
            } else {
                palette.ok
            }))
            .block(Block::new().padding(Padding::horizontal(2))),
        toast,
    );
}

fn shadow(frame: &mut Frame<'_>, area: Rect, palette: Palette) {
    if area.width == 0 || area.height == 0 || palette.shadow == Color::Reset {
        return;
    }
    let shadow = Rect::new(
        (area.x + 1).min(frame.area().right()),
        (area.y + 1).min(frame.area().bottom()),
        area.width
            .min(frame.area().right().saturating_sub(area.x + 1)),
        area.height
            .min(frame.area().bottom().saturating_sub(area.y + 1)),
    );
    frame.render_widget(Block::new().style(Style::new().bg(palette.shadow)), shadow);
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    )
}

fn empty(frame: &mut Frame<'_>, area: Rect, message: &str, palette: Palette) {
    frame.render_widget(
        Paragraph::new(message)
            .style(Style::new().fg(palette.faint))
            .alignment(Alignment::Center),
        area,
    );
}

fn resource_kind(kind: centeral_sdk::protocol::ResourceKind) -> &'static str {
    match kind {
        centeral_sdk::protocol::ResourceKind::KeyValue => "KV",
        centeral_sdk::protocol::ResourceKind::AppendOnlyLog => "LOG",
        centeral_sdk::protocol::ResourceKind::Hyperdrive => "DRIVE",
        centeral_sdk::protocol::ResourceKind::BlobStore => "BLOB",
    }
}

fn target_label(target: &Target) -> String {
    match target {
        Target::Account { public_key } => format!("Account {}", short_key(public_key)),
        Target::Group { group_id } => format!("Group {group_id}"),
        Target::Device { device_id } => format!("Device {}", short_key(device_id)),
    }
}

fn short_key(value: &str) -> String {
    if value.chars().count() <= 16 {
        value.into()
    } else {
        format!("{}…{}", &value[..8], &value[value.len() - 6..])
    }
}

fn short_key_long(value: &str) -> String {
    if value.chars().count() <= 34 {
        value.into()
    } else {
        format!("{}…{}", &value[..20], &value[value.len() - 12..])
    }
}

fn fallback_name(value: &str, prefix: &str) -> String {
    if value.is_empty() {
        format!("{prefix}-{}", hex::encode(rand::random::<[u8; 3]>()))
    } else {
        value.into()
    }
}

fn is_light(palette: Palette) -> bool {
    palette.text == Color::Indexed(234)
}

fn data_root() -> PathBuf {
    directories::BaseDirs::new()
        .map(|dirs| dirs.data_dir().join("centeral"))
        .unwrap_or_else(|| PathBuf::from("./data"))
}

fn account_seed(keypair: &KeyPair) -> [u8; 32] {
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&keypair.secret_key[..32]);
    seed
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::{AppRecord, ResourceKey, ResourceKind, ResourceRecord};
    use ratatui::{backend::TestBackend, buffer::Buffer};

    #[test]
    fn secret_overlay_refuses_terminal_clipboard_copy() {
        let mut model = Model::new();
        model.overlay = Some(Overlay::Secret("secret".into()));

        copy_overlay(&mut model);

        assert!(matches!(
            model.overlay.as_ref(),
            Some(Overlay::Secret(value)) if value == "secret"
        ));
        assert!(model.toast.as_ref().is_some_and(|(message, _, is_error)| {
            message == "Recovery key copy is disabled in terminal mode" && *is_error
        }));
    }

    #[test]
    fn invite_overlay_refuses_terminal_clipboard_copy() {
        let mut model = Model::new();
        model.overlay = Some(Overlay::Invite("pairing-capability".into()));

        copy_overlay(&mut model);

        assert!(matches!(
            model.overlay.as_ref(),
            Some(Overlay::Invite(value)) if value == "pairing-capability"
        ));
        assert!(model.toast.as_ref().is_some_and(|(message, _, is_error)| {
            message == "Device invite copy is disabled in terminal mode" && *is_error
        }));
    }

    #[test]
    fn osc52_base64_encoder_matches_rfc4648_examples() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn filters_apps_by_id_and_name() {
        let mut model = Model::new();
        model.snapshot.apps = vec![
            AppRecord {
                id: "org.notes.one".into(),
                display_name: "Notebook".into(),
                protocols: vec![],
            },
            AppRecord {
                id: "org.files".into(),
                display_name: "Storage".into(),
                protocols: vec![],
            },
        ];
        model.search = "notes".into();
        assert_eq!(model.filtered_apps(), vec![0]);
        model.search = "storage".into();
        assert_eq!(model.filtered_apps(), vec![1]);
    }

    #[test]
    fn renders_wide_dashboard_and_hyperdrive() {
        let backend = TestBackend::new(120, 36);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut model = Model::new();
        model.public_key = "ab".repeat(32);
        model.provider_online = true;
        model.snapshot.apps.push(AppRecord {
            id: "org.files".into(),
            display_name: "Files".into(),
            protocols: vec![],
        });
        model.snapshot.resources.push(ResourceRecord {
            key: ResourceKey {
                app_id: "org.files".into(),
                resource_id: "home".into(),
            },
            display_name: "Home drive".into(),
            kind: ResourceKind::Hyperdrive,
            public_key: "cd".repeat(32),
            metadata: Default::default(),
        });
        terminal
            .draw(|frame| draw(frame, &mut model))
            .expect("draw");
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("Centeral"));
        assert!(text.contains("Hyperdrives"));
        model.set_page(Page::Apps);
        terminal
            .draw(|frame| draw(frame, &mut model))
            .expect("draw");
        assert!(buffer_text(terminal.backend().buffer()).contains("Home drive"));
    }

    #[test]
    fn compact_layout_keeps_all_navigation_reachable() {
        let backend = TestBackend::new(58, 22);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut model = Model::new();
        model.public_key = "ab".repeat(32);
        terminal
            .draw(|frame| draw(frame, &mut model))
            .expect("draw");
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("Overview"));
        assert!(text.contains("Account"));
    }

    fn buffer_text(buffer: &Buffer) -> String {
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}
