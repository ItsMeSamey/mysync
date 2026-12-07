//! Terminal management client for desktop Centeral installations.

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use centeral_sdk::{
    Client,
    protocol::{
        ConnectionPolicy, ConnectionRequestRecord, ConnectionStatus, DeviceRecord, Target,
        TunnelTransport,
    },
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

use crate::{account, installed_app_search::InstalledAppQuery, net, service};

const APP_ID: &str = "com.centeral.tui";
const REFRESH: Duration = Duration::from_millis(700);
const RUNTIME_RETRY: Duration = Duration::from_secs(5);
const ATTACHMENT_TIMEOUT: Duration = Duration::from_secs(30);
const FRAME: Duration = Duration::from_millis(70);
const PAIRING_IN_PROGRESS: &str = "Device pairing is in progress. Wait for it to finish.";
const OPERATION_IN_PROGRESS: &str = "A change is in progress. Wait for it to finish.";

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
    pending: bool,
    restore_saved: bool,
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
    Help(u16),
    Details {
        account: String,
        row: RowIdentity,
        scroll: u16,
    },
    Form(Form),
    FormError {
        form: Form,
        scroll: u16,
    },
    Confirm {
        title: String,
        detail: String,
        action: DeleteAction,
        scroll: u16,
    },
    Secret(String, u16),
    Invite(String, u16),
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

#[derive(Clone, Debug, PartialEq, Eq)]
enum RowIdentity {
    App(String),
    Request(String),
    Group(String),
    Person(String),
    Tunnel(String, String),
    Pairing(String),
    Device(String),
}

struct Model {
    page: Page,
    selected: [usize; 5],
    snapshot: service::UiSnapshot,
    base_path: PathBuf,
    public_key: String,
    account_open_retry_available: bool,
    provider_online: bool,
    invite_pending: bool,
    operation_pending: bool,
    requests_refresh_required: bool,
    ready_invite: Option<String>,
    dht_online: bool,
    connected_paths: usize,
    overlay: Option<Overlay>,
    search: String,
    searching: bool,
    toast: Option<(String, Instant, bool)>,
    toast_owned_by_operation: bool,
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
            account_open_retry_available: false,
            provider_online: false,
            invite_pending: false,
            operation_pending: false,
            requests_refresh_required: false,
            ready_invite: None,
            dht_online: false,
            connected_paths: 0,
            overlay: None,
            search: String::new(),
            searching: false,
            toast: None,
            toast_owned_by_operation: false,
            tick: 0,
            transition: 0,
            terminal_size: Rect::default(),
            should_quit: false,
        }
    }

    fn set_page(&mut self, page: Page) {
        // A filtered index belongs to the departing view. Store its unfiltered
        // position before changing pages so returning keeps the same row.
        let identity = self.selected_row_identity();
        self.search.clear();
        if let Some(index) = identity
            .as_ref()
            .and_then(|row| self.row_identity_index(row))
        {
            self.set_selection(index);
        }
        self.normalize();
        self.page = page;
        self.normalize();
        self.searching = false;
        self.transition = 0;
    }

    fn page_search(&self, page: Page) -> &str {
        if page == self.page { &self.search } else { "" }
    }

    fn selection(&self) -> usize {
        self.selected[self.page.index()]
    }

    fn set_selection(&mut self, value: usize) {
        self.selected[self.page.index()] = value;
    }

    fn list_len(&self) -> usize {
        self.page_list_len(self.page)
    }

    fn page_list_len(&self, page: Page) -> usize {
        let search = self.page_search(page);
        match page {
            Page::Overview => 0,
            Page::Apps if search.is_empty() => self.snapshot.apps.len(),
            Page::Apps => self.filtered_apps_matching(search).count(),
            Page::People => self.social_rows_matching(search).len(),
            Page::Tunnels => self.filtered_tunnels_matching(search).len(),
            Page::Account => self.account_rows_matching(search).len(),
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

    fn selected_row_identity(&self) -> Option<RowIdentity> {
        self.page_row_identity(self.page)
    }

    fn page_row_identity(&self, page: Page) -> Option<RowIdentity> {
        let selected = self.selected[page.index()];
        let search = self.page_search(page);
        match page {
            Page::Apps => self
                .filtered_apps_matching(search)
                .nth(selected)
                .map(|index| RowIdentity::App(self.snapshot.apps[index].id.clone())),
            Page::People => self
                .social_rows_matching(search)
                .get(selected)
                .map(|row| match row {
                    SocialRow::Request(index) => {
                        RowIdentity::Request(self.snapshot.connection_requests[*index].id.clone())
                    }
                    SocialRow::Group(index) => {
                        RowIdentity::Group(self.snapshot.groups[*index].id.clone())
                    }
                    SocialRow::Person(index) => {
                        RowIdentity::Person(self.snapshot.people[*index].public_key.clone())
                    }
                }),
            Page::Tunnels => self
                .filtered_tunnels_matching(search)
                .get(selected)
                .map(|&index| {
                    let tunnel = &self.snapshot.tunnels[index];
                    RowIdentity::Tunnel(tunnel.owner_app.clone(), tunnel.id.clone())
                }),
            Page::Account => {
                self.account_rows_matching(search)
                    .get(selected)
                    .map(|row| match row {
                        AccountRow::Pairing(index) => RowIdentity::Pairing(
                            self.snapshot.device_pairing_requests[*index].id.clone(),
                        ),
                        AccountRow::Device(index) => {
                            RowIdentity::Device(self.snapshot.devices[*index].id.clone())
                        }
                    })
            }
            Page::Overview => None,
        }
    }

    fn row_identity_index(&self, identity: &RowIdentity) -> Option<usize> {
        self.page_row_identity_index(self.page, identity)
    }

    fn page_row_identity_index(&self, page: Page, identity: &RowIdentity) -> Option<usize> {
        let search = self.page_search(page);
        match (page, identity) {
            (Page::Apps, RowIdentity::App(id)) => self.filtered_apps_matching(search)
                .position(|index| self.snapshot.apps[index].id == *id),
            (Page::People, RowIdentity::Request(id)) => self.social_rows_matching(search).iter().position(|row| {
                matches!(row, SocialRow::Request(index) if self.snapshot.connection_requests[*index].id == *id)
            }),
            (Page::People, RowIdentity::Group(id)) => self.social_rows_matching(search).iter().position(|row| {
                matches!(row, SocialRow::Group(index) if self.snapshot.groups[*index].id == *id)
            }),
            (Page::People, RowIdentity::Person(id)) => self.social_rows_matching(search).iter().position(|row| {
                matches!(row, SocialRow::Person(index) if self.snapshot.people[*index].public_key == *id)
            }),
            (Page::Tunnels, RowIdentity::Tunnel(owner, id)) => self.filtered_tunnels_matching(search).iter()
                .position(|&index| {
                    let tunnel = &self.snapshot.tunnels[index];
                    tunnel.owner_app == *owner && tunnel.id == *id
                }),
            (Page::Account, RowIdentity::Pairing(id)) => self.account_rows_matching(search).iter().position(|row| {
                matches!(row, AccountRow::Pairing(index) if self.snapshot.device_pairing_requests[*index].id == *id)
            }),
            (Page::Account, RowIdentity::Device(id)) => self.account_rows_matching(search).iter().position(|row| {
                matches!(row, AccountRow::Device(index) if self.snapshot.devices[*index].id == *id)
            }),
            _ => None,
        }
    }

    fn replace_snapshot_preserving_selection(&mut self, snapshot: service::UiSnapshot) {
        // Inactive pages retain unfiltered row positions; only the active page
        // uses the current search. Identities never cross account boundaries.
        let same_account = !self.snapshot.local_public_key.is_empty()
            && self.snapshot.local_public_key == snapshot.local_public_key;
        let identities =
            Page::ALL.map(|page| same_account.then(|| self.page_row_identity(page)).flatten());
        self.snapshot = snapshot;
        for (page, identity) in Page::ALL.into_iter().zip(identities) {
            let index = identity
                .as_ref()
                .and_then(|row| self.page_row_identity_index(page, row))
                .unwrap_or(self.selected[page.index()]);
            // Removed rows select the nearest remaining index; empty lists use zero.
            self.selected[page.index()] = index.min(self.page_list_len(page).saturating_sub(1));
        }
    }

    fn filtered_apps(&self) -> impl Iterator<Item = usize> + '_ {
        self.filtered_apps_matching(&self.search)
    }

    fn filtered_apps_matching<'a>(&'a self, search: &'a str) -> impl Iterator<Item = usize> + 'a {
        let query = InstalledAppQuery::new(search);
        self.snapshot.apps.iter().enumerate().filter_map(move |(index, app)| {
            query.matches(&app.id, &app.display_name).then_some(index)
        })
    }

    fn filtered_tunnels(&self) -> Vec<usize> {
        self.filtered_tunnels_matching(&self.search)
    }

    fn filtered_tunnels_matching(&self, search: &str) -> Vec<usize> {
        let query = search.to_lowercase();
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
        self.social_rows_matching(&self.search)
    }

    fn social_rows_matching(&self, search: &str) -> Vec<SocialRow> {
        let query = search.to_lowercase();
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

    fn selected_incoming_request(&self) -> Option<&ConnectionRequestRecord> {
        if self.page != Page::People {
            return None;
        }
        match self.social_rows().get(self.selection()) {
            Some(SocialRow::Request(index)) => self
                .snapshot
                .connection_requests
                .get(*index)
                .filter(|request| request.incoming),
            _ => None,
        }
    }

    fn account_rows(&self) -> Vec<AccountRow> {
        self.account_rows_matching(&self.search)
    }

    fn account_rows_matching(&self, search: &str) -> Vec<AccountRow> {
        let query = search.to_lowercase();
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
        self.toast_owned_by_operation = false;
    }

    fn operation_notice(&mut self, message: impl Into<String>) {
        self.notice(message, false);
        self.toast_owned_by_operation = true;
    }

    fn finish_operation_notice(&mut self) {
        if self.toast_owned_by_operation {
            self.toast = None;
        }
        self.toast_owned_by_operation = false;
    }

    fn account_open_failed(&mut self, message: impl Into<String>) {
        if self.public_key.is_empty() {
            self.account_open_retry_available = true;
        }
        self.notice(message, true);
    }
}

fn registry_modified(base_path: &Path) -> Option<SystemTime> {
    std::fs::metadata(base_path.join("service").join("registry.json"))
        .and_then(|metadata| metadata.modified())
        .ok()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AttachmentIdentity {
    account: String,
    device: String,
    base_path: PathBuf,
}

fn current_device_id(devices: &[DeviceRecord]) -> Option<&str> {
    let mut current = devices
        .iter()
        .filter(|device| device.current && !device.revoked);
    let device = current.next()?;
    (!device.id.is_empty() && current.next().is_none()).then_some(device.id.as_str())
}

impl AttachmentIdentity {
    fn from_model(model: &Model) -> Option<Self> {
        if model.public_key.is_empty() || model.snapshot.local_public_key != model.public_key {
            return None;
        }
        Some(Self {
            account: model.public_key.clone(),
            device: current_device_id(&model.snapshot.devices)?.to_owned(),
            base_path: model.base_path.clone(),
        })
    }

    fn matches_provider(&self, account: &str, devices: &[DeviceRecord]) -> bool {
        self.account == account && current_device_id(devices) == Some(self.device.as_str())
    }
}

struct AttachmentProbe {
    expected: AttachmentIdentity,
    receiver: std::sync::mpsc::Receiver<Result<(), String>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for AttachmentProbe {
    fn drop(&mut self) {
        // The receiver belongs only to this attachment. A canceled task cannot
        // deliver a completion to a later account or attachment.
        self.task.abort();
    }
}

async fn probe_external_provider(expected: AttachmentIdentity) -> Result<(), String> {
    let client = Client::connect(APP_ID)
        .await
        .map_err(|error| error.to_string())?;
    let pinned = client
        .pin_provider_generation()
        .await
        .map_err(|error| error.to_string())?;
    let (account, _) = pinned.identity().await.map_err(|error| error.to_string())?;
    let devices = pinned.devices().await.map_err(|error| error.to_string())?;
    if !expected.matches_provider(&account, &devices) {
        return Err("Provider account or device does not match this account".into());
    }
    let current = client
        .pin_provider_generation()
        .await
        .map_err(|error| error.to_string())?;
    if !pinned.shares_pinned_provider_generation(&current) {
        return Err("Provider restarted during the IPC check".into());
    }
    // Ping, identity and device queries are read-only. Success observes this
    // IPC generation only; it makes no claim about peer connectivity.
    Ok(())
}

struct ExternalInviteRequest {
    expected: AttachmentIdentity,
    receiver: std::sync::mpsc::Receiver<Result<String, String>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ExternalInviteRequest {
    fn drop(&mut self) {
        // Cancel only our wait. A Provider request already sent may still finish;
        // dropping this exclusive receiver cannot undo or expose that invite.
        self.task.abort();
    }
}

async fn create_external_invite(expected: AttachmentIdentity) -> Result<String, String> {
    let client = Client::connect(APP_ID)
        .await
        .map_err(|error| error.to_string())?;
    let pinned = client
        .pin_provider_generation()
        .await
        .map_err(|error| error.to_string())?;
    let (account, _) = pinned.identity().await.map_err(|error| error.to_string())?;
    let devices = pinned.devices().await.map_err(|error| error.to_string())?;
    if !expected.matches_provider(&account, &devices) {
        return Err("Provider account or device does not match this account".into());
    }
    pinned
        .register_app(
            "Centeral TUI",
            vec!["centeral.management".into(), "centeral.device".into()],
        )
        .await
        .map_err(|error| error.to_string())?;
    let invite = pinned
        .create_device_invite(Duration::from_secs(15 * 60))
        .await
        .map_err(|error| error.to_string())?;
    let current = client
        .pin_provider_generation()
        .await
        .map_err(|error| error.to_string())?;
    if !pinned.shares_pinned_provider_generation(&current) {
        return Err("Provider restarted while creating the device invite".into());
    }
    invite.pairing_payload().map_err(|error| error.to_string())
}

struct ServiceRestart {
    account: String,
    base_path: PathBuf,
    swarm: Option<Arc<net::Swarm>>,
    retiring: service::ServiceRuntime,
    task: Option<tokio::task::JoinHandle<()>>,
    cancelled: bool,
}

impl Drop for ServiceRestart {
    fn drop(&mut self) {
        // Cancellation of replacement intent never drops this owner. This is
        // reached after a successful barrier or during whole-Provider teardown.
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

struct StartedProvider {
    service: service::ServiceRuntime,
    swarm: Option<Arc<net::Swarm>>,
    snapshot: Option<(service::UiSnapshot, Option<SystemTime>)>,
    notice: Option<(String, bool)>,
}

enum OperationOutcome {
    Applied(&'static str),
    Policy(ConnectionPolicy),
    Invite(String),
    StartupProbe(bool),
    ProviderStarted(Box<StartedProvider>),
    NetworkStarted(Arc<net::Swarm>),
}

enum OperationPurpose {
    Mutation,
    RequestResponse,
    StartupProbe,
    RuntimeStart,
}

// Accepted mutations are never aborted when their form is hidden or the TUI
// exits. Only the read-only startup probe may be canceled. Runtime startup
// keeps ownership through every await, including cleanup of an unadopted service.
struct PendingOperation {
    purpose: OperationPurpose,
    account: String,
    base_path: PathBuf,
    page: Page,
    submitted: Option<Form>,
    task: tokio::task::JoinHandle<Result<OperationOutcome, String>>,
}

#[derive(Debug, PartialEq, Eq)]
struct SessionExitError<E> {
    primary: Option<E>,
    failures: Vec<String>,
}

impl<E: std::fmt::Display> std::fmt::Display for SessionExitError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(primary) = &self.primary {
            write!(f, "{primary}")?;
        } else {
            write!(f, "TUI shutdown failed")?;
        }
        for failure in &self.failures {
            write!(f, "; {failure}")?;
        }
        Ok(())
    }
}

impl std::error::Error for SessionExitError<Box<dyn std::error::Error>> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.primary.as_deref()
    }
}

impl SessionExitError<Box<dyn std::error::Error>> {
    fn into_boxed(self) -> Box<dyn std::error::Error> {
        if self.failures.is_empty() {
            // Preserve the original error's type and source when shutdown succeeded.
            self.primary
                .expect("a session error has a primary or late failure")
        } else {
            Box::new(self)
        }
    }
}

struct Provider {
    runtime: tokio::runtime::Runtime,
    service: Option<service::ServiceRuntime>,
    service_restart: Option<ServiceRestart>,
    swarm: Option<Arc<net::Swarm>>,
    pairing_rx: Option<std::sync::mpsc::Receiver<Result<KeyPair, String>>>,
    pairing_task: Option<tokio::task::JoinHandle<()>>,
    registry_modified: Option<SystemTime>,
    reported_account_refresh_error: Option<String>,
    external: bool,
    verified_attachment: Option<AttachmentIdentity>,
    attachment_probe: Option<AttachmentProbe>,
    invite_request: Option<ExternalInviteRequest>,
    operation: Option<PendingOperation>,
}

impl Provider {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self {
            runtime: tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?,
            service: None,
            service_restart: None,
            swarm: None,
            pairing_rx: None,
            pairing_task: None,
            registry_modified: None,
            reported_account_refresh_error: None,
            external: false,
            verified_attachment: None,
            attachment_probe: None,
            invite_request: None,
            operation: None,
        })
    }

    fn run_session<T, E>(
        &mut self,
        session: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, SessionExitError<E>> {
        // The session owns the terminal guard. Restore the terminal on both
        // normal and error returns before waiting for any service teardown.
        let result = session(self);
        let operation = self.operation.take();
        let pairing = self.pairing_task.take();
        let pairing_rx = self.pairing_rx.take();
        let service = self.service.take();
        let restart = self.service_restart.take();
        let failures = self.runtime.block_on(async move {
            let mut failures = Vec::new();
            // Enrollment is an accepted mutation. Keep its owner and result through
            // normal or error exit, without reopening a Provider after the UI quits.
            let pairing_failed = if let Some(pairing) = pairing {
                if let Err(error) = pairing.await {
                    failures.push(format!(
                        "Device pairing task failed during shutdown: {error}"
                    ));
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if let Some(receiver) = pairing_rx {
                match receiver.try_recv() {
                    Ok(Err(error)) => {
                        failures.push(format!("Device pairing failed during shutdown: {error}"));
                    }
                    Ok(Ok(_)) => {}
                    Err(_) if pairing_failed => {}
                    Err(_) => failures.push(
                        "Device pairing task stopped without a result during shutdown".into(),
                    ),
                }
            }
            if let Some(operation) = operation {
                let cancelled_probe = matches!(operation.purpose, OperationPurpose::StartupProbe);
                if cancelled_probe {
                    // This task owns only a read-only Ping, never a service.
                    operation.task.abort();
                }
                match operation.task.await {
                    Ok(Ok(OperationOutcome::ProviderStarted(started))) => {
                        started.service.shutdown().await;
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => {
                        failures.push(format!("Pending operation failed during shutdown: {error}"));
                    }
                    Err(error) if cancelled_probe && error.is_cancelled() => {}
                    Err(error) => {
                        failures.push(format!(
                            "Pending operation task failed during shutdown: {error}"
                        ));
                    }
                }
            }
            let current = async move {
                if let Some(service) = service {
                    service.shutdown().await;
                }
            };
            let retiring = async move {
                if let Some(mut restart) = restart {
                    // Retain the service owner while its existing waiter runs.
                    // A failed waiter can still resume the real join barrier.
                    if let Some(task) = restart.task.take() {
                        let _ = task.await;
                    }
                    restart.retiring.clone().shutdown().await;
                }
            };
            tokio::join!(current, retiring);
            failures
        });
        if failures.is_empty() {
            result.map_err(|primary| SessionExitError {
                primary: Some(primary),
                failures,
            })
        } else {
            // Late failures become visible only after every owned cleanup completes.
            Err(SessionExitError {
                primary: result.err(),
                failures,
            })
        }
    }

    fn prepare_account_start(
        &mut self,
        model: &mut Model,
        keypair: &KeyPair,
    ) -> Result<(), String> {
        if self.operation.is_some() {
            return Err(OPERATION_IN_PROGRESS.into());
        }
        self.reset_external_attachment();
        model.invite_pending = false;
        model.ready_invite = None;
        model.provider_online = false;
        model.dht_online = false;
        model.connected_paths = 0;
        let public_key = account::public_key_hex(keypair);
        if model.public_key != public_key {
            model.replace_snapshot_preserving_selection(service::UiSnapshot::default());
        }
        model.public_key = public_key;
        model.account_open_retry_available = false;
        model.base_path = data_root().join("accounts").join(&model.public_key);
        self.registry_modified = None;
        self.reported_account_refresh_error = None;
        if self.service_restart.is_some() {
            self.cancel_service_restart();
            model.snapshot = service::UiSnapshot::default();
            return Err("Account selected · waiting for previous Provider cleanup".into());
        }
        Ok(())
    }

    fn start_or_attach(&mut self, model: &mut Model, keypair: KeyPair) -> Result<(), String> {
        self.prepare_account_start(model, &keypair)?;
        // Initial saved-account startup precedes raw mode and the input loop.
        let reachable = self.runtime.block_on(Client::connect(APP_ID)).is_ok();
        self.finish_start_or_attach(model, keypair, reachable)
    }

    fn request_start_or_attach(
        &mut self,
        model: &mut Model,
        keypair: KeyPair,
    ) -> Result<(), String> {
        self.request_start_or_attach_with(model, keypair, async {
            Client::connect(APP_ID).await.is_ok()
        })
    }

    fn request_start_or_attach_with<Future>(
        &mut self,
        model: &mut Model,
        keypair: KeyPair,
        probe: Future,
    ) -> Result<(), String>
    where
        Future: std::future::Future<Output = bool> + Send + 'static,
    {
        if model.should_quit || self.pairing_rx.is_some() {
            return Err("Provider is changing. Wait for it to finish.".into());
        }
        self.prepare_account_start(model, &keypair)?;
        // Share admission, account-change exclusion and completed-only polling
        // with ordinary operations. No service can be published by this worker.
        self.operation = Some(PendingOperation {
            purpose: OperationPurpose::StartupProbe,
            account: model.public_key.clone(),
            base_path: model.base_path.clone(),
            page: model.page,
            submitted: None,
            task: self
                .runtime
                .spawn(async move { Ok(OperationOutcome::StartupProbe(probe.await)) }),
        });
        model.operation_pending = true;
        model.operation_notice("Checking Provider · you can keep browsing");
        Ok(())
    }

    fn finish_start_or_attach(
        &mut self,
        model: &mut Model,
        keypair: KeyPair,
        reachable: bool,
    ) -> Result<(), String> {
        let base_path = model.base_path.clone();
        let account = model.public_key.clone();
        let startup_key = keypair.clone();
        self.finish_start_or_attach_with(model, keypair, reachable, async move {
            account::ensure_device_identity(&base_path)?;
            let transport = account::load_device_identity(&base_path)?;
            let account_key = startup_key.public_key;
            let (swarm, warning) = match net::start_for_account(transport, account_key).await {
                Ok(swarm) => {
                    if swarm.local_public_key() != account_key {
                        swarm.connect_account(account_key).await?;
                    }
                    (Some(swarm), None)
                }
                Err(error) => (None, Some((format!("DHT unavailable · {error}"), true))),
            };
            let mut started = start_provider_service_with(
                base_path.clone(),
                account,
                swarm,
                false,
                |path, account, network| service::start_for_account(path, network, account),
            )
            .await?;
            let snapshot = match service::load_ui_snapshot_with_seed(
                &base_path,
                &account_seed(&startup_key),
            ) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    started.service.shutdown().await;
                    return Err(error);
                }
            };
            started.snapshot = Some((snapshot, registry_modified(&base_path)));
            if started.notice.is_none() {
                started.notice = warning;
            }
            Ok(started)
        })
    }

    fn finish_start_or_attach_with<Future>(
        &mut self,
        model: &mut Model,
        keypair: KeyPair,
        reachable: bool,
        startup: Future,
    ) -> Result<(), String>
    where
        Future: std::future::Future<Output = Result<StartedProvider, String>> + Send + 'static,
    {
        if reachable {
            self.external = true;
            let snapshot =
                service::load_ui_snapshot_with_seed(&model.base_path, &account_seed(&keypair))?;
            model.replace_snapshot_preserving_selection(snapshot);
            self.registry_modified = registry_modified(&model.base_path);
            self.request_attachment_probe(model, probe_external_provider);
            return Ok(());
        }
        self.request_runtime_start(
            model,
            "Starting Provider · you can keep browsing",
            async move {
                startup
                    .await
                    .map(|started| OperationOutcome::ProviderStarted(Box::new(started)))
            },
        )
    }

    fn request_runtime_start<Future>(
        &mut self,
        model: &mut Model,
        notice: &str,
        startup: Future,
    ) -> Result<(), String>
    where
        Future: std::future::Future<Output = Result<OperationOutcome, String>> + Send + 'static,
    {
        if self.operation.is_some()
            || self.service_restart.is_some()
            || self.pairing_rx.is_some()
            || model.should_quit
        {
            return Err(OPERATION_IN_PROGRESS.into());
        }
        self.operation = Some(PendingOperation {
            purpose: OperationPurpose::RuntimeStart,
            account: model.public_key.clone(),
            base_path: model.base_path.clone(),
            page: model.page,
            submitted: None,
            task: self.runtime.spawn(startup),
        });
        model.operation_pending = true;
        model.operation_notice(notice);
        Ok(())
    }

    fn discard_startup_result(
        &mut self,
        model: &mut Model,
        result: Result<OperationOutcome, String>,
    ) {
        if let Ok(OperationOutcome::ProviderStarted(started)) = result {
            // Reuse the retirement owner, including its resumable barrier if a
            // waiter fails. No replacement intent survives this stale result.
            // Runtime startup and retirement exclude each other at admission.
            debug_assert!(self.service_restart.is_none());
            let retiring = started.service;
            let service = retiring.clone();
            self.service_restart = Some(ServiceRestart {
                account: model.public_key.clone(),
                base_path: model.base_path.clone(),
                swarm: None,
                retiring,
                task: Some(self.runtime.spawn(async move {
                    service.shutdown().await;
                })),
                cancelled: true,
            });
        }
    }

    fn start_operation<Future>(
        &mut self,
        model: &mut Model,
        submitted: Option<Form>,
        request: Future,
    ) -> bool
    where
        Future: std::future::Future<Output = Result<OperationOutcome, String>> + Send + 'static,
    {
        self.start_operation_with_purpose(model, submitted, OperationPurpose::Mutation, request)
    }

    fn start_operation_with_purpose<Future>(
        &mut self,
        model: &mut Model,
        submitted: Option<Form>,
        purpose: OperationPurpose,
        request: Future,
    ) -> bool
    where
        Future: std::future::Future<Output = Result<OperationOutcome, String>> + Send + 'static,
    {
        if self.operation.is_some() {
            model.operation_notice(OPERATION_IN_PROGRESS);
            return false;
        }
        if self.invite_request.is_some() {
            model.notice(OPERATION_IN_PROGRESS, false);
            return false;
        }
        if self.service_restart.is_some() || self.pairing_rx.is_some() || model.should_quit {
            model.notice("Provider is changing. Wait for it to finish.", false);
            return false;
        }
        if let Some(Overlay::Form(form)) = model.overlay.as_mut() {
            form.error = None;
            form.pending = true;
        }
        self.operation = Some(PendingOperation {
            purpose,
            account: model.public_key.clone(),
            base_path: model.base_path.clone(),
            page: model.page,
            submitted,
            task: self.runtime.spawn(request),
        });
        model.operation_pending = true;
        model.operation_notice("Working · you can keep browsing");
        true
    }

    fn poll_operation(&mut self, model: &mut Model) {
        self.poll_operation_with(model, Self::refresh);
    }

    fn poll_operation_with(
        &mut self,
        model: &mut Model,
        refresh: impl FnOnce(&mut Self, &mut Model),
    ) {
        self.poll_operation_with_startup(
            model,
            refresh,
            account::load_keypair,
            Self::finish_start_or_attach,
        );
    }

    fn poll_operation_with_startup(
        &mut self,
        model: &mut Model,
        refresh: impl FnOnce(&mut Self, &mut Model),
        load: impl FnOnce() -> Result<Option<KeyPair>, String>,
        start: impl FnOnce(&mut Self, &mut Model, KeyPair, bool) -> Result<(), String>,
    ) {
        let Some(operation) = self
            .operation
            .take_if(|operation| operation.task.is_finished())
        else {
            return;
        };
        // is_finished makes joining ready: accepted IPC work is never awaited
        // by the input loop while it is still running.
        let result = self.runtime.block_on(operation.task).unwrap_or_else(|_| {
            Err("Request stopped. Check current state before retrying.".into())
        });
        model.operation_pending = false;
        model.finish_operation_notice();
        if operation.account != model.public_key || operation.base_path != model.base_path {
            self.discard_startup_result(model, result);
            model.notice(
                "Account changed · previous request finished; reopen Centeral",
                true,
            );
            return;
        }
        let response = matches!(operation.purpose, OperationPurpose::RequestResponse);
        match result {
            Ok(outcome) => {
                if operation.submitted.is_some() && matches!(model.overlay, Some(Overlay::Form(_)))
                {
                    model.overlay = None;
                }
                match outcome {
                    OperationOutcome::StartupProbe(reachable) => {
                        if model.should_quit {
                            return;
                        }
                        // The saved account can change outside this TUI while
                        // Ping is pending. Missing or replaced credentials must
                        // not start a service for the previously selected account.
                        let result = with_current_account(model, load, |model, keypair| {
                            start(self, model, keypair, reachable)
                        });
                        match result {
                            Ok(Some(Ok(()))) if !model.operation_pending => model.notice(
                                if self.external && !model.provider_online {
                                    "Checking Provider identity"
                                } else {
                                    "Provider ready"
                                },
                                false,
                            ),
                            Ok(Some(Ok(()))) => {}
                            Ok(Some(Err(error))) => {
                                model.notice(format!("Provider startup failed · {error}"), true);
                            }
                            Ok(None) => {
                                model.notice(
                                    "Account is no longer available · reopen Centeral",
                                    true,
                                );
                            }
                            Err(error) => model.notice(format!("account: {error}"), true),
                        }
                    }
                    outcome @ (OperationOutcome::ProviderStarted(_)
                    | OperationOutcome::NetworkStarted(_)) => {
                        if model.should_quit {
                            self.discard_startup_result(model, Ok(outcome));
                            return;
                        }
                        let current = with_current_account(model, load, |_, _| ());
                        if !matches!(current, Ok(Some(()))) {
                            self.discard_startup_result(model, Ok(outcome));
                            model.notice(
                                match current {
                                    Err(error) => format!("account: {error}"),
                                    _ => "Account is no longer available · reopen Centeral".into(),
                                },
                                true,
                            );
                            return;
                        }
                        match outcome {
                            OperationOutcome::ProviderStarted(started) => {
                                if self.external || self.service.is_some() {
                                    self.discard_startup_result(
                                        model,
                                        Ok(OperationOutcome::ProviderStarted(started)),
                                    );
                                    return;
                                }
                                self.service = Some(started.service);
                                self.swarm = started.swarm;
                                model.provider_online = true;
                                model.dht_online = self.swarm.is_some();
                                if let Some((snapshot, modified)) = started.snapshot {
                                    model.replace_snapshot_preserving_selection(snapshot);
                                    self.registry_modified = modified;
                                }
                                let (notice, error) = started
                                    .notice
                                    .unwrap_or_else(|| ("Provider ready".into(), false));
                                model.notice(notice, error);
                            }
                            OperationOutcome::NetworkStarted(swarm) => {
                                // Keep the old local Provider available throughout
                                // bootstrap. Retire it only after the network is ready.
                                self.request_service_restart_with(
                                    model,
                                    Some(swarm),
                                    |retiring| async move {
                                        retiring.shutdown().await;
                                    },
                                );
                            }
                            _ => unreachable!(),
                        }
                    }
                    OperationOutcome::Applied(message) => {
                        finish_successful_action(model, message, |model| refresh(self, model));
                    }
                    OperationOutcome::Policy(policy) => {
                        model.snapshot.connection_policy = policy;
                        model.notice("Connection policy updated", false);
                    }
                    OperationOutcome::Invite(invite) => {
                        if model.page == Page::Account && model.overlay.is_none() {
                            model.overlay = Some(Overlay::Invite(invite, 0));
                        } else {
                            model.ready_invite = Some(invite);
                            model.notice("Device invite ready · open Account and press N", false);
                        }
                    }
                }
            }
            Err(error) => {
                if let Some(mut form) = operation.submitted {
                    form.error = Some(error);
                    form.pending = false;
                    model.set_page(operation.page);
                    model.overlay = Some(Overlay::Form(form));
                } else {
                    model.notice(error, true);
                }
                if response {
                    // The response may have committed before its reply failed.
                    refresh(self, model);
                }
            }
        }
    }

    fn account_change<T>(&self, action: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        if self.pairing_rx.is_some() {
            return Err(PAIRING_IN_PROGRESS.into());
        }
        if self.operation.is_some() {
            return Err(OPERATION_IN_PROGRESS.into());
        }
        action()
    }

    fn start_pairing(&mut self, payload: String, device_name: String) -> Result<(), String> {
        let root = data_root();
        self.start_pairing_with(async move {
            service::join_device_over_network(&payload, &device_name, std::env::consts::OS, &root)
                .await
        })
    }

    fn start_pairing_with(
        &mut self,
        pairing: impl std::future::Future<Output = Result<KeyPair, String>> + Send + 'static,
    ) -> Result<(), String> {
        if self.pairing_rx.is_some() {
            return Err(PAIRING_IN_PROGRESS.into());
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.pairing_task = Some(self.runtime.spawn(async move {
            let result = pairing.await;
            let _ = tx.send(result);
        }));
        self.pairing_rx = Some(rx);
        Ok(())
    }

    fn poll_pairing(&mut self) -> Option<Result<KeyPair, String>> {
        // Sending the result happens just before the task returns. Never drop
        // that live owner, and never block the UI waiting for it to finish.
        if self
            .pairing_task
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return None;
        }
        let result = self.pairing_rx.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Some(Err("device pairing task stopped unexpectedly".into()))
            }
        });
        if result.is_some() {
            self.pairing_rx = None;
            self.pairing_task = None;
        }
        result
    }

    fn finish_logout(&mut self, model: &mut Model) {
        self.reset_external_attachment();
        // Drop only the UI's network handle before requesting retirement. The
        // owned service keeps its actual shutdown waiter through Welcome/exit.
        self.swarm = None;
        self.request_service_restart_with(model, None, |retiring| async move {
            retiring.shutdown().await;
        });
        self.cancel_service_restart();
        model.invite_pending = false;
        model.ready_invite = None;
        self.registry_modified = None;
        model.public_key.clear();
        model.account_open_retry_available = false;
        model.snapshot = service::UiSnapshot::default();
        model.requests_refresh_required = false;
        model.provider_online = false;
        model.dht_online = false;
        model.connected_paths = 0;
        model.notice("Done", false);
    }

    fn reset_external_attachment(&mut self) {
        self.invite_request = None;
        self.attachment_probe = None;
        self.verified_attachment = None;
        self.external = false;
    }

    fn invalidate_external_attachment(&mut self, model: &mut Model) {
        if self.external
            && self.service.is_none()
            && (self.verified_attachment.is_none()
                || self.verified_attachment != AttachmentIdentity::from_model(model))
        {
            self.verified_attachment = None;
            model.provider_online = false;
            model.dht_online = false;
            model.connected_paths = 0;
        }
    }

    fn request_attachment_probe<F, Future>(&mut self, model: &mut Model, probe: F)
    where
        F: FnOnce(AttachmentIdentity) -> Future + Send + 'static,
        Future: std::future::Future<Output = Result<(), String>> + Send + 'static,
    {
        self.invalidate_external_attachment(model);
        if !self.external
            || self.service.is_some()
            || model.should_quit
            || self.attachment_probe.is_some()
        {
            return;
        }
        let Some(expected) = AttachmentIdentity::from_model(model) else {
            model.provider_online = false;
            model.dht_online = false;
            model.connected_paths = 0;
            model.notice(
                "Provider identity is unavailable; retry after the account refreshes",
                true,
            );
            return;
        };
        let (tx, receiver) = std::sync::mpsc::channel();
        let task_expected = expected.clone();
        let task = self.runtime.spawn(async move {
            let result = tokio::time::timeout(ATTACHMENT_TIMEOUT, probe(task_expected))
                .await
                .unwrap_or_else(|_| Err("IPC check timed out".into()));
            let _ = tx.send(result);
        });
        self.attachment_probe = Some(AttachmentProbe {
            expected,
            receiver,
            task,
        });
    }

    fn poll_attachment_probe(&mut self, model: &mut Model) {
        self.invalidate_external_attachment(model);
        let Some(probe) = self.attachment_probe.as_ref() else {
            return;
        };
        if !self.external
            || self.service.is_some()
            || model.should_quit
            || AttachmentIdentity::from_model(model).as_ref() != Some(&probe.expected)
        {
            self.attachment_probe = None;
            return;
        }
        let result = match probe.receiver.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("IPC check stopped unexpectedly".into())
            }
        };
        self.verified_attachment = result.as_ref().ok().map(|_| probe.expected.clone());
        self.attachment_probe = None;
        let was_online = model.provider_online;
        model.provider_online = result.is_ok();
        model.dht_online = false;
        model.connected_paths = 0;
        match result {
            Ok(()) if !was_online => model.notice("Provider IPC restored", false),
            Ok(()) => {}
            Err(error) => model.notice(format!("Provider IPC unavailable · {error}"), true),
        }
    }

    fn external_invite_identity(&self, model: &Model) -> Option<AttachmentIdentity> {
        let expected = AttachmentIdentity::from_model(model)?;
        (self.external
            && self.service.is_none()
            && self.swarm.is_none()
            && model.provider_online
            && !model.should_quit
            && model.page == Page::Account
            && !model.searching
            && model.overlay.is_none()
            && self.verified_attachment.as_ref() == Some(&expected))
        .then_some(expected)
    }

    fn request_external_invite<F, Future>(&mut self, model: &mut Model, request: F)
    where
        F: FnOnce(AttachmentIdentity) -> Future + Send + 'static,
        Future: std::future::Future<Output = Result<String, String>> + Send + 'static,
    {
        if self.invite_request.is_some() {
            return;
        }
        let Some(expected) = self.external_invite_identity(model) else {
            model.notice(
                "Provider identity must be verified before creating a device invite",
                true,
            );
            return;
        };
        let (tx, receiver) = std::sync::mpsc::channel();
        let task_expected = expected.clone();
        let task = self.runtime.spawn(async move {
            let result = tokio::time::timeout(ATTACHMENT_TIMEOUT, request(task_expected))
                .await
                .unwrap_or_else(|_| {
                    Err("Request timed out\nProvider may still\ncreate an invite".into())
                });
            let _ = tx.send(result);
        });
        self.invite_request = Some(ExternalInviteRequest {
            expected,
            receiver,
            task,
        });
        model.invite_pending = true;
        model.toast = None;
    }

    fn cancel_external_invite(&mut self, model: &mut Model) {
        self.invite_request = None;
        model.invite_pending = false;
    }

    fn poll_external_invite(&mut self, model: &mut Model) {
        let Some(request) = self.invite_request.as_ref() else {
            model.invite_pending = false;
            return;
        };
        // A result belongs only to the account and unobstructed Account view
        // that requested it. Never reveal an invite over a newer page or form.
        if self.external_invite_identity(model).as_ref() != Some(&request.expected) {
            self.cancel_external_invite(model);
            return;
        }
        let result = match request.receiver.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("Request stopped\nProvider may still\ncreate an invite".into())
            }
        };
        self.cancel_external_invite(model);
        match result {
            Ok(invite) => model.overlay = Some(Overlay::Invite(invite, 0)),
            Err(error) => model.notice(error, true),
        }
    }

    fn request_service_restart_with<F, Future>(
        &mut self,
        model: &mut Model,
        swarm: Option<Arc<net::Swarm>>,
        shutdown: F,
    ) -> bool
    where
        F: FnOnce(service::ServiceRuntime) -> Future,
        Future: std::future::Future<Output = ()> + Send + 'static,
    {
        if self.service_restart.is_some()
            || self.operation.is_some()
            || self.external
            || self.swarm.is_some()
            || model.public_key.is_empty()
            || model.should_quit
        {
            return false;
        }
        let Some(retiring) = self.service.take() else {
            return false;
        };
        let task = self.runtime.spawn(shutdown(retiring.clone()));
        self.service_restart = Some(ServiceRestart {
            account: model.public_key.clone(),
            base_path: model.base_path.clone(),
            swarm,
            retiring,
            task: Some(task),
            cancelled: false,
        });
        model.provider_online = false;
        model.dht_online = false;
        model.connected_paths = 0;
        true
    }

    fn cancel_service_restart(&mut self) {
        if let Some(restart) = &mut self.service_restart {
            // Keep the old runtime and its real shutdown waiter owned.
            restart.cancelled = true;
            restart.swarm = None;
        }
    }

    fn resume_service_retirement(&mut self) {
        let Some(restart) = &mut self.service_restart else {
            return;
        };
        if restart.task.is_none() {
            let retiring = restart.retiring.clone();
            restart.task = Some(self.runtime.spawn(async move {
                retiring.shutdown().await;
            }));
        }
    }

    fn poll_service_restart(&mut self, model: &mut Model) {
        self.poll_service_restart_with(
            model,
            account::load_keypair,
            |base_path, account, swarm| service::start_for_account(base_path, swarm, account),
        );
    }

    fn poll_service_restart_with<L, Start, Future>(
        &mut self,
        model: &mut Model,
        load: L,
        start: Start,
    ) where
        L: FnOnce() -> Result<Option<KeyPair>, String>,
        Start: FnMut(PathBuf, String, Option<Arc<net::Swarm>>) -> Future + Send + 'static,
        Future:
            std::future::Future<Output = Result<service::ServiceRuntime, String>> + Send + 'static,
    {
        if model.should_quit {
            self.cancel_service_restart();
        }
        let Some(mut restart) = self.service_restart.take() else {
            return;
        };
        let Some(task) = restart.task.take_if(|task| task.is_finished()) else {
            self.service_restart = Some(restart);
            return;
        };
        // is_finished makes this join immediately ready; shutdown itself never
        // runs synchronously on the input thread.
        if let Err(error) = self.runtime.block_on(task) {
            self.service_restart = Some(restart);
            model.notice(
                format!("Provider cleanup stopped · {error}. Ctrl+R retries cleanup."),
                true,
            );
            return;
        }
        if restart.cancelled
            || model.should_quit
            || self.external
            || self.service.is_some()
            || model.public_key != restart.account
            || model.base_path != restart.base_path
        {
            return;
        }
        let result = with_current_account(model, load, |model, _keypair| {
            let base_path = restart.base_path.clone();
            let account = restart.account.clone();
            let swarm = restart.swarm.clone();
            self.request_runtime_start(
                model,
                "Restarting Provider · you can keep browsing",
                async move {
                    start_provider_service_with(base_path, account, swarm, true, start)
                        .await
                        .map(|started| OperationOutcome::ProviderStarted(Box::new(started)))
                },
            )
        });
        match result {
            Ok(Some(Ok(()))) => {}
            Ok(Some(Err(error))) | Err(error) => model.notice(format!("account: {error}"), true),
            Ok(None) => model.notice("Account is no longer available · reopen Centeral", true),
        }
    }

    fn retry_runtime(&mut self, model: &mut Model) {
        self.retry_runtime_with(
            model,
            account::load_keypair,
            |base_path, account_key| async move {
                let transport = account::load_device_identity(&base_path)
                    .map_err(|error| format!("device identity: {error}"))?;
                let swarm = net::start_for_account(transport, account_key)
                    .await
                    .map_err(|error| format!("Peer network retry failed · {error}"))?;
                if swarm.local_public_key() != account_key {
                    swarm
                        .connect_account(account_key)
                        .await
                        .map_err(|error| format!("peer reconnect failed · {error}"))?;
                }
                Ok(swarm)
            },
        );
    }

    fn retry_runtime_with<Start, Future>(
        &mut self,
        model: &mut Model,
        load: impl FnOnce() -> Result<Option<KeyPair>, String>,
        start: Start,
    ) where
        Start: FnOnce(PathBuf, [u8; 32]) -> Future + Send + 'static,
        Future: std::future::Future<Output = Result<Arc<net::Swarm>, String>> + Send + 'static,
    {
        if self.service_restart.is_some() || self.operation.is_some() {
            return;
        }
        if self.external {
            self.request_attachment_probe(model, probe_external_provider);
            return;
        }
        if model.public_key.is_empty() {
            return;
        }
        let result = with_current_account(model, load, |model, keypair| {
            if !model.provider_online {
                if let Err(error) = self.request_start_or_attach(model, keypair) {
                    model.notice(format!("Provider retry failed · {error}"), true);
                }
                return;
            }

            // An externally managed provider owns its own networking lifecycle.
            if self.service.is_none() || self.swarm.is_some() {
                return;
            }
            let base_path = model.base_path.clone();
            let account_key = keypair.public_key;
            if let Err(error) = self.request_runtime_start(
                model,
                "Connecting peer network · you can keep browsing",
                async move {
                    start(base_path, account_key)
                        .await
                        .map(OperationOutcome::NetworkStarted)
                },
            ) {
                model.notice(error, true);
            }
        });
        if let Err(error) = result {
            model.notice(format!("account: {error}"), true);
        }
    }

    fn refresh(&mut self, model: &mut Model) {
        self.refresh_with_account_loader(model, account::load_keypair);
    }

    fn refresh_with_account_loader(
        &mut self,
        model: &mut Model,
        load: impl FnOnce() -> Result<Option<KeyPair>, String>,
    ) {
        let modified = registry_modified(&model.base_path);
        // A read during the response may update the mtime cache. Only a new
        // authoritative read after the response joins can admit another response.
        let reconcile_requests = model.requests_refresh_required && self.operation.is_none();
        if reconcile_requests
            || modified != self.registry_modified
            || self.registry_modified.is_none()
        {
            let refreshed = with_current_account(model, load, |model, keypair| {
                let snapshot =
                    service::load_ui_snapshot_with_seed(&model.base_path, &account_seed(&keypair))?;
                model.replace_snapshot_preserving_selection(snapshot);
                self.registry_modified = modified;
                if reconcile_requests {
                    model.requests_refresh_required = false;
                }
                Ok(())
            })
            .and_then(Option::transpose);
            if !finish_account_refresh(model, &mut self.reported_account_refresh_error, refreshed) {
                return;
            }
        }
        if let Some(swarm) = &self.swarm {
            model.connected_paths = swarm.connection_count();
            model.dht_online = true;
        }
        self.invalidate_external_attachment(model);
    }
}

async fn start_provider_service_with<Start, Future>(
    base_path: PathBuf,
    account: String,
    mut swarm: Option<Arc<net::Swarm>>,
    retry: bool,
    mut start: Start,
) -> Result<StartedProvider, String>
where
    Start: FnMut(PathBuf, String, Option<Arc<net::Swarm>>) -> Future,
    Future: std::future::Future<Output = Result<service::ServiceRuntime, String>>,
{
    let mut notice = retry.then(|| ("Peer network restored".into(), false));
    let service = match start(base_path.clone(), account.clone(), swarm.clone()).await {
        Ok(service) => service,
        Err(error) if retry || swarm.is_some() => {
            swarm = None;
            let service = start(base_path, account, None)
                .await
                .map_err(|local_error| {
                    format!("Provider restart failed · {error}; local fallback: {local_error}")
                })?;
            notice = Some((format!("Peer network retry failed · {error}"), true));
            service
        }
        Err(error) => return Err(error),
    };
    Ok(StartedProvider {
        service,
        swarm,
        snapshot: None,
        notice,
    })
}

async fn run_verified_operation<T, Connect, F, Future>(
    expected: Option<AttachmentIdentity>,
    connection: Connect,
    register_management: bool,
    operation: F,
) -> Result<T, String>
where
    Connect: std::future::Future<Output = centeral_sdk::Result<Client>>,
    F: FnOnce(Client) -> Future,
    Future: std::future::Future<Output = Result<T, String>>,
{
    let expected =
        expected.ok_or_else(|| "Provider identity is not ready. Refresh and retry.".to_string())?;
    let client = connection.await.map_err(|error| error.to_string())?;
    let pinned = client
        .pin_provider_generation()
        .await
        .map_err(|error| error.to_string())?;
    let (account, _) = pinned.identity().await.map_err(|error| error.to_string())?;
    let devices = pinned.devices().await.map_err(|error| error.to_string())?;
    if !expected.matches_provider(&account, &devices) {
        return Err("Provider account or device does not match this account".into());
    }
    // Registration is also a mutation. Keep it and the accepted operation on
    // the generation whose account and current device were just checked.
    if register_management {
        pinned
            .register_app(
                "Centeral TUI",
                vec!["centeral.management".into(), "centeral.device".into()],
            )
            .await
            .map_err(|error| error.to_string())?;
    }
    operation(pinned).await
}

async fn management<T, F, Future>(
    expected: Option<AttachmentIdentity>,
    operation: F,
) -> Result<T, String>
where
    F: FnOnce(Client) -> Future,
    Future: std::future::Future<Output = Result<T, String>>,
{
    run_verified_operation(expected, Client::connect(APP_ID), true, operation).await
}

async fn app<T, F, Future>(
    expected: Option<AttachmentIdentity>,
    app_id: String,
    operation: F,
) -> Result<T, String>
where
    F: FnOnce(Client) -> Future,
    Future: std::future::Future<Output = Result<T, String>>,
{
    run_verified_operation(expected, Client::connect(app_id), false, operation).await
}

fn with_current_account<T>(
    model: &mut Model,
    load: impl FnOnce() -> Result<Option<KeyPair>, String>,
    operation: impl FnOnce(&mut Model, KeyPair) -> T,
) -> Result<Option<T>, String> {
    let Some(keypair) = load()? else {
        return Ok(None);
    };
    if account::public_key_hex(&keypair) != model.public_key {
        return Err("Account changed\nClose and reopen\nCenteral".into());
    }
    Ok(Some(operation(model, keypair)))
}

fn finish_successful_action(model: &mut Model, message: &str, refresh: impl FnOnce(&mut Model)) {
    // Let refresh defer any read error until the success notice has been seen.
    model.notice(message, false);
    refresh(model);
}

fn finish_account_refresh(
    model: &mut Model,
    reported_error: &mut Option<String>,
    refreshed: Result<Option<()>, String>,
) -> bool {
    match refreshed {
        Ok(Some(())) => {
            *reported_error = None;
            true
        }
        Ok(None) => false,
        Err(error) => {
            if reported_error.as_deref() != Some(error.as_str()) && model.toast.is_none() {
                model.notice(format!("account: {error}"), true);
                *reported_error = Some(error);
            }
            false
        }
    }
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let guard = Self;
        execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("could not initialize terminal display: {error}"),
            )
        })?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
    }
}

// Register only for the dedicated TUI entry point, before entering raw mode.
// Tokio retains the process-wide handlers after these receivers are dropped.
struct TerminationRequest {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
    requested: bool,
}

impl TerminationRequest {
    fn new(_runtime: &tokio::runtime::Runtime) -> io::Result<Self> {
        #[cfg(unix)]
        let (terminate, interrupt) = {
            let _context = _runtime.enter();
            (
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?,
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?,
            )
        };
        #[cfg(windows)]
        let ctrl_break = tokio::signal::windows::ctrl_break()?;
        Ok(Self {
            #[cfg(unix)]
            terminate,
            #[cfg(unix)]
            interrupt,
            #[cfg(windows)]
            ctrl_break,
            requested: false,
        })
    }

    fn requested(&mut self) -> bool {
        #[cfg(unix)]
        {
            // The synchronous terminal loop polls independently every FRAME;
            // no task or terminal I/O runs in a signal callback.
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            self.requested |= matches!(
                self.terminate.poll_recv(&mut context),
                std::task::Poll::Ready(Some(()))
            );
            self.requested |= matches!(
                self.interrupt.poll_recv(&mut context),
                std::task::Poll::Ready(Some(()))
            );
        }
        #[cfg(windows)]
        {
            // Ctrl+Break remains a console signal even while input is in raw mode.
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            self.requested |= matches!(
                self.ctrl_break.poll_recv(&mut context),
                std::task::Poll::Ready(Some(()))
            );
        }
        self.requested
    }
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut provider = Provider::new()?;
    let mut termination = TerminationRequest::new(&provider.runtime)?;
    let result = provider.run_session(|provider| run_terminal_session(provider, &mut termination));
    // Observe signals received during owned-task teardown too, without replacing
    // an existing session or cleanup error with the interruption notice.
    let interrupted = termination.requested();
    match result {
        Err(error) => Err(error.into_boxed()),
        Ok(()) if interrupted => {
            Err(io::Error::new(io::ErrorKind::Interrupted, "TUI interrupted by a signal").into())
        }
        Ok(()) => Ok(()),
    }
}

fn run_terminal_session(
    provider: &mut Provider,
    termination: &mut TerminationRequest,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut model = Model::new();
    match account::load_keypair_at(&data_root()) {
        Ok(Some(keypair)) => {
            if let Err(error) = provider.start_or_attach(&mut model, keypair) {
                model.account_open_failed(error);
            }
        }
        Ok(None) => {}
        Err(error) => model.account_open_failed(format!("account: {error}")),
    }

    let _guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    let mut refreshed = Instant::now();
    let mut runtime_retry = Instant::now();

    while !model.should_quit {
        if termination.requested() {
            model.should_quit = true;
        } else {
            terminal.draw(|frame| draw(frame, &mut model, provider.pairing_rx.is_some()))?;
            let input_ready = event::poll(FRAME)?;
            if termination.requested() {
                model.should_quit = true;
            } else if input_ready {
                match event::read()? {
                    Event::Key(key) if key.kind == event::KeyEventKind::Press => {
                        handle_key(key, &mut model, provider)
                    }
                    Event::Mouse(mouse) => {
                        handle_mouse(mouse.kind, mouse.column, mouse.row, &mut model)
                    }
                    Event::Resize(_, _) => model.transition = 0,
                    _ => {}
                }
            }
        }
        if model.should_quit {
            provider.cancel_service_restart();
            break;
        }
        provider.poll_operation(&mut model);
        provider.poll_service_restart(&mut model);
        model.tick = model.tick.wrapping_add(1);
        model.transition = model.transition.saturating_add(1).min(12);
        if let Some(result) = provider.poll_pairing() {
            finish_pairing_result(&mut model, result, |model, keypair| {
                provider.request_start_or_attach(model, keypair)
            });
        }
        provider.poll_attachment_probe(&mut model);
        if model
            .toast
            .as_ref()
            .is_some_and(|(_, at, _)| at.elapsed() > Duration::from_secs(4))
        {
            model.toast = None;
        }
        if (model.provider_online || provider.external || model.requests_refresh_required)
            && refreshed.elapsed() >= REFRESH
        {
            provider.refresh(&mut model);
            refreshed = Instant::now();
        }
        if runtime_retry.elapsed() >= RUNTIME_RETRY
            && (provider.external
                || !model.provider_online
                || (provider.service.is_some() && provider.swarm.is_none()))
        {
            provider.retry_runtime(&mut model);
            runtime_retry = Instant::now();
        }
        provider.poll_external_invite(&mut model);
    }
    Ok(())
}

fn finish_pairing_result(
    model: &mut Model,
    result: Result<KeyPair, String>,
    start: impl FnOnce(&mut Model, KeyPair) -> Result<(), String>,
) {
    // The sole pairing receiver is consumed synchronously before another input
    // can open a form. An explicitly dismissed capability must never reappear.
    let owns_form = matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
        if matches!(form.kind, FormKind::JoinDevice) && form.pending);
    match result {
        Ok(keypair) => {
            if owns_form {
                model.overlay = None;
            }
            if let Err(error) = start(model, keypair) {
                model.account_open_failed(error);
            }
        }
        Err(error) => {
            if owns_form {
                if let Some(Overlay::Form(form)) = model.overlay.as_mut() {
                    form.pending = false;
                    form.error = Some(error);
                }
                model.toast = None;
            } else {
                model.notice(error, true);
            }
        }
    }
}

fn retry_open_account(
    key: KeyEvent,
    model: &mut Model,
    pairing_in_progress: bool,
    load: impl FnOnce() -> Result<Option<KeyPair>, String>,
    start: impl FnOnce(&mut Model, KeyPair) -> Result<(), String>,
) -> bool {
    if key.code != KeyCode::Char('r') || !key.modifiers.contains(KeyModifiers::CONTROL) {
        return false;
    }
    if !model.account_open_retry_available
        || !model.public_key.is_empty()
        || model.overlay.is_some()
        || model.should_quit
    {
        return true;
    }
    if pairing_in_progress {
        model.notice(PAIRING_IN_PROGRESS, false);
        return true;
    }
    model.toast = None;
    match load() {
        Ok(Some(keypair)) => {
            model.account_open_retry_available = false;
            match start(model, keypair) {
                Ok(()) => {
                    if model.toast.is_none() {
                        model.notice("Account opened", false);
                    }
                }
                Err(error) => model.account_open_failed(format!(
                    "Account opened, but provider startup failed · {error}"
                )),
            }
        }
        Ok(None) => {
            model.account_open_retry_available = false;
            model.notice(
                "No saved account was found. Create, restore or join an account.",
                false,
            );
        }
        Err(error) => model.account_open_failed(format!("Account open failed · {error}")),
    }
    true
}

fn handle_key(key: KeyEvent, model: &mut Model, provider: &mut Provider) {
    handle_key_with_create(key, model, provider, create_account);
}

fn handle_key_with_create(
    key: KeyEvent,
    model: &mut Model,
    provider: &mut Provider,
    create: impl FnOnce(&mut Model, &mut Provider),
) {
    // Raw mode delivers Ctrl+C as a key. Let the run loop own normal cleanup.
    if matches!(key.code, KeyCode::Char('c' | 'C')) && key.modifiers.contains(KeyModifiers::CONTROL)
    {
        model.should_quit = true;
        return;
    }
    if key.code == KeyCode::Esc && model.overlay.is_none() && provider.invite_request.is_some() {
        provider.cancel_external_invite(model);
        model.notice(
            "Stopped waiting\nProvider may still\ncreate an invite",
            false,
        );
        return;
    }
    if model.overlay.is_some() {
        handle_overlay_key(key, model, provider);
        return;
    }
    if key.code == KeyCode::Char('r')
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && provider.service_restart.is_some()
    {
        provider.resume_service_retirement();
        return;
    }
    if model.public_key.is_empty() {
        if provider.pairing_rx.is_some()
            && matches!(key.code, KeyCode::Enter | KeyCode::Char('c' | 'r' | 'j'))
        {
            model.notice(PAIRING_IN_PROGRESS, false);
            return;
        }
        if retry_open_account(
            key,
            model,
            provider.pairing_rx.is_some(),
            || account::load_keypair_at(&data_root()),
            |model, keypair| provider.request_start_or_attach(model, keypair),
        ) {
            return;
        }
        match key.code {
            KeyCode::Char('c') | KeyCode::Enter if key.modifiers.is_empty() => {
                create(model, provider)
            }
            KeyCode::Char('r') => open_form(model, FormKind::Restore),
            KeyCode::Char('j') => open_form(model, FormKind::JoinDevice),
            KeyCode::Char('q') | KeyCode::Esc => model.should_quit = true,
            KeyCode::Char('?') => model.overlay = Some(Overlay::Help(0)),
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
    if provider.operation.is_some()
        && matches!(
            key.code,
            KeyCode::Char('n' | 'g' | 'm' | 's' | 'o' | 'x' | 'a' | 'r' | 'd') | KeyCode::Delete
        )
    {
        model.operation_notice(OPERATION_IN_PROGRESS);
        return;
    }
    match key.code {
        KeyCode::Char('q') if key.modifiers.is_empty() => model.should_quit = true,
        KeyCode::Char('?') => model.overlay = Some(Overlay::Help(0)),
        KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            provider.retry_runtime(model)
        }
        KeyCode::Char('/') => model.searching = true,
        KeyCode::Enter => {
            if let Some(row) = model.selected_row_identity() {
                model.overlay = Some(Overlay::Details {
                    account: model.public_key.clone(),
                    row,
                    scroll: 0,
                });
            }
        }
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
                scroll: 0,
            })
        }
        KeyCode::Char('a') => respond_selected(model, provider, true),
        KeyCode::Char('r') => respond_selected(model, provider, false),
        KeyCode::Char('d') | KeyCode::Delete => confirm_selected(model),
        _ => {}
    }
}

fn handle_overlay_key(key: KeyEvent, model: &mut Model, provider: &mut Provider) {
    let pairing_form_pending = provider.pairing_rx.is_some()
        && matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
            if matches!(form.kind, FormKind::JoinDevice) && form.pending);
    if (provider.operation.is_some() || pairing_form_pending)
        && matches!(model.overlay, Some(Overlay::Form(_)))
    {
        if key.code == KeyCode::Esc {
            model.overlay = None;
            model.notice(
                if pairing_form_pending {
                    "Form discarded · device approval is still pending"
                } else {
                    "Form hidden · submitted change is still running"
                },
                false,
            );
        } else {
            model.notice(
                if pairing_form_pending {
                    PAIRING_IN_PROGRESS
                } else {
                    OPERATION_IN_PROGRESS
                },
                false,
            );
        }
        if !pairing_form_pending {
            model.toast_owned_by_operation = true;
        }
        return;
    }
    if key.code == KeyCode::F(2)
        && matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
            if form.error.is_some() && !form.pending)
    {
        if let Some(Overlay::Form(form)) = model.overlay.take() {
            model.overlay = Some(Overlay::FormError { form, scroll: 0 });
        }
        return;
    }
    if matches!(
        key.code,
        KeyCode::Esc | KeyCode::Enter | KeyCode::F(2) | KeyCode::Char('q')
    ) && matches!(model.overlay, Some(Overlay::FormError { .. }))
    {
        if let Some(Overlay::FormError { form, .. }) = model.overlay.take() {
            model.overlay = Some(Overlay::Form(form));
        }
        return;
    }
    let details = match model.overlay.as_ref() {
        Some(Overlay::Details { account, row, .. }) => match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                model.overlay = None;
                return;
            }
            KeyCode::Home => None,
            _ => Some(details_text(model, account, row, Palette::detect())),
        },
        _ => None,
    };
    match model.overlay.as_mut() {
        Some(Overlay::Details { scroll, .. }) => match details {
            None => *scroll = 0, // Home is independent of the current content and viewport.
            Some(text) => {
                let body = text_overlay_body(model.terminal_size, 22);
                scroll_overlay(key.code, scroll, body, text_scroll_max(text, body));
            }
        },
        Some(Overlay::FormError { form, scroll }) => {
            let body = text_overlay_body(model.terminal_size, 22);
            scroll_overlay(
                key.code,
                scroll,
                body,
                text_scroll_max(form_error_text(form, Palette::detect()), body),
            );
        }
        Some(Overlay::Help(scroll)) => match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => model.overlay = None,
            _ => {
                let body = text_overlay_body(model.terminal_size, 22);
                scroll_overlay(
                    key.code,
                    scroll,
                    body,
                    text_scroll_max(Text::raw(help_text(model.public_key.is_empty())), body),
                );
            }
        },
        Some(Overlay::Secret(value, scroll) | Overlay::Invite(value, scroll)) => {
            let body = code_overlay_body(model.terminal_size);
            let maximum = code_scroll_max(value, body);
            *scroll = (*scroll).min(maximum);
            match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => model.overlay = None,
                KeyCode::Char('c') => copy_overlay(model),
                _ => scroll_overlay(key.code, scroll, body, maximum),
            }
        }
        Some(Overlay::Confirm {
            title,
            detail,
            action,
            scroll,
        }) => match key.code {
            KeyCode::Esc | KeyCode::Char('n') => model.overlay = None,
            KeyCode::Enter | KeyCode::Char('y') => {
                let action = action.clone();
                model.overlay = None;
                execute_delete(action, model, provider);
            }
            _ => {
                let body = text_overlay_body(model.terminal_size, 11);
                scroll_overlay(
                    key.code,
                    scroll,
                    body,
                    text_scroll_max(confirmation_text(title, detail), body),
                );
            }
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

fn scroll_overlay(key: KeyCode, scroll: &mut u16, body: Rect, maximum: u16) {
    *scroll = (*scroll).min(maximum);
    match key {
        KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => {
            *scroll = scroll.saturating_add(1).min(maximum);
        }
        KeyCode::PageUp => *scroll = scroll.saturating_sub(body.height.max(1)),
        KeyCode::PageDown => {
            *scroll = scroll.saturating_add(body.height.max(1)).min(maximum);
        }
        KeyCode::Home => *scroll = 0,
        KeyCode::End => *scroll = maximum,
        _ => {}
    }
}

fn handle_mouse(kind: MouseEventKind, column: u16, row: u16, model: &mut Model) {
    if model.overlay.is_some() {
        return;
    }
    match kind {
        MouseEventKind::ScrollDown => model.move_selection(1),
        MouseEventKind::ScrollUp => model.move_selection(-1),
        MouseEventKind::Down(MouseButton::Left) => {
            // Welcome and the cramped workspace don't draw page tabs or a sidebar.
            if model.public_key.is_empty() || workspace_is_cramped(model.terminal_size) {
                return;
            }
            if let Some(index) = navigation_areas(model.terminal_size)
                .iter()
                .position(|area| {
                    column >= area.x
                        && column < area.right()
                        && row >= area.y
                        && row < area.bottom()
                })
            {
                model.set_page(Page::ALL[index]);
            }
        }
        _ => {}
    }
}

fn open_form(model: &mut Model, kind: FormKind) {
    let (title, labels, values) = match kind {
        FormKind::Restore => ("Restore account", vec!["Recovery key"], vec![String::new()]),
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
        pending: false,
        restore_saved: false,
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
                pending: false,
                restore_saved: false,
            }
        }
        FormKind::ResourceShare => {
            let Some(app_index) = model.filtered_apps().nth(model.selection()) else {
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
                title: "Manage resource sharing",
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
                pending: false,
                restore_saved: false,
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
                pending: false,
                restore_saved: false,
            }
        }
        _ => return,
    };
    model.overlay = Some(Overlay::Form(form));
}

fn submit_form(model: &mut Model, provider: &mut Provider) {
    let expected = AttachmentIdentity::from_model(model);
    submit_form_with(model, provider, move |kind, values| {
        apply_form(expected, kind, values)
    });
}

fn submit_form_with<Future>(
    model: &mut Model,
    provider: &mut Provider,
    request: impl FnOnce(FormKind, Vec<String>) -> Future,
) where
    Future: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    submit_form_with_pairing(model, provider, request, Provider::start_pairing);
}

fn submit_form_with_pairing<Future>(
    model: &mut Model,
    provider: &mut Provider,
    request: impl FnOnce(FormKind, Vec<String>) -> Future,
    pair: impl FnOnce(&mut Provider, String, String) -> Result<(), String>,
) where
    Future: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    submit_form_with_restore(
        model,
        provider,
        request,
        pair,
        account::restore_from_seed_hex_with_recovery,
    );
}

fn submit_form_with_restore<Future>(
    model: &mut Model,
    provider: &mut Provider,
    request: impl FnOnce(FormKind, Vec<String>) -> Future,
    pair: impl FnOnce(&mut Provider, String, String) -> Result<(), String>,
    restore: impl FnOnce(&str) -> Result<KeyPair, account::RestoreFailure>,
) where
    Future: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    if provider.pairing_rx.is_some() {
        model.notice(PAIRING_IN_PROGRESS, false);
        return;
    }
    if provider.operation.is_some() {
        model.operation_notice(OPERATION_IN_PROGRESS);
        return;
    }
    let Some(Overlay::Form(form)) = model.overlay.as_ref() else {
        return;
    };
    let submitted = form.clone();
    let kind = form.kind.clone();
    let values = form.values.clone();
    let mut saved_restore_failed = false;
    let result = match kind {
        FormKind::Restore => provider
            .account_change(|| {
                restore(values[0].trim()).map_err(|failure| {
                    let (message, saved) = failure.into_parts();
                    saved_restore_failed = saved;
                    message
                })
            })
            .and_then(|keypair| {
                let result = provider.request_start_or_attach(model, keypair);
                if result.is_err() && model.public_key.is_empty() {
                    saved_restore_failed = true;
                }
                result
            }),
        FormKind::JoinDevice => {
            let payload = values[0].trim().to_string();
            if payload.is_empty() {
                Err("Pairing code or invite is required".into())
            } else if let Err(error) = service::validate_pairing_invite(&payload) {
                Err(error)
            } else {
                let name = if values[1].trim().is_empty() {
                    std::env::var("HOSTNAME").unwrap_or_else(|_| "Terminal device".into())
                } else {
                    values[1].trim().to_string()
                };
                pair(provider, payload, name)
            }
        }
        _ => {
            let request = request(kind, values);
            provider.start_operation(model, Some(submitted), async move {
                request
                    .await
                    .map(|()| OperationOutcome::Applied("Change applied"))
            });
            return;
        }
    };
    if saved_restore_failed && model.public_key.is_empty() {
        model.account_open_retry_available = true;
        if let Some(Overlay::Form(form)) = model.overlay.as_mut() {
            form.restore_saved = true;
        }
    }
    match result {
        Ok(()) if matches!(kind, FormKind::JoinDevice) => {
            if let Some(Overlay::Form(form)) = model.overlay.as_mut() {
                form.pending = true;
                form.error = None;
            }
            model.toast = None;
        }
        Ok(()) => {
            model.overlay = None;
            finish_successful_action(model, "Account restored · checking Provider", |model| {
                provider.refresh(model)
            });
        }
        Err(error) => {
            if let Some(Overlay::Form(form)) = model.overlay.as_mut() {
                form.error = Some(error);
            }
        }
    }
}

async fn apply_form(
    expected: Option<AttachmentIdentity>,
    kind: FormKind,
    values: Vec<String>,
) -> Result<(), String> {
    match kind {
        FormKind::Connect => {
            let public_key = values[0].trim().to_string();
            if public_key.is_empty() {
                Err("Public connection ID is required".into())
            } else {
                let message = (!values[1].trim().is_empty()).then(|| values[1].trim().to_string());
                management(expected, move |client| async move {
                    client
                        .connect_account(public_key, message)
                        .await
                        .map_err(|error| error.to_string())
                })
                .await
            }
        }
        FormKind::Group => {
            let name = fallback_name(values[0].trim(), "Group");
            management(expected, move |client| async move {
                client
                    .create_group(name)
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            })
            .await
        }
        FormKind::GroupMember => {
            let group_id = values[0].trim().to_string();
            let public_key = values[1].trim().to_string();
            let role = values[2].trim().to_lowercase();
            if public_key.is_empty() {
                Err("Member public ID is required".into())
            } else if role == "remove" {
                management(expected, move |client| async move {
                    client
                        .remove_group_member(&group_id, &public_key)
                        .await
                        .map_err(|error| error.to_string())
                })
                .await
            } else {
                let role = match role.as_str() {
                    "admin" => Ok(centeral_sdk::protocol::GroupRole::Admin),
                    "member" => Ok(centeral_sdk::protocol::GroupRole::Member),
                    "spectator" => Ok(centeral_sdk::protocol::GroupRole::Spectator),
                    _ => Err("Role must be admin, member, spectator, or remove".to_string()),
                };
                let role = role?;
                management(expected, move |client| async move {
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
                .await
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
                app(expected, app_id, move |client| async move {
                    if action == "share" {
                        client.share_resource(&group_id, &resource_id).await
                    } else {
                        client.unshare_resource(&group_id, &resource_id).await
                    }
                    .map_err(|error| error.to_string())
                })
                .await
            }
        }
        FormKind::Tunnel => {
            let name = fallback_name(values[0].trim(), "Service");
            let host = values[1].trim().to_string();
            let port = values[2]
                .trim()
                .parse::<std::num::NonZeroU16>()
                .map(std::num::NonZeroU16::get)
                .map_err(|_| "Port must be between 1 and 65535".to_string());
            let transport = match values[3].trim().to_lowercase().as_str() {
                "tcp" => Ok(TunnelTransport::Tcp),
                "udp" => Ok(TunnelTransport::Udp),
                _ => Err("Protocol must be tcp or udp".to_string()),
            };
            match (port, transport) {
                (Ok(port), Ok(transport)) if !host.is_empty() => {
                    let id = format!("manual/{}", hex::encode(rand::random::<[u8; 8]>()));
                    management(expected, move |client| async move {
                        client
                            .register_tunnel(id, name, transport, host, port)
                            .await
                            .map(|_| ())
                            .map_err(|error| error.to_string())
                    })
                    .await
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
                let target = target?;
                app(expected, owner, move |client| async move {
                    client
                        .set_tunnel_access(&tunnel_id, target, action == "allow")
                        .await
                        .map_err(|error| error.to_string())
                })
                .await
            }
        }
        FormKind::Restore | FormKind::JoinDevice => {
            Err("Account changes must use the account flow".into())
        }
    }
}

fn create_account(model: &mut Model, provider: &mut Provider) {
    create_account_with(
        model,
        provider,
        account::create_account,
        Provider::request_start_or_attach,
    );
}

fn create_account_with(
    model: &mut Model,
    provider: &mut Provider,
    create: impl FnOnce() -> Result<KeyPair, String>,
    start: impl FnOnce(&mut Provider, &mut Model, KeyPair) -> Result<(), String>,
) {
    // Admission failures never touched credentials. A failed creation can have
    // saved the account before device setup failed, so retain its read retry.
    match provider.account_change(|| Ok(create())) {
        Err(error) => model.notice(error, true),
        Ok(created) => match created.and_then(|keypair| start(provider, model, keypair)) {
            Ok(()) => model.notice("Account created · checking Provider", false),
            Err(error) => model.account_open_failed(error),
        },
    }
}

fn create_invite(model: &mut Model, provider: &mut Provider) {
    create_invite_with(model, provider, create_external_invite);
}

fn create_invite_with<F, Future>(model: &mut Model, provider: &mut Provider, request: F)
where
    F: FnOnce(AttachmentIdentity) -> Future + Send + 'static,
    Future: std::future::Future<Output = Result<String, String>> + Send + 'static,
{
    if provider.operation.is_some() {
        model.operation_notice(OPERATION_IN_PROGRESS);
        return;
    }
    if let Some(invite) = model.ready_invite.take() {
        model.overlay = Some(Overlay::Invite(invite, 0));
        return;
    }
    if provider.external {
        // External IPC health does not imply DHT health. Let the same verified
        // Provider decide network readiness without blocking the input loop.
        provider.request_external_invite(model, request);
        return;
    }
    if !model.dht_online {
        model.notice(
            "Peer networking must be online before creating a device invite",
            true,
        );
        return;
    }
    let expected = AttachmentIdentity::from_model(model);
    provider.start_operation(model, None, async move {
        management(expected, |client| async move {
            client
                .create_device_invite(Duration::from_secs(15 * 60))
                .await
                .map_err(|error| error.to_string())?
                .pairing_payload()
                .map_err(|error| error.to_string())
        })
        .await
        .map(OperationOutcome::Invite)
    });
}

fn toggle_policy(model: &mut Model, provider: &mut Provider) {
    let policy = match model.snapshot.connection_policy {
        ConnectionPolicy::Open => ConnectionPolicy::Mutual,
        ConnectionPolicy::Mutual => ConnectionPolicy::Open,
    };
    let expected = AttachmentIdentity::from_model(model);
    provider.start_operation(model, None, async move {
        management(expected, move |client| async move {
            client
                .set_connection_policy(policy)
                .await
                .map_err(|error| error.to_string())
        })
        .await?;
        Ok(OperationOutcome::Policy(policy))
    });
}

fn reveal_secret(model: &mut Model) {
    match account::export_seed_hex() {
        Ok(secret) => model.overlay = Some(Overlay::Secret(secret, 0)),
        Err(error) => model.notice(error, true),
    }
}

fn respond_selected(model: &mut Model, provider: &mut Provider, accept: bool) {
    respond_selected_with(model, provider, accept, |expected, pairing, id, accept| {
        management(expected, move |client| async move {
            if pairing {
                client.respond_to_device_pairing(&id, accept).await
            } else {
                client.respond_to_connection(&id, accept).await
            }
            .map_err(|error| error.to_string())
        })
    });
}

fn respond_selected_with<Request, Response>(
    model: &mut Model,
    provider: &mut Provider,
    accept: bool,
    request: Request,
) where
    Request: FnOnce(Option<AttachmentIdentity>, bool, String, bool) -> Response + Send + 'static,
    Response: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    let selected = match model.page {
        Page::People => model
            .selected_incoming_request()
            .map(|request| (false, request.id.clone())),
        Page::Account => model.account_rows().get(model.selection()).and_then(|row| {
            if let AccountRow::Pairing(index) = row {
                Some((
                    true,
                    model.snapshot.device_pairing_requests[*index].id.clone(),
                ))
            } else {
                None
            }
        }),
        _ => None,
    };
    if let Some((pairing, id)) = selected {
        if model.requests_refresh_required {
            if model.toast.is_none() {
                model.notice(
                    "Updating requests; retrying automatically. You can keep browsing.",
                    false,
                );
            }
            return;
        }
        let expected = AttachmentIdentity::from_model(model);
        if provider.start_operation_with_purpose(
            model,
            None,
            OperationPurpose::RequestResponse,
            async move {
                request(expected, pairing, id, accept).await?;
                Ok(OperationOutcome::Applied(if accept {
                    "Request approved"
                } else {
                    "Request declined"
                }))
            },
        ) {
            model.requests_refresh_required = true;
        }
    }
}

fn confirm_selected(model: &mut Model) {
    let selected = model.selection();
    let choice = match model.page {
        Page::Apps => model.filtered_apps().nth(selected).map(|index| {
            let app = &model.snapshot.apps[index];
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
            scroll: 0,
        });
    }
}

fn execute_delete(action: DeleteAction, model: &mut Model, provider: &mut Provider) {
    if matches!(action, DeleteAction::Logout) {
        match provider.account_change(account::logout) {
            Ok(()) => provider.finish_logout(model),
            Err(error) => model.notice(error, true),
        }
        return;
    }
    let expected = AttachmentIdentity::from_model(model);
    provider.start_operation(model, None, async move {
        match action {
            DeleteAction::App(id) => {
                app(expected, id, |client| async move {
                    client
                        .unregister_app()
                        .await
                        .map_err(|error| error.to_string())
                })
                .await
            }
            DeleteAction::Group(id) => {
                management(expected, move |client| async move {
                    client
                        .delete_group(&id)
                        .await
                        .map_err(|error| error.to_string())
                })
                .await
            }
            DeleteAction::Person(key) => {
                management(expected, move |client| async move {
                    client
                        .disconnect_account(&key)
                        .await
                        .map_err(|error| error.to_string())
                })
                .await
            }
            DeleteAction::Tunnel(owner, id) => {
                app(expected, owner, move |client| async move {
                    client
                        .remove_tunnel(&id)
                        .await
                        .map_err(|error| error.to_string())
                })
                .await
            }
            DeleteAction::Device(id) => {
                management(expected, move |client| async move {
                    client
                        .revoke_device(&id)
                        .await
                        .map_err(|error| error.to_string())
                })
                .await
            }
            DeleteAction::Logout => unreachable!("logout uses the account flow"),
        }?;
        Ok(OperationOutcome::Applied("Done"))
    });
}

fn copy_overlay(model: &mut Model) {
    match model.overlay.as_ref() {
        Some(Overlay::Secret(_, _)) => {
            model.notice("Recovery key copy is disabled in terminal mode", true);
        }
        Some(Overlay::Invite(_, _)) => {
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
    let stdout = io::stdout();
    copy_value_with_writer(value, model, &mut stdout.lock());
}

fn copy_value_with_writer(value: &str, model: &mut Model, writer: &mut impl Write) {
    let result = write!(writer, "\x1b]52;c;{}\x07", base64_encode(value.as_bytes()))
        .and_then(|()| writer.flush());
    match result {
        // OSC52 requests a change; the terminal does not acknowledge success.
        Ok(()) => model.notice("Clipboard request sent to terminal", false),
        Err(error) => model.notice(format!("Could not send clipboard request: {error}"), true),
    }
}

fn draw(frame: &mut Frame<'_>, model: &mut Model, pairing_in_progress: bool) {
    let area = frame.area();
    model.terminal_size = area;
    let palette = Palette::detect();
    frame.render_widget(
        Block::new().style(Style::new().bg(palette.canvas).fg(palette.text)),
        area,
    );
    if model.public_key.is_empty() {
        draw_welcome(frame, area, model, palette, pairing_in_progress);
    } else if model.overlay.is_none() && workspace_is_cramped(area) {
        draw_cramped_workspace(frame, area, model, palette);
    } else if uses_sidebar(area) {
        draw_wide(frame, area, model, palette);
    } else {
        draw_compact(frame, area, model, palette);
    }
    match &mut model.overlay {
        Some(Overlay::FormError { form, scroll }) => {
            *scroll = (*scroll).min(text_scroll_max(
                form_error_text(form, palette),
                text_overlay_body(area, 22),
            ));
        }
        Some(Overlay::Secret(value, scroll) | Overlay::Invite(value, scroll)) => {
            *scroll = (*scroll).min(code_scroll_max(value, code_overlay_body(area)));
        }
        Some(Overlay::Help(scroll)) => {
            *scroll = (*scroll).min(text_scroll_max(
                Text::raw(help_text(model.public_key.is_empty())),
                text_overlay_body(area, 22),
            ));
        }
        Some(Overlay::Confirm {
            title,
            detail,
            scroll,
            ..
        }) => {
            *scroll = (*scroll).min(text_scroll_max(
                confirmation_text(title, detail),
                text_overlay_body(area, 11),
            ));
        }
        _ => {}
    }
    if let Some(overlay) = &model.overlay {
        let painted_scroll = draw_overlay(frame, area, overlay, palette, model);
        if let (Some(offset), Some(Overlay::Details { scroll, .. })) =
            (painted_scroll, &mut model.overlay)
        {
            *scroll = offset;
        }
    }
    if let Some((message, _, error)) = &model.toast
        && !(model.public_key.is_empty() && model.overlay.is_none() && welcome_uses_compact(area))
    {
        draw_toast(
            frame,
            area,
            message,
            *error,
            palette,
            !model.public_key.is_empty() && model.overlay.is_none(),
        );
    }
}

#[derive(Clone, Copy)]
struct Palette {
    light: bool,
    background_known: bool,
    canvas: Color,
    raised: Color,
    elevated: Color,
    shadow: Color,
    text: Color,
    soft: Color,
    // Reserve faint colors for decoration and inactive controls.
    faint: Color,
    accent: Color,
    danger: Color,
    ok: Color,
}

impl Palette {
    fn detect() -> Self {
        Self::from_colorfgbg(std::env::var("COLORFGBG").ok().as_deref())
    }

    fn from_colorfgbg(value: Option<&str>) -> Self {
        match value.and_then(|value| value.rsplit(';').next()?.parse::<u8>().ok()) {
            Some(0) => Self::for_background(false),
            Some(7 | 15) => Self::for_background(true),
            // Colored or unknown backgrounds need the terminal's own foreground.
            _ => Self {
                background_known: false,
                soft: Color::Reset,
                ..Self::for_background(false)
            },
        }
    }

    fn for_background(light: bool) -> Self {
        if light {
            Self {
                light,
                background_known: true,
                canvas: Color::Reset,
                raised: Color::Reset,
                elevated: Color::Indexed(254),
                shadow: Color::Reset,
                text: Color::Reset,
                soft: Color::DarkGray,
                faint: Color::Gray,
                // ANSI colors can remain bright under a light terminal theme.
                accent: Color::Rgb(0, 95, 135),
                danger: Color::Rgb(175, 0, 0),
                ok: Color::Rgb(0, 95, 0),
            }
        } else {
            Self {
                light,
                background_known: true,
                canvas: Color::Reset,
                raised: Color::Reset,
                elevated: Color::Indexed(236),
                shadow: Color::Reset,
                text: Color::Reset,
                soft: Color::Gray,
                faint: Color::DarkGray,
                // Explicit cube colors avoid terminal-dependent ANSI blue/red contrast.
                accent: Color::Rgb(95, 175, 255),
                danger: Color::Rgb(255, 135, 135),
                ok: Color::LightGreen,
            }
        }
    }

    // Use only on canvas/raised surfaces; explicit elevated pairs keep their colors.
    fn canvas_text(self, color: Color) -> Color {
        if self.background_known {
            color
        } else {
            self.text
        }
    }

    fn elevated_text(self) -> Color {
        // Match the explicit background even when terminal theme detection is unavailable.
        Color::Indexed(if self.light { 16 } else { 231 })
    }
}

fn draw_welcome(
    frame: &mut Frame<'_>,
    area: Rect,
    model: &Model,
    palette: Palette,
    pairing_in_progress: bool,
) {
    if welcome_uses_compact(area) {
        draw_compact_welcome(frame, area, model, palette, pairing_in_progress);
        return;
    }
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
        Line::styled("PRIVATE P2P CONTROL PLANE", Style::new().fg(palette.text)),
        Line::default(),
        if pairing_in_progress {
            Line::styled("Waiting for device approval", Style::new().fg(palette.text))
        } else if model.account_open_retry_available {
            Line::from(vec![
                Span::styled(
                    " Ctrl-R ",
                    Style::new()
                        .bg(palette.elevated)
                        .fg(palette.elevated_text()),
                ),
                Span::styled(" Retry opening account", Style::new().fg(palette.text)),
            ])
        } else {
            Line::default()
        },
        if pairing_in_progress {
            Line::styled("Account changes are paused", Style::new().fg(palette.soft))
        } else {
            Line::from(vec![
                Span::styled(
                    " ENTER ",
                    Style::new()
                        .bg(palette.accent)
                        .fg(if is_light(palette) {
                            Color::White
                        } else {
                            Color::Black
                        })
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("  Create account", Style::new().fg(palette.text)),
            ])
        },
        Line::default(),
        if pairing_in_progress {
            Line::default()
        } else {
            Line::from(vec![
                Span::styled(
                    " R ",
                    Style::new()
                        .bg(palette.elevated)
                        .fg(palette.elevated_text()),
                ),
                Span::styled(
                    if inner.width >= 34 {
                        "      Restore with recovery key"
                    } else {
                        "      Restore account"
                    },
                    Style::new().fg(palette.soft),
                ),
            ])
        },
        Line::default(),
        if pairing_in_progress {
            Line::default()
        } else {
            Line::from(vec![
                Span::styled(
                    " J ",
                    Style::new()
                        .bg(palette.elevated)
                        .fg(palette.elevated_text()),
                ),
                Span::styled("      Join existing account", Style::new().fg(palette.soft)),
            ])
        },
        Line::default(),
        Line::styled(
            "? help   q quit",
            Style::new().fg(if model.overlay.is_some() {
                palette.faint
            } else {
                palette.text
            }),
        ),
    ]);
    frame.render_widget(Paragraph::new(body).alignment(Alignment::Left), inner);
}

fn welcome_uses_compact(area: Rect) -> bool {
    // The wide view needs twelve content rows and six rows of vertical margin.
    area.width < 40 || area.height < 18
}

fn draw_compact_welcome(
    frame: &mut Frame<'_>,
    area: Rect,
    model: &Model,
    palette: Palette,
    pairing_in_progress: bool,
) {
    if area.width < 20 || area.height < 8 {
        frame.render_widget(
            Paragraph::new(if area.width >= 14 {
                "Resize to 20×8\n? help q quit"
            } else {
                "Resize\n? q"
            })
            .style(Style::new().fg(palette.text)),
            area,
        );
        return;
    }
    let inner = centered(area, area.width.min(70), 8).inner(Margin {
        horizontal: 1,
        vertical: 0,
    });
    let narrow = inner.width < 30;
    // A notice owns its own row here; a floating toast would cover the actions.
    let notice = model
        .toast
        .as_ref()
        .map_or_else(Line::default, |(text, _, error)| {
            Line::styled(
                text.lines().next().unwrap_or_default(),
                Style::new().fg(palette.canvas_text(if *error {
                    palette.danger
                } else {
                    palette.ok
                })),
            )
        });
    let body = vec![
        Line::styled(
            "CENTERAL",
            Style::new().fg(palette.text).add_modifier(Modifier::BOLD),
        ),
        notice,
        if pairing_in_progress {
            Line::styled(
                if narrow {
                    "Waiting approval"
                } else {
                    "Waiting for device approval"
                },
                Style::new().fg(palette.text),
            )
        } else if model.account_open_retry_available {
            Line::styled(
                if narrow {
                    "Ctrl-R Retry"
                } else {
                    "Ctrl-R Retry opening account"
                },
                Style::new().fg(palette.text),
            )
        } else {
            Line::default()
        },
        if pairing_in_progress {
            Line::styled(
                if narrow {
                    "Changes paused"
                } else {
                    "Account changes are paused"
                },
                Style::new().fg(palette.text),
            )
        } else {
            Line::from(vec![
                Span::styled(
                    " ENTER ",
                    Style::new()
                        .bg(palette.accent)
                        .fg(if is_light(palette) {
                            Color::White
                        } else {
                            Color::Black
                        })
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    if narrow { " Create" } else { " Create account" },
                    Style::new().fg(palette.text),
                ),
            ])
        },
        if pairing_in_progress {
            Line::default()
        } else {
            Line::styled(
                if narrow {
                    "R Restore"
                } else {
                    "R Restore with recovery key"
                },
                Style::new().fg(palette.text),
            )
        },
        if pairing_in_progress {
            Line::default()
        } else {
            Line::styled(
                if narrow {
                    "J Join"
                } else {
                    "J Join existing account"
                },
                Style::new().fg(palette.text),
            )
        },
        Line::default(),
        Line::styled(
            "? help q quit",
            Style::new().fg(if model.overlay.is_some() {
                palette.faint
            } else {
                palette.text
            }),
        ),
    ];
    frame.render_widget(Paragraph::new(body), inner);
}

fn draw_cramped_workspace(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    // The compact layout needs twelve rows for its header, margins, page
    // heading and keybar before any content. Keep navigation reachable below
    // that size, without changing overlays, input routing or pending work.
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(model.page.label(), Style::new().fg(palette.text)),
            Line::styled(
                "Resize terminal",
                Style::new().fg(palette.canvas_text(palette.accent)),
            ),
        ]),
        area,
    );
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(
                if model.searching {
                    format!(
                        "/{}█",
                        input_tail(&model.search, area.width.saturating_sub(2))
                    )
                } else {
                    "1–5 pages / search".into()
                },
                Style::new().fg(palette.text),
            ),
            Line::styled(
                if model.searching {
                    "Esc/Enter done"
                } else {
                    "? help q quit"
                },
                Style::new().fg(palette.text),
            ),
        ]),
        Rect::new(
            area.x,
            area.bottom().saturating_sub(3).max(area.y),
            area.width,
            area.height.min(2),
        ),
    );
}

fn workspace_is_cramped(area: Rect) -> bool {
    area.width < 20 || area.height < 13
}

fn uses_sidebar(area: Rect) -> bool {
    area.width >= 92 && area.height >= 22
}

fn navigation_areas(area: Rect) -> [Rect; 5] {
    if uses_sidebar(area) {
        let sidebar =
            Layout::horizontal([Constraint::Length(26), Constraint::Min(50)]).split(area)[0];
        let inner = sidebar.inner(Margin {
            horizontal: 2,
            vertical: 2,
        });
        std::array::from_fn(|index| {
            let y = if index < 4 {
                inner.y + 4 + index as u16 * 3
            } else {
                inner.bottom().saturating_sub(3)
            };
            Rect::new(inner.x, y, inner.width, 2)
        })
    } else {
        let header = Layout::vertical([Constraint::Length(4), Constraint::Min(8)]).split(area)[0];
        let tabs = Layout::horizontal([Constraint::Ratio(1, 5); 5]).split(header);
        std::array::from_fn(|index| tabs[index])
    }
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
    for (page, tab) in Page::ALL.into_iter().zip(navigation_areas(area)) {
        let style = if page == model.page {
            Style::new()
                .bg(palette.elevated)
                .fg(palette.elevated_text())
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(if model.overlay.is_some() {
                palette.faint
            } else {
                palette.text
            })
        };
        frame.render_widget(
            Paragraph::new(format!(
                "{} {}",
                page.glyph(),
                if area.width > 46 { page.label() } else { "" }
            ))
            .alignment(Alignment::Center)
            .style(style),
            tab,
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
    for (page, navigation) in Page::ALL.into_iter().zip(navigation_areas(frame.area())) {
        draw_nav_item(frame, navigation, page, model, palette);
    }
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
            .fg(palette.elevated_text())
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
    // Content may shrink in short windows; the two rows of controls must fit.
    let chunks = Layout::vertical([
        Constraint::Length(4),
        Constraint::Min(0),
        Constraint::Length(2),
    ])
    .split(area);
    let mut heading = vec![
        Line::styled(
            model.page.label(),
            Style::new().fg(palette.text).add_modifier(Modifier::BOLD),
        ),
        Line::styled(
            if model.provider_online {
                "Provider online"
            } else {
                "Provider offline"
            },
            Style::new().fg(palette.text),
        ),
    ];
    if model.operation_pending || model.invite_pending {
        let activity =
            ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"][(model.tick as usize) % 10];
        heading.push(Line::from(vec![
            Span::styled(activity, Style::new().fg(palette.accent)),
            Span::styled(
                if model.operation_pending {
                    " Working"
                } else {
                    " Invite pending"
                },
                Style::new().fg(palette.text),
            ),
        ]));
    }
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
                Line::styled(label, Style::new().fg(palette.text)),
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
        Paragraph::new(Line::styled(title, Style::new().fg(palette.text))),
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
                Span::styled(value, Style::new().fg(palette.text)),
            ]))
            .alignment(Alignment::Left),
            Rect::new(inner.x, y, inner.width, 1),
        );
    }
}

fn draw_apps(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    let mut indices = model.filtered_apps().peekable();
    if indices.peek().is_none() {
        let (heading, next_step) = if model.snapshot.apps.is_empty() {
            (
                "No apps registered",
                "Open an app that supports Centeral. It appears here after registering.",
            )
        } else {
            (
                "No matching apps",
                if model.searching {
                    "Type or Backspace to edit. Esc/Enter finishes."
                } else {
                    "Press / to edit or clear the search with Backspace."
                },
            )
        };
        draw_empty_guidance(frame, area, heading, next_step, palette);
        return;
    }
    let rows: Vec<ListItem<'_>> = indices
        .map(|index| {
            let app = &model.snapshot.apps[index];
            ListItem::new(Text::from(vec![
                Line::styled(&app.display_name, Style::new().fg(palette.text)),
                Line::styled(&app.id, Style::new().fg(palette.text)),
            ]))
        })
        .collect();
    draw_master_detail(
        frame,
        area,
        rows,
        model.selection(),
        palette,
        |frame, detail| draw_selected_detail(frame, detail, model, palette),
    );
}

fn draw_people(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    let rows_data = model.social_rows();
    if rows_data.is_empty() {
        let (heading, next_step) = if !model.search.is_empty()
            && (!model.snapshot.people.is_empty()
                || !model.snapshot.groups.is_empty()
                || !model.snapshot.connection_requests.is_empty())
        {
            (
                "No matching people or groups",
                if model.searching {
                    "Type or Backspace to edit. Esc/Enter finishes."
                } else {
                    "Press / to edit or clear the search with Backspace."
                },
            )
        } else {
            (
                "No people or groups",
                "Press n to connect or g to create a group.",
            )
        };
        draw_empty_guidance(frame, area, heading, next_step, palette);
        return;
    }
    let items: Vec<ListItem<'_>> = rows_data
        .iter()
        .map(|row| match row {
            SocialRow::Request(index) => {
                let request = &model.snapshot.connection_requests[*index];
                ListItem::new(Text::from(vec![
                    Line::styled(
                        if request.incoming {
                            "Incoming request"
                        } else {
                            "Outgoing · waiting"
                        },
                        Style::new().fg(palette.canvas_text(palette.accent)),
                    ),
                    Line::styled(
                        short_key(&request.public_key),
                        Style::new().fg(palette.text),
                    ),
                ]))
            }
            SocialRow::Group(index) => {
                let group = &model.snapshot.groups[*index];
                ListItem::new(Text::from(vec![
                    Line::styled(&group.name, Style::new().fg(palette.text)),
                    Line::styled(
                        format!(
                            "Group · {} member{}",
                            group.members.len(),
                            if group.members.len() == 1 { "" } else { "s" },
                        ),
                        Style::new().fg(palette.text),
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
                    Line::styled(short_key(&person.public_key), Style::new().fg(palette.text)),
                ]))
            }
        })
        .collect();
    draw_master_detail(
        frame,
        area,
        items,
        model.selection(),
        palette,
        |frame, detail| draw_selected_detail(frame, detail, model, palette),
    );
}

fn draw_tunnels(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    let indices = model.filtered_tunnels();
    if indices.is_empty() {
        empty(
            frame,
            area,
            if model.snapshot.tunnels.is_empty() {
                "No active tunnels"
            } else {
                "No matching tunnels"
            },
            palette,
        );
        return;
    }
    let items: Vec<ListItem<'_>> = indices
        .iter()
        .map(|index| {
            let tunnel = &model.snapshot.tunnels[*index];
            ListItem::new(Text::from(vec![
                Line::styled(&tunnel.display_name, Style::new().fg(palette.text)),
                Line::styled(
                    format!(
                        "{:?} · {} target{}",
                        tunnel.transport,
                        tunnel.allowed.len(),
                        if tunnel.allowed.len() == 1 { "" } else { "s" },
                    ),
                    Style::new().fg(palette.text),
                ),
            ]))
        })
        .collect();
    draw_master_detail(
        frame,
        area,
        items,
        model.selection(),
        palette,
        |frame, detail| draw_selected_detail(frame, detail, model, palette),
    );
}

fn draw_account(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    let compact = area.height < 12;
    let summary_rows = if compact {
        if area.height >= 4 { 2 } else { 1 }
    } else {
        7
    };
    let vertical = Layout::vertical([
        Constraint::Length(summary_rows),
        Constraint::Min(if compact { 0 } else { 7 }),
    ])
    .split(area);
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
    let policy_line = Line::from(vec![
        Span::styled("POLICY  ", Style::new().fg(palette.text)),
        Span::styled(policy, Style::new().fg(palette.canvas_text(palette.accent))),
    ]);
    let identity_style = Style::new().fg(palette.text).add_modifier(Modifier::BOLD);
    let summary = if compact && summary_rows == 1 {
        vec![Line::from(vec![
            Span::styled(policy, Style::new().fg(palette.canvas_text(palette.accent))),
            Span::raw(" "),
            Span::styled(
                elided_identifier(
                    &model.public_key,
                    area.width.saturating_sub(policy.len() as u16 + 1),
                ),
                identity_style,
            ),
        ])]
    } else if compact {
        vec![
            Line::from(vec![
                Span::styled("ID ", Style::new().fg(palette.text)),
                Span::styled(
                    elided_identifier(&model.public_key, area.width.saturating_sub(3)),
                    identity_style,
                ),
            ]),
            policy_line,
        ]
    } else {
        vec![
            Line::styled("PUBLIC CONNECTION ID", Style::new().fg(palette.text)),
            Line::styled(short_key_long(&model.public_key), identity_style),
            policy_line,
        ]
    };
    frame.render_widget(
        Paragraph::new(summary),
        vertical[0].inner(Margin {
            horizontal: if compact { 0 } else { 2 },
            vertical: if compact { 0 } else { 1 },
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
                        if model.requests_refresh_required {
                            format!("Requests updating - {}", request.device_name)
                        } else {
                            format!("Approve {}?", request.device_name)
                        },
                        Style::new().fg(palette.canvas_text(palette.accent)),
                    ),
                    Line::styled(&request.platform, Style::new().fg(palette.text)),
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
                        Style::new().fg(palette.text),
                    ),
                ]))
            }
        })
        .collect();
    draw_master_detail(
        frame,
        vertical[1].inner(Margin {
            horizontal: 0,
            vertical: if compact { 0 } else { 1 },
        }),
        items,
        model.selection(),
        palette,
        |frame, detail| draw_selected_detail(frame, detail, model, palette),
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
                        .fg(palette.elevated_text())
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
                        .fg(palette.elevated_text())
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

fn draw_empty_guidance(
    frame: &mut Frame<'_>,
    area: Rect,
    heading: &str,
    next_step: &str,
    palette: Palette,
) {
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(heading, Style::new().fg(palette.text)),
            Line::styled(next_step, Style::new().fg(palette.soft)),
        ])
        .wrap(Wrap { trim: true }),
        area,
    );
}

// Shared by the side pane and the scrollable Details overlay. A missing width
// requests complete identifiers; the side pane retains its compact labels.
fn row_detail_text(
    model: &Model,
    identity: &RowIdentity,
    palette: Palette,
    width: Option<u16>,
) -> Option<Text<'static>> {
    let full = width.is_none();
    let key = |value: &str| {
        if full {
            value.to_owned()
        } else {
            short_key(value)
        }
    };
    let title = |value: String| {
        Line::styled(
            value,
            Style::new().fg(palette.text).add_modifier(Modifier::BOLD),
        )
    };
    let line =
        |value: String, color| Line::styled(value, Style::new().fg(palette.canvas_text(color)));
    let actions = |value: &str| {
        line(
            if full {
                "Close details to use row actions."
            } else {
                value
            }
            .to_owned(),
            if full { palette.text } else { palette.accent },
        )
    };
    let lines = match identity {
        RowIdentity::App(id) => {
            let app = model.snapshot.apps.iter().find(|app| app.id == *id)?;
            let resources: Vec<_> = model
                .snapshot
                .resources
                .iter()
                .filter(|resource| resource.key.app_id == app.id)
                .collect();
            let mut lines = vec![
                title(app.display_name.clone()),
                line(app.id.clone(), palette.text),
                Line::default(),
                line(
                    format!(
                        "{} RESOURCE{}",
                        resources.len(),
                        if resources.len() == 1 { "" } else { "S" }
                    ),
                    palette.text,
                ),
            ];
            for resource in resources {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("  {}", resource_kind(resource.kind)),
                        Style::new().fg(palette.canvas_text(palette.accent)),
                    ),
                    Span::styled(
                        format!("  {}", resource.display_name),
                        Style::new().fg(palette.soft),
                    ),
                ]));
                lines.push(line(
                    format!("     {}", key(&resource.public_key)),
                    palette.text,
                ));
            }
            lines
        }
        RowIdentity::Request(id) => {
            let request = model
                .snapshot
                .connection_requests
                .iter()
                .find(|request| request.id == *id)?;
            vec![
                title(
                    if request.incoming {
                        "Incoming request"
                    } else {
                        "Outgoing request"
                    }
                    .into(),
                ),
                Line::default(),
                line(key(&request.public_key), palette.soft),
                if request.incoming {
                    if model.requests_refresh_required {
                        line(
                            "Updating requests; retrying automatically".into(),
                            palette.text,
                        )
                    } else {
                        actions("A accept   R decline")
                    }
                } else {
                    line("Waiting for peer response".into(), palette.text)
                },
            ]
        }
        RowIdentity::Group(id) => {
            let group = model.snapshot.groups.iter().find(|group| group.id == *id)?;
            let mut lines = vec![
                title(group.name.clone()),
                line(
                    width.map_or_else(
                        || group.id.clone(),
                        |columns| elided_identifier(&group.id, columns),
                    ),
                    palette.text,
                ),
                Line::default(),
                line("MEMBERS".into(), palette.text),
            ];
            for member in &group.members {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("{:?}", member.role),
                        Style::new().fg(palette.canvas_text(palette.accent)),
                    ),
                    Span::styled(
                        format!("  {}", key(&member.public_key)),
                        Style::new().fg(palette.soft),
                    ),
                ]));
            }
            lines.push(Line::default());
            lines.push(line(
                format!(
                    "{} shared resource{}",
                    group.resources.len(),
                    if group.resources.len() == 1 { "" } else { "s" }
                ),
                palette.text,
            ));
            lines
        }
        RowIdentity::Person(public_key) => {
            let person = model
                .snapshot
                .people
                .iter()
                .find(|person| person.public_key == *public_key)?;
            vec![
                title(
                    person
                        .display_name
                        .clone()
                        .unwrap_or_else(|| "Account".into()),
                ),
                Line::default(),
                line(key(&person.public_key), palette.soft),
                line(format!("{:?}", person.status), palette.accent),
            ]
        }
        RowIdentity::Tunnel(owner, id) => {
            let tunnel = model
                .snapshot
                .tunnels
                .iter()
                .find(|tunnel| tunnel.owner_app == *owner && tunnel.id == *id)?;
            let mut lines = vec![
                title(tunnel.display_name.clone()),
                line(
                    format!("{:?}  {}:{}", tunnel.transport, tunnel.host, tunnel.port),
                    palette.accent,
                ),
                line(format!("by {}", tunnel.owner_app), palette.text),
                Line::default(),
                line("EXPOSED TO".into(), palette.text),
            ];
            if tunnel.allowed.is_empty() {
                lines.push(line("  Nobody".into(), palette.soft));
            }
            for target in &tunnel.allowed {
                lines.push(line(
                    format!("  {}", target_label(target, full)),
                    palette.soft,
                ));
            }
            lines
        }
        RowIdentity::Pairing(id) => {
            let request = model
                .snapshot
                .device_pairing_requests
                .iter()
                .find(|request| request.id == *id)?;
            vec![
                title(request.device_name.clone()),
                Line::default(),
                line(request.platform.clone(), palette.soft),
                if model.requests_refresh_required {
                    line(
                        "Updating requests; retrying automatically".into(),
                        palette.text,
                    )
                } else {
                    actions("A approve   R decline")
                },
            ]
        }
        RowIdentity::Device(id) => {
            let device = model
                .snapshot
                .devices
                .iter()
                .find(|device| device.id == *id)?;
            vec![
                title(device.name.clone()),
                Line::default(),
                line(device.platform.clone(), palette.soft),
                line(
                    if full {
                        device.id.clone()
                    } else {
                        short_key_long(&device.id)
                    },
                    palette.text,
                ),
                if device.current {
                    line("Current device".into(), palette.ok)
                } else if full {
                    actions("D revoke")
                } else {
                    line("D revoke".into(), palette.danger)
                },
            ]
        }
    };
    Some(Text::from(lines))
}

fn draw_selected_detail(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    if let Some(text) = model
        .selected_row_identity()
        .and_then(|identity| row_detail_text(model, &identity, palette, Some(area.width)))
    {
        frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: true }), area);
    } else {
        empty(
            frame,
            area,
            match model.page {
                Page::Account => "No devices",
                Page::Tunnels => "No active tunnels",
                Page::Apps => "No apps registered",
                _ => "No people or groups",
            },
            palette,
        );
    }
}

#[cfg(test)]
std::thread_local! {
    static APP_DETAILS_FORMATS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn details_text(
    model: &Model,
    account: &str,
    row: &RowIdentity,
    palette: Palette,
) -> Text<'static> {
    #[cfg(test)]
    if matches!(row, RowIdentity::App(_)) {
        APP_DETAILS_FORMATS.with(|calls| calls.set(calls.get() + 1));
    }
    if model.public_key == account
        && (model.snapshot.local_public_key.is_empty()
            || model.snapshot.local_public_key == account)
        && let Some(text) = row_detail_text(model, row, palette, None)
    {
        return text;
    }
    Text::from(vec![
        Line::styled(
            "Details unavailable",
            Style::new().fg(palette.text).add_modifier(Modifier::BOLD),
        ),
        Line::default(),
        Line::from("This item is no longer available. Close details to return to the list."),
    ])
}

fn draw_keybar(frame: &mut Frame<'_>, area: Rect, model: &Model, palette: Palette) {
    // Global actions are inactive while an overlay owns keyboard input.
    let hint_color = if model.overlay.is_some() {
        palette.faint
    } else {
        palette.text
    };
    if model.operation_pending {
        frame.render_widget(
            Paragraph::new(Text::from(vec![
                Line::styled(
                    "Working · browsing is available",
                    Style::new().fg(palette.text),
                ),
                Line::styled(
                    "Ctrl+C quits after completion",
                    Style::new().fg(palette.text),
                ),
            ])),
            area,
        );
        return;
    }
    if model.page == Page::Account && model.invite_pending {
        frame.render_widget(
            Paragraph::new(Text::from(vec![
                Line::styled(
                    "Creating invite...",
                    Style::new().fg(palette.canvas_text(palette.accent)),
                ),
                Line::styled("Esc stop waiting · q quit", Style::new().fg(hint_color)),
            ])),
            area,
        );
        return;
    }
    let (people_context, people_compact) = if model.page == Page::People {
        match model.social_rows().get(model.selection()) {
            Some(SocialRow::Group(_)) => {
                ("n connect  g group  m member  d remove", "n/g/m  d remove")
            }
            Some(SocialRow::Person(_)) => ("n connect  g group  d remove", "n/g  d remove"),
            Some(SocialRow::Request(_)) if model.selected_incoming_request().is_some() => {
                if model.requests_refresh_required {
                    (
                        "n connect  g group  requests updating",
                        "n/g  requests updating",
                    )
                } else {
                    ("n connect  g group  a/r respond", "n/g  a/r")
                }
            }
            _ => ("n connect  g group", "n/g"),
        }
    } else {
        ("", "")
    };
    let context = match model.page {
        Page::People => people_context,
        Page::Tunnels => "n expose  s access  d close",
        Page::Account => account_keybar_context(model.ready_invite.is_some(), area.width),
        Page::Apps if model.filtered_apps().next().is_none() => "",
        Page::Apps => "s share  d remove",
        Page::Overview => "",
    };
    let left = if model.searching {
        let prefix = if area.width > 8 { "SEARCH  " } else { "" };
        let columns = area.width.saturating_sub(prefix.len() as u16 + 1);
        format!("{prefix}{}█", input_tail(&model.search, columns))
    } else if model.search.is_empty() {
        let context = if model.page != Page::People
            || Span::raw(context).width() <= usize::from(area.width)
        {
            context
        } else if Span::raw(people_compact).width() <= usize::from(area.width) {
            people_compact
        } else {
            ""
        };
        context.into()
    } else {
        let minimum_query = Span::raw(&model.search).width().min(12);
        let context_budget = usize::from(area.width).saturating_sub(minimum_query + 6);
        // Keep complete action hints beside the filter instead of clipping
        // their final action. Very narrow views retain the query and Help row.
        let compact = match model.page {
            Page::People => people_compact,
            _ => "",
        };
        let context = if model.page == Page::Account {
            account_keybar_context(model.ready_invite.is_some(), context_budget as u16)
        } else if Span::raw(context).width() <= context_budget {
            context
        } else if Span::raw(compact).width() <= context_budget {
            compact
        } else {
            ""
        };
        let separator = if context.is_empty() { "" } else { "  ·  " };
        let columns = area
            .width
            .saturating_sub((1 + Span::raw(separator).width() + Span::raw(context).width()) as u16);
        let query = if Span::raw(&model.search).width() > usize::from(columns) {
            if columns == 0 {
                String::new()
            } else {
                format!("…{}", input_tail(&model.search, columns - 1))
            }
        } else {
            model.search.clone()
        };
        format!("/{query}{separator}{context}")
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(
                left,
                Style::new().fg(if model.searching {
                    palette.canvas_text(palette.accent)
                } else {
                    hint_color
                }),
            ),
            Line::styled(
                if model.searching {
                    "Esc/Enter done"
                } else if model.selected_row_identity().is_some() {
                    // Keep global actions discoverable; Help also explains
                    // Enter when the complete Details hint cannot fit.
                    [
                        "Enter details  1–5 navigate  / search  ? help  q quit",
                        "Enter details  / search  ? help  q quit",
                        "Enter details / search ? help q quit",
                        "Enter details / ? help q quit",
                        "Enter / ? help q quit",
                        "/ ? help q quit",
                    ]
                    .into_iter()
                    .find(|hint| Span::raw(*hint).width() <= usize::from(area.width))
                    .unwrap_or_default()
                } else if area.width >= 38 {
                    "1–5 navigate  / search  ? help  q quit"
                } else if area.width >= 24 {
                    "/ search  ? help  q quit"
                } else {
                    "/ ? help q quit"
                },
                Style::new().fg(hint_color),
            ),
        ]),
        area,
    );
}

fn account_keybar_context(ready_invite: bool, columns: u16) -> &'static str {
    let choices: &[&str] = if ready_invite {
        &[
            "n show ready device invite  o policy  x logout",
            "n show invite o policy x logout",
            "n show invite x logout",
            "x logout",
        ]
    } else {
        &[
            "n device  o policy  c copy ID  e recovery key  x logout",
            "n device o policy c copy ID e key x logout",
            "n device o policy x logout",
            "n device x logout",
            "x logout",
        ]
    };
    choices
        .iter()
        .copied()
        .find(|hint| Span::raw(*hint).width() <= usize::from(columns))
        .unwrap_or_default()
}

fn elided_identifier(value: &str, columns: u16) -> String {
    if Span::raw(value).width() <= usize::from(columns) {
        return value.into();
    }
    if columns == 0 {
        return String::new();
    }
    let prefix_budget = usize::from((columns - 1) / 2);
    let mut prefix = String::new();
    let mut used = 0usize;
    let span = Span::raw(value);
    for grapheme in span.styled_graphemes(Style::default()) {
        let width = usize::from(ratatui::buffer::CellWidth::cell_width(grapheme.symbol));
        if used + width > prefix_budget {
            break;
        }
        prefix.push_str(grapheme.symbol);
        used += width;
    }
    format!("{prefix}…{}", input_tail(value, columns - 1 - used as u16))
}

fn input_tail(value: &str, columns: u16) -> String {
    if columns == 0 {
        return String::new();
    }
    let span = Span::raw(value);
    let graphemes = span.styled_graphemes(Style::default()).collect::<Vec<_>>();
    let mut first = graphemes.len();
    let mut width = 0;
    for (index, grapheme) in graphemes.iter().enumerate().rev() {
        let next = usize::from(ratatui::buffer::CellWidth::cell_width(grapheme.symbol));
        if width + next > usize::from(columns) {
            break;
        }
        width += next;
        first = index;
    }
    graphemes[first..]
        .iter()
        .map(|grapheme| grapheme.symbol)
        .collect()
}

fn pending_form_caption(kind: &FormKind, columns: u16) -> &'static str {
    let captions = if matches!(kind, FormKind::JoinDevice) {
        [
            "Waiting · Esc discard · Ctrl+C quit after completion",
            "Esc discard · Ctrl+C quit after completion",
            "Waiting · Esc discard",
            "Esc discard",
            "Wait",
        ]
    } else {
        [
            "Working · Esc hide · Ctrl+C quit after completion",
            "Esc hide · Ctrl+C quit after completion",
            "Working · Esc hide",
            "Esc hide",
            "Wait",
        ]
    };
    captions
        .into_iter()
        .find(|caption| Span::raw(*caption).width() <= usize::from(columns))
        .unwrap_or("")
}

// Return the painted offset for text overlays; Details retains it without building the text again.
fn draw_overlay(
    frame: &mut Frame<'_>,
    area: Rect,
    overlay: &Overlay,
    palette: Palette,
    model: &Model,
) -> Option<u16> {
    let tick = model.tick;
    let welcome = model.public_key.is_empty();
    // Every overlay owns input; keep all inactive content readable without
    // competing with its dialog. Clear below preserves the dialog's own styles.
    let backdrop = Style::new()
        .bg(Color::Indexed(if is_light(palette) { 250 } else { 232 }))
        .fg(Color::Indexed(if is_light(palette) { 238 } else { 244 }))
        .remove_modifier(Modifier::BOLD | Modifier::DIM);
    frame.render_widget(Block::new().style(backdrop), area);
    let height = match overlay {
        Overlay::Help(_) | Overlay::Details { .. } | Overlay::FormError { .. } => 22,
        Overlay::Form(form) => 9 + form.values.len() as u16 * 3,
        Overlay::Confirm { .. } => 11,
        Overlay::Secret(_, _) | Overlay::Invite(_, _) => 14,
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
        Overlay::Details {
            account,
            row,
            scroll,
        } => return Some(draw_text_overlay(
            frame,
            inner,
            details_text(model, account, row, palette),
            *scroll,
            Line::styled(
                if inner.width >= 26 {
                    "↑↓ scroll · Esc/Enter back"
                } else if inner.width >= 11 {
                    "↑↓ Esc back"
                } else {
                    "Esc"
                },
                Style::new().fg(palette.canvas_text(palette.accent)),
            ),
            palette,
        )),
        Overlay::FormError { form, scroll } => return Some(draw_text_overlay(
            frame,
            inner,
            form_error_text(form, palette),
            *scroll,
            Line::styled(
                if inner.width >= 26 {
                    "↑↓ scroll · Esc/Enter back"
                } else if inner.width >= 11 {
                    "↑↓ Esc back"
                } else {
                    "Esc"
                },
                Style::new().fg(palette.canvas_text(palette.accent)),
            ),
            palette,
        )),
        Overlay::Help(scroll) => return Some(draw_text_overlay(
            frame,
            inner,
            Text::raw(help_text(welcome)),
            *scroll,
            Line::styled(
                if inner.width < 14 {
                    ["↑↓ Esc close", "Esc close", "Esc"]
                        .into_iter()
                        .find(|label| Span::raw(*label).width() <= usize::from(inner.width))
                        .unwrap_or("")
                } else if inner.width < 40 {
                    "↑↓ Esc/q close"
                } else {
                    "↑↓ scroll · Esc / Enter / q close help"
                },
                Style::new().fg(palette.canvas_text(palette.accent)),
            ),
            palette,
        )),
        Overlay::Form(form) => {
            // Keep complete label/input pairs between the title and status rows.
            let status_rows = u16::from((form.error.is_some() || form.pending) && inner.height > 1);
            let recovery_hint = matches!(form.kind, FormKind::Restore)
                && form.restore_saved
                && !form.pending
                && inner.height >= 2
                && inner.width >= 11;
            let form_hint = recovery_hint
                || (!form.pending && inner.height >= 5 + status_rows && inner.width >= 13);
            let hint_rows = u16::from(form_hint);
            let field_space = inner.height.saturating_sub(status_rows + hint_rows);
            let field_height = field_space.saturating_sub(2);
            let visible_fields =
                usize::from(field_height.saturating_add(1) / 3).min(form.values.len());
            let compact = visible_fields == 0;
            let visible_fields = if compact {
                usize::from(field_space > 0).min(form.values.len())
            } else {
                visible_fields
            };
            let first = if compact {
                form.active
            } else {
                form.active.saturating_add(1).saturating_sub(visible_fields)
            };
            if !compact || field_space >= 3 {
                frame.render_widget(
                    Paragraph::new(form.title)
                        .style(Style::new().fg(palette.text).add_modifier(Modifier::BOLD)),
                    Rect::new(inner.x, inner.y, inner.width, inner.height.min(1)),
                );
            }
            if form.pending && !compact {
                let progress = if matches!(form.kind, FormKind::JoinDevice) {
                    "Waiting"
                } else {
                    "Working"
                };
                if !pending_form_caption(&form.kind, inner.width).starts_with(progress)
                    && Span::raw(progress).width() <= usize::from(inner.width)
                {
                    // The blank row below the title keeps progress visible when
                    // a narrow footer has room only for the pending controls.
                    frame.render_widget(
                        Paragraph::new(progress)
                            .style(Style::new().fg(palette.canvas_text(palette.accent))),
                        Rect::new(inner.x, inner.y + 1, inner.width, 1),
                    );
                }
            }
            for (index, (label, value)) in form
                .labels
                .iter()
                .zip(&form.values)
                .enumerate()
                .skip(first)
                .take(visible_fields)
            {
                let y = inner.y
                    + if compact {
                        u16::from(field_space >= 3)
                    } else {
                        2 + (index - first) as u16 * 3
                    };
                let show_label = !compact || field_space >= 2;
                if show_label {
                    frame.render_widget(
                        Paragraph::new(*label).style(Style::new().fg(palette.text)),
                        Rect::new(inner.x, y, inner.width, 1),
                    );
                }
                let cursor =
                    if !form.pending && index == form.active && (tick / 6).is_multiple_of(2) {
                        "█"
                    } else {
                        ""
                    };
                let content = if matches!(form.kind, FormKind::Restore) && !value.is_empty() {
                    format!(
                        "{}{}",
                        "•".repeat(
                            value
                                .chars()
                                .count()
                                .min(inner.width.saturating_sub(2) as usize)
                        ),
                        cursor
                    )
                } else if index == form.active {
                    // Reserve the cursor column during both blink phases.
                    format!(
                        "{}{cursor}",
                        input_tail(value, inner.width.saturating_sub(1))
                    )
                } else if matches!(
                    *label,
                    "Group ID" | "Target ID" | "Member public ID" | "Public connection ID"
                ) {
                    elided_identifier(value, inner.width)
                } else {
                    value.clone()
                };
                frame.render_widget(
                    Paragraph::new(content).style(
                        Style::new()
                            .bg(if index == form.active {
                                palette.elevated
                            } else {
                                palette.canvas
                            })
                            .fg(if index == form.active {
                                palette.elevated_text()
                            } else {
                                palette.text
                            }),
                    ),
                    Rect::new(inner.x, y + u16::from(show_label), inner.width, 1),
                );
            }
            if form.pending && inner.height > 1 {
                frame.render_widget(
                    Paragraph::new(pending_form_caption(&form.kind, inner.width))
                        .style(Style::new().fg(palette.canvas_text(palette.accent))),
                    Rect::new(inner.x, inner.bottom().saturating_sub(1), inner.width, 1),
                );
            }
            if let Some(error) = &form.error
                && inner.height > 1
            {
                frame.render_widget(
                    Paragraph::new(Line::from(vec![
                        Span::styled(
                            if form.pending { "" } else { "F2 error · " },
                            Style::new().fg(palette.canvas_text(palette.accent)),
                        ),
                        Span::raw(error.lines().next().unwrap_or_default()),
                    ]))
                    .style(Style::new().fg(palette.canvas_text(palette.danger))),
                    Rect::new(
                        inner.x,
                        inner.bottom().saturating_sub(1 + hint_rows),
                        inner.width,
                        1,
                    ),
                );
            }
            if form_hint {
                frame.render_widget(
                    Paragraph::new(if recovery_hint {
                        if inner.width < 24 {
                            "Esc, Ctrl+R"
                        } else {
                            "Esc, then Ctrl+R to open"
                        }
                    } else if inner.width < 26 {
                        "↵ OK Esc back"
                    } else if matches!(form.kind, FormKind::JoinDevice) {
                        if inner.width >= 33 {
                            "Tab field · Enter join · Esc back"
                        } else {
                            "Enter join · Esc back"
                        }
                    } else if matches!(form.kind, FormKind::Restore) {
                        "Enter restore · Esc cancel"
                    } else if form.values.len() > 1 && inner.width >= 35 {
                        "Tab field · Enter submit · Esc back"
                    } else {
                        "Enter submit · Esc back"
                    })
                    .style(Style::new().fg(palette.canvas_text(palette.accent))),
                    Rect::new(inner.x, inner.bottom().saturating_sub(1), inner.width, 1),
                );
            }
        }
        Overlay::Confirm {
            title,
            detail,
            scroll,
            ..
        } => return Some(draw_text_overlay(
            frame,
            inner,
            confirmation_text(title, detail),
            *scroll,
            Line::styled(
                if inner.width < 44 {
                    "y yes n no ↑↓"
                } else {
                    "Enter/y confirm · Esc/n cancel · ↑↓ scroll"
                },
                Style::new().fg(palette.canvas_text(palette.danger)),
            ),
            palette,
        )),
        Overlay::Secret(secret, scroll) => draw_code(
            frame,
            inner,
            "RECOVERY KEY",
            secret,
            *scroll,
            "↑↓ scroll · Clipboard disabled · Enter close",
            palette,
        ),
        Overlay::Invite(invite, scroll) => draw_code(
            frame,
            inner,
            "DEVICE INVITE",
            invite,
            *scroll,
            "↑↓ scroll · Clipboard disabled · Enter close",
            palette,
        ),
    }
    None
}

fn form_error_text(form: &Form, palette: Palette) -> Text<'_> {
    let mut text =
        Text::raw(form.error.as_deref().unwrap_or_default()).style(Style::new().fg(palette.text));
    text.lines.insert(0, Line::default());
    text.lines.insert(
        0,
        Line::styled("Error details", Style::new().add_modifier(Modifier::BOLD)),
    );
    text
}

fn help_text(welcome: bool) -> &'static str {
    if welcome {
        WELCOME_HELP_TEXT
    } else {
        HELP_TEXT
    }
}

const WELCOME_HELP_TEXT: &str = concat!(
    "WELCOME\n",
    "Enter / c    Create a new account\n",
    "r            Restore an account with its recovery key\n",
    "j            Join an account with a device invite\n",
    "Ctrl-R       Retry if opening an account failed\n",
    "q / Esc      Quit TUI (outside this help)\n",
    "\n",
    "Close this help before using these shortcuts.\n",
    "Create, restore, or join an account to continue.",
);

const HELP_TEXT: &str = concat!(
    "KEYBOARD\n",
    "1–5 / Tab   Switch page\n",
    "j k / ↑ ↓   Select\n",
    "Enter        Read selected details (Esc returns)\n",
    "/            Search current page\n",
    "n            New contextual action\n",
    "g            Create group\n",
    "a / r        Approve / reject incoming request\n",
    "d            Remove selected item\n",
    "o            Toggle connection policy\n",
    "Ctrl-R       Retry account opening / provider\n",
    "c            Copy public connection ID\n",
    "e            Show recovery key\n",
    "x            Log out of account\n",
    "q            Quit TUI (outside this help)\n",
    "\n",
    "Mouse navigation and scrolling work outside overlays.",
);

fn confirmation_text<'a>(title: &'a str, detail: &'a str) -> Text<'a> {
    Text::from(vec![
        Line::styled(title, Style::new().add_modifier(Modifier::BOLD)),
        Line::default(),
        Line::from(detail),
    ])
}

fn text_body_area(area: Rect) -> Rect {
    Rect::new(
        area.x,
        area.y,
        area.width,
        area.height.saturating_sub(u16::from(area.height > 1)),
    )
}

fn text_overlay_body(area: Rect, height: u16) -> Rect {
    text_body_area(
        centered(
            area,
            area.width.min(68),
            height.min(area.height.saturating_sub(2)),
        )
        .inner(Margin {
            horizontal: 3,
            vertical: 2,
        }),
    )
}

fn text_scroll_max(value: Text<'_>, body: Rect) -> u16 {
    paragraph_scroll_max(&Paragraph::new(value).wrap(Wrap { trim: false }), body)
}

fn paragraph_scroll_max(paragraph: &Paragraph<'_>, body: Rect) -> u16 {
    if body.width == 0 || body.height == 0 {
        return 0;
    }
    paragraph
        .line_count(body.width)
        .saturating_sub(usize::from(body.height))
        .min(usize::from(u16::MAX)) as u16
}

fn draw_text_overlay(
    frame: &mut Frame<'_>,
    area: Rect,
    value: Text<'_>,
    scroll: u16,
    footer: Line<'_>,
    palette: Palette,
) -> u16 {
    let body = text_body_area(area);
    let paragraph = Paragraph::new(value)
        .style(Style::new().fg(palette.soft))
        .wrap(Wrap { trim: false });
    let offset = scroll.min(paragraph_scroll_max(&paragraph, body));
    frame.render_widget(paragraph.scroll((offset, 0)), body);
    if area.height > 1 {
        frame.render_widget(
            Paragraph::new(footer),
            Rect::new(area.x, area.bottom() - 1, area.width, 1),
        );
    }
    offset
}

fn code_body_area(area: Rect) -> Rect {
    if area.height >= 5 {
        Rect::new(area.x, area.y + 2, area.width, area.height - 4)
    } else {
        Rect::new(
            area.x,
            area.y,
            area.width,
            area.height.saturating_sub(u16::from(area.height > 1)),
        )
    }
}

fn code_overlay_body(area: Rect) -> Rect {
    code_body_area(
        centered(
            area,
            area.width.min(68),
            14.min(area.height.saturating_sub(2)),
        )
        .inner(Margin {
            horizontal: 3,
            vertical: 2,
        }),
    )
}

fn code_scroll_max(value: &str, body: Rect) -> u16 {
    text_scroll_max(Text::raw(value), body)
}

fn draw_code(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    value: &str,
    scroll: u16,
    hint: &str,
    palette: Palette,
) {
    let body = code_body_area(area);
    if area.height >= 5 {
        frame.render_widget(
            Paragraph::new(title).style(Style::new().fg(palette.text)),
            Rect::new(area.x, area.y, area.width, 1),
        );
    }
    frame.render_widget(
        Paragraph::new(value)
            .style(Style::new().fg(palette.text))
            .wrap(Wrap { trim: false })
            .scroll((scroll.min(code_scroll_max(value, body)), 0)),
        body,
    );
    if area.height > 1 {
        frame.render_widget(
            Paragraph::new(hint).style(Style::new().fg(palette.canvas_text(palette.accent))),
            Rect::new(area.x, area.bottom() - 1, area.width, 1),
        );
    }
}

fn draw_toast(
    frame: &mut Frame<'_>,
    area: Rect,
    message: &str,
    error: bool,
    palette: Palette,
    workspace_footer_visible: bool,
) {
    let width = (message.chars().count() + 6)
        .max(24)
        .min(area.width.saturating_sub(4) as usize) as u16;
    let height = area.height.min(3);
    if width == 0 || height == 0 {
        return;
    }
    let toast = Rect::new(
        area.right().saturating_sub(width + 2),
        area.bottom()
            .saturating_sub(if workspace_footer_visible { 6 } else { 5 })
            .max(area.y),
        width,
        height,
    );
    shadow(frame, toast, palette);
    frame.render_widget(Clear, toast);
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
            .style(Style::new().fg(palette.text))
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

fn target_label(target: &Target, full: bool) -> String {
    let key = |value: &str| {
        if full {
            value.to_owned()
        } else {
            short_key(value)
        }
    };
    match target {
        Target::Account { public_key } => format!("Account {}", key(public_key)),
        Target::AccountDevice {
            public_key,
            device_id,
        } => {
            format!("Account {} · Device {}", key(public_key), key(device_id))
        }
        Target::Group { group_id } => format!("Group {group_id}"),
        Target::Device { device_id } => format!("Device {}", key(device_id)),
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
    palette.light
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

    fn wait_for_operation_task(provider: &Provider) {
        provider.runtime.block_on(async {
            tokio::time::timeout(ATTACHMENT_TIMEOUT, async {
                while !provider
                    .operation
                    .as_ref()
                    .expect("owned operation")
                    .task
                    .is_finished()
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("controlled operation completed");
        });
    }

    struct GatedStartupEndpoint {
        _root: tempfile::TempDir,
        endpoint: PathBuf,
        release: tokio::sync::oneshot::Sender<bool>,
        ping_seen: std::sync::mpsc::Receiver<()>,
        task: tokio::task::JoinHandle<bool>,
    }

    fn gated_startup_endpoint(provider: &Provider) -> GatedStartupEndpoint {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root = tempfile::tempdir().expect("private Ping fixture");
        let endpoint = root.path().join("endpoint.json");
        let listener = provider
            .runtime
            .block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))
            .expect("private listener");
        let token = "a".repeat(64);
        std::fs::write(
            &endpoint,
            serde_json::to_vec(&centeral_sdk::Endpoint {
                port: listener.local_addr().expect("listener address").port(),
                token: token.clone(),
            })
            .expect("fixture endpoint"),
        )
        .expect("write private endpoint");
        let (release, released) = tokio::sync::oneshot::channel();
        let (seen, ping_seen) = std::sync::mpsc::channel();
        let task = provider.runtime.spawn(async move {
            tokio::time::timeout(ATTACHMENT_TIMEOUT, async move {
                let (mut stream, _) = listener.accept().await.expect("SDK connection");
                let length = stream.read_u32().await.expect("request length") as usize;
                assert!(length < 4096, "bounded Ping envelope");
                let mut bytes = vec![0; length];
                stream.read_exact(&mut bytes).await.expect("Ping envelope");
                let envelope: serde_json::Value =
                    serde_json::from_slice(&bytes).expect("SDK envelope");
                assert_eq!(envelope["app_id"], APP_ID);
                assert_eq!(envelope["token"], token);
                assert_eq!(
                    envelope["request"],
                    serde_json::to_value(centeral_sdk::protocol::Request::Ping).unwrap()
                );
                seen.send(()).expect("observe actual SDK Ping");
                let mut byte = [0u8; 1];
                tokio::select! {
                    reachable = released => {
                        if reachable.unwrap_or(false) {
                            let pong = serde_json::to_vec(
                                &centeral_sdk::protocol::Response::Pong,
                            ).expect("Pong");
                            stream.write_u32(pong.len() as u32).await.expect("Pong length");
                            stream.write_all(&pong).await.expect("Pong payload");
                        }
                        false
                    }
                    closed = stream.read(&mut byte) => {
                        assert_eq!(closed.expect("read canceled probe"), 0);
                        true
                    }
                }
            })
            .await
            .expect("bounded private Ping fixture")
        });
        GatedStartupEndpoint {
            _root: root,
            endpoint,
            release,
            ping_seen,
            task,
        }
    }

    #[test]
    fn startup_probe_keeps_input_live_and_exit_cancels_owned_ping() {
        let mut provider = Provider::new().expect("runtime");
        let mut model = Model::new();
        let fixture = gated_startup_endpoint(&provider);
        let endpoint = fixture.endpoint.clone();
        provider
            .request_start_or_attach_with(&mut model, KeyPair::from_seed([124; 32]), async move {
                Client::connect_to(APP_ID, endpoint).await.is_ok()
            })
            .expect("admit startup probe");
        fixture
            .ping_seen
            .recv_timeout(ATTACHMENT_TIMEOUT)
            .expect("real SDK is waiting for gated Pong");
        let task_id = provider.operation.as_ref().unwrap().task.id();
        assert!(!provider.operation.as_ref().unwrap().task.is_finished());
        assert!(model.operation_pending && !model.provider_online);
        assert!(
            model
                .toast
                .as_ref()
                .unwrap()
                .0
                .contains("Checking Provider")
        );

        // Automatic and manual retries, account changes and ordinary writes
        // cannot overtake the one owned probe.
        provider.retry_runtime(&mut model);
        handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            &mut model,
            &mut provider,
        );
        assert!(
            provider
                .request_start_or_attach_with(&mut model, KeyPair::from_seed([124; 32]), async {
                    panic!("duplicate probe must not run")
                },)
                .is_err()
        );
        assert!(
            provider
                .account_change::<()>(|| panic!("account change must not run"))
                .is_err()
        );
        provider.start_operation(&mut model, None, async {
            panic!("ordinary mutation must not run during startup")
        });
        assert_eq!(provider.operation.as_ref().unwrap().task.id(), task_id);

        handle_key(
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert_eq!(model.page, Page::Apps);
        let mut terminal = Terminal::new(TestBackend::new(120, 36)).expect("terminal");
        for (width, height) in [(120, 36), (50, 18)] {
            terminal.backend_mut().resize(width, height);
            terminal
                .draw(|frame| draw(frame, &mut model, false))
                .expect("draw and resize with SDK Ping pending");
        }
        let result: Result<(), SessionExitError<()>> = provider.run_session(|provider| {
            handle_key(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                &mut model,
                provider,
            );
            assert!(model.should_quit);
            Ok(())
        });
        assert!(result.is_ok());
        // The reply gate is still owned and unreleased. Exit must cancel and
        // join Ping, closing the actual socket instead of waiting for Pong.
        assert!(
            provider
                .runtime
                .block_on(fixture.task)
                .expect("joined fixture")
        );
        assert!(provider.operation.is_none());
        assert!(provider.service.is_none() && provider.service_restart.is_none());
        assert!(provider.swarm.is_none() && !provider.external);
        assert!(
            fixture.release.send(true).is_err(),
            "no remaining Ping receiver"
        );
    }

    #[test]
    fn startup_probe_dispatches_real_sdk_outcomes_after_account_revalidation() {
        for (reachable, startup_fails) in [(true, false), (false, false), (true, true)] {
            let mut provider = Provider::new().expect("runtime");
            let mut model = Model::new();
            let fixture = gated_startup_endpoint(&provider);
            let endpoint = fixture.endpoint.clone();
            provider
                .request_start_or_attach_with(
                    &mut model,
                    KeyPair::from_seed([125; 32]),
                    async move { Client::connect_to(APP_ID, endpoint).await.is_ok() },
                )
                .expect("admit startup probe");
            fixture
                .ping_seen
                .recv_timeout(ATTACHMENT_TIMEOUT)
                .expect("actual SDK Ping");
            fixture.release.send(reachable).expect("release response");
            assert!(
                !provider
                    .runtime
                    .block_on(fixture.task)
                    .expect("joined fixture")
            );
            wait_for_operation_task(&provider);
            let starts = std::cell::Cell::new(0);
            // Only the post-probe network/service continuation is substituted.
            // The owned probe, real SDK result and identity checks are production.
            provider.poll_operation_with_startup(
                &mut model,
                |_, _| panic!("startup is not an ordinary mutation refresh"),
                || Ok(Some(KeyPair::from_seed([125; 32]))),
                |provider, model, keypair, actual_reachable| {
                    starts.set(starts.get() + 1);
                    assert_eq!(account::public_key_hex(&keypair), model.public_key);
                    assert_eq!(actual_reachable, reachable);
                    if startup_fails {
                        return Err("controlled startup failure".into());
                    }
                    provider.external = reachable;
                    model.provider_online = !reachable;
                    Ok(())
                },
            );
            assert_eq!(starts.get(), 1);
            assert!(provider.operation.is_none() && !model.operation_pending);
            let (notice, _, error) = model.toast.as_ref().expect("completion notice");
            if startup_fails {
                assert!(*error && notice.contains("controlled startup failure"));
                assert!(!model.provider_online);
            } else {
                assert!(!*error);
                assert_eq!(
                    notice,
                    if reachable {
                        "Checking Provider identity"
                    } else {
                        "Provider ready"
                    }
                );
            }
            assert!(provider.account_change(|| Ok(())).is_ok());
        }
    }

    #[test]
    fn startup_probe_completion_cannot_publish_after_account_change_or_quit() {
        for case in ["missing", "replaced", "load error", "model", "path", "quit"] {
            let mut provider = Provider::new().expect("runtime");
            let mut model = Model::new();
            let fixture = gated_startup_endpoint(&provider);
            let endpoint = fixture.endpoint.clone();
            provider
                .request_start_or_attach_with(
                    &mut model,
                    KeyPair::from_seed([126; 32]),
                    async move { Client::connect_to(APP_ID, endpoint).await.is_ok() },
                )
                .expect("admit startup probe");
            fixture
                .ping_seen
                .recv_timeout(ATTACHMENT_TIMEOUT)
                .expect("actual SDK Ping");
            fixture.release.send(true).expect("release Pong");
            assert!(
                !provider
                    .runtime
                    .block_on(fixture.task)
                    .expect("joined fixture")
            );
            wait_for_operation_task(&provider);
            match case {
                "model" => model.public_key = "ab".repeat(32),
                "path" => model.base_path = PathBuf::from("replaced-account"),
                "quit" => model.should_quit = true,
                _ => {}
            }
            provider.poll_operation_with_startup(
                &mut model,
                |_, _| panic!("startup must not refresh as a mutation"),
                || match case {
                    "missing" => Ok(None),
                    "replaced" => Ok(Some(KeyPair::from_seed([127; 32]))),
                    "load error" => Err("account storage unavailable".into()),
                    _ => panic!("stale model or quit must not reload credentials"),
                },
                |_, _, _, _| panic!("obsolete probe must not publish or start a service"),
            );
            assert!(provider.operation.is_none() && !model.operation_pending);
            assert!(provider.service.is_none() && provider.service_restart.is_none());
            assert!(provider.swarm.is_none() && !provider.external);
            assert!(!model.provider_online);
            if case != "quit" {
                assert!(model.toast.as_ref().is_some_and(|(_, _, error)| *error));
            }
        }
    }

    fn runtime_start_fixture(seed: u8) -> (tempfile::TempDir, Provider, Model, PathBuf) {
        let root = tempfile::tempdir().expect("private startup fixture");
        let provider = Provider::new().expect("runtime");
        let mut model = Model::new();
        model.public_key = account::public_key_hex(&KeyPair::from_seed([seed; 32]));
        model.base_path = root.path().join("account");
        let endpoint = root.path().join("endpoint.json");
        (root, provider, model, endpoint)
    }

    async fn private_started_provider(
        base: PathBuf,
        account: String,
        endpoint: PathBuf,
    ) -> StartedProvider {
        let service = service::start_with_identity_at(base, None, Some(account), endpoint)
            .await
            .expect("private local Provider");
        StartedProvider {
            service,
            swarm: None,
            snapshot: None,
            notice: None,
        }
    }

    fn poll_runtime_result(provider: &mut Provider, model: &mut Model, seed: u8) {
        provider.poll_operation_with_startup(
            model,
            |_, _| panic!("runtime completion must not refresh a mutation"),
            || Ok(Some(KeyPair::from_seed([seed; 32]))),
            |_, _, _, _| panic!("runtime completion must not repeat Ping"),
        );
    }

    // The gate is held by the observing thread, so a synchronous startup/poll
    // cannot satisfy this check. Dropping it also releases the worker on failure.
    fn browse_while_runtime_held(
        mut provider: Provider,
        mut model: Model,
        release: tokio::sync::oneshot::Sender<()>,
    ) -> (Provider, Model) {
        std::thread::scope(move |scope| {
            let task_release = release;
            let (polled, observed) = std::sync::mpsc::channel();
            let owner = scope.spawn(move || {
                let task_id = provider
                    .operation
                    .as_ref()
                    .expect("retained startup")
                    .task
                    .id();
                for _ in 0..3 {
                    provider.poll_operation_with_startup(
                        &mut model,
                        |_, _| panic!("pending startup cannot refresh"),
                        || panic!("pending startup cannot load credentials"),
                        |_, _, _, _| panic!("pending startup cannot restart"),
                    );
                    provider.retry_runtime_with(
                        &mut model,
                        || panic!("duplicate retry cannot load credentials"),
                        |_, _| async { panic!("duplicate retry cannot bootstrap") },
                    );
                    assert_eq!(provider.operation.as_ref().unwrap().task.id(), task_id);
                    assert!(!provider.operation.as_ref().unwrap().task.is_finished());
                }
                assert!(model.operation_pending);
                assert!(
                    !provider.request_service_restart_with(&mut model, None, |_| async {
                        panic!("startup ownership excludes retirement admission");
                    })
                );
                assert!(
                    provider
                        .account_change::<()>(|| panic!("pending account change"))
                        .is_err()
                );
                provider.start_operation(&mut model, None, async { panic!("pending mutation") });
                assert_eq!(provider.operation.as_ref().unwrap().task.id(), task_id);
                handle_key(
                    KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert_eq!(model.page, Page::Apps);
                handle_key(
                    KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(model.searching);
                handle_key(
                    KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                handle_key(
                    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(!model.searching);
                let mut terminal = Terminal::new(TestBackend::new(120, 36)).expect("terminal");
                for (width, height) in [(120, 36), (50, 18)] {
                    terminal.backend_mut().resize(width, height);
                    terminal
                        .draw(|frame| draw(frame, &mut model, false))
                        .expect("pending startup redraw");
                }
                polled.send(()).expect("observe responsive UI");
                (provider, model)
            });
            observed
                .recv_timeout(ATTACHMENT_TIMEOUT)
                .expect("input and redraw finish before startup gate");
            task_release.send(()).expect("release startup");
            owner.join().expect("responsive owner")
        })
    }

    #[test]
    fn runtime_start_false_ping_continuation_keeps_input_live() {
        let (_root, mut provider, mut model, endpoint) = runtime_start_fixture(150);
        let ping = gated_startup_endpoint(&provider);
        let ping_endpoint = ping.endpoint.clone();
        provider
            .request_start_or_attach_with(&mut model, KeyPair::from_seed([150; 32]), async move {
                Client::connect_to(APP_ID, ping_endpoint).await.is_ok()
            })
            .expect("admit real private Ping");
        // prepare_account_start selects the production path; redirect only this
        // fixture's storage before the post-Ping continuation is admitted.
        let fixture_base = _root.path().join("account");
        model.base_path = fixture_base.clone();
        provider.operation.as_mut().unwrap().base_path = fixture_base;
        ping.ping_seen
            .recv_timeout(ATTACHMENT_TIMEOUT)
            .expect("real SDK Ping");
        ping.release.send(false).expect("unavailable response");
        assert!(
            !provider
                .runtime
                .block_on(ping.task)
                .expect("Ping fixture joined")
        );
        wait_for_operation_task(&provider);
        let (release, released) = tokio::sync::oneshot::channel();
        let (started, observed_start) = std::sync::mpsc::channel();
        let future_base = model.base_path.clone();
        let future_account = model.public_key.clone();
        let future_endpoint = endpoint.clone();
        let (mut provider, model) = std::thread::scope(move |scope| {
            let task_release = release;
            let (admitted, observed_admission) = std::sync::mpsc::channel();
            let owner = scope.spawn(move || {
                provider.poll_operation_with_startup(
                    &mut model,
                    |_, _| panic!("startup is not a mutation"),
                    || Ok(Some(KeyPair::from_seed([150; 32]))),
                    |provider, model, keypair, reachable| {
                        assert!(!reachable);
                        provider.finish_start_or_attach_with(
                            model,
                            keypair,
                            reachable,
                            async move {
                                started.send(()).expect("observe bootstrap continuation");
                                let _ = released.await;
                                Ok(private_started_provider(
                                    future_base,
                                    future_account,
                                    future_endpoint,
                                )
                                .await)
                            },
                        )
                    },
                );
                assert!(model.operation_pending && !model.provider_online);
                assert!(
                    model
                        .toast
                        .as_ref()
                        .unwrap()
                        .0
                        .contains("Starting Provider")
                );
                admitted.send(()).expect("observe asynchronous admission");
                (provider, model)
            });
            observed_admission
                .recv_timeout(ATTACHMENT_TIMEOUT)
                .expect("post-Ping poll returns before bootstrap");
            observed_start
                .recv_timeout(ATTACHMENT_TIMEOUT)
                .expect("worker started");
            let (provider, model) = owner.join().expect("admission owner");
            browse_while_runtime_held(provider, model, task_release)
        });
        let mut model = model;
        wait_for_operation_task(&provider);
        poll_runtime_result(&mut provider, &mut model, 150);
        assert!(provider.service.is_some() && model.provider_online && !model.dht_online);
        assert_eq!(model.page, Page::Apps, "completion preserves browsing");
        assert!(endpoint.exists());
        provider.run_session(|_| Ok::<_, ()>(())).unwrap();
        assert!(!endpoint.exists());
    }

    #[test]
    fn runtime_start_local_retry_keeps_local_service_and_single_admission() {
        let (_root, mut provider, mut model, endpoint) = runtime_start_fixture(151);
        let local = provider.runtime.block_on(private_started_provider(
            model.base_path.clone(),
            model.public_key.clone(),
            endpoint.clone(),
        ));
        let port = local.service.port();
        provider.service = Some(local.service);
        model.provider_online = true;
        let (release, released) = tokio::sync::oneshot::channel();
        let (started, observed_start) = std::sync::mpsc::channel();
        let held_endpoint = endpoint.clone();
        let (mut provider, mut model) = std::thread::scope(move |scope| {
            let task_release = release;
            let (admitted, observed_admission) = std::sync::mpsc::channel();
            let owner = scope.spawn(move || {
                provider.retry_runtime_with(
                    &mut model,
                    || Ok(Some(KeyPair::from_seed([151; 32]))),
                    |_, _| async move {
                        started.send(()).expect("observe network worker");
                        let _ = released.await;
                        Err("controlled network unavailable".into())
                    },
                );
                admitted.send(()).expect("observe retry admission");
                (provider, model)
            });
            observed_admission
                .recv_timeout(ATTACHMENT_TIMEOUT)
                .expect("retry returns before bootstrap");
            observed_start
                .recv_timeout(ATTACHMENT_TIMEOUT)
                .expect("network worker started");
            let (provider, model) = owner.join().expect("retry owner");
            assert_eq!(provider.service.as_ref().unwrap().port(), port);
            assert!(model.provider_online && !model.dht_online);
            assert!(
                held_endpoint.exists(),
                "local service is retained during network discovery"
            );
            provider
                .runtime
                .block_on(Client::connect_to(APP_ID, &held_endpoint))
                .expect("local IPC still works");
            browse_while_runtime_held(provider, model, task_release)
        });
        wait_for_operation_task(&provider);
        poll_runtime_result(&mut provider, &mut model, 151);
        assert!(provider.operation.is_none() && !model.operation_pending);
        assert_eq!(provider.service.as_ref().unwrap().port(), port);
        assert!(model.provider_online && !model.dht_online);
        assert!(
            model
                .toast
                .as_ref()
                .unwrap()
                .0
                .contains("controlled network unavailable")
        );
        assert!(provider.account_change(|| Ok(())).is_ok());
        provider.retry_runtime_with(
            &mut model,
            || Ok(Some(KeyPair::from_seed([151; 32]))),
            |_, _| async { Err("second explicit attempt".into()) },
        );
        wait_for_operation_task(&provider);
        poll_runtime_result(&mut provider, &mut model, 151);
        assert!(
            model
                .toast
                .as_ref()
                .unwrap()
                .0
                .contains("second explicit attempt")
        );
        provider.run_session(|_| Ok::<_, ()>(())).unwrap();
        assert!(!endpoint.exists());
    }

    #[test]
    fn runtime_start_replacement_and_fallback_are_both_async() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for held_attempt in [1, 2] {
            let (_root, mut provider, mut model, endpoint) = runtime_start_fixture(152);
            let local = provider.runtime.block_on(private_started_provider(
                model.base_path.clone(),
                model.public_key.clone(),
                endpoint.clone(),
            ));
            provider.service = Some(local.service);
            model.provider_online = true;
            assert!(
                provider.request_service_restart_with(&mut model, None, |old| async move {
                    old.shutdown().await;
                })
            );
            provider.runtime.block_on(async {
                tokio::time::timeout(ATTACHMENT_TIMEOUT, async {
                    while !provider
                        .service_restart
                        .as_ref()
                        .unwrap()
                        .task
                        .as_ref()
                        .unwrap()
                        .is_finished()
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("old service retirement");
            });
            assert!(!endpoint.exists());
            let count = Arc::new(AtomicUsize::new(0));
            let worker_count = count.clone();
            let worker_endpoint = endpoint.clone();
            let (release, released) = tokio::sync::oneshot::channel();
            let mut gate = Some(released);
            let (started, observed_start) = std::sync::mpsc::channel();
            let (mut provider, mut model) = std::thread::scope(move |scope| {
                let task_release = release;
                let (admitted, observed_admission) = std::sync::mpsc::channel();
                let owner = scope.spawn(move || {
                    provider.poll_service_restart_with(
                        &mut model,
                        || Ok(Some(KeyPair::from_seed([152; 32]))),
                        move |path, account, network| {
                            assert!(network.is_none(), "synthetic no-network startup");
                            let number = worker_count.fetch_add(1, Ordering::SeqCst) + 1;
                            let gate = if number == held_attempt {
                                gate.take()
                            } else {
                                None
                            };
                            let endpoint = worker_endpoint.clone();
                            let started = started.clone();
                            async move {
                                assert!(!endpoint.exists(), "old endpoint gone before each start");
                                if let Some(gate) = gate {
                                    started.send(()).expect("observe held service attempt");
                                    let _ = gate.await;
                                }
                                if number == 1 {
                                    Err("controlled network-service failure".into())
                                } else {
                                    assert_eq!(number, 2, "only one local fallback");
                                    service::start_with_identity_at(
                                        path,
                                        None,
                                        Some(account),
                                        endpoint,
                                    )
                                    .await
                                }
                            }
                        },
                    );
                    admitted
                        .send(())
                        .expect("observe async replacement admission");
                    (provider, model)
                });
                observed_admission
                    .recv_timeout(ATTACHMENT_TIMEOUT)
                    .expect("retirement poll returns before service start");
                observed_start
                    .recv_timeout(ATTACHMENT_TIMEOUT)
                    .expect("selected attempt is gated");
                let (provider, model) = owner.join().expect("replacement owner");
                browse_while_runtime_held(provider, model, task_release)
            });
            wait_for_operation_task(&provider);
            poll_runtime_result(&mut provider, &mut model, 152);
            assert_eq!(count.load(Ordering::SeqCst), 2);
            assert!(provider.service.is_some() && model.provider_online && !model.dht_online);
            assert!(
                model
                    .toast
                    .as_ref()
                    .unwrap()
                    .0
                    .contains("controlled network-service failure")
            );
            assert_eq!(model.page, Page::Apps);
            provider.run_session(|_| Ok::<_, ()>(())).unwrap();
            assert!(!endpoint.exists());
        }
    }

    #[test]
    fn runtime_start_stale_completed_service_is_owned_until_cleanup() {
        for case in ["model", "path", "missing", "replaced", "load error", "quit"] {
            let (_root, mut provider, mut model, endpoint) = runtime_start_fixture(153);
            let started = provider.runtime.block_on(private_started_provider(
                model.base_path.clone(),
                model.public_key.clone(),
                endpoint.clone(),
            ));
            provider
                .request_runtime_start(&mut model, "Synthetic startup", async move {
                    Ok(OperationOutcome::ProviderStarted(Box::new(started)))
                })
                .expect("admit owned fixture result");
            wait_for_operation_task(&provider);
            match case {
                "model" => model.public_key = "ab".repeat(32),
                "path" => model.base_path = PathBuf::from("replaced-path"),
                "quit" => model.should_quit = true,
                _ => {}
            }
            provider.poll_operation_with_startup(
                &mut model,
                |_, _| panic!("stale startup must not refresh"),
                || match case {
                    "missing" => Ok(None),
                    "replaced" => Ok(Some(KeyPair::from_seed([154; 32]))),
                    "load error" => Err("controlled credential read failure".into()),
                    _ => panic!("stale model or quit must not reload"),
                },
                |_, _, _, _| panic!("completed startup must not replay"),
            );
            assert!(provider.operation.is_none() && !model.operation_pending);
            assert!(provider.service.is_none() && provider.swarm.is_none());
            assert!(!model.provider_online && !model.dht_online);
            assert!(
                provider
                    .service_restart
                    .as_ref()
                    .expect("owned stale cleanup")
                    .cancelled
            );
            provider.run_session(|_| Ok::<_, ()>(())).unwrap();
            assert!(
                !endpoint.exists(),
                "stale result is shut down before owner exits"
            );
            assert!(provider.service_restart.is_none());
        }
    }

    #[test]
    fn runtime_start_failed_replacement_and_local_fallback_preserve_both_errors() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (_root, mut provider, mut model, endpoint) = runtime_start_fixture(155);
        let count = Arc::new(AtomicUsize::new(0));
        let worker_count = count.clone();
        let base = model.base_path.clone();
        let account = model.public_key.clone();
        provider
            .request_runtime_start(&mut model, "Synthetic restart", async move {
                start_provider_service_with(base, account, None, true, move |_, _, _| {
                    let attempt = worker_count.fetch_add(1, Ordering::SeqCst);
                    async move {
                        Err(if attempt == 0 {
                            "replacement failed"
                        } else {
                            "local fallback failed"
                        }
                        .into())
                    }
                })
                .await
                .map(|started| OperationOutcome::ProviderStarted(Box::new(started)))
            })
            .expect("admit failing restart");
        wait_for_operation_task(&provider);
        poll_runtime_result(&mut provider, &mut model, 155);
        assert_eq!(count.load(Ordering::SeqCst), 2);
        let (notice, _, error) = model.toast.as_ref().expect("failure notice");
        assert!(
            *error
                && notice.contains("replacement failed")
                && notice.contains("local fallback failed")
        );
        assert!(!model.operation_pending && !model.provider_online && !model.dht_online);
        assert!(
            provider.operation.is_none()
                && provider.service.is_none()
                && provider.service_restart.is_none()
        );
        assert!(!endpoint.exists());
    }

    #[test]
    fn runtime_start_exit_restores_session_before_joining_every_owned_phase() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        struct SessionGuardWitness(Arc<AtomicBool>, std::sync::mpsc::Sender<()>);
        impl Drop for SessionGuardWitness {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
                let _ = self.1.send(());
            }
        }
        for phase in ["initial", "network", "replacement", "fallback"] {
            for session_error in [false, true] {
                let (_root, mut provider, mut model, endpoint) = runtime_start_fixture(156);
                let restored = Arc::new(AtomicBool::new(false));
                let worker_restored = restored.clone();
                let completed = Arc::new(AtomicUsize::new(0));
                let worker_completed = completed.clone();
                let (release, released) = tokio::sync::oneshot::channel();
                let (started, observed_start) = std::sync::mpsc::channel();
                let base = model.base_path.clone();
                let account = model.public_key.clone();
                let worker_endpoint = endpoint.clone();
                if phase == "network" {
                    let local = provider.runtime.block_on(private_started_provider(
                        base,
                        account,
                        worker_endpoint,
                    ));
                    provider.service = Some(local.service);
                    model.provider_online = true;
                    provider.retry_runtime_with(
                        &mut model,
                        || Ok(Some(KeyPair::from_seed([156; 32]))),
                        move |_, _| async move {
                            started.send(()).expect("network phase started");
                            let _ = released.await;
                            assert!(worker_restored.load(Ordering::SeqCst));
                            worker_completed.fetch_add(1, Ordering::SeqCst);
                            Err("controlled network result after exit".into())
                        },
                    );
                } else {
                    let mut attempt = 0;
                    let mut gate = Some(released);
                    let startup = async move {
                        start_provider_service_with(
                            base,
                            account,
                            None,
                            true,
                            move |base, account, _| {
                                attempt += 1;
                                let pause_here = phase != "fallback" || attempt == 2;
                                let gate = if pause_here { gate.take() } else { None };
                                let started = started.clone();
                                let worker_restored = worker_restored.clone();
                                let worker_completed = worker_completed.clone();
                                let endpoint = worker_endpoint.clone();
                                async move {
                                    if !pause_here {
                                        return Err("controlled first failure".into());
                                    }
                                    started.send(()).expect("service phase started");
                                    let _ = gate.expect("one held attempt").await;
                                    assert!(
                                        worker_restored.load(Ordering::SeqCst),
                                        "session guard precedes service completion"
                                    );
                                    let service = service::start_with_identity_at(
                                        base,
                                        None,
                                        Some(account),
                                        &endpoint,
                                    )
                                    .await?;
                                    assert!(
                                        endpoint.exists(),
                                        "unadopted service really acquired its endpoint"
                                    );
                                    worker_completed.fetch_add(1, Ordering::SeqCst);
                                    Ok(service)
                                }
                            },
                        )
                        .await
                    };
                    if phase == "initial" {
                        provider
                            .finish_start_or_attach_with(
                                &mut model,
                                KeyPair::from_seed([156; 32]),
                                false,
                                startup,
                            )
                            .expect("initial startup");
                    } else {
                        provider
                            .request_runtime_start(&mut model, "Synthetic replacement", async {
                                startup.await.map(|started| {
                                    OperationOutcome::ProviderStarted(Box::new(started))
                                })
                            })
                            .expect("replacement startup");
                    }
                }
                observed_start
                    .recv_timeout(ATTACHMENT_TIMEOUT)
                    .expect("held phase started");
                let task_id = provider.operation.as_ref().unwrap().task.id();
                let (provider, result) = std::thread::scope(move |scope| {
                    let task_release = release;
                    let (restored_tx, observed_restore) = std::sync::mpsc::channel();
                    let (finished, observed_finish) = std::sync::mpsc::channel();
                    let owner = scope.spawn(move || {
                        let result = provider.run_session(|provider| {
                            let _guard = SessionGuardWitness(restored, restored_tx);
                            handle_key(
                                KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
                                &mut model,
                                provider,
                            );
                            assert!(model.should_quit);
                            assert_eq!(provider.operation.as_ref().unwrap().task.id(), task_id);
                            if session_error {
                                Err("synthetic session error")
                            } else {
                                Ok("session closed")
                            }
                        });
                        let _ = finished.send(());
                        (provider, result)
                    });
                    observed_restore
                        .recv_timeout(ATTACHMENT_TIMEOUT)
                        .expect("session guard restored");
                    assert!(matches!(
                        observed_finish.try_recv(),
                        Err(std::sync::mpsc::TryRecvError::Empty)
                    ));
                    task_release
                        .send(())
                        .expect("release after terminal/session restoration");
                    observed_finish
                        .recv_timeout(ATTACHMENT_TIMEOUT)
                        .expect("owned startup joined and service retired");
                    owner.join().expect("session owner")
                });
                if phase == "network" {
                    let error = result.expect_err("late network failure must be returned");
                    assert_eq!(
                        error.primary,
                        session_error.then_some("synthetic session error")
                    );
                    assert_eq!(
                        error.failures,
                        [
                            "Pending operation failed during shutdown: controlled network result after exit"
                        ]
                    );
                } else {
                    assert_eq!(
                        result,
                        if session_error {
                            Err(SessionExitError {
                                primary: Some("synthetic session error"),
                                failures: Vec::new(),
                            })
                        } else {
                            Ok("session closed")
                        }
                    );
                }
                assert_eq!(completed.load(Ordering::SeqCst), 1);
                assert!(
                    provider.operation.is_none()
                        && provider.service.is_none()
                        && provider.service_restart.is_none()
                );
                assert!(provider.swarm.is_none());
                assert!(
                    !endpoint.exists(),
                    "unadopted service cannot remain after exit"
                );
            }
        }
    }

    #[test]
    fn tui_rpc_rejects_missing_or_changed_identity_before_registration() {
        let temp = tempfile::tempdir().expect("private fixture");
        let provider = Provider::new().expect("runtime");
        provider.runtime.block_on(async {
            let base = temp.path().join("account");
            let endpoint = temp.path().join("provider.endpoint");
            let account = account::public_key_hex(&KeyPair::from_seed([130; 32]));
            let service = service::start_with_pairing_identity_at(
                base.clone(),
                None,
                Some(account.clone()),
                Some([130; 32]),
                &endpoint,
            )
            .await
            .expect("private Provider");
            let observer = Client::connect_to("tui-test-observer", &endpoint)
                .await
                .expect("observer");
            let devices = observer.devices().await.expect("current devices");
            let expected = AttachmentIdentity {
                account,
                device: current_device_id(&devices).expect("current device").into(),
                base_path: base.clone(),
            };
            let registered_apps = || {
                service::load_ui_snapshot_with_seed(&base, &[130; 32])
                    .unwrap()
                    .apps
            };
            for register_management in [false, true] {
                for mismatch in ["missing", "account", "device"] {
                    let mut captured = Some(expected.clone());
                    match mismatch {
                        "missing" => captured = None,
                        "account" => captured.as_mut().unwrap().account = "ff".repeat(32),
                        "device" => captured.as_mut().unwrap().device.push_str("-replaced"),
                        _ => unreachable!(),
                    }
                    let connected = std::cell::Cell::new(false);
                    let invoked = std::cell::Cell::new(false);
                    let result = run_verified_operation(
                        captured,
                        async {
                            connected.set(true);
                            Client::connect_to(APP_ID, &endpoint).await
                        },
                        register_management,
                        |client| {
                            invoked.set(true);
                            async move {
                                client
                                    .create_group("must not be created")
                                    .await
                                    .map(|_| ())
                                    .map_err(|error| error.to_string())
                            }
                        },
                    )
                    .await;
                    assert!(result.is_err(), "{mismatch}");
                    assert_eq!(connected.get(), mismatch != "missing");
                    assert!(!invoked.get(), "mismatch must stop before the mutation");
                    assert!(
                        !registered_apps().iter().any(|app| app.id == APP_ID),
                        "a mismatched Provider must not even register the TUI"
                    );
                    assert!(observer.groups().await.unwrap().is_empty());
                }
            }
            // A matching owner can retry after every rejected attempt.
            run_verified_operation(
                Some(expected),
                Client::connect_to(APP_ID, &endpoint),
                true,
                |client| async move {
                    client
                        .create_group("matching retry")
                        .await
                        .map_err(|error| error.to_string())
                },
            )
            .await
            .expect("matching account retry");
            assert_eq!(observer.groups().await.unwrap().len(), 1);
            assert!(registered_apps().iter().any(|app| app.id == APP_ID));
            service.shutdown().await;
        });
    }

    #[test]
    fn tui_rpc_keeps_accepted_mutations_on_the_verified_provider_generation() {
        let temp = tempfile::tempdir().expect("private fixture");
        let provider = Provider::new().expect("runtime");
        provider.runtime.block_on(async {
            let first_root = temp.path().join("first");
            let second_root = temp.path().join("second");
            let first_endpoint = temp.path().join("first.endpoint");
            let second_endpoint = temp.path().join("second.endpoint");
            let selected_endpoint = temp.path().join("selected.endpoint");
            let first_account = account::public_key_hex(&KeyPair::from_seed([131; 32]));
            let second_account = account::public_key_hex(&KeyPair::from_seed([132; 32]));
            let first = service::start_with_pairing_identity_at(
                first_root.clone(),
                None,
                Some(first_account.clone()),
                Some([131; 32]),
                &first_endpoint,
            )
            .await
            .expect("first Provider");
            let second = service::start_with_pairing_identity_at(
                second_root.clone(),
                None,
                Some(second_account.clone()),
                Some([132; 32]),
                &second_endpoint,
            )
            .await
            .expect("second Provider");
            let first_observer = Client::connect_to("tui-test-observer", &first_endpoint)
                .await
                .unwrap();
            let second_observer = Client::connect_to("tui-test-observer", &second_endpoint)
                .await
                .unwrap();
            let first_expected = AttachmentIdentity {
                account: first_account,
                device: current_device_id(&first_observer.devices().await.unwrap())
                    .unwrap()
                    .into(),
                base_path: first_root.clone(),
            };
            let second_expected = AttachmentIdentity {
                account: second_account,
                device: current_device_id(&second_observer.devices().await.unwrap())
                    .unwrap()
                    .into(),
                base_path: second_root.clone(),
            };
            let first_apps = || {
                service::load_ui_snapshot_with_seed(&first_root, &[131; 32])
                    .unwrap()
                    .apps
            };
            let second_apps = || {
                service::load_ui_snapshot_with_seed(&second_root, &[132; 32])
                    .unwrap()
                    .apps
            };
            std::fs::copy(&first_endpoint, &selected_endpoint).unwrap();
            let replacement_endpoint = &second_endpoint;
            let selected_path = &selected_endpoint;
            run_verified_operation(
                Some(first_expected.clone()),
                Client::connect_to(APP_ID, &selected_endpoint),
                true,
                |client| async move {
                    // Replacement after identity admission cannot retarget this
                    // accepted management request, even though both Providers live.
                    std::fs::copy(replacement_endpoint, selected_path).unwrap();
                    client
                        .create_group("accepted for first")
                        .await
                        .map_err(|error| error.to_string())
                },
            )
            .await
            .expect("first account mutation");
            assert_eq!(
                first_observer.groups().await.unwrap()[0].name,
                "accepted for first"
            );
            assert!(second_observer.groups().await.unwrap().is_empty());
            assert!(!second_apps().iter().any(|app| app.id == APP_ID));

            // The arbitrary-app helper uses the same admission path without
            // management registration; deleting an app stays with its owner too.
            std::fs::copy(&first_endpoint, &selected_endpoint).unwrap();
            run_verified_operation(
                Some(first_expected),
                Client::connect_to(APP_ID, &selected_endpoint),
                false,
                |client| async move {
                    std::fs::copy(replacement_endpoint, selected_path).unwrap();
                    client
                        .unregister_app()
                        .await
                        .map_err(|error| error.to_string())
                },
            )
            .await
            .expect("first app deletion");
            assert!(!first_apps().iter().any(|app| app.id == APP_ID));
            assert!(second_observer.groups().await.unwrap().is_empty());
            assert!(!second_apps().iter().any(|app| app.id == APP_ID));

            run_verified_operation(
                Some(second_expected),
                Client::connect_to(APP_ID, &selected_endpoint),
                true,
                |client| async move {
                    client
                        .create_group("retry for second")
                        .await
                        .map_err(|error| error.to_string())
                },
            )
            .await
            .expect("fresh second account retry");
            assert_eq!(
                first_observer.groups().await.unwrap()[0].name,
                "accepted for first"
            );
            assert_eq!(
                second_observer.groups().await.unwrap()[0].name,
                "retry for second"
            );
            first.shutdown().await;
            second.shutdown().await;
        });
    }

    #[test]
    fn tui_rpc_pending_form_remains_responsive_and_retry_preserves_submission() {
        let mut provider = Provider::new().expect("runtime");
        let mut model = Model::new();
        model.public_key = "ab".repeat(32);
        model.base_path = PathBuf::from("synthetic-account");
        model.set_page(Page::People);
        open_form(&mut model, FormKind::Group);
        let Some(Overlay::Form(form)) = model.overlay.as_mut() else {
            panic!("group form")
        };
        form.values[0] = "retained group draft".into();
        form.error = Some("previous validation error".into());
        let submitted_values = form.values.clone();
        let submitted_active = form.active;
        let (release, released) = tokio::sync::oneshot::channel();
        let mut submissions = 0;
        submit_form_with(&mut model, &mut provider, |kind, values| {
            submissions += 1;
            assert!(matches!(kind, FormKind::Group));
            assert_eq!(values, submitted_values);
            async move { released.await.expect("controlled result") }
        });
        assert_eq!(submissions, 1);
        let task = provider.operation.as_ref().unwrap().task.id();
        assert!(model.operation_pending);
        assert!(
            matches!(&model.overlay, Some(Overlay::Form(form)) if form.pending && form.error.is_none())
        );
        for code in [
            KeyCode::Char('z'),
            KeyCode::Backspace,
            KeyCode::Enter,
            KeyCode::Tab,
        ] {
            handle_key(
                KeyEvent::new(code, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(matches!(&model.overlay, Some(Overlay::Form(form))
                if form.values == submitted_values && form.active == submitted_active && form.pending));
            assert_eq!(provider.operation.as_ref().unwrap().task.id(), task);
        }
        handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut model,
            &mut provider,
        );
        assert!(model.should_quit && provider.operation.as_ref().unwrap().task.id() == task);
        assert!(
            matches!(&model.overlay, Some(Overlay::Form(form)) if form.values == submitted_values)
        );
        model.should_quit = false; // Continue this controlled session to deliver its failure/retry.
        // Redraw while the real submitted future is gated, including each caption boundary.
        for (width, height, caption) in [
            (100, 32, "Working · Esc hide · Ctrl+C quit after completion"),
            (60, 20, "Working · Esc hide · Ctrl+C quit after completion"),
            (55, 20, "Working · Esc hide · Ctrl+C quit after completion"),
            (54, 20, "Esc hide · Ctrl+C quit after completion"),
            (45, 20, "Esc hide · Ctrl+C quit after completion"),
            (44, 20, "Working · Esc hide"),
            (24, 20, "Working · Esc hide"),
            (23, 20, "Esc hide"),
            (20, 20, "Esc hide"),
        ] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| draw(frame, &mut model, false))
                .unwrap();
            assert_eq!(model.terminal_size, Rect::new(0, 0, width, height));
            let visible = buffer_text(terminal.backend().buffer());
            assert!(visible.contains(caption), "{width}x{height}: {visible}");
            assert!(!visible.contains("Esc discard"));
            assert!(matches!(&model.overlay, Some(Overlay::Form(form))
                if form.values == submitted_values && form.active == submitted_active && form.pending));
            assert_eq!(provider.operation.as_ref().unwrap().task.id(), task);
        }
        provider.poll_operation_with(&mut model, |_, _| panic!("pending result cannot refresh"));
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(model.overlay.is_none() && model.operation_pending);
        handle_key(
            KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert_eq!(model.page, Page::Tunnels);
        handle_key(
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert_eq!(model.search, "s", "search remains editable");
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        for code in [KeyCode::Char('n'), KeyCode::Char('r'), KeyCode::Delete] {
            handle_key(
                KeyEvent::new(code, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(model.overlay.is_none());
            assert_eq!(provider.operation.as_ref().unwrap().task.id(), task);
            assert!(
                model
                    .toast
                    .as_ref()
                    .is_some_and(|(text, _, _)| text == OPERATION_IN_PROGRESS)
            );
        }
        assert_eq!(
            provider.account_change::<()>(|| panic!("account action must not run while pending")),
            Err(OPERATION_IN_PROGRESS.into())
        );
        release.send(Err("controlled failure".into())).unwrap();
        wait_for_operation_task(&provider);
        provider.poll_operation_with(&mut model, |_, _| panic!("failed request cannot refresh"));
        assert!(provider.operation.is_none() && !model.operation_pending);
        assert_eq!(model.page, Page::People);
        assert!(model.toast.is_none() && !model.toast_owned_by_operation);
        assert!(matches!(&model.overlay, Some(Overlay::Form(form))
            if form.values == submitted_values && form.active == submitted_active
                && !form.pending && form.error.as_deref() == Some("controlled failure")));

        let (release, released) = tokio::sync::oneshot::channel();
        submit_form_with(&mut model, &mut provider, |kind, values| {
            submissions += 1;
            assert!(matches!(kind, FormKind::Group));
            assert_eq!(values, submitted_values);
            async move { released.await.expect("controlled retry result") }
        });
        assert_eq!(submissions, 2);
        release.send(Ok(())).unwrap();
        wait_for_operation_task(&provider);
        let mut refreshes = 0;
        provider.poll_operation_with(&mut model, |_, _| refreshes += 1);
        assert_eq!(refreshes, 1);
        assert!(
            model.overlay.is_none() && !model.operation_pending && provider.operation.is_none()
        );
        assert!(
            model
                .toast
                .as_ref()
                .is_some_and(|(text, _, error)| text == "Change applied" && !*error)
        );
    }

    #[test]
    fn tui_rpc_exit_joins_accepted_operation_before_owned_service_shutdown() {
        struct SessionGuardWitness(std::sync::mpsc::Sender<()>);
        impl Drop for SessionGuardWitness {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        for (seed, quit, session_error, operation_failure) in [
            (
                121u8,
                KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
                false,
                None,
            ),
            (
                122u8,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                false,
                None,
            ),
            (
                123u8,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                true,
                None,
            ),
            (
                124u8,
                KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
                false,
                Some("error"),
            ),
            (
                125u8,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                false,
                Some("panic"),
            ),
            (
                126u8,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                true,
                Some("error"),
            ),
            (
                127u8,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                true,
                Some("panic"),
            ),
        ] {
            let temp = tempfile::tempdir().expect("private fixture");
            let mut provider = Provider::new().expect("runtime");
            let mut model = Model::new();
            model.public_key = account::public_key_hex(&KeyPair::from_seed([seed; 32]));
            model.base_path = temp.path().join("account");
            let endpoint = temp.path().join("provider.endpoint");
            provider.service = Some(
                provider
                    .runtime
                    .block_on(service::start_with_identity_at(
                        model.base_path.clone(),
                        None,
                        Some(model.public_key.clone()),
                        &endpoint,
                    ))
                    .expect("private Provider"),
            );
            model.provider_online = true;
            let worker = provider.service.as_ref().unwrap().backends_for_tui_test();
            let files = temp.path().join("accepted-files");
            let submitted_files = files.clone();
            let (release, released) = tokio::sync::oneshot::channel::<()>();
            let (written, observed_write) = std::sync::mpsc::channel();
            provider.start_operation(&mut model, None, async move {
                // Sender Drop also releases this gate if an assertion unwinds.
                let _ = released.await;
                worker
                    .file(
                        submitted_files,
                        crate::backend::FileOperation::Put(
                            "keep".into(),
                            Arc::new(b"accepted after quit".to_vec()),
                        ),
                    )
                    .await?;
                written.send(()).map_err(|error| error.to_string())?;
                match operation_failure {
                    Some("error") => Err("synthetic accepted operation failure".into()),
                    Some("panic") => panic!("synthetic accepted operation panic"),
                    _ => Ok(OperationOutcome::Applied("Done")),
                }
            });
            assert!(provider.operation.is_some());
            assert!(
                !provider.request_service_restart_with(&mut model, None, |_| async {
                    panic!("retirement cannot overtake an owned operation")
                })
            );
            provider.retry_runtime(&mut model);
            assert!(provider.service.is_some() && provider.service_restart.is_none());
            let (provider, result) = std::thread::scope(move |scope| {
                let release_on_failure = release;
                let (session_returned, observed_session) = std::sync::mpsc::channel();
                let (finished, observed_finish) = std::sync::mpsc::channel();
                let owner = scope.spawn(move || {
                    let result = provider.run_session(|provider| {
                        let _guard = SessionGuardWitness(session_returned);
                        handle_key(quit, &mut model, provider);
                        assert!(model.should_quit && provider.operation.is_some());
                        if session_error {
                            Err("controlled terminal error")
                        } else {
                            Ok("finished")
                        }
                    });
                    let _ = finished.send(());
                    (provider, result)
                });
                observed_session
                    .recv_timeout(ATTACHMENT_TIMEOUT)
                    .expect("responsive exit");
                assert!(
                    endpoint.exists(),
                    "Provider retained until the operation completes"
                );
                assert!(matches!(
                    observed_finish.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Empty)
                ));
                assert!(matches!(
                    observed_write.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Empty)
                ));
                release_on_failure
                    .send(())
                    .expect("release accepted request");
                observed_write
                    .recv_timeout(ATTACHMENT_TIMEOUT)
                    .expect("request completed before shutdown");
                observed_finish
                    .recv_timeout(ATTACHMENT_TIMEOUT)
                    .expect("exit joined request and Provider");
                assert!(!endpoint.exists(), "owned endpoint released");
                owner.join().expect("session owner")
            });
            if session_error || operation_failure.is_some() {
                let error = result.expect_err("accepted failure must survive exit");
                assert_eq!(
                    error.primary,
                    session_error.then_some("controlled terminal error")
                );
                if let Some(failure) = operation_failure {
                    assert_eq!(error.failures.len(), 1);
                    assert!(error.failures[0].contains(match failure {
                        "error" => "synthetic accepted operation failure",
                        _ => "synthetic accepted operation panic",
                    }));
                } else {
                    assert!(error.failures.is_empty());
                }
            } else {
                assert_eq!(result.unwrap(), "finished");
            }
            assert!(provider.operation.is_none() && provider.service.is_none());
            let reopened = crate::backend::BackendWorker::start().expect("reopen storage");
            provider.runtime.block_on(async {
                assert!(matches!(
                    reopened.file(files, crate::backend::FileOperation::Get("keep".into())).await.unwrap(),
                    crate::backend::FileResult::Value(Some(bytes)) if bytes == b"accepted after quit"
                ));
                reopened.shutdown().await.expect("close reopened storage");
            });
        }
    }

    #[test]
    fn session_exit_preserves_primary_error_type_and_late_failure() {
        for late_failure in [false, true] {
            let mut provider = Provider::new().expect("runtime");
            if late_failure {
                let mut model = Model::new();
                provider.start_operation(&mut model, None, async {
                    Err("synthetic late failure".into())
                });
                assert!(provider.operation.is_some());
            }
            let error = provider
                .run_session(|_| {
                    Err::<(), Box<dyn std::error::Error>>(
                        io::Error::new(io::ErrorKind::BrokenPipe, "synthetic terminal failure")
                            .into(),
                    )
                })
                .expect_err("terminal failure")
                .into_boxed();
            let primary = if late_failure {
                assert!(error.to_string().contains("synthetic terminal failure"));
                assert!(error.to_string().contains("synthetic late failure"));
                error.source().expect("original primary error retained")
            } else {
                error.as_ref()
            };
            assert_eq!(
                primary
                    .downcast_ref::<io::Error>()
                    .expect("original error type")
                    .kind(),
                io::ErrorKind::BrokenPipe
            );
            assert_eq!(primary.to_string(), "synthetic terminal failure");
            assert!(provider.operation.is_none());
        }
    }

    #[test]
    fn tui_rpc_late_invite_stays_private_and_stale_result_cannot_replace_a_draft() {
        let mut provider = Provider::new().expect("runtime");
        let mut model = attachment_model();
        model.set_page(Page::Account);
        let (release, released) = tokio::sync::oneshot::channel();
        provider.start_operation(&mut model, None, async move {
            released
                .await
                .map_err(|error| error.to_string())
                .map(OperationOutcome::Invite)
        });
        handle_key(
            KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        release.send("synthetic private invite".into()).unwrap();
        wait_for_operation_task(&provider);
        provider.poll_operation_with(&mut model, |_, _| panic!("invite does not refresh"));
        assert!(matches!(model.overlay, Some(Overlay::Help(_))));
        assert_eq!(
            model.ready_invite.as_deref(),
            Some("synthetic private invite")
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 32)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut model, false))
            .unwrap();
        assert!(!buffer_text(terminal.backend().buffer()).contains("synthetic private invite"));
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        model.set_page(Page::Account);
        create_invite_with(&mut model, &mut provider, |_| async {
            panic!("a retained invite does not issue another request");
        });
        assert!(
            matches!(&model.overlay, Some(Overlay::Invite(invite, _)) if invite == "synthetic private invite")
        );
        assert!(model.ready_invite.is_none());

        model.overlay = None;
        let (release, released) = tokio::sync::oneshot::channel();
        provider.start_operation(&mut model, None, async move {
            released
                .await
                .map_err(|error| error.to_string())
                .map(OperationOutcome::Invite)
        });
        model.public_key = "cd".repeat(32);
        model.base_path = PathBuf::from("different-account");
        open_form(&mut model, FormKind::Group);
        let unchanged = format!("{:?}", model.overlay);
        release.send("stale private invite".into()).unwrap();
        wait_for_operation_task(&provider);
        provider.poll_operation_with(&mut model, |_, _| panic!("stale result does not refresh"));
        assert_eq!(format!("{:?}", model.overlay), unchanged);
        assert!(
            model.ready_invite.is_none()
                && provider.operation.is_none()
                && !model.operation_pending
        );
        assert!(
            model
                .toast
                .as_ref()
                .is_some_and(|(text, _, error)| *error && text.contains("Account changed"))
        );
    }

    #[test]
    fn welcome_creation_requires_unmodified_activation() {
        let mut provider = Provider::new().expect("provider runtime");
        for code in [KeyCode::Char('c'), KeyCode::Char('C'), KeyCode::Enter] {
            for bits in 0..=KeyModifiers::all().bits() {
                let modifiers = KeyModifiers::from_bits_truncate(bits);
                let mut model = Model::new();
                let mut creations = 0;
                // Exercise the real dispatch branch without allowing a regression
                // to create credentials in the user's default profile.
                handle_key_with_create(
                    KeyEvent::new(code, modifiers),
                    &mut model,
                    &mut provider,
                    |_, _| creations += 1,
                );
                let activation =
                    modifiers.is_empty() && matches!(code, KeyCode::Char('c') | KeyCode::Enter);
                assert_eq!(creations, usize::from(activation), "{code:?} {modifiers:?}");
                assert_eq!(
                    model.should_quit,
                    matches!(code, KeyCode::Char('c' | 'C'))
                        && modifiers.contains(KeyModifiers::CONTROL),
                    "{code:?} {modifiers:?}",
                );
                assert!(model.public_key.is_empty() && model.overlay.is_none());
                assert!(provider.service.is_none() && provider.pairing_rx.is_none());
            }
        }
    }

    #[test]
    fn ctrl_c_quits_before_context_dispatch_without_changing_drafts() {
        let mut provider = Provider::new().expect("provider runtime");
        for code in [KeyCode::Char('c'), KeyCode::Char('C')] {
            for context in [
                "welcome",
                "pairing",
                "dashboard",
                "search",
                "restore form",
                "join form",
                "tunnel form",
                "help",
                "confirmation",
                "secret",
                "invite",
            ] {
                let mut model = Model::new();
                if !matches!(
                    context,
                    "welcome" | "pairing" | "restore form" | "join form"
                ) {
                    model.public_key = "ab".repeat(32);
                }
                model.search = "unchanged search draft".into();
                model.searching = context == "search";
                model.account_open_retry_available = true;
                model.notice("unchanged notice", false);
                let (sender, receiver) = std::sync::mpsc::channel();
                if context == "pairing" {
                    provider.pairing_rx = Some(receiver);
                }
                match context {
                    "restore form" => open_form(&mut model, FormKind::Restore),
                    "join form" => open_form(&mut model, FormKind::JoinDevice),
                    "tunnel form" => open_form(&mut model, FormKind::Tunnel),
                    "help" => model.overlay = Some(Overlay::Help(0)),
                    "confirmation" => {
                        model.overlay = Some(Overlay::Confirm {
                            title: "Retained confirmation".into(),
                            detail: "Retained detail".into(),
                            action: DeleteAction::Logout,
                            scroll: 0,
                        });
                    }
                    "secret" => model.overlay = Some(Overlay::Secret("synthetic secret".into(), 0)),
                    "invite" => model.overlay = Some(Overlay::Invite("synthetic invite".into(), 0)),
                    _ => {}
                }
                if let Some(Overlay::Form(form)) = model.overlay.as_mut() {
                    form.values.fill("unchanged synthetic draft".into());
                    form.active = form.values.len() - 1;
                    form.error = Some("unchanged validation error".into());
                }
                let overlay = format!("{:?}", model.overlay);
                let public_key = model.public_key.clone();
                let toast = model.toast.clone();
                handle_key_with_create(
                    KeyEvent::new(code, KeyModifiers::CONTROL),
                    &mut model,
                    &mut provider,
                    |_, _| panic!("Ctrl+C must not create an account"),
                );
                assert!(model.should_quit, "{context}: {code:?}");
                assert_eq!(format!("{:?}", model.overlay), overlay, "{context}");
                assert_eq!(model.public_key, public_key);
                assert_eq!(model.search, "unchanged search draft");
                assert_eq!(model.searching, context == "search");
                assert_eq!(model.toast, toast);
                assert!(model.account_open_retry_available);
                if context == "pairing" {
                    assert!(provider.pairing_rx.is_some());
                    sender
                        .send(Err("synthetic pairing result".into()))
                        .expect("retained receiver");
                    assert!(
                        matches!(provider.poll_pairing(), Some(Err(error)) if error == "synthetic pairing result")
                    );
                    assert!(provider.pairing_rx.is_none());
                }
            }
        }
    }

    #[test]
    fn ctrl_c_keeps_external_request_tasks_and_receivers_owned() {
        let mut provider = Provider::new().expect("provider runtime");
        let mut model = attachment_model();
        model.set_page(Page::Account);
        model.provider_online = true;
        provider.external = true;
        provider.verified_attachment = AttachmentIdentity::from_model(&model);
        let (probe_sender, probe_receiver) = tokio::sync::oneshot::channel();
        provider.request_attachment_probe(&mut model, move |_| async move {
            probe_receiver.await.expect("controlled probe completion")
        });
        let (invite_sender, invite_receiver) = tokio::sync::oneshot::channel();
        provider.request_external_invite(&mut model, move |_| async move {
            invite_receiver.await.expect("controlled invite completion")
        });
        let probe_task = provider
            .attachment_probe
            .as_ref()
            .expect("pending probe")
            .task
            .id();
        let invite_task = provider
            .invite_request
            .as_ref()
            .expect("pending invite")
            .task
            .id();
        model.searching = true;
        model.search = "retained request draft".into();
        handle_key_with_create(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut model,
            &mut provider,
            |_, _| panic!("Ctrl+C must not create an account"),
        );
        assert!(model.should_quit && model.invite_pending && model.searching);
        assert_eq!(model.search, "retained request draft");
        assert_eq!(
            provider.attachment_probe.as_ref().unwrap().task.id(),
            probe_task
        );
        assert_eq!(
            provider.invite_request.as_ref().unwrap().task.id(),
            invite_task
        );
        assert!(provider.external && provider.service.is_none() && provider.swarm.is_none());
        // The dispatcher retains both exact receivers and tasks. Only synthetic
        // completion is released here; the production run loop proceeds to Drop.
        probe_sender.send(Ok(())).expect("retained probe wait");
        invite_sender
            .send(Ok("synthetic invite result".into()))
            .expect("retained invite wait");
        provider.runtime.block_on(async {
            tokio::time::timeout(
                ATTACHMENT_TIMEOUT,
                &mut provider.attachment_probe.as_mut().unwrap().task,
            )
            .await
            .expect("probe completed")
            .expect("probe task");
        });
        wait_for_external_invite(&mut provider);
        assert_eq!(
            provider
                .attachment_probe
                .as_ref()
                .unwrap()
                .receiver
                .try_recv(),
            Ok(Ok(()))
        );
        assert_eq!(
            provider
                .invite_request
                .as_ref()
                .unwrap()
                .receiver
                .try_recv(),
            Ok(Ok("synthetic invite result".into())),
        );
        assert!(model.overlay.is_none());
    }

    #[test]
    fn resized_navigation_clicks_the_page_label_that_is_visible() {
        fn label_position(buffer: &Buffer, label: &str) -> Option<(u16, u16)> {
            for y in 0..buffer.area.height {
                for x in 0..buffer.area.width {
                    if (x < 26 || y < 4)
                        && usize::from(x) + label.len() <= usize::from(buffer.area.width)
                        && label.chars().enumerate().all(|(offset, character)| {
                            buffer[(x + offset as u16, y)].symbol() == character.to_string()
                        })
                    {
                        return Some((x, y));
                    }
                }
            }
            None
        }

        let mut model = Model::new();
        model.public_key = "ab".repeat(32);
        let mut terminal = Terminal::new(TestBackend::new(100, 36)).expect("terminal");
        for (width, height) in [
            (100, 36),
            (100, 14),
            (100, 17),
            (100, 20),
            (100, 21),
            (100, 22),
            (58, 22),
            (100, 36),
        ] {
            terminal.backend_mut().resize(width, height);
            for page in Page::ALL {
                model.set_page(Page::Overview);
                terminal
                    .draw(|frame| draw(frame, &mut model, false))
                    .expect("draw resized navigation");
                let buffer = terminal.backend().buffer();
                for visible in Page::ALL {
                    assert!(
                        label_position(buffer, visible.label()).is_some(),
                        "{width}x{height}: missing {}",
                        visible.label(),
                    );
                }
                let (x, y) =
                    label_position(buffer, page.label()).expect("displayed navigation label");
                handle_mouse(MouseEventKind::Down(MouseButton::Left), x, y, &mut model);
                assert_eq!(model.page, page, "{width}x{height}: click {}", page.label());
            }
        }

        // These screens have no page navigation at the coordinates which would
        // be Overview/Apps in the compact workspace.
        for (signed_in, width, height, x) in
            [(true, 19, 18, 0), (true, 60, 12, 0), (false, 58, 22, 15)]
        {
            let mut hidden = Model::new();
            if signed_in {
                hidden.public_key = "ab".repeat(32);
                hidden.set_page(Page::People);
                hidden.search = "peer".into();
            }
            let page = hidden.page;
            terminal.backend_mut().resize(width, height);
            terminal
                .draw(|frame| draw(frame, &mut hidden, false))
                .expect("draw without page navigation");
            let screen = buffer_text(terminal.backend().buffer());
            assert!(screen.contains(if signed_in { "Resize terminal" } else { "CENTERAL" }));
            handle_mouse(MouseEventKind::Down(MouseButton::Left), x, 0, &mut hidden);
            assert_eq!(
                hidden.page, page,
                "{width}x{height}: hidden navigation accepted click"
            );
            if signed_in {
                assert_eq!(hidden.search, "peer");
            }
        }

        // The rendered highlight gives the actual fractional tab boundaries.
        terminal.backend_mut().resize(58, 22);
        let palette = Palette::detect();
        for page in Page::ALL {
            model.set_page(page);
            terminal
                .draw(|frame| draw(frame, &mut model, false))
                .expect("draw selected compact tab");
            let visible_cells: Vec<_> = (0..58)
                .filter(|x| terminal.backend().buffer()[(*x, 0)].bg == palette.elevated)
                .collect();
            assert!(!visible_cells.is_empty(), "selected tab has a visible area");
            for x in visible_cells {
                handle_mouse(MouseEventKind::Down(MouseButton::Left), x, 0, &mut model);
                assert_eq!(model.page, page, "rendered tab cell {x}");
            }
        }
    }

    #[test]
    fn search_keeps_editable_tail_visible_without_changing_query_or_filter() {
        use centeral_sdk::protocol::{ConnectionRequestRecord, GroupRecord};

        fn key(code: KeyCode, model: &mut Model, provider: &mut Provider) {
            handle_key(KeyEvent::new(code, KeyModifiers::NONE), model, provider);
        }

        fn render(
            terminal: &mut Terminal<TestBackend>,
            model: &mut Model,
            width: u16,
            height: u16,
        ) -> Buffer {
            terminal.backend_mut().resize(width, height);
            terminal
                .draw(|frame| draw(frame, model, false))
                .expect("draw editable search");
            terminal.backend().buffer().clone()
        }

        fn cursor(buffer: &Buffer) -> (u16, u16) {
            (0..buffer.area.height)
                .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
                .find(|position| buffer[*position].symbol() == "█")
                .expect("visible search cursor")
        }

        let mut model = Model::new();
        let mut provider = Provider::new().expect("provider runtime");
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        model.public_key = "cd".repeat(32);
        let public_id = format!("{}cdef", "a".repeat(60));
        model
            .snapshot
            .connection_requests
            .push(ConnectionRequestRecord {
                id: "request".into(),
                public_key: public_id.clone(),
                incoming: true,
                message: None,
                created_at: 0,
            });
        key(KeyCode::Char('3'), &mut model, &mut provider);
        key(KeyCode::Char('/'), &mut model, &mut provider);
        for character in public_id.chars() {
            key(KeyCode::Char(character), &mut model, &mut provider);
        }
        for (width, height) in [(80, 24), (58, 22), (100, 24), (58, 22)] {
            let buffer = render(&mut terminal, &mut model, width, height);
            let (x, y) = cursor(&buffer);
            for (distance, expected) in [(4, "c"), (3, "d"), (2, "e"), (1, "f")] {
                assert_eq!(buffer[(x - distance, y)].symbol(), expected);
            }
            assert!(model.searching);
            assert_eq!(model.search, public_id);
            assert!(matches!(
                model.social_rows().as_slice(),
                [SocialRow::Request(0)]
            ));
        }
        key(KeyCode::Backspace, &mut model, &mut provider);
        let buffer = render(&mut terminal, &mut model, 58, 22);
        let (x, y) = cursor(&buffer);
        for (distance, expected) in [(3, "c"), (2, "d"), (1, "e")] {
            assert_eq!(buffer[(x - distance, y)].symbol(), expected);
        }
        assert_eq!(model.search, &public_id[..63]);
        assert!(matches!(
            model.social_rows().as_slice(),
            [SocialRow::Request(0)]
        ));
        key(KeyCode::Char('f'), &mut model, &mut provider);
        key(KeyCode::Enter, &mut model, &mut provider);
        assert!(!model.searching);
        assert_eq!(model.search, public_id);

        let name = format!("{}e\u{301}界👩\u{200d}💻Z", "p".repeat(64));
        model.snapshot.groups.push(GroupRecord {
            id: "11".repeat(16),
            name: name.clone(),
            members: vec![],
            resources: vec![],
            created_at: 0,
        });
        key(KeyCode::Char('3'), &mut model, &mut provider);
        key(KeyCode::Char('/'), &mut model, &mut provider);
        for character in name.chars() {
            key(KeyCode::Char(character), &mut model, &mut provider);
        }
        for (width, height) in [(58, 22), (80, 24), (58, 22)] {
            let buffer = render(&mut terminal, &mut model, width, height);
            let (x, y) = cursor(&buffer);
            for (distance, expected) in [(1, "Z"), (3, "👩\u{200d}💻"), (5, "界"), (6, "e\u{301}")]
            {
                assert_eq!(buffer[(x - distance, y)].symbol(), expected);
            }
            assert_eq!(model.search, name);
            assert!(matches!(
                model.social_rows().as_slice(),
                [SocialRow::Group(0)]
            ));
        }
        key(KeyCode::Backspace, &mut model, &mut provider);
        let buffer = render(&mut terminal, &mut model, 58, 22);
        let (x, y) = cursor(&buffer);
        assert_eq!(buffer[(x - 2, y)].symbol(), "👩\u{200d}💻");
        assert_eq!(
            model.search,
            name.strip_suffix('Z').expect("fixture suffix")
        );
        assert!(matches!(
            model.social_rows().as_slice(),
            [SocialRow::Group(0)]
        ));
        key(KeyCode::Char('Z'), &mut model, &mut provider);

        for width in [0, 1, 8, 9, 10] {
            let mut narrow =
                Terminal::new(TestBackend::new(width, 1)).expect("narrow search terminal");
            narrow
                .draw(|frame| {
                    let area = frame.area();
                    draw_keybar(frame, area, &model, Palette::detect());
                })
                .expect("draw narrow search bar");
            if width == 0 {
                assert!(!buffer_text(narrow.backend().buffer()).contains('█'));
            } else {
                let (x, _) = cursor(narrow.backend().buffer());
                assert!(x < width);
                if width == 1 {
                    assert_eq!(narrow.backend().buffer()[(0, 0)].symbol(), "█");
                }
            }
            assert_eq!(model.search, name);
            assert!(matches!(
                model.social_rows().as_slice(),
                [SocialRow::Group(0)]
            ));
        }
        key(KeyCode::Esc, &mut model, &mut provider);
        assert!(!model.searching);
        assert_eq!(model.search, name);
    }

    #[test]
    fn refreshed_lists_preserve_selected_action_identity_and_open_drafts() {
        use centeral_sdk::protocol::{
            ConnectionRequestRecord, DevicePairingRequestRecord, GroupRecord,
        };

        let group = |id: &str, name: &str| GroupRecord {
            id: id.into(),
            name: name.into(),
            members: vec![],
            resources: vec![],
            created_at: 0,
        };
        let request = |id: &str| ConnectionRequestRecord {
            id: id.into(),
            public_key: "ab".repeat(32),
            incoming: true,
            message: None,
            created_at: 0,
        };
        let mut model = Model::new();
        let mut provider = Provider::new().expect("provider runtime");
        model.public_key = "cd".repeat(32);
        model.snapshot.local_public_key = model.public_key.clone();
        model.page = Page::People;
        model.search = "ab".into();
        model.snapshot.groups = vec![
            group("group-a", "ab A"),
            group("group-b", "ab B"),
            group("filtered", "not visible"),
        ];
        model.set_selection(1);

        let mut refreshed = model.snapshot.clone();
        refreshed.connection_requests.push(request("group-b"));
        model.replace_snapshot_preserving_selection(refreshed);
        // The request has the same text ID; its row kind must not steal selection.
        handle_key(
            KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        let Some(Overlay::Form(form)) = model.overlay.as_mut() else {
            panic!("the surviving group still opens its member form");
        };
        assert_eq!(form.values[0], "group-b");
        form.values[1] = "ef".repeat(32);
        form.error = Some("retry this draft".into());
        let draft = form.values.clone();
        let active = form.active;

        let mut refreshed = model.snapshot.clone();
        refreshed.groups.swap(0, 1);
        model.replace_snapshot_preserving_selection(refreshed);
        let Some(Overlay::Form(form)) = model.overlay.as_ref() else {
            panic!("refresh must not close an owned draft");
        };
        assert_eq!(form.values, draft);
        assert_eq!(form.active, active);
        assert_eq!(form.error.as_deref(), Some("retry this draft"));
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(matches!(model.overlay.as_ref(),
            Some(Overlay::Confirm { action: DeleteAction::Group(id), .. }) if id == "group-b"));
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );

        // Existing request routing must continue to resolve the same request,
        // even after a preceding request disappears.
        let mut refreshed = model.snapshot.clone();
        refreshed.connection_requests.push(request("new-request"));
        model.replace_snapshot_preserving_selection(refreshed);
        model.set_selection(1);
        let mut refreshed = model.snapshot.clone();
        refreshed.connection_requests.remove(0);
        model.replace_snapshot_preserving_selection(refreshed);
        let Some(SocialRow::Request(index)) = model.social_rows().get(model.selection()).cloned()
        else {
            panic!("the surviving request must remain selected");
        };
        assert_eq!(model.snapshot.connection_requests[index].id, "new-request");

        let device = |id: &str, name: &str| DeviceRecord {
            id: id.into(),
            name: name.into(),
            platform: "test".into(),
            added_at: 0,
            last_seen_at: 0,
            current: false,
            revoked: false,
        };
        model.set_page(Page::Account);
        let device_a = "a1".repeat(32);
        let device_b = "b2".repeat(32);
        model.snapshot.devices = vec![device(&device_a, "A"), device(&device_b, "B")];
        model.set_selection(1);
        let mut refreshed = model.snapshot.clone();
        refreshed
            .device_pairing_requests
            .push(DevicePairingRequestRecord {
                id: device_b.clone(),
                device_name: "New device".into(),
                platform: "test".into(),
                requested_at: 0,
                expires_at: 1,
            });
        model.replace_snapshot_preserving_selection(refreshed);
        handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(matches!(model.overlay.as_ref(),
            Some(Overlay::Confirm { action: DeleteAction::Device(id), .. }) if id == &device_b));
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );

        let mut reordered = model.snapshot.clone();
        reordered.devices.swap(0, 1);
        model.replace_snapshot_preserving_selection(reordered);
        handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(matches!(model.overlay.as_ref(),
            Some(Overlay::Confirm { action: DeleteAction::Device(id), .. }) if id == &device_b));
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );

        // Account replacement must not carry a matching ID across accounts.
        let prior_index = model.selection();
        let mut changed_account = model.snapshot.clone();
        changed_account.local_public_key = "12".repeat(32);
        changed_account.devices.swap(0, 1);
        model.replace_snapshot_preserving_selection(changed_account);
        assert_eq!(model.selection(), prior_index);
        handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(matches!(model.overlay.as_ref(),
            Some(Overlay::Confirm { action: DeleteAction::Device(id), .. }) if id == &device_a));
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );

        // When the selected identity is gone, keep the old bounded clamp,
        // including the empty-list case; do not leave an invalid index.
        model.set_selection(model.account_rows().len() - 1);
        let mut removed = model.snapshot.clone();
        removed.devices.clear();
        model.replace_snapshot_preserving_selection(removed);
        assert_eq!(model.selection(), 0);
        let Some(AccountRow::Pairing(index)) = model.account_rows().get(model.selection()).cloned()
        else {
            panic!("fallback must route to the remaining pairing row");
        };
        assert_eq!(model.snapshot.device_pairing_requests[index].id, device_b);
        let mut empty = model.snapshot.clone();
        empty.device_pairing_requests.clear();
        model.replace_snapshot_preserving_selection(empty);
        assert_eq!(model.selection(), 0);
        assert!(model.account_rows().is_empty());
    }

    #[test]
    fn short_form_resize_keeps_the_active_field_visible_without_changing_values() {
        fn render(terminal: &mut Terminal<TestBackend>, model: &Model, height: u16) -> Buffer {
            terminal.backend_mut().resize(80, height);
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    let _ = draw_overlay(
                        frame,
                        area,
                        model.overlay.as_ref().expect("form"),
                        Palette::detect(),
                        model,
                    );
                })
                .expect("resized form");
            terminal.backend().buffer().clone()
        }

        fn row_text(buffer: &Buffer, y: u16) -> String {
            let mut text = String::new();
            let mut x = 0;
            while x < buffer.area.width {
                let symbol = buffer[(x, y)].symbol();
                text.push_str(symbol);
                x = x.saturating_add(ratatui::buffer::CellWidth::cell_width(symbol).max(1));
            }
            text
        }

        fn cursor_row(buffer: &Buffer) -> Option<u16> {
            (0..buffer.area.height)
                .find(|y| (0..buffer.area.width).any(|x| buffer[(x, *y)].symbol() == "█"))
        }

        let mut model = Model::new();
        let mut provider = Provider::new().expect("provider runtime");
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        open_form(&mut model, FormKind::Tunnel);
        let values = vec![
            "Public 界 service".to_owned(),
            "127.0.0.1".to_owned(),
            "8022".to_owned(),
            "tcp".to_owned(),
        ];
        let labels = if let Some(Overlay::Form(form)) = &mut model.overlay {
            form.values = values.clone();
            form.labels.clone()
        } else {
            panic!("tunnel form");
        };
        let full = render(&mut terminal, &model, 24);
        for label in &labels {
            assert!(buffer_text(&full).contains(*label));
        }

        // The same terminal shrinks while the real Tab route visits every field.
        for (active, (label, value)) in labels.iter().zip(&values).enumerate() {
            let compact = render(&mut terminal, &model, 14);
            let y = cursor_row(&compact).expect("visible active field after resize");
            assert!(row_text(&compact, y - 1).contains(*label));
            assert!(row_text(&compact, y).contains(value.as_str()));
            assert!(matches!(
                model.overlay.as_ref(),
                Some(Overlay::Form(form)) if form.active == active && form.values == values
            ));
            handle_overlay_key(
                KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
        }
        handle_overlay_key(
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
            &mut model,
            &mut provider,
        );
        if let Some(Overlay::Form(form)) = &mut model.overlay {
            form.error = Some("fixture validation failure".into());
        }
        // One complete field still fits with a title and independent error row.
        for height in [14, 11, 10, 9, 24] {
            let buffer = render(&mut terminal, &model, height);
            let y = cursor_row(&buffer).expect("reverse traversal keeps Protocol visible");
            assert!(row_text(&buffer, y - 1).contains("Protocol (tcp/udp)"));
            assert!(row_text(&buffer, y).contains("tcp"));
            let error_y = (0..height)
                .find(|row| row_text(&buffer, *row).contains("fixture validation failure"))
                .expect("visible error");
            assert!(error_y > y, "error must not overwrite the active field");
        }
        assert!(matches!(
            model.overlay.as_ref(),
            Some(Overlay::Form(form)) if form.active == 3 && form.values == values
        ));
        // A single available row still exposes the input without painting outside.
        for height in 7..=8 {
            let buffer = render(&mut terminal, &model, height);
            let y = cursor_row(&buffer).expect("input survives minimal viewport");
            assert!(row_text(&buffer, y).contains("tcp"));
        }
        for height in 0..=6 {
            let buffer = render(&mut terminal, &model, height);
            assert!(cursor_row(&buffer).is_none());
        }

        open_form(&mut model, FormKind::Restore);
        let secret = "0123456789abcdef".repeat(4);
        for character in secret.chars() {
            handle_overlay_key(
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
        }
        let masked = render(&mut terminal, &model, 11);
        assert!(cursor_row(&masked).is_some());
        assert!(buffer_text(&masked).contains('•'));
        assert!(!buffer_text(&masked).contains(&secret));
        assert!(matches!(
            model.overlay.as_ref(),
            Some(Overlay::Form(form)) if form.values[0] == secret
        ));
        handle_overlay_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(model.overlay.is_none());
    }

    #[test]
    fn public_form_input_keeps_its_tail_visible_without_changing_values() {
        fn render(model: &Model, width: u16) -> Buffer {
            let mut terminal = Terminal::new(TestBackend::new(width, 24)).expect("terminal");
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    let _ = draw_overlay(
                        frame,
                        area,
                        model.overlay.as_ref().expect("form"),
                        Palette::detect(),
                        model,
                    );
                })
                .expect("render form");
            terminal.backend().buffer().clone()
        }

        fn cursor(buffer: &Buffer) -> (u16, u16) {
            (0..buffer.area.height)
                .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
                .find(|position| buffer[*position].symbol() == "█")
                .expect("active input cursor")
        }

        let mut model = Model::new();
        let mut provider = Provider::new().expect("provider runtime");
        open_form(&mut model, FormKind::Connect);
        let public_id = format!("{}cdef", "a".repeat(60));
        for character in public_id.chars() {
            handle_overlay_key(
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
        }
        for width in [80, 58] {
            model.tick = 0;
            let visible = render(&model, width);
            let (x, y) = cursor(&visible);
            for (distance, expected) in [(4, "c"), (3, "d"), (2, "e"), (1, "f")] {
                assert_eq!(visible[(x - distance, y)].symbol(), expected);
            }
            model.tick = 6;
            let blink = render(&model, width);
            assert_eq!(blink[(x, y)].symbol(), " ");
            for distance in 1..=4 {
                assert_eq!(blink[(x - distance, y)], visible[(x - distance, y)]);
            }
            handle_overlay_key(
                KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            model.tick = 0;
            let edited = render(&model, width);
            let (x, y) = cursor(&edited);
            for (distance, expected) in [(3, "c"), (2, "d"), (1, "e")] {
                assert_eq!(edited[(x - distance, y)].symbol(), expected);
            }
            handle_overlay_key(
                KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
        }
        assert!(matches!(
            model.overlay.as_ref(),
            Some(Overlay::Form(form)) if form.active == 0 && form.values[0] == public_id
        ));

        // Each expected symbol is one complete grapheme, including combining and ZWJ text.
        open_form(&mut model, FormKind::Group);
        let name = format!("{}e\u{301}界👩\u{200d}💻Z", "p".repeat(64));
        for character in name.chars() {
            handle_overlay_key(
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
        }
        for (width, expected) in [
            (7, vec![]),
            (8, vec![(1, "Z")]),
            (10, vec![(1, "Z"), (3, "👩\u{200d}💻")]),
            (12, vec![(1, "Z"), (3, "👩\u{200d}💻"), (5, "界")]),
            (
                13,
                vec![(1, "Z"), (3, "👩\u{200d}💻"), (5, "界"), (6, "e\u{301}")],
            ),
        ] {
            model.tick = 0;
            let buffer = render(&model, width);
            let (x, y) = cursor(&buffer);
            for (distance, symbol) in expected {
                assert_eq!(buffer[(x - distance, y)].symbol(), symbol);
            }
            let text = buffer_text(&buffer);
            assert_eq!(text.contains("界"), width >= 12);
            assert_eq!(text.contains("e\u{301}"), width >= 13);
        }
        for width in [0, 1, 6] {
            let buffer = render(&model, width);
            assert!(!buffer_text(&buffer).contains('█'));
        }
        assert!(matches!(
            model.overlay.as_ref(),
            Some(Overlay::Form(form)) if form.active == 0 && form.values[0] == name
        ));

        // Ratatui gives halfwidth voiced marks a cell of their own.
        open_form(&mut model, FormKind::Group);
        let halfwidth_name = format!("{}ｶﾞZ", "p".repeat(64));
        for character in halfwidth_name.chars() {
            handle_overlay_key(
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
        }
        for width in [9, 10] {
            model.tick = 0;
            let buffer = render(&model, width);
            let (x, y) = cursor(&buffer);
            assert_eq!(buffer[(x - 1, y)].symbol(), "Z");
            assert_eq!(buffer_text(&buffer).contains("ｶﾞ"), width == 10);
            if width == 10 {
                assert_eq!(buffer[(x - 3, y)].symbol(), "ｶﾞ");
            }
        }
        assert!(matches!(
            model.overlay.as_ref(),
            Some(Overlay::Form(form)) if form.active == 0 && form.values[0] == halfwidth_name
        ));

        open_form(&mut model, FormKind::Restore);
        let secret = "private-test-seed-not-for-display";
        for character in secret.chars() {
            handle_overlay_key(
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
        }
        let masked = buffer_text(&render(&model, 80));
        assert!(masked.contains('•'));
        assert!(!masked.contains(secret));
        assert!(!masked.contains("display"));
        assert!(matches!(
            model.overlay.as_ref(),
            Some(Overlay::Form(form)) if form.values[0] == secret
        ));
    }

    #[test]
    fn owned_provider_restart_waits_for_teardown_without_blocking_input() {
        fn fixture(seed: u8) -> (tempfile::TempDir, Provider, Model, PathBuf) {
            let temp = tempfile::tempdir().expect("private fixture");
            let mut provider = Provider::new().expect("runtime");
            let mut model = Model::new();
            model.public_key = account::public_key_hex(&KeyPair::from_seed([seed; 32]));
            model.base_path = temp.path().join("account");
            model.snapshot.local_public_key = model.public_key.clone();
            let endpoint = temp.path().join("provider.endpoint");
            provider.service = Some(
                provider
                    .runtime
                    .block_on(service::start_with_identity_at(
                        model.base_path.clone(),
                        None,
                        Some(model.public_key.clone()),
                        &endpoint,
                    ))
                    .expect("old scoped provider"),
            );
            model.provider_online = true;
            (temp, provider, model, endpoint)
        }

        fn wait_for_retirement_task(provider: &Provider) {
            provider.runtime.block_on(async {
                tokio::time::timeout(ATTACHMENT_TIMEOUT, async {
                    while !provider
                        .service_restart
                        .as_ref()
                        .expect("retirement")
                        .task
                        .as_ref()
                        .expect("waiter")
                        .is_finished()
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("retirement waiter completed");
            });
        }

        // Drive the actual session-return seam with accepted storage commands, including
        // an abandoned reply and a canceled retirement waiter. This proves orderly
        // completion and reopened state, not power-loss durability or terminal modes.
        for (seed, quit, retire, cancel_waiter, session_error, logout) in [
            (
                101u8,
                Some(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
                false,
                false,
                false,
                false,
            ),
            (
                102,
                Some(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
                true,
                false,
                false,
                false,
            ),
            (
                103,
                Some(KeyEvent::new(
                    KeyCode::Char('C'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                )),
                true,
                true,
                false,
                false,
            ),
            (104, None, false, false, true, false),
            (
                106,
                Some(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
                false,
                false,
                false,
                true,
            ),
            (
                107,
                Some(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
                true,
                false,
                false,
                true,
            ),
            (
                108,
                Some(KeyEvent::new(
                    KeyCode::Char('C'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                )),
                true,
                true,
                false,
                true,
            ),
            (109, None, false, false, true, true),
        ] {
            let (_temp, mut provider, mut model, endpoint) = fixture(seed);
            let base = model.base_path.clone();
            let account = model.public_key.clone();
            let files = _temp.path().join("accepted-files");
            let worker = provider.service.as_ref().unwrap().backends_for_tui_test();
            let (resume, stop, completion) = provider
                .runtime
                .block_on(worker.pause_accepted_files_for_tui_test(files.clone()));
            let completed_after = completion.clone();
            if retire {
                assert!(provider.request_service_restart_with(
                    &mut model,
                    None,
                    |old| async move {
                        old.shutdown().await;
                    }
                ));
                // A changed UI attachment flag cannot relinquish an owned retirement.
                provider.external = true;
                if cancel_waiter {
                    provider
                        .service_restart
                        .as_ref()
                        .unwrap()
                        .task
                        .as_ref()
                        .unwrap()
                        .abort();
                }
            }
            let (mut provider, mut model, result) = std::thread::scope(move |scope| {
                // This local must drop before scope joins its child on any assertion
                // failure. Sender Drop releases the existing TestPause receiver.
                let paused_actor_release = resume;
                let (session_returned, observed_session) = std::sync::mpsc::channel();
                let (finished, observed_finish) = std::sync::mpsc::channel();
                let owner = scope.spawn(move || {
                    let result = provider.run_session(|provider| {
                        if logout {
                            let old_waiter = provider
                                .service_restart
                                .as_ref()
                                .and_then(|restart| restart.task.as_ref().map(|task| task.id()));
                            provider.finish_logout(&mut model);
                            assert!(model.public_key.is_empty());
                            assert!(!model.provider_online && !model.dht_online);
                            assert!(provider.service.is_none() && !provider.external);
                            let restart = provider
                                .service_restart
                                .as_ref()
                                .expect("successful logout retains owned cleanup");
                            assert!(restart.cancelled && restart.swarm.is_none());
                            let waiter = restart.task.as_ref().expect("owned cleanup waiter").id();
                            if let Some(previous) = old_waiter {
                                assert_eq!(waiter, previous, "logout retains the same retirement");
                            }
                            assert!(
                                model
                                    .toast
                                    .as_ref()
                                    .is_some_and(|(text, _, error)| { text == "Done" && !*error })
                            );
                            // Welcome remains responsive while cleanup is pending.
                            // Ctrl+R keeps a live waiter; retry cannot start a replacement.
                            handle_key(
                                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
                                &mut model,
                                provider,
                            );
                            provider.retry_runtime(&mut model);
                            assert_eq!(
                                provider
                                    .service_restart
                                    .as_ref()
                                    .unwrap()
                                    .task
                                    .as_ref()
                                    .unwrap()
                                    .id(),
                                waiter
                            );
                        }
                        if logout {
                            let replacement_key = KeyPair::from_seed([seed.wrapping_add(16); 32]);
                            assert_eq!(
                                provider.prepare_account_start(&mut model, &replacement_key),
                                Err("Account selected · waiting for previous Provider cleanup"
                                    .into())
                            );
                            assert_eq!(model.public_key, account::public_key_hex(&replacement_key));
                            assert!(
                                provider.service.is_none() && provider.service_restart.is_some()
                            );
                        }
                        if let Some(key) = quit {
                            handle_key(key, &mut model, provider);
                            assert!(model.should_quit);
                        }
                        session_returned.send(()).expect("observe session callback");
                        if session_error {
                            Err("synthetic terminal-session error")
                        } else {
                            Ok("session finished")
                        }
                    });
                    let _ = finished.send(());
                    (provider, model, result)
                });
                observed_session
                    .recv_timeout(ATTACHMENT_TIMEOUT)
                    .expect("session callback ran");
                // Observe real shutdown admission, not elapsed sleep, before asserting
                // that the TUI owner is still waiting on the paused accepted mutations.
                let deadline = std::time::Instant::now() + ATTACHMENT_TIMEOUT;
                while !*stop.borrow() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "owned storage shutdown was not requested"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert!(
                    completion.borrow().is_none(),
                    "paused worker has not completed"
                );
                assert!(matches!(
                    observed_finish.recv_timeout(Duration::from_millis(20)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ));
                paused_actor_release
                    .send(())
                    .expect("release accepted mutations");
                observed_finish
                    .recv_timeout(ATTACHMENT_TIMEOUT)
                    .expect("session owner completed after release");
                owner.join().expect("session owner did not panic")
            });
            assert_eq!(
                result,
                if session_error {
                    Err(SessionExitError {
                        primary: Some("synthetic terminal-session error"),
                        failures: Vec::new(),
                    })
                } else {
                    Ok("session finished")
                }
            );
            assert!(provider.service.is_none() && provider.service_restart.is_none());
            assert!(completed_after.borrow().as_ref().is_some_and(Result::is_ok));
            assert!(
                !endpoint.exists(),
                "owned endpoint removed before session return"
            );
            let reopened = crate::backend::BackendWorker::start().expect("reopen retired storage");
            provider.runtime.block_on(async {
                assert!(matches!(
                    reopened.file(files.clone(), crate::backend::FileOperation::Get("keep".into())).await.unwrap(),
                    crate::backend::FileResult::Value(Some(bytes)) if bytes == b"accepted"
                ));
                assert!(matches!(
                    reopened.file(files, crate::backend::FileOperation::Get("remove".into())).await.unwrap(),
                    crate::backend::FileResult::Value(None)
                ));
                reopened.shutdown().await.expect("close reopened worker");
            });
            let (base, account) = if logout {
                model.should_quit = false;
                let replacement_key = KeyPair::from_seed([seed.wrapping_add(16); 32]);
                provider
                    .prepare_account_start(&mut model, &replacement_key)
                    .expect("replacement startup admitted after actual teardown");
                assert_eq!(model.public_key, account::public_key_hex(&replacement_key));
                assert!(provider.service_restart.is_none());
                (
                    _temp.path().join("replacement-account"),
                    model.public_key.clone(),
                )
            } else {
                (base, account)
            };
            let replacement = provider
                .runtime
                .block_on(service::start_with_identity_at(
                    base,
                    None,
                    Some(account),
                    &endpoint,
                ))
                .expect("same endpoint can be acquired after orderly exit");
            assert!(endpoint.exists());
            provider.runtime.block_on(replacement.shutdown());
            assert!(!endpoint.exists());
            drop(worker);
        }

        // An external-only attachment owns no ServiceRuntime and must leave that
        // independent service alive when the TUI session returns.
        let (_temp, mut provider, mut model, endpoint) = fixture(105);
        let external_owner = provider.service.take().unwrap();
        provider.external = true;
        assert_eq!(
            provider.run_session(|provider| {
                handle_key(
                    KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
                    &mut model,
                    provider,
                );
                assert!(model.should_quit);
                Ok::<_, &'static str>("external session finished")
            }),
            Ok("external session finished")
        );
        assert!(
            endpoint.exists(),
            "external-only exit must not stop another owner"
        );
        provider
            .runtime
            .block_on(external_owner.backends_for_tui_test().file(
                _temp.path().join("external-files"),
                crate::backend::FileOperation::Put(
                    "alive".into(),
                    Arc::new(b"still running".to_vec()),
                ),
            ))
            .expect("external Provider still accepts storage work");
        provider.runtime.block_on(external_owner.shutdown());
        assert!(!endpoint.exists());

        // Successful logout also leaves an independently owned Provider alive.
        let (_temp, mut provider, mut model, endpoint) = fixture(110);
        let external_owner = provider.service.take().unwrap();
        provider.external = true;
        provider.finish_logout(&mut model);
        assert!(model.public_key.is_empty() && provider.service_restart.is_none());
        assert_eq!(
            provider.run_session(|provider| {
                handle_key(
                    KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
                    &mut model,
                    provider,
                );
                assert!(model.should_quit);
                Ok::<_, &'static str>("external session finished")
            }),
            Ok("external session finished")
        );
        assert!(
            endpoint.exists(),
            "external-only exit must not stop another owner"
        );
        provider
            .runtime
            .block_on(external_owner.backends_for_tui_test().file(
                _temp.path().join("external-files"),
                crate::backend::FileOperation::Put(
                    "alive".into(),
                    Arc::new(b"still running".to_vec()),
                ),
            ))
            .expect("external Provider still accepts storage work");
        provider.runtime.block_on(external_owner.shutdown());
        assert!(!endpoint.exists());

        // The real old runtime owns the endpoint. Its actual shutdown is gated;
        // neither cancellation of a waiter nor a test flag can release the lock.
        let (_temp, mut provider, mut model, endpoint) = fixture(91);
        let account = model.public_key.clone();
        let base = model.base_path.clone();
        let old_clone = provider.service.as_ref().unwrap().clone();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        assert!(
            provider.request_service_restart_with(&mut model, None, move |old| async move {
                released.await.expect("release old shutdown");
                old.shutdown().await;
            })
        );
        let pending = provider
            .service_restart
            .as_ref()
            .unwrap()
            .task
            .as_ref()
            .unwrap()
            .id();
        assert!(endpoint.exists());
        assert!(!model.provider_online && !model.dht_online);
        for _ in 0..2 {
            provider.poll_service_restart_with(
                &mut model,
                || panic!("a pending barrier must not load account credentials"),
                |_, _, _| async {
                    panic!("a pending barrier must not start replacement or fallback")
                },
            );
            assert!(
                provider
                    .request_runtime_start(&mut model, "Duplicate startup", async {
                        panic!("retirement ownership excludes startup admission");
                    })
                    .is_err()
            );
            handle_key(
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
                &mut model,
                &mut provider,
            );
            assert!(
                !provider.request_service_restart_with(&mut model, None, |_| async {
                    panic!("duplicate retry must not start a second waiter");
                })
            );
            assert_eq!(
                provider
                    .service_restart
                    .as_ref()
                    .unwrap()
                    .task
                    .as_ref()
                    .unwrap()
                    .id(),
                pending
            );
        }
        handle_key(
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert_eq!(model.page, Page::Apps);
        let mut terminal = Terminal::new(TestBackend::new(32, 24)).expect("terminal");
        terminal
            .draw(|frame| draw(frame, &mut model, false))
            .expect("draw while shutdown is pending");
        assert!(endpoint.exists());
        release.send(()).expect("release");
        wait_for_retirement_task(&provider);
        let loads = std::cell::Cell::new(0);
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker_starts = starts.clone();
        let worker_endpoint = endpoint.clone();
        provider.poll_service_restart_with(
            &mut model,
            || {
                loads.set(loads.get() + 1);
                Ok(Some(KeyPair::from_seed([91; 32])))
            },
            move |path, expected, network| {
                let number = worker_starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let endpoint = worker_endpoint.clone();
                assert!(
                    !endpoint.exists(),
                    "old endpoint removed before either start"
                );
                assert_eq!(path, base);
                assert_eq!(expected, account);
                assert!(network.is_none(), "no real peer network in this fixture");
                async move {
                    if number == 1 {
                        Err("controlled replacement failure".into())
                    } else {
                        assert_eq!(number, 2, "exactly one local fallback");
                        service::start_with_identity_at(path, None, Some(expected), endpoint).await
                    }
                }
            },
        );
        assert_eq!(loads.get(), 1);
        assert!(provider.operation.is_some() && model.operation_pending);
        wait_for_operation_task(&provider);
        provider.poll_operation_with_startup(
            &mut model,
            |_, _| panic!("runtime adoption is not a mutation refresh"),
            || Ok(Some(KeyPair::from_seed([91; 32]))),
            |_, _, _, _| panic!("runtime adoption must not repeat Ping"),
        );
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(provider.service_restart.is_none());
        assert!(provider.service.is_some() && model.provider_online && !model.dht_online);
        // Successful binding at the same endpoint also proves release of its old
        // nonblocking exclusive lock, even though another runtime clone survived.
        assert!(endpoint.exists());
        for _ in 0..2 {
            provider.poll_service_restart_with(
                &mut model,
                || panic!("completed retirement must not reload"),
                |_, _, _| async { panic!("completed retirement must not replay a start") },
            );
        }
        provider
            .runtime
            .block_on(provider.service.take().unwrap().shutdown());
        assert!(!endpoint.exists());
        drop(old_clone);

        // Canceling the restart intent does not abort teardown. Matching the same
        // account again must not revive the canceled intent; quitting stays live.
        for quit in [
            None,
            Some(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
            Some(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(KeyEvent::new(
                KeyCode::Char('C'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            )),
        ] {
            let (_temp, mut provider, mut model, endpoint) =
                fixture(if quit.is_some() { 93 } else { 92 });
            let account = model.public_key.clone();
            let (release, released) = tokio::sync::oneshot::channel::<()>();
            assert!(provider.request_service_restart_with(
                &mut model,
                None,
                move |old| async move {
                    released.await.expect("release canceled retirement");
                    old.shutdown().await;
                }
            ));
            if let Some(key) = quit {
                let pending = provider
                    .service_restart
                    .as_ref()
                    .unwrap()
                    .task
                    .as_ref()
                    .unwrap()
                    .id();
                handle_key_with_create(key, &mut model, &mut provider, |_, _| {
                    panic!("quit must not create an account");
                });
                assert!(model.should_quit);
                let retained = provider.service_restart.as_ref().expect("owned retirement");
                assert_eq!(retained.task.as_ref().unwrap().id(), pending);
                assert!(!retained.cancelled, "the run loop owns cancellation");
            } else {
                provider.cancel_service_restart();
                model.public_key.clear();
                model.public_key = account.clone();
            }
            provider.poll_service_restart_with(
                &mut model,
                || panic!("pending canceled retirement must not load"),
                |_, _, _| async { panic!("pending canceled retirement must not start") },
            );
            assert!(provider.service_restart.is_some());
            assert!(
                endpoint.exists(),
                "intent cancellation is not a shutdown barrier"
            );
            release.send(()).expect("release");
            wait_for_retirement_task(&provider);
            provider.poll_service_restart_with(
                &mut model,
                || panic!("canceled intent must not reload even for the same account"),
                |_, _, _| async { panic!("canceled or quitting intent must not restart") },
            );
            assert!(provider.service_restart.is_none() && provider.service.is_none());
            assert_eq!(model.public_key, account);
            assert!(!endpoint.exists());
        }

        // A failed waiter is not evidence of teardown. Retain the old runtime;
        // only explicit Ctrl+R resumes cleanup, including after logout.
        let (_temp, mut provider, mut model, endpoint) = fixture(94);
        assert!(
            provider.request_service_restart_with(&mut model, None, |_old| async {
                std::future::pending::<()>().await;
            })
        );
        let waiter = provider
            .service_restart
            .as_ref()
            .unwrap()
            .task
            .as_ref()
            .unwrap();
        let first_waiter = waiter.id();
        waiter.abort();
        wait_for_retirement_task(&provider);
        for _ in 0..2 {
            provider.poll_service_restart_with(
                &mut model,
                || panic!("failed waiter must not admit a credential load"),
                |_, _, _| async { panic!("failed waiter must not admit a start") },
            );
            provider.retry_runtime(&mut model);
            assert!(provider.service_restart.as_ref().unwrap().task.is_none());
            assert!(
                endpoint.exists(),
                "the old runtime must remain owned after waiter failure"
            );
        }
        provider.cancel_service_restart();
        model.public_key.clear();
        handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            &mut model,
            &mut provider,
        );
        assert_ne!(
            provider
                .service_restart
                .as_ref()
                .unwrap()
                .task
                .as_ref()
                .unwrap()
                .id(),
            first_waiter
        );
        wait_for_retirement_task(&provider);
        provider.poll_service_restart_with(
            &mut model,
            || panic!("cleanup after logout must not load credentials"),
            |_, _, _| async { panic!("cleanup after logout must not restart") },
        );
        assert!(provider.service_restart.is_none() && provider.service.is_none());
        assert!(model.public_key.is_empty());
        assert!(!endpoint.exists());

        // Account data is reloaded after teardown; a different saved key cannot
        // start either replacement even though the displayed identity is unchanged.
        let (_temp, mut provider, mut model, endpoint) = fixture(95);
        let account = model.public_key.clone();
        let base = model.base_path.clone();
        assert!(
            provider.request_service_restart_with(&mut model, None, |old| async move {
                old.shutdown().await;
            })
        );
        wait_for_retirement_task(&provider);
        let loads = std::cell::Cell::new(0);
        provider.poll_service_restart_with(
            &mut model,
            || {
                loads.set(loads.get() + 1);
                Ok(Some(KeyPair::from_seed([96; 32])))
            },
            |_, _, _| async {
                panic!("a changed saved credential must not start replacement or fallback")
            },
        );
        assert_eq!(loads.get(), 1);
        assert!(provider.service_restart.is_none() && provider.service.is_none());
        assert_eq!(model.public_key, account);
        assert_eq!(model.base_path, base);
        assert!(!model.provider_online && !model.dht_online);
        assert!(!endpoint.exists());
    }

    fn attachment_model() -> Model {
        let mut model = Model::new();
        model.public_key = "ab".repeat(32);
        model.base_path = PathBuf::from("owned-test-account");
        model.snapshot.local_public_key = model.public_key.clone();
        model.snapshot.devices.push(DeviceRecord {
            id: "cd".repeat(32),
            name: "This device".into(),
            platform: "test".into(),
            added_at: 0,
            last_seen_at: 0,
            current: true,
            revoked: false,
        });
        model
    }

    fn finish_attachment_probe(provider: &mut Provider, model: &mut Model) {
        provider.runtime.block_on(async {
            tokio::time::timeout(
                ATTACHMENT_TIMEOUT,
                &mut provider
                    .attachment_probe
                    .as_mut()
                    .expect("pending probe")
                    .task,
            )
            .await
            .expect("probe completed")
            .expect("probe task");
        });
        provider.poll_attachment_probe(model);
    }

    fn wait_for_external_invite(provider: &mut Provider) {
        provider.runtime.block_on(async {
            tokio::time::timeout(
                ATTACHMENT_TIMEOUT,
                &mut provider
                    .invite_request
                    .as_mut()
                    .expect("pending invite")
                    .task,
            )
            .await
            .expect("invite task completed")
            .expect("invite task");
        });
    }

    #[test]
    fn external_attachment_failure_retry_keeps_input_live_and_ownership_external() {
        let mut provider = Provider::new().expect("runtime");
        let mut model = attachment_model();
        provider.external = true;
        provider.verified_attachment = AttachmentIdentity::from_model(&model);
        model.provider_online = true;
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        provider.request_attachment_probe(&mut model, move |_| async move {
            rx.await.expect("controlled result")
        });
        let pending = provider
            .attachment_probe
            .as_ref()
            .expect("pending")
            .task
            .id();
        handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            &mut model,
            &mut provider,
        );
        provider.request_attachment_probe(&mut model, |_| async {
            panic!("only one probe may be in flight");
        });
        assert_eq!(
            provider.attachment_probe.as_ref().unwrap().task.id(),
            pending
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert_eq!(model.page, Page::Apps);
        let mut terminal = Terminal::new(TestBackend::new(120, 36)).expect("terminal");
        terminal
            .draw(|frame| draw(frame, &mut model, false))
            .expect("draw while pending");
        assert!(provider.service.is_none() && provider.swarm.is_none());

        tx.send(Err("owned test provider stopped".into()))
            .expect("deliver");
        finish_attachment_probe(&mut provider, &mut model);
        assert!(!model.provider_online && !model.dht_online);
        assert_eq!(model.connected_paths, 0);
        assert!(provider.external && provider.service.is_none() && provider.swarm.is_none());
        model.set_page(Page::Overview);
        terminal
            .draw(|frame| draw(frame, &mut model, false))
            .expect("draw failure");
        assert!(buffer_text(terminal.backend().buffer()).contains("Unavailable"));
        assert!(
            model
                .toast
                .as_ref()
                .is_some_and(|(text, _, error)| *error && text.contains("provider stopped"))
        );

        provider.request_attachment_probe(&mut model, |expected| async move {
            assert_eq!(expected.account, "ab".repeat(32));
            assert_eq!(expected.device, "cd".repeat(32));
            Ok(())
        });
        finish_attachment_probe(&mut provider, &mut model);
        assert!(model.provider_online && !model.dht_online);
        assert!(provider.external && provider.service.is_none() && provider.swarm.is_none());
        terminal
            .draw(|frame| draw(frame, &mut model, false))
            .expect("draw recovery");
        assert!(buffer_text(terminal.backend().buffer()).contains("Attached"));

        model.set_page(Page::Account);
        let expected = AttachmentIdentity::from_model(&model).expect("verified identity");
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<String, String>>();
        create_invite_with(&mut model, &mut provider, move |actual| async move {
            assert_eq!(actual, expected);
            rx.await.expect("controlled invite")
        });
        let pending = provider
            .invite_request
            .as_ref()
            .expect("pending invite")
            .task
            .id();
        // The real Account N action reuses the pending request instead of
        // dispatching its real SDK closure, and rendering/input stay live.
        handle_key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert_eq!(provider.invite_request.as_ref().unwrap().task.id(), pending);
        terminal
            .draw(|frame| draw(frame, &mut model, false))
            .expect("draw pending invite");
        assert!(buffer_text(terminal.backend().buffer()).contains("Creating invite..."));
        model.search = "ab".repeat(32);
        for (width, height) in [(58, 22), (32, 24)] {
            let mut compact =
                Terminal::new(TestBackend::new(width, height)).expect("compact terminal");
            compact
                .draw(|frame| draw(frame, &mut model, false))
                .expect("draw pending after retained search");
            let text = buffer_text(compact.backend().buffer());
            assert!(text.contains("Creating invite..."));
            assert!(text.contains("Esc stop waiting · q quit"));
        }
        model.search.clear();
        assert!(model.invite_pending && model.overlay.is_none() && !model.dht_online);
        handle_key(
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert_eq!(model.page, Page::Apps);
        provider.poll_external_invite(&mut model);
        assert!(
            provider.invite_request.is_none() && !model.invite_pending && model.overlay.is_none()
        );
        let _ = tx.send(Ok("superseded-test-invite".into()));

        model.set_page(Page::Account);
        provider.request_external_invite(&mut model, |_| async { Ok("owned-test-invite".into()) });
        wait_for_external_invite(&mut provider);
        provider.poll_external_invite(&mut model);
        assert!(
            matches!(model.overlay.as_ref(), Some(Overlay::Invite(value, _)) if value == "owned-test-invite")
        );
        assert!(model.provider_online && !model.dht_online && !model.invite_pending);
        assert!(provider.external && provider.service.is_none() && provider.swarm.is_none());
        model.overlay = None;
        provider.request_external_invite(&mut model, |_| async {
            Err("Provider rejected invite: peer networking is offline".into())
        });
        wait_for_external_invite(&mut provider);
        provider.poll_external_invite(&mut model);
        assert!(model.overlay.is_none());
        assert!(model.toast.as_ref().is_some_and(|(text, _, error)| *error
            && text == "Provider rejected invite: peer networking is offline"));

        // A completed result must not replace a newer identity, ownership,
        // page or form, even if that change happens before the next poll.
        for changed in 0..10 {
            model = attachment_model();
            model.set_page(Page::Account);
            model.provider_online = true;
            provider.external = true;
            provider.verified_attachment = AttachmentIdentity::from_model(&model);
            provider
                .request_external_invite(&mut model, |_| async { Ok("stale-test-invite".into()) });
            wait_for_external_invite(&mut provider);
            match changed {
                0 => {
                    model.public_key = "01".repeat(32);
                    model.snapshot.local_public_key = model.public_key.clone();
                }
                1 => model.snapshot.devices[0].id = "ef".repeat(32),
                2 => model.base_path = PathBuf::from("newer-owned-account"),
                3 => provider.verified_attachment = None,
                4 => provider.external = false,
                5 => model.set_page(Page::Apps),
                6 => open_form(&mut model, FormKind::Group),
                7 => model.should_quit = true,
                8 => provider.reset_external_attachment(),
                9 => model.searching = true,
                _ => unreachable!(),
            }
            provider.poll_external_invite(&mut model);
            assert!(provider.invite_request.is_none() && !model.invite_pending);
            if changed == 6 {
                assert!(matches!(model.overlay, Some(Overlay::Form(_))));
            } else {
                assert!(model.overlay.is_none());
            }
        }

        // Esc, quit, and account reset abort only the owned wait. Observe the
        // actual future being dropped; no backend rollback is claimed.
        for action in 0..3 {
            model = attachment_model();
            model.set_page(Page::Account);
            model.provider_online = true;
            provider.external = true;
            provider.verified_attachment = AttachmentIdentity::from_model(&model);
            let (started, started_rx) = tokio::sync::oneshot::channel();
            let (canceled, canceled_rx) = tokio::sync::oneshot::channel();
            struct OnDrop(Option<tokio::sync::oneshot::Sender<()>>);
            impl Drop for OnDrop {
                fn drop(&mut self) {
                    let _ = self.0.take().unwrap().send(());
                }
            }
            provider.request_external_invite(&mut model, move |_| async move {
                let _guard = OnDrop(Some(canceled));
                let _ = started.send(());
                std::future::pending::<Result<String, String>>().await
            });
            provider
                .runtime
                .block_on(started_rx)
                .expect("invite started");
            match action {
                0 => handle_key(
                    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                ),
                1 => handle_key(
                    KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                ),
                2 => provider.reset_external_attachment(),
                _ => unreachable!(),
            }
            provider.poll_external_invite(&mut model);
            provider.runtime.block_on(async {
                tokio::time::timeout(ATTACHMENT_TIMEOUT, canceled_rx)
                    .await
                    .expect("abort completed")
                    .expect("invite future dropped");
            });
            assert!(
                provider.invite_request.is_none()
                    && !model.invite_pending
                    && model.overlay.is_none()
            );
            if action == 0 {
                assert!(model.toast.as_ref().is_some_and(|(text, _, error)| !*error
                    && text == "Stopped waiting\nProvider may still\ncreate an invite"));
                let mut compact = Terminal::new(TestBackend::new(32, 24)).expect("compact toast");
                compact
                    .draw(|frame| draw(frame, &mut model, false))
                    .expect("draw stopped wait");
                let buffer = compact.backend().buffer();
                for (y, expected) in
                    (18..21).zip(["Stopped waiting", "Provider may still", "create an invite"])
                {
                    let row = (4..28).map(|x| buffer[(x, y)].symbol()).collect::<String>();
                    assert_eq!(row.trim_end(), expected);
                }
                // An active toast must also survive an ordinary resize into a
                // frame smaller than its usual width or three content rows.
                for (width, height) in [
                    (1, 1),
                    (4, 2),
                    (5, 1),
                    (20, 1),
                    (27, 2),
                    (27, 3),
                    (32, 1),
                    (58, 2),
                    (58, 22),
                ] {
                    let mut resized =
                        Terminal::new(TestBackend::new(width, height)).expect("resized toast");
                    resized
                        .draw(|frame| draw(frame, &mut model, false))
                        .expect("draw toast after resize");
                    if width >= 20 {
                        let buffer = resized.backend().buffer();
                        let first_row = height.saturating_sub(6);
                        for (row_index, expected) in
                            ["Stopped waiting", "Provider may still", "create an invite"]
                                .into_iter()
                                .take(height.min(3) as usize)
                                .enumerate()
                        {
                            let row = (4..width - 4)
                                .map(|x| buffer[(x, first_row + row_index as u16)].symbol())
                                .collect::<String>();
                            let clipped = expected
                                .chars()
                                .take((width - 8) as usize)
                                .collect::<String>();
                            assert_eq!(
                                row.trim_end(),
                                clipped,
                                "toast content at {width}x{height}, row {row_index}"
                            );
                        }
                    }
                }
            } else if action == 1 {
                assert!(model.should_quit);
            }
        }

        model = attachment_model();
        model.set_page(Page::Account);
        model.provider_online = true;
        model.dht_online = true;
        provider.external = true;
        provider.verified_attachment = None;
        provider.request_external_invite(&mut model, |_| async {
            panic!("unverified identity must not dispatch")
        });
        assert!(provider.invite_request.is_none() && model.overlay.is_none());
        provider.verified_attachment = AttachmentIdentity::from_model(&model);
        model.snapshot.devices[0].revoked = true;
        provider.request_external_invite(&mut model, |_| async {
            panic!("revoked identity must not dispatch")
        });
        assert!(provider.invite_request.is_none() && model.overlay.is_none());
        provider.external = false;
        model.dht_online = false;
        create_invite(&mut model, &mut provider);
        assert!(provider.invite_request.is_none() && model.overlay.is_none());
        assert!(model.toast.as_ref().is_some_and(|(text, _, error)| *error
            && text == "Peer networking must be online before creating a device invite"));
    }

    #[test]
    fn external_attachment_rejects_wrong_identity_and_discards_stale_or_canceled_probes() {
        let mut model = attachment_model();
        let expected = AttachmentIdentity::from_model(&model).expect("local identity");
        assert!(expected.matches_provider(&model.public_key, &model.snapshot.devices));
        assert!(!expected.matches_provider(&"ef".repeat(32), &model.snapshot.devices));
        let mut devices = model.snapshot.devices.clone();
        devices[0].id = "ef".repeat(32);
        assert!(!expected.matches_provider(&model.public_key, &devices));
        devices = model.snapshot.devices.clone();
        devices[0].revoked = true;
        assert!(!expected.matches_provider(&model.public_key, &devices));
        devices = model.snapshot.devices.clone();
        devices.push(devices[0].clone());
        assert!(!expected.matches_provider(&model.public_key, &devices));

        let mut provider = Provider::new().expect("runtime");
        provider.external = true;
        for changed in 0..5 {
            model = attachment_model();
            provider.verified_attachment = AttachmentIdentity::from_model(&model);
            model.provider_online = true;
            provider.request_attachment_probe(&mut model, |_| async { Ok(()) });
            provider
                .runtime
                .block_on(&mut provider.attachment_probe.as_mut().unwrap().task)
                .expect("completed");
            match changed {
                0 => model.public_key = "ef".repeat(32),
                1 => model.base_path = PathBuf::from("a-new-account-location"),
                2 => model.snapshot.devices[0].id = "ef".repeat(32),
                3 => provider.external = false,
                _ => {
                    model.snapshot.devices[0].id = "ef".repeat(32);
                    provider.verified_attachment = AttachmentIdentity::from_model(&model);
                }
            }
            model.notice("newer state", false);
            provider.poll_attachment_probe(&mut model);
            assert_eq!(model.provider_online, changed >= 3);
            assert!(
                model
                    .toast
                    .as_ref()
                    .is_some_and(|(text, _, _)| text == "newer state")
            );
            assert!(provider.attachment_probe.is_none());
            provider.external = true;
        }

        // A successful observation must also expire when local identity changes
        // between probes, and remain unavailable while its replacement is pending.
        model = attachment_model();
        provider.verified_attachment = AttachmentIdentity::from_model(&model);
        model.provider_online = true;
        model.snapshot.devices[0].id = "ef".repeat(32);
        provider.poll_attachment_probe(&mut model);
        assert!(!model.provider_online && provider.verified_attachment.is_none());
        assert!(provider.attachment_probe.is_none());
        let (tx, rx) = tokio::sync::oneshot::channel();
        provider.request_attachment_probe(&mut model, move |expected| async move {
            assert_eq!(expected.device, "ef".repeat(32));
            rx.await.expect("replacement probe")
        });
        handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            &mut model,
            &mut provider,
        );
        assert!(!model.provider_online);
        tx.send(Ok(())).expect("replacement identity verified");
        finish_attachment_probe(&mut provider, &mut model);
        assert!(model.provider_online);
        assert_eq!(
            provider.verified_attachment,
            AttachmentIdentity::from_model(&model)
        );

        model = attachment_model();
        provider.reset_external_attachment();
        provider.external = true;
        let (started, started_rx) = tokio::sync::oneshot::channel();
        let (canceled, canceled_rx) = tokio::sync::oneshot::channel();
        struct OnDrop(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                let _ = self.0.take().unwrap().send(());
            }
        }
        provider.request_attachment_probe(&mut model, move |_| async move {
            let _guard = OnDrop(Some(canceled));
            let _ = started.send(());
            std::future::pending::<Result<(), String>>().await
        });
        provider
            .runtime
            .block_on(started_rx)
            .expect("probe started");
        provider.reset_external_attachment();
        provider.runtime.block_on(async {
            tokio::time::timeout(ATTACHMENT_TIMEOUT, canceled_rx)
                .await
                .expect("abort completed")
                .expect("future dropped");
        });
        assert!(!provider.external && provider.attachment_probe.is_none());
        provider.poll_attachment_probe(&mut model);
        assert!(!model.provider_online && provider.service.is_none() && provider.swarm.is_none());

        model.snapshot.devices.clear();
        provider.external = true;
        provider.request_attachment_probe(&mut model, |_| async {
            panic!("missing expected identity must not probe")
        });
        assert!(provider.attachment_probe.is_none() && !model.provider_online);
    }

    #[test]
    fn pending_pairing_serializes_account_changes_until_completion() {
        let mut provider = Provider::new().expect("runtime");
        let mut model = Model::new();
        model.account_open_retry_available = true;
        let (sender, receiver) = std::sync::mpsc::channel();
        provider.pairing_rx = Some(receiver);
        let mutations = std::cell::Cell::new(0);

        // The production mutation gate must not invoke credential code while
        // the retained pairing worker can still publish its enrollment.
        for _ in 0..3 {
            let result: Result<(), String> = provider.account_change(|| {
                mutations.set(mutations.get() + 1);
                Ok(())
            });
            assert_eq!(result, Err(PAIRING_IN_PROGRESS.into()));
        }
        assert_eq!(mutations.get(), 0);
        for key in [
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        ] {
            handle_key(key, &mut model, &mut provider);
            assert!(model.public_key.is_empty() && model.overlay.is_none());
            assert!(provider.pairing_rx.is_some());
            assert!(
                model
                    .toast
                    .as_ref()
                    .is_some_and(|(text, _, error)| { text == PAIRING_IN_PROGRESS && !*error })
            );
        }
        assert!(provider.pairing_rx.is_some());
        assert!(provider.poll_pairing().is_none());
        assert_eq!(
            provider.start_pairing(String::new(), String::new()),
            Err(PAIRING_IN_PROGRESS.into())
        );

        model.toast = None;
        let mut terminal = Terminal::new(TestBackend::new(50, 18)).expect("terminal");
        terminal
            .draw(|frame| draw(frame, &mut model, provider.pairing_rx.is_some()))
            .expect("pending view");
        let visible = buffer_text(terminal.backend().buffer());
        assert!(visible.contains("Waiting for device approval"));
        assert!(visible.contains("Account changes are paused"));
        assert!(visible.contains("q quit"));
        for unavailable in [
            "Create account",
            "Restore with recovery key",
            "Join existing account",
            "Retry opening account",
        ] {
            assert!(!visible.contains(unavailable));
        }

        handle_key(
            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(matches!(model.overlay, Some(Overlay::Help(_))));
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(model.overlay.is_none() && provider.pairing_rx.is_some());
        handle_key(
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(model.should_quit && provider.pairing_rx.is_some());

        // Quit intent does not detach a still-persisting worker. The normal
        // receiver path can still deliver exactly its original completion.
        let keypair = KeyPair::from_seed([87; 32]);
        let public_key = keypair.public_key;
        sender.send(Ok(keypair)).expect("retained receiver");
        assert_eq!(
            provider.poll_pairing().unwrap().unwrap().public_key,
            public_key
        );
        assert!(provider.pairing_rx.is_none());
        assert!(provider.poll_pairing().is_none());
        model.should_quit = false;
        let result = provider.account_change(|| {
            mutations.set(mutations.get() + 1);
            Ok(())
        });
        assert_eq!(result, Ok(()));
        assert_eq!(mutations.get(), 1);
        terminal
            .draw(|frame| draw(frame, &mut model, provider.pairing_rx.is_some()))
            .expect("completed view");
        let visible = buffer_text(terminal.backend().buffer());
        assert!(
            visible.contains("Create account") && visible.contains("Restore with recovery key")
        );

        // Failure also releases the operation only when the result is taken.
        let (sender, receiver) = std::sync::mpsc::channel();
        provider.pairing_rx = Some(receiver);
        sender.send(Err("approval denied".into())).unwrap();
        assert!(provider.account_change(|| Ok(())).is_err());
        assert!(matches!(provider.poll_pairing(), Some(Err(error)) if error == "approval denied"));
        assert!(provider.pairing_rx.is_none());
        assert!(provider.account_change(|| Ok(())).is_ok());
    }

    #[test]
    fn invalid_onboarding_forms_preserve_only_existing_account_retry() {
        for (open, input) in [('r', ""), ('r', "not a seed"), ('r', "abcd"), ('j', "")] {
            for existing_retry in [false, true] {
                let mut provider = Provider::new().expect("runtime");
                let mut model = Model::new();
                if existing_retry {
                    model.account_open_failed("Account open failed");
                    model.toast = None;
                }
                handle_key(
                    KeyEvent::new(KeyCode::Char(open), KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                for character in input.chars() {
                    handle_key(
                        KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                        &mut model,
                        &mut provider,
                    );
                }
                handle_key(
                    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(matches!(
                    &model.overlay,
                    Some(Overlay::Form(form)) if form.error.is_some() && !form.pending && !form.restore_saved
                ));
                assert_eq!(model.account_open_retry_available, existing_retry);
                assert!(model.public_key.is_empty());
                assert!(provider.service.is_none());
                assert!(provider.operation.is_none() && provider.pairing_rx.is_none());
                handle_key(
                    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(model.overlay.is_none() && !model.should_quit);
                let mut terminal = Terminal::new(TestBackend::new(50, 18)).expect("terminal");
                terminal
                    .draw(|frame| draw(frame, &mut model, false))
                    .expect("draw Welcome after invalid form");
                assert_eq!(
                    buffer_text(terminal.backend().buffer()).contains("Retry opening account"),
                    existing_retry,
                );

                let loads = std::cell::Cell::new(0);
                assert!(retry_open_account(
                    KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
                    &mut model,
                    false,
                    || {
                        loads.set(loads.get() + 1);
                        Ok(None)
                    },
                    |_, _| panic!("invalid forms must not create or start an account"),
                ));
                assert_eq!(loads.get(), u32::from(existing_retry));
                assert!(!model.account_open_retry_available);
            }
        }
    }

    #[test]
    fn restore_saved_account_failure_recovers_through_welcome_retry() {
        let directory = tempfile::tempdir().expect("private account fixture");
        let account_path = directory.path().join("account.json");
        let store = centeral_core::AccountStore::new(account_path.clone());
        let data = directory.path().join("data");
        let seed = [93; 32];
        let public_key = account::public_key_hex(&KeyPair::from_seed(seed));
        let account_directory = data.join("accounts").join(&public_key);
        std::fs::create_dir_all(account_directory.parent().unwrap()).unwrap();
        std::fs::write(&account_directory, b"owned device-directory obstruction").unwrap();

        let mut provider = Provider::new().expect("runtime");
        let mut model = Model::new();
        handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        let seed_text = hex::encode(seed);
        for character in seed_text.chars() {
            handle_key(
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
        }
        submit_form_with_restore(
            &mut model,
            &mut provider,
            |_, _| async { panic!("Restore must not use generic RPC") },
            |_, _, _| panic!("Restore must not pair a device"),
            |value| account::restore_from_seed_hex_in(&store, &data, value),
        );
        assert!(model.public_key.is_empty() && model.account_open_retry_available);
        let first_error = match model.overlay.as_ref() {
            Some(Overlay::Form(form)) => {
                assert!(form.restore_saved && !form.pending);
                assert_eq!(form.values[0], seed_text);
                form.error.clone().expect("original device setup error")
            }
            _ => panic!("failed Restore retains its form"),
        };
        assert!(!first_error.is_empty() && !first_error.contains(&seed_text));
        assert_eq!(
            store.load().expect("saved identity").public_key_hex(),
            public_key
        );
        let saved_bytes = std::fs::read(&account_path).expect("saved credential bytes");
        assert!(provider.service.is_none() && provider.operation.is_none());
        let retry = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert!(retry_open_account(
            retry,
            &mut model,
            false,
            || panic!("Restore form still owns keyboard input"),
            |_, _| panic!("dismiss the form before opening its saved account"),
        ));

        // A second import is rejected, but cannot erase the first save's recovery action.
        submit_form_with_restore(
            &mut model,
            &mut provider,
            |_, _| async { panic!("Restore must not use generic RPC") },
            |_, _, _| panic!("Restore must not pair a device"),
            |value| account::restore_from_seed_hex_in(&store, &data, value),
        );
        assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
            if form.restore_saved && form.error.is_some()));
        assert_eq!(std::fs::read(&account_path).unwrap(), saved_bytes);
        for (width, height, hint) in [(50, 18, "Esc, then Ctrl+R to open"), (20, 8, "Esc, Ctrl+R")]
        {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
            let visible = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            ));
            assert!(
                visible.contains(hint),
                "complete recovery action at {width}x{height}"
            );
            assert!(!visible.contains("Esc cancel"));
        }
        std::fs::remove_file(&account_directory).expect("remove owned obstruction");
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(model.overlay.is_none() && !model.should_quit);
        let mut terminal = Terminal::new(TestBackend::new(50, 18)).expect("terminal");
        terminal
            .draw(|frame| draw(frame, &mut model, false))
            .expect("Welcome recovery");
        assert!(buffer_text(terminal.backend().buffer()).contains("Retry opening account"));
        let starts = std::cell::Cell::new(0);
        assert!(retry_open_account(
            retry,
            &mut model,
            false,
            || account::load_keypair_in(&store, &data),
            |model, keypair| {
                starts.set(starts.get() + 1);
                assert_eq!(account::public_key_hex(&keypair), public_key);
                provider.prepare_account_start(model, &keypair)
            },
        ));
        assert_eq!(starts.get(), 1);
        assert_eq!(model.public_key, public_key);
        assert!(!model.account_open_retry_available);
        assert_eq!(std::fs::read(&account_path).unwrap(), saved_bytes);
        assert!(account_directory.is_dir());
        assert!(provider.service.is_none() && provider.operation.is_none());
    }

    #[test]
    fn restore_recovery_footer_requires_confirmed_save_and_survives_editing() {
        for existing_retry in [false, true] {
            for saved in [false, true] {
                let mut provider = Provider::new().expect("runtime");
                let mut model = Model::new();
                if existing_retry {
                    model.account_open_failed("previous account read failure");
                    model.toast = None;
                }
                open_form(&mut model, FormKind::Restore);
                if let Some(Overlay::Form(form)) = model.overlay.as_mut() {
                    form.values[0] = "private draft".into();
                }
                submit_form_with_restore(
                    &mut model,
                    &mut provider,
                    |_, _| async { panic!("Restore must not use generic RPC") },
                    |_, _, _| panic!("Restore must not pair a device"),
                    |_| {
                        Err(if saved {
                            account::RestoreFailure::AccountSaved("Setup failed".into())
                        } else {
                            account::RestoreFailure::Unconfirmed("Setup failed".into())
                        })
                    },
                );
                assert_eq!(model.account_open_retry_available, existing_retry || saved);
                assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                    if form.restore_saved == saved && form.error.as_deref() == Some("Setup failed")));
                for (width, height) in [(50, 18), (20, 8)] {
                    let mut terminal =
                        Terminal::new(TestBackend::new(width, height)).expect("terminal");
                    let visible = buffer_text(&render_scrolling_overlay_at(
                        &mut terminal,
                        &mut model,
                        width,
                        height,
                    ));
                    assert!(visible.contains("F2 error"), "{width}x{height}: {visible}");
                    if width == 50 {
                        assert!(visible.contains("Setup failed"));
                    }
                    if saved {
                        assert!(visible.contains(if width == 20 {
                            "Esc, Ctrl+R"
                        } else {
                            "Esc, then Ctrl+R to open"
                        }));
                        assert!(!visible.contains("Esc cancel"));
                    } else {
                        assert!(
                            !visible.contains("Esc, Ctrl+R")
                                && !visible.contains("Esc, then Ctrl+R")
                        );
                        if width == 50 {
                            assert!(visible.contains("Enter restore · Esc cancel"));
                        }
                    }
                    let original_form = format!("{:?}", model.overlay);
                    handle_key(
                        KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE),
                        &mut model,
                        &mut provider,
                    );
                    assert!(matches!(model.overlay, Some(Overlay::FormError { .. })));
                    let complete_error = if width == 20 {
                        read_short_overlay_to_end(
                            &mut terminal,
                            &mut model,
                            &mut provider,
                            20,
                            "↑↓ Esc back",
                        )
                    } else {
                        buffer_text(&render_scrolling_overlay_at(
                            &mut terminal,
                            &mut model,
                            width,
                            height,
                        ))
                    };
                    assert!(without_whitespace(&complete_error).contains("Setupfailed"));
                    assert!(!complete_error.contains("private draft"));
                    handle_key(
                        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                        &mut model,
                        &mut provider,
                    );
                    assert_eq!(format!("{:?}", model.overlay), original_form);
                    assert_eq!(model.account_open_retry_available, existing_retry || saved);
                    assert_eq!(
                        buffer_text(&render_scrolling_overlay_at(
                            &mut terminal,
                            &mut model,
                            width,
                            height,
                        )),
                        visible,
                    );
                    assert!(provider.operation.is_none() && provider.pairing_rx.is_none());
                }
                handle_key(
                    KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                    if form.restore_saved == saved && form.error.is_none() && form.values[0] == "private draf"));
                let mut terminal = Terminal::new(TestBackend::new(20, 8)).expect("terminal");
                let edited = buffer_text(&render_scrolling_overlay_at(
                    &mut terminal,
                    &mut model,
                    20,
                    8,
                ));
                assert_eq!(edited.contains("Esc, Ctrl+R"), saved);
                assert!(!edited.contains("Setup failed"));
                assert!(edited.contains(&"•".repeat(12)));
                assert!(!edited.contains("private draf"));
                handle_key(
                    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(model.overlay.is_none());
                assert_eq!(model.account_open_retry_available, existing_retry || saved);
                open_form(&mut model, FormKind::Restore);
                assert!(
                    matches!(model.overlay.as_ref(), Some(Overlay::Form(form)) if !form.restore_saved)
                );
            }
        }
    }

    #[test]
    fn invalid_join_drafts_stay_local_and_corrected_codes_reach_pairing() {
        for draft in [" malformed-invite ", r#" {"code":"bad"} "#] {
            for existing_retry in [false, true] {
                for active in [0, 1] {
                    let mut provider = Provider::new().expect("runtime");
                    let mut model = Model::new();
                    if existing_retry {
                        model.account_open_failed("saved account could not be opened");
                        model.toast = None;
                    }
                    open_form(&mut model, FormKind::JoinDevice);
                    let values = vec![draft.to_string(), " My terminal ".to_string()];
                    let Some(Overlay::Form(form)) = model.overlay.as_mut() else {
                        panic!("Join form")
                    };
                    form.values = values.clone();
                    form.active = active;
                    submit_form_with_pairing(
                        &mut model,
                        &mut provider,
                        |_, _| async { panic!("invalid Join must not use generic RPC") },
                        |_, _, _| panic!("invalid Join must not enter enrollment or networking"),
                    );
                    assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                        if form.values == values && form.active == active
                            && !form.pending && !form.restore_saved
                            && form.error.as_ref().is_some_and(|error| !error.is_empty())));
                    assert_eq!(model.account_open_retry_available, existing_retry);
                    assert!(model.public_key.is_empty() && model.toast.is_none());
                    assert!(provider.service.is_none() && provider.operation.is_none());
                    assert!(provider.pairing_rx.is_none() && provider.pairing_task.is_none());

                    // Correct the same owned draft; a valid code still enters the
                    // pairing callback exactly once, with whitespace normalized.
                    let corrected = " CNT-AAAA-BBBB-CCCC-DDDD-EEEE ";
                    let Some(Overlay::Form(form)) = model.overlay.as_mut() else {
                        panic!("invalid draft remains editable")
                    };
                    form.values[0] = corrected.into();
                    let calls = std::cell::Cell::new(0);
                    let (sender, receiver) = std::sync::mpsc::channel();
                    submit_form_with_pairing(
                        &mut model,
                        &mut provider,
                        |_, _| async { panic!("Join must not use generic RPC") },
                        |provider, payload, name| {
                            calls.set(calls.get() + 1);
                            assert_eq!(payload, "CNT-AAAA-BBBB-CCCC-DDDD-EEEE");
                            assert_eq!(name, "My terminal");
                            provider.pairing_rx = Some(receiver);
                            Ok(())
                        },
                    );
                    assert_eq!(calls.get(), 1);
                    assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                        if form.pending && form.error.is_none() && form.active == active
                            && form.values[0] == corrected && form.values[1] == values[1]));
                    assert_eq!(model.account_open_retry_available, existing_retry);
                    sender
                        .send(Err("Device approval was declined".into()))
                        .expect("owned receiver");
                    let result = provider.poll_pairing().expect("controlled completion");
                    finish_pairing_result(&mut model, result, |_, _| {
                        panic!("declined Join must not start Provider")
                    });
                    assert!(provider.pairing_rx.is_none() && provider.pairing_task.is_none());
                    assert_eq!(model.account_open_retry_available, existing_retry);
                }
            }
        }
    }

    #[test]
    fn asynchronous_join_errors_preserve_only_owned_account_retry() {
        for existing_retry in [false, true] {
            for dismissal in [0, 1, 2] {
                for disconnect in [false, true] {
                    let mut provider = Provider::new().expect("runtime");
                    let mut model = Model::new();
                    if existing_retry {
                        model.account_open_failed("saved account could not be opened");
                    }
                    handle_key(
                        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
                        &mut model,
                        &mut provider,
                    );
                    for character in "CNT-AAAA-BBBB-CCCC-DDDD-EEEE".chars() {
                        handle_key(
                            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                            &mut model,
                            &mut provider,
                        );
                    }
                    let (sender, receiver) = std::sync::mpsc::channel();
                    submit_form_with_pairing(
                        &mut model,
                        &mut provider,
                        |_, _| async { panic!("Join must not use generic RPC") },
                        |provider, payload, _| {
                            assert_eq!(payload, "CNT-AAAA-BBBB-CCCC-DDDD-EEEE");
                            provider.pairing_rx = Some(receiver);
                            Ok(())
                        },
                    );
                    assert!(provider.poll_pairing().is_none());
                    if dismissal != 0 {
                        handle_key(
                            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                            &mut model,
                            &mut provider,
                        );
                        assert!(model.overlay.is_none() && provider.pairing_rx.is_some());
                    }
                    if dismissal == 2 {
                        handle_key(
                            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
                            &mut model,
                            &mut provider,
                        );
                    }
                    let expected = if disconnect {
                        "device pairing task stopped unexpectedly"
                    } else {
                        "Device approval was declined"
                    };
                    if !disconnect {
                        sender.send(Err(expected.into())).expect("owned receiver");
                    }
                    drop(sender);
                    let result = provider.poll_pairing().expect("completed pairing");
                    finish_pairing_result(&mut model, result, |_, _| {
                        panic!("failed Join must not start Provider")
                    });
                    assert!(provider.pairing_rx.is_none() && provider.poll_pairing().is_none());
                    assert_eq!(model.account_open_retry_available, existing_retry);
                    assert!(model.public_key.is_empty() && provider.operation.is_none());
                    if dismissal == 0 {
                        assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                            if !form.pending && form.values[0] == "CNT-AAAA-BBBB-CCCC-DDDD-EEEE"
                                && form.error.as_deref() == Some(expected)));
                        assert!(model.toast.is_none());
                    } else {
                        assert!(
                            model
                                .toast
                                .as_ref()
                                .is_some_and(|(message, _, error)| message == expected && *error)
                        );
                        assert_eq!(
                            matches!(model.overlay, Some(Overlay::Help(_))),
                            dismissal == 2
                        );
                    }
                    if model.overlay.is_some() {
                        handle_key(
                            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                            &mut model,
                            &mut provider,
                        );
                    }
                    model.toast = None;
                    let mut terminal = Terminal::new(TestBackend::new(50, 18)).expect("terminal");
                    terminal
                        .draw(|frame| draw(frame, &mut model, false))
                        .expect("Welcome");
                    assert_eq!(
                        buffer_text(terminal.backend().buffer()).contains("Retry opening account"),
                        existing_retry
                    );
                    let loads = std::cell::Cell::new(0);
                    assert!(retry_open_account(
                        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
                        &mut model,
                        false,
                        || {
                            loads.set(loads.get() + 1);
                            Ok(None)
                        },
                        |_, _| panic!("Join failure must not invent a saved identity"),
                    ));
                    assert_eq!(loads.get(), u32::from(existing_retry));
                    assert!(!model.account_open_retry_available);
                }
            }
        }
    }

    #[test]
    fn account_retry_tracks_creation_admission_selection_and_logout() {
        let mut provider = Provider::new().expect("runtime");
        let mut model = Model::new();
        let (sender, receiver) = std::sync::mpsc::channel();
        provider.pairing_rx = Some(receiver);
        create_account_with(
            &mut model,
            &mut provider,
            || panic!("pending enrollment must prevent creation"),
            |_, _, _| panic!("rejected creation must not start Provider"),
        );
        assert!(!model.account_open_retry_available);
        drop(sender);
        assert!(provider.poll_pairing().unwrap().is_err());
        // Creation may have saved credentials before device setup failed.
        create_account_with(
            &mut model,
            &mut provider,
            || Err("device setup failed".into()),
            |_, _, _| panic!("failed creation must not start Provider"),
        );
        assert!(model.account_open_retry_available && model.public_key.is_empty());
        let expected = account::public_key_hex(&KeyPair::from_seed([81; 32]));
        let starts = std::cell::Cell::new(0);
        create_account_with(
            &mut model,
            &mut provider,
            || Ok(KeyPair::from_seed([81; 32])),
            |provider, model, keypair| {
                starts.set(starts.get() + 1);
                provider.prepare_account_start(model, &keypair)
            },
        );
        assert_eq!(starts.get(), 1);
        assert_eq!(model.public_key, expected);
        assert!(!model.account_open_retry_available);
        assert!(provider.service.is_none() && provider.operation.is_none());
        provider.finish_logout(&mut model);
        assert!(model.public_key.is_empty() && !model.account_open_retry_available);
        // Logout also clears eligibility independently of the selection path.
        model.account_open_failed("previous saved-account failure");
        provider.finish_logout(&mut model);
        model.notice("Provider cleanup failed", true);
        assert!(!model.account_open_retry_available);
        let mut terminal = Terminal::new(TestBackend::new(50, 18)).expect("terminal");
        terminal
            .draw(|frame| draw(frame, &mut model, false))
            .expect("Welcome after logout");
        assert!(!buffer_text(terminal.backend().buffer()).contains("Retry opening account"));
    }

    #[test]
    fn saved_account_start_rejection_retains_retry_until_selection() {
        let retry = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
        let mut model = Model::new();
        finish_pairing_result(&mut model, Ok(KeyPair::from_seed([82; 32])), |_, _| {
            Err("Provider is changing".into())
        });
        assert!(model.account_open_retry_available && model.public_key.is_empty());
        let starts = std::cell::Cell::new(0);
        assert!(retry_open_account(
            retry,
            &mut model,
            false,
            || Ok(Some(KeyPair::from_seed([82; 32]))),
            |_, _| {
                starts.set(starts.get() + 1);
                Err("Provider is still changing".into())
            },
        ));
        assert_eq!(starts.get(), 1);
        assert!(model.account_open_retry_available && model.public_key.is_empty());
        let mut provider = Provider::new().expect("runtime");
        assert!(retry_open_account(
            retry,
            &mut model,
            false,
            || Ok(Some(KeyPair::from_seed([82; 32]))),
            |model, keypair| provider.prepare_account_start(model, &keypair),
        ));
        assert!(!model.account_open_retry_available && !model.public_key.is_empty());
        assert!(provider.service.is_none() && provider.operation.is_none());
    }

    #[test]
    fn welcome_retry_reopens_saved_account_after_transient_failure() {
        let retry = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
        let plain_restore = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE);
        let mut model = Model::new();
        assert!(retry_open_account(
            retry,
            &mut model,
            false,
            || panic!("pristine Welcome must not load an account"),
            |_, _| panic!("pristine Welcome must not start a provider"),
        ));

        // This is the startup error path; the retry remains after the toast expires.
        model.account_open_failed("account: enrollment lock is busy");
        model.toast = None;
        let mut terminal = Terminal::new(TestBackend::new(50, 18)).expect("terminal");
        terminal
            .draw(|frame| draw(frame, &mut model, false))
            .expect("draw");
        let visible = buffer_text(terminal.backend().buffer());
        assert!(visible.contains("Retry opening account"));
        assert!(visible.contains("Create account"));
        assert!(visible.contains("Restore with recovery key"));
        assert!(visible.contains("Join existing account"));

        assert!(!retry_open_account(
            plain_restore,
            &mut model,
            false,
            || panic!("plain r must retain Restore"),
            |_, _| panic!("plain r must not start a provider"),
        ));
        model.overlay = Some(Overlay::Help(0));
        assert!(retry_open_account(
            retry,
            &mut model,
            false,
            || panic!("an overlay owns input"),
            |_, _| panic!("an overlay must not start a provider"),
        ));
        model.overlay = None;
        assert!(retry_open_account(
            retry,
            &mut model,
            true,
            || panic!("pending pairing owns the account operation"),
            |_, _| panic!("pending pairing must not start another provider"),
        ));
        model.should_quit = true;
        assert!(retry_open_account(
            retry,
            &mut model,
            false,
            || panic!("quitting must not reopen an account"),
            |_, _| panic!("quitting must not start a provider"),
        ));
        model.should_quit = false;

        let loads = std::cell::Cell::new(0);
        let starts = std::cell::Cell::new(0);
        assert!(retry_open_account(
            retry,
            &mut model,
            false,
            || {
                loads.set(loads.get() + 1);
                Err("enrollment lock is still busy".into())
            },
            |_, _| panic!("a failed read must not create or start an identity"),
        ));
        assert!(model.public_key.is_empty() && model.account_open_retry_available);
        assert!(model.toast.as_ref().is_some_and(|(text, _, error)| {
            text.contains("enrollment lock is still busy") && *error
        }));

        let seed = [84; 32];
        let existing = account::public_key_hex(&KeyPair::from_seed(seed));
        assert!(retry_open_account(
            retry,
            &mut model,
            false,
            || {
                loads.set(loads.get() + 1);
                Ok(Some(KeyPair::from_seed(seed)))
            },
            |model, keypair| {
                starts.set(starts.get() + 1);
                assert_eq!(account_seed(&keypair), seed);
                assert_eq!(account::public_key_hex(&keypair), existing);
                // Stand in only for start_or_attach: no runtime, files or network.
                model.public_key = account::public_key_hex(&keypair);
                model.provider_online = true;
                Ok(())
            },
        ));
        assert_eq!(loads.get(), 2);
        assert_eq!(starts.get(), 1);
        assert_eq!(model.public_key, existing);
        assert!(!model.account_open_retry_available);
        assert!(model.overlay.is_none());
        assert!(
            model
                .toast
                .as_ref()
                .is_some_and(|(text, _, error)| { text == "Account opened" && !*error })
        );
        assert!(retry_open_account(
            retry,
            &mut model,
            false,
            || panic!("an open account must not be loaded again"),
            |_, _| panic!("an open account must not start twice"),
        ));

        let mut absent = Model::new();
        absent.account_open_failed("account: temporary read failure");
        assert!(retry_open_account(
            retry,
            &mut absent,
            false,
            || Ok(None),
            |_, _| panic!("no saved account must not create a new identity"),
        ));
        assert!(absent.public_key.is_empty() && !absent.account_open_retry_available);
        assert!(absent.toast.as_ref().is_some_and(|(text, _, error)| {
            text.starts_with("No saved account was found.") && !*error
        }));
        // Owned retry and refresh must not adopt credentials from another account.
        model.base_path = std::path::PathBuf::from("fixture-owned-account-root");
        model.snapshot.local_public_key = "kept snapshot".into();
        let before = (
            model.public_key.clone(),
            model.base_path.clone(),
            model.snapshot.local_public_key.clone(),
            model.provider_online,
            model.dht_online,
            model.connected_paths,
        );
        let checked_loads = std::cell::Cell::new(0);
        let operations = std::cell::Cell::new(0);
        for (loaded, expected_error) in [
            (
                Ok(Some(KeyPair::from_seed([85; 32]))),
                Some("Account changed\nClose and reopen\nCenteral"),
            ),
            (Ok(None), None),
            (
                Err("fixture read failed".into()),
                Some("fixture read failed"),
            ),
        ] {
            let result: Result<Option<()>, String> = with_current_account(
                &mut model,
                || {
                    checked_loads.set(checked_loads.get() + 1);
                    loaded
                },
                |_, _| {
                    operations.set(operations.get() + 1);
                    panic!("rejected credentials must not reach startup or snapshot loading");
                },
            );
            match expected_error {
                Some(expected) => assert!(matches!(result, Err(ref error) if error == expected)),
                None => assert!(matches!(result, Ok(None))),
            }
            assert_eq!(
                (
                    model.public_key.clone(),
                    model.base_path.clone(),
                    model.snapshot.local_public_key.clone(),
                    model.provider_online,
                    model.dht_online,
                    model.connected_paths,
                ),
                before
            );
        }
        assert_eq!(checked_loads.get(), 3);
        assert_eq!(operations.get(), 0);
        let current = with_current_account(
            &mut model,
            || {
                checked_loads.set(checked_loads.get() + 1);
                Ok(Some(KeyPair::from_seed(seed)))
            },
            |model, keypair| {
                operations.set(operations.get() + 1);
                assert_eq!(account::public_key_hex(&keypair), model.public_key);
                account_seed(&keypair)
            },
        )
        .expect("matching credentials remain eligible");
        assert_eq!(current, Some(seed));
        assert_eq!(checked_loads.get(), 4);
        assert_eq!(operations.get(), 1);

        // Refresh errors wait for other notices, then report once until recovery.
        let error = with_current_account::<()>(
            &mut model,
            || Ok(Some(KeyPair::from_seed([85; 32]))),
            |_, _| panic!("changed credentials must not reach refresh"),
        )
        .expect_err("changed account");
        let mut reported = None;
        model.notice("Existing user notice", false);
        let existing_toast = model.toast.clone();
        assert!(!finish_account_refresh(
            &mut model,
            &mut reported,
            Err(error.clone()),
        ));
        assert_eq!(model.toast, existing_toast);
        assert!(reported.is_none());

        model.toast = None;
        assert!(!finish_account_refresh(
            &mut model,
            &mut reported,
            Err(error.clone()),
        ));
        assert!(reported.is_some());
        assert!(model.toast.as_ref().is_some_and(|(_, _, error)| *error));
        let first_report = model.toast.clone();
        assert!(!finish_account_refresh(
            &mut model,
            &mut reported,
            Err(error.clone()),
        ));
        assert_eq!(model.toast, first_report);

        for width in [32, 58] {
            let mut compact = Terminal::new(TestBackend::new(width, 24)).expect("account notice");
            compact
                .draw(|frame| draw(frame, &mut model, false))
                .expect("draw account recovery notice");
            let buffer = compact.backend().buffer();
            for (row, instruction) in [
                (18, "Account changed"),
                (19, "Close and reopen"),
                (20, "Centeral"),
            ] {
                let visible = (0..width)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>();
                assert!(
                    visible.contains(instruction),
                    "recovery notice {width}x24 expected row {row}: {instruction}\n{}",
                    buffer_text(buffer),
                );
            }
        }

        model.toast = None;
        assert!(!finish_account_refresh(
            &mut model,
            &mut reported,
            Err(error.clone()),
        ));
        assert!(
            model.toast.is_none(),
            "same error must not reappear after expiry"
        );
        assert!(!finish_account_refresh(&mut model, &mut reported, Ok(None)));
        assert!(reported.is_some() && model.toast.is_none());
        assert!(finish_account_refresh(
            &mut model,
            &mut reported,
            Ok(Some(())),
        ));
        assert!(reported.is_none());
        assert!(!finish_account_refresh(
            &mut model,
            &mut reported,
            Err(error),
        ));
        assert!(model.toast.as_ref().is_some_and(|(_, _, error)| *error));
    }

    #[test]
    fn snapshot_refresh_keeps_rows_and_retries_registry_failures_until_recovery() {
        use centeral_sdk::protocol::GroupRecord;

        let temp = tempfile::tempdir().unwrap();
        let seed = [117; 32];
        let mut provider = Provider::new().expect("provider runtime");
        let mut model = Model::new();
        model.public_key = account::public_key_hex(&KeyPair::from_seed(seed));
        model.base_path = temp.path().to_path_buf();
        model.snapshot.local_public_key = model.public_key.clone();
        model.snapshot.groups = ["first", "selected"]
            .into_iter()
            .map(|id| GroupRecord {
                id: id.into(),
                name: id.into(),
                members: vec![],
                resources: vec![],
                created_at: 0,
            })
            .collect();
        model.set_page(Page::People);
        model.set_selection(1);
        let before = serde_json::to_value(&model.snapshot).unwrap();
        let loads = std::cell::Cell::new(0);
        let load = || {
            loads.set(loads.get() + 1);
            Ok(Some(KeyPair::from_seed(seed)))
        };

        // An obstructed parent has no registry metadata, but is a real read failure.
        let directory = temp.path().join("service");
        #[cfg(unix)]
        {
            std::fs::write(&directory, b"not a directory").unwrap();
            assert!(registry_modified(temp.path()).is_none());
            for _ in 0..2 {
                provider.refresh_with_account_loader(&mut model, load);
                assert_eq!(serde_json::to_value(&model.snapshot).unwrap(), before);
                assert_eq!(model.selection(), 1);
                assert!(provider.registry_modified.is_none());
                assert!(provider.reported_account_refresh_error.is_some());
            }
            assert_eq!(
                loads.get(),
                2,
                "a failed initial read must remain retryable"
            );
            std::fs::remove_file(&directory).unwrap();
        }
        let initial_loads = loads.get();
        std::fs::create_dir(&directory).unwrap();
        let registry = directory.join("registry.json");
        std::fs::write(&registry, b"broken owned registry").unwrap();
        let bad_modified = registry_modified(temp.path());
        assert!(bad_modified.is_some());
        for _ in 0..2 {
            provider.refresh_with_account_loader(&mut model, load);
            assert_eq!(serde_json::to_value(&model.snapshot).unwrap(), before);
            assert_eq!(model.selection(), 1);
            assert!(provider.registry_modified.is_none());
            assert_eq!(registry_modified(temp.path()), bad_modified);
        }
        assert_eq!(
            loads.get(),
            initial_loads + 2,
            "an unchanged failed registry must be retried"
        );
        assert!(model.toast.as_ref().is_some_and(|(_, _, error)| *error));

        std::fs::remove_file(&registry).unwrap();
        provider.refresh_with_account_loader(&mut model, load);
        assert_eq!(loads.get(), initial_loads + 3);
        assert!(model.snapshot.groups.is_empty());
        assert_eq!(model.selection(), 0);
        assert!(provider.reported_account_refresh_error.is_none());
        assert!(
            !registry.exists(),
            "missing state is a successful read, not a write"
        );
    }

    #[test]
    fn successful_action_refresh_reports_deferred_read_failure_and_recovers() {
        use centeral_sdk::protocol::GroupRecord;

        for success in [
            "Change applied",
            "Request approved",
            "Request declined",
            "Done",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let seed = [118; 32];
            let mut provider = Provider::new().expect("provider runtime");
            let mut model = Model::new();
            model.public_key = account::public_key_hex(&KeyPair::from_seed(seed));
            model.base_path = temp.path().to_path_buf();
            model.snapshot.local_public_key = model.public_key.clone();
            model.snapshot.groups = ["first", "selected"]
                .into_iter()
                .map(|id| GroupRecord {
                    id: id.into(),
                    name: id.into(),
                    members: vec![],
                    resources: vec![],
                    created_at: 0,
                })
                .collect();
            model.set_page(Page::People);
            model.set_selection(1);
            let before = serde_json::to_value(&model.snapshot).unwrap();
            let directory = temp.path().join("service");
            std::fs::create_dir(&directory).unwrap();
            let registry = directory.join("registry.json");
            std::fs::write(&registry, b"broken owned registry").unwrap();
            let modified = registry_modified(temp.path());
            let loads = std::cell::Cell::new(0);
            let load = || {
                loads.set(loads.get() + 1);
                Ok(Some(KeyPair::from_seed(seed)))
            };

            // Exercise the same completion used by successful form, request,
            // and delete actions, with a real failed registry read.
            finish_successful_action(&mut model, success, |model| {
                provider.refresh_with_account_loader(model, load);
            });
            assert!(
                model
                    .toast
                    .as_ref()
                    .is_some_and(|(message, _, error)| message == success && !error)
            );
            assert!(provider.reported_account_refresh_error.is_none());
            provider.refresh_with_account_loader(&mut model, load);
            assert!(
                model
                    .toast
                    .as_ref()
                    .is_some_and(|(message, _, error)| message == success && !error)
            );
            assert!(provider.reported_account_refresh_error.is_none());

            // Expiry of the success notice must reveal the still-failing read.
            model.toast = None;
            provider.refresh_with_account_loader(&mut model, load);
            let error = provider
                .reported_account_refresh_error
                .clone()
                .expect("read failure reported after success notice");
            assert!(model.toast.as_ref().is_some_and(
                |(message, _, failed)| *failed && message == &format!("account: {error}")
            ));
            assert_eq!(serde_json::to_value(&model.snapshot).unwrap(), before);
            assert_eq!(model.selection(), 1);
            assert!(provider.registry_modified.is_none());
            assert_eq!(registry_modified(temp.path()), modified);
            assert_eq!(loads.get(), 3);

            // The same visible error remains deduplicated, while reads retry.
            model.toast = None;
            provider.refresh_with_account_loader(&mut model, load);
            assert!(model.toast.is_none());
            assert_eq!(
                provider.reported_account_refresh_error.as_deref(),
                Some(error.as_str())
            );
            assert_eq!(loads.get(), 4);

            // Genuine absent-state recovery clears the latch; a later recurrence
            // is visible again rather than inherited from the previous failure.
            std::fs::remove_file(&registry).unwrap();
            provider.refresh_with_account_loader(&mut model, load);
            assert!(provider.reported_account_refresh_error.is_none());
            assert!(model.snapshot.groups.is_empty());
            assert_eq!(model.selection(), 0);
            std::fs::write(&registry, b"broken owned registry").unwrap();
            provider.refresh_with_account_loader(&mut model, load);
            assert!(model.toast.as_ref().is_some_and(|(_, _, error)| *error));
            assert!(provider.reported_account_refresh_error.is_some());
            assert_eq!(loads.get(), 6);
        }
    }

    fn render_scrolling_overlay_at(
        terminal: &mut Terminal<TestBackend>,
        model: &mut Model,
        width: u16,
        height: u16,
    ) -> Buffer {
        terminal.backend_mut().resize(width, height);
        terminal
            .draw(|frame| draw(frame, model, false))
            .expect("render overlay at requested size");
        terminal.backend().buffer().clone()
    }

    fn without_whitespace(value: &str) -> String {
        value
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect()
    }

    fn read_short_overlay_to_end(
        terminal: &mut Terminal<TestBackend>,
        model: &mut Model,
        provider: &mut Provider,
        width: u16,
        footer: &str,
    ) -> String {
        // These two actual terminal sizes have one content row above the footer.
        // Read the rendered cells, independently of the production scroll bounds.
        let columns = match width {
            20 => 3..17,
            80 => 9..71,
            _ => panic!("unsupported test viewport"),
        };
        let mut observed = String::new();
        for _ in 0..128 {
            let buffer = render_scrolling_overlay_at(terminal, model, width, 8);
            assert!(buffer_text(&buffer).contains(footer));
            for x in columns.clone() {
                observed.push_str(buffer[(x, 3)].symbol());
            }
            handle_key(
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                model,
                provider,
            );
        }
        let last = render_scrolling_overlay_at(terminal, model, width, 8);
        handle_key(
            KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
            model,
            provider,
        );
        assert_eq!(render_scrolling_overlay_at(terminal, model, width, 8), last);
        observed
    }

    #[test]
    fn short_help_overlay_exposes_all_instructions_and_close_keys() {
        let mut provider = Provider::new().expect("runtime");
        let mut model = Model::new();
        model.public_key = "ab".repeat(32);
        let mut terminal = Terminal::new(TestBackend::new(20, 8)).expect("terminal");
        handle_key(
            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        for (width, footer) in [
            (9, "Esc"),
            (15, "Esc close"),
            (18, "↑↓ Esc close"),
            (20, "↑↓ Esc/q close"),
            (80, "↑↓ scroll · Esc / Enter / q close help"),
        ] {
            let buffer = render_scrolling_overlay_at(&mut terminal, &mut model, width, 8);
            assert!(buffer_text(&buffer).contains(footer), "width {width}");
            assert!(matches!(model.overlay, Some(Overlay::Help(0))));
        }
        let observed = without_whitespace(&read_short_overlay_to_end(
            &mut terminal,
            &mut model,
            &mut provider,
            20,
            "↑↓ Esc/q close",
        ));
        for instruction in [
            "KEYBOARD",
            "1–5 / Tab Switch page",
            "j k / ↑ ↓ Select",
            "/ Search current page",
            "n New contextual action",
            "g Create group",
            "a / r Approve / reject incoming request",
            "d Remove selected item",
            "o Toggle connection policy",
            "Ctrl-R Retry account opening / provider",
            "c Copy public connection ID",
            "e Show recovery key",
            "x Log out of account",
            "q Quit TUI (outside this help)",
            "Mouse navigation and scrolling work outside overlays.",
        ] {
            assert!(
                observed.contains(&without_whitespace(instruction)),
                "{instruction}"
            );
        }
        let last = render_scrolling_overlay_at(&mut terminal, &mut model, 20, 8);
        assert!(buffer_text(&last).contains("overlays."));
        handle_key(
            KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert_ne!(
            render_scrolling_overlay_at(&mut terminal, &mut model, 20, 8),
            last
        );
        handle_key(
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert_eq!(
            render_scrolling_overlay_at(&mut terminal, &mut model, 20, 8),
            last
        );
        let expanded = render_scrolling_overlay_at(&mut terminal, &mut model, 80, 24);
        assert!(buffer_text(&expanded).contains("KEYBOARD"));
        assert!(buffer_text(&expanded).contains("outside overlays."));
        assert!(matches!(model.overlay, Some(Overlay::Help(0))));
        for close in [KeyCode::Esc, KeyCode::Enter, KeyCode::Char('q')] {
            handle_key(
                KeyEvent::new(close, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(model.overlay.is_none() && !model.should_quit);
            handle_key(
                KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(matches!(model.overlay, Some(Overlay::Help(0))));
        }
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(model.should_quit);
    }

    #[test]
    fn short_confirmation_exposes_complete_frozen_target_across_resize() {
        use centeral_sdk::protocol::GroupRecord;

        for width in [20, 80] {
            let mut provider = Provider::new().expect("runtime");
            let mut model = Model::new();
            model.public_key = "ab".repeat(32);
            let name = format!("{}ORIGINAL-END", "Quarterly archive ".repeat(5));
            model.snapshot.groups = [
                ("original", name.clone()),
                ("replacement", "Other group".into()),
            ]
            .into_iter()
            .map(|(id, name)| GroupRecord {
                id: id.into(),
                name,
                members: vec![],
                resources: vec![],
                created_at: 0,
            })
            .collect();
            model.set_page(Page::People);
            model.set_selection(0);
            handle_key(
                KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            // A normal refresh can reorder the list while review is open.
            model.snapshot.groups.swap(0, 1);
            let mut terminal = Terminal::new(TestBackend::new(width, 8)).expect("terminal");
            let observed = without_whitespace(&read_short_overlay_to_end(
                &mut terminal,
                &mut model,
                &mut provider,
                width,
                if width == 20 {
                    "y yes n no ↑↓"
                } else {
                    "Enter/y confirm"
                },
            ));
            assert!(observed.contains(&without_whitespace(&format!("Delete {name}?"))));
            assert!(observed.contains(&without_whitespace(
                "This removes the group for every member."
            )));
            assert!(
                matches!(model.overlay.as_ref(), Some(Overlay::Confirm { title, action: DeleteAction::Group(id), .. })
                if title == &format!("Delete {name}?") && id == "original")
            );
            assert!(provider.operation.is_none());
            let expanded = render_scrolling_overlay_at(&mut terminal, &mut model, 80, 24);
            assert!(buffer_text(&expanded).contains("ORIGINAL-END?"));
            assert!(buffer_text(&expanded).contains("This removes the group for every member."));
            assert!(matches!(
                model.overlay,
                Some(Overlay::Confirm { scroll: 0, .. })
            ));
            handle_key(
                KeyEvent::new(KeyCode::Home, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(
                buffer_text(&render_scrolling_overlay_at(
                    &mut terminal,
                    &mut model,
                    width,
                    8
                ))
                .contains("Delete")
            );
            handle_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(model.overlay.is_none() && provider.operation.is_none());
            handle_key(
                KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(
                matches!(model.overlay.as_ref(), Some(Overlay::Confirm { action: DeleteAction::Group(id), .. })
                if id == "replacement")
            );
            handle_key(
                KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(model.overlay.is_none() && provider.operation.is_none());
        }
    }

    #[test]
    fn cramped_workspace_keeps_navigation_help_and_pending_work_reachable() {
        for (width, height) in [(20, 8), (20, 12), (19, 18)] {
            let mut provider = Provider::new().expect("runtime");
            let mut model = Model::new();
            model.public_key = "ab".repeat(32);
            model.set_page(Page::People);
            let (release, released) =
                tokio::sync::oneshot::channel::<Result<OperationOutcome, String>>();
            provider.start_operation(&mut model, None, async move { released.await.unwrap() });
            let task = provider.operation.as_ref().unwrap().task.id();
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let visible = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            ));
            assert!(visible.contains("People") && visible.contains("Resize terminal"));
            assert!(visible.contains("1–5 pages / search") && visible.contains("? help q quit"));
            handle_key(
                KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert_eq!(model.page, Page::Tunnels);
            handle_key(
                KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(matches!(model.overlay, Some(Overlay::Help(_))));
            let visible = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            ));
            assert!(!visible.contains("Resize terminal"));
            handle_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(model.overlay.is_none() && !model.should_quit);
            handle_key(
                KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            handle_key(
                KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            handle_key(
                KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            let searching = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            ));
            assert!(searching.contains("/zq█") && model.search == "zq");
            assert!(searching.contains("Esc/Enter done") && !searching.contains("? help q quit"));
            assert!(!model.should_quit);
            handle_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(!model.searching);
            assert!(
                model.operation_pending && provider.operation.as_ref().unwrap().task.id() == task
            );
            let normal = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                80,
                24,
            ));
            assert!(!normal.contains("Resize terminal") && normal.contains("Tunnels"));
            assert!(
                release.send(Err("Controlled completion".into())).is_ok(),
                "the controlled operation must still own its receiver",
            );
            wait_for_operation_task(&provider);
            provider.poll_operation_with(&mut model, |_, _| panic!("failure cannot refresh"));
            assert!(provider.operation.is_none() && !model.operation_pending);
        }
    }

    #[test]
    fn group_identifiers_show_elision_without_truncating_stored_or_editable_values() {
        use centeral_sdk::protocol::GroupRecord;
        let id = "0123456789abcdef".repeat(4);
        for columns in [0, 1, 2, 8, 17, 32, 64, 80] {
            let displayed = elided_identifier(&id, columns);
            assert!(Span::raw(&displayed).width() <= usize::from(columns));
            if columns >= 64 {
                assert_eq!(displayed, id);
            } else if columns > 0 {
                assert!(displayed.contains('…'));
                if columns >= 3 {
                    assert!(displayed.starts_with('0') && displayed.ends_with('f'));
                }
            } else {
                assert!(displayed.is_empty());
            }
        }
        let unicode = "界e\u{301}👩\u{200d}💻".repeat(8);
        for columns in 0..20 {
            let displayed = elided_identifier(&unicode, columns);
            assert!(Span::raw(&displayed).width() <= usize::from(columns));
        }
        for (width, height) in [(128, 36), (80, 24), (50, 18)] {
            let mut provider = Provider::new().expect("runtime");
            let mut model = Model::new();
            model.public_key = "ab".repeat(32);
            model.set_page(Page::People);
            model.snapshot.groups.push(GroupRecord {
                id: id.clone(),
                name: "Own group".into(),
                members: vec![],
                resources: vec![],
                created_at: 0,
            });
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            if width >= 80 {
                let visible = buffer_text(&render_scrolling_overlay_at(
                    &mut terminal,
                    &mut model,
                    width,
                    height,
                ));
                assert!(visible.contains("01234567") && visible.contains("89abcdef"));
                assert!(visible.contains('…') && !visible.contains(&id));
            }
            handle_key(
                KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                if form.active == 1 && form.values[0] == id));
            let visible = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            ));
            assert!(visible.contains("Group ID") && visible.contains('…'));
            assert!(visible.contains("01234567") && visible.contains("89abcdef"));
            handle_key(
                KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
                &mut model,
                &mut provider,
            );
            assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                if form.active == 0 && form.values[0] == id));
            let visible = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            ));
            assert!(visible.contains("89abcdef█"));
            handle_key(
                KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                if form.values[0] == id[..id.len() - 1]));
            assert_eq!(model.snapshot.groups[0].id, id);
            assert!(provider.operation.is_none());

            // Public account IDs use the same display-only treatment as group
            // and tunnel targets, while their editable draft stays complete.
            handle_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            let public_id = "437a772297f093d901bd44a6cb78e4650b56f6bae54538ace974ab960b5f26bf";
            for (open_key, label, field) in [
                ('m', "Member public ID", 1),
                ('n', "Public connection ID", 0),
            ] {
                handle_key(
                    KeyEvent::new(KeyCode::Char(open_key), KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                    if form.active == field && form.labels[field] == label));
                for character in public_id.chars() {
                    handle_key(
                        KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                        &mut model,
                        &mut provider,
                    );
                }
                handle_key(
                    KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                    if form.active == field + 1 && form.values[field] == public_id));
                let inactive = buffer_text(&render_scrolling_overlay_at(
                    &mut terminal,
                    &mut model,
                    width,
                    height,
                ));
                let row = inactive
                    .lines()
                    .skip_while(|line| !line.contains(label))
                    .nth(1)
                    .expect("the public ID value follows its visible label");
                assert!(
                    row.contains(&public_id[..8])
                        && row.contains('…')
                        && row.contains(&public_id[public_id.len() - 8..]),
                    "{width}x{height} inactive {label}: {row}"
                );
                assert!(!row.contains(public_id));
                handle_key(
                    KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
                    &mut model,
                    &mut provider,
                );
                assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                    if form.active == field && form.values[field] == public_id));
                let active = buffer_text(&render_scrolling_overlay_at(
                    &mut terminal,
                    &mut model,
                    width,
                    height,
                ));
                let row = active
                    .lines()
                    .skip_while(|line| !line.contains(label))
                    .nth(1)
                    .expect("the editable public ID keeps its label");
                assert!(
                    row.contains(&format!("{}█", &public_id[public_id.len() - 8..])),
                    "{width}x{height} editable {label}: {row}"
                );
                assert!(!row.contains('…'));
                handle_key(
                    KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                    if form.values[field] == public_id[..public_id.len() - 1]));
                assert_eq!(model.snapshot.groups[0].id, id);
                assert!(model.snapshot.groups[0].members.is_empty());
                assert!(provider.operation.is_none() && provider.pairing_rx.is_none());
                handle_key(
                    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
            }
        }
    }

    #[test]
    fn ordinary_forms_keep_submit_back_and_field_navigation_visible() {
        for kind in [FormKind::Connect, FormKind::Group, FormKind::Tunnel] {
            for (width, height) in [(128, 36), (50, 18), (28, 18)] {
                let mut provider = Provider::new().expect("runtime");
                let mut model = Model::new();
                model.public_key = "ab".repeat(32);
                open_form(&mut model, kind.clone());
                let Some(Overlay::Form(form)) = model.overlay.as_mut() else {
                    panic!("ordinary form")
                };
                let multiple = form.values.len() > 1;
                form.values[0] = "Draft".into();
                form.error = Some("Fix input".into());
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                let visible = buffer_text(&render_scrolling_overlay_at(
                    &mut terminal,
                    &mut model,
                    width,
                    height,
                ));
                assert!(visible.contains("Draft") && visible.contains("Fix input"));
                assert!(visible.contains("Esc back"));
                assert!(visible.contains("Enter submit") || visible.contains("↵ OK"));
                assert_eq!(visible.contains("Tab field"), multiple && width >= 50);
                assert!(!visible.contains("Enter restore") && !visible.contains("Enter join"));
                handle_key(
                    KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                    if form.active == usize::from(multiple)));
                handle_key(
                    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(model.overlay.is_none() && !model.should_quit);
                assert!(provider.operation.is_none());
            }
        }
    }

    #[test]
    fn tunnel_port_validation_precedes_provider_lookup() {
        let provider = Provider::new().expect("runtime");
        // No identity is supplied, so even the baseline cannot poll a connection future.
        // Invalid input must report its field error before that Provider admission check.
        for port in ["0", " 0 ", "-1", "65536", "not-a-port", ""] {
            let result = provider.runtime.block_on(apply_form(
                None,
                FormKind::Tunnel,
                vec![
                    "Fixture".into(),
                    "127.0.0.1".into(),
                    port.into(),
                    "tcp".into(),
                ],
            ));
            assert_eq!(
                result,
                Err("Port must be between 1 and 65535".into()),
                "port {port:?}",
            );
        }
        for port in ["1", "65535"] {
            let result = provider.runtime.block_on(apply_form(
                None,
                FormKind::Tunnel,
                vec![
                    "Fixture".into(),
                    "127.0.0.1".into(),
                    port.into(),
                    "tcp".into(),
                ],
            ));
            assert_eq!(
                result,
                Err("Provider identity is not ready. Refresh and retry.".into()),
                "valid boundary port {port}",
            );
        }
        assert!(provider.operation.is_none() && provider.pairing_rx.is_none());
    }

    #[test]
    fn empty_connect_validation_replaces_progress_with_inline_error() {
        let mut provider = Provider::new().expect("runtime");
        let mut model = Model::new();
        model.public_key = "ab".repeat(32);
        model.set_page(Page::People);
        handle_key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        // The real request rejects an empty ID before opening any IPC connection.
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(model.operation_pending && model.toast_owned_by_operation);
        wait_for_operation_task(&provider);
        provider.poll_operation_with(&mut model, |_, _| panic!("validation must not refresh"));
        assert!(provider.operation.is_none() && !model.operation_pending);
        assert!(model.toast.is_none() && !model.toast_owned_by_operation);
        assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
            if !form.pending && form.error.as_deref() == Some("Public connection ID is required")));
        for (width, height) in [(128, 36), (50, 18)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let visible = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            ));
            assert!(visible.contains("Public connection ID is required"));
            assert!(visible.contains("Enter submit") && visible.contains("Esc back"));
            assert!(!visible.contains("Working"));
        }
    }

    #[test]
    fn completed_form_operation_clears_only_its_own_progress_notice() {
        for case in 0..6 {
            let mut provider = Provider::new().expect("runtime");
            let mut model = Model::new();
            model.public_key = "ab".repeat(32);
            model.set_page(Page::People);
            open_form(&mut model, FormKind::Connect);
            let (release, released) = tokio::sync::oneshot::channel();
            submit_form_with(&mut model, &mut provider, |_, _| async move {
                released.await.expect("controlled completion")
            });
            match case {
                1 => handle_key(
                    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                ),
                2 => handle_key(
                    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                ),
                3 => model.notice("New independent warning", true),
                // Identical text is still a newer ordinary notification, not
                // evidence that the in-flight operation owns it.
                4 => model.notice("Working · you can keep browsing", false),
                5 => model.toast = None, // The normal expiration path.
                _ => {}
            }
            let ordinary = matches!(case, 3 | 4).then(|| model.toast.clone()).flatten();
            let before = model.toast.clone();
            provider.poll_operation_with(&mut model, |_, _| panic!("pending cannot refresh"));
            assert_eq!(model.toast, before);
            release.send(Err("Controlled failure".into())).unwrap();
            wait_for_operation_task(&provider);
            provider.poll_operation_with(&mut model, |_, _| panic!("failed cannot refresh"));
            assert_eq!(model.toast, ordinary);
            assert!(!model.toast_owned_by_operation && !model.operation_pending);
            assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                if !form.pending && form.error.as_deref() == Some("Controlled failure")));
        }
    }

    #[test]
    fn compact_account_footer_keeps_complete_actions_at_width_boundaries() {
        for ready in [false, true] {
            for width in [53, 52, 50, 49, 48, 35, 34, 26, 25, 21, 20] {
                let mut model = Model::new();
                model.public_key = "ab".repeat(32);
                model.set_page(Page::Account);
                model.ready_invite = ready.then(|| "retained invite".into());
                let mut terminal = Terminal::new(TestBackend::new(width, 18)).unwrap();
                let buffer = render_scrolling_overlay_at(&mut terminal, &mut model, width, 18);
                let footer = (0..width)
                    .map(|x| buffer[(x, 15)].symbol())
                    .collect::<String>();
                let global = (0..width)
                    .map(|x| buffer[(x, 16)].symbol())
                    .collect::<String>();
                assert!(footer.trim_end().ends_with("x logout"), "{width}: {footer}");
                assert!(
                    global.contains("? help") && global.contains("q quit"),
                    "{width}: {global}"
                );
                if !ready && width >= 49 {
                    for action in ["n device", "o policy", "c copy ID", "e key"] {
                        assert!(
                            footer.contains(action),
                            "{width}: missing {action}: {footer}"
                        );
                    }
                } else if ready && width >= 35 {
                    assert!(
                        footer.contains("n show")
                            && footer.contains("invite")
                            && footer.contains("o policy"),
                        "{width}: {footer}"
                    );
                }
                assert_eq!(model.ready_invite.is_some(), ready);
                assert!(model.overlay.is_none() && model.search.is_empty());

                model.search = "bc".repeat(32);
                let filtered = render_scrolling_overlay_at(&mut terminal, &mut model, width, 18);
                let footer = (0..width)
                    .map(|x| filtered[(x, 15)].symbol())
                    .collect::<String>();
                if width >= 30 {
                    assert!(footer.trim_end().ends_with("x logout"), "{width}: {footer}");
                } else {
                    assert!(!footer.contains("x log"), "{width}: {footer}");
                }
                assert_eq!(model.search, "bc".repeat(32));
            }
        }
    }

    #[test]
    fn workspace_notices_preserve_footer_and_welcome_help() {
        for page in [Page::People, Page::Account] {
            for (width, height) in [(128, 36), (80, 24), (50, 18), (50, 13)] {
                for error in [false, true] {
                    let mut model = Model::new();
                    model.public_key = "ab".repeat(32);
                    model.set_page(page);
                    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                    let before =
                        render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
                    assert!(
                        buffer_text(&before).contains("/ search  ? help  q quit"),
                        "workspace footer {page:?} at {width}x{height}\n{}",
                        buffer_text(&before),
                    );
                    model.notice(
                        if error {
                            "Failed\nTry again\nDetails"
                        } else {
                            "Saved\nChange kept\nReady"
                        },
                        error,
                    );
                    let after =
                        render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
                    // Compare text and style for the complete two-row footer.
                    for y in height - 3..height - 1 {
                        for x in 0..width {
                            assert_eq!(
                                after[(x, y)],
                                before[(x, y)],
                                "footer at {width}x{height} ({x},{y})"
                            );
                        }
                    }
                    let visible = buffer_text(&after);
                    for line in model.toast.as_ref().unwrap().0.lines() {
                        assert!(visible.contains(line), "notice line {line}");
                    }
                }
            }
        }
        let mut model = Model::new();
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        let before = render_scrolling_overlay_at(&mut terminal, &mut model, 80, 20);
        assert!(buffer_text(&before).contains("? help   q quit"));
        let message = "The saved account could not be opened; please try again.";
        model.notice(message, true);
        let after = render_scrolling_overlay_at(&mut terminal, &mut model, 80, 20);
        assert!(buffer_text(&after).contains("? help   q quit"));
        assert!(buffer_text(&after).contains(message));
    }

    #[test]
    fn apps_and_people_empty_states_explain_next_steps_and_search_results() {
        use centeral_sdk::protocol::{GroupMember, GroupRecord, GroupRole};
        for (width, height) in [(128, 36), (80, 24), (50, 24), (28, 24)] {
            let mut model = Model::new();
            model.public_key = "ab".repeat(32);
            model.set_page(Page::Apps);
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let visible = without_whitespace(&buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            )));
            assert!(visible.contains("Noappsregistered"));
            assert!(visible.contains("OpenanappthatsupportsCenteral."));
            assert!(visible.contains("Itappearshereafterregistering."));
            assert!(!visible.contains("sshare") && !visible.contains("dremove"));
            model.snapshot.apps.push(AppRecord {
                id: "org.notes".into(),
                display_name: "Notebook".into(),
                protocols: vec![],
            });
            model.search = "missing".into();
            let visible = without_whitespace(&buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            )));
            assert!(visible.contains("Nomatchingapps"));
            assert!(visible.contains("Press/toeditorclearthesearchwithBackspace."));
            assert!(!visible.contains("Noappsregistered"));
            model.search.clear();
            let visible = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            ));
            assert!(visible.contains("Notebook") && visible.contains("s share"));

            model.set_page(Page::People);
            model.snapshot.groups.push(GroupRecord {
                id: "own-group".into(),
                name: "Own group".into(),
                members: vec![],
                resources: vec![],
                created_at: 0,
            });
            model.search = "missing".into();
            let visible = without_whitespace(&buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            )));
            assert!(visible.contains("Nomatchingpeopleorgroups"));
            assert!(visible.contains("Press/toeditorclearthesearchwithBackspace."));
            assert!(!visible.contains("Nopeopleorgroups"));
            model.search.clear();
            // Ordinary rows remain reachable after clearing the unchanged filter.
            for count in 0..3 {
                model.snapshot.groups[0].members = (0..count)
                    .map(|_| GroupMember {
                        public_key: "cd".repeat(32),
                        role: GroupRole::Member,
                    })
                    .collect();
                let visible = buffer_text(&render_scrolling_overlay_at(
                    &mut terminal,
                    &mut model,
                    width,
                    height,
                ));
                assert!(visible.contains("Own group"));
                assert!(visible.contains(&format!("Group · {count} member")));
                assert_eq!(
                    visible.contains(&format!("Group · {count} members")),
                    count != 1
                );
            }
        }
    }

    #[test]
    fn filtered_empty_guidance_matches_real_search_editing_mode() {
        use centeral_sdk::protocol::{AccountRecord, ConnectionStatus};
        for page in [Page::Apps, Page::People] {
            for (width, height) in [(128, 36), (50, 24), (28, 24)] {
                let mut provider = Provider::new().expect("runtime");
                let mut model = Model::new();
                model.public_key = "ab".repeat(32);
                model.snapshot.apps.push(AppRecord {
                    id: "org.notes".into(),
                    display_name: "Notebook".into(),
                    protocols: vec![],
                });
                model.snapshot.people.push(AccountRecord {
                    public_key: "cd".repeat(32),
                    display_name: Some("Peer".into()),
                    status: ConnectionStatus::Connected,
                    connected_at: Some(1),
                });
                model.set_page(page);
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                handle_key(
                    KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                for character in "missing".chars() {
                    handle_key(
                        KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                        &mut model,
                        &mut provider,
                    );
                }
                assert!(model.searching && model.search == "missing" && model.list_len() == 0);
                let active = without_whitespace(&buffer_text(&render_scrolling_overlay_at(
                    &mut terminal,
                    &mut model,
                    width,
                    height,
                )));
                assert!(active.contains("Nomatching"));
                assert!(active.contains("TypeorBackspacetoedit.Esc/Enterfinishes."));
                assert!(!active.contains("Press/toedit"));
                handle_key(
                    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(!model.searching && model.search == "missing" && model.list_len() == 0);
                let inactive = without_whitespace(&buffer_text(&render_scrolling_overlay_at(
                    &mut terminal,
                    &mut model,
                    width,
                    height,
                )));
                assert!(inactive.contains("Press/toeditorclearthesearchwithBackspace."));
                assert!(!inactive.contains("TypeorBackspacetoedit."));
                handle_key(
                    KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                handle_key(
                    KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert_eq!(model.search, "missin");
                let edited = without_whitespace(&buffer_text(&render_scrolling_overlay_at(
                    &mut terminal,
                    &mut model,
                    width,
                    height,
                )));
                assert!(edited.contains("TypeorBackspacetoedit."));
                for _ in 0..6 {
                    handle_key(
                        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
                        &mut model,
                        &mut provider,
                    );
                }
                handle_key(
                    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(!model.searching && model.search.is_empty() && model.list_len() == 1);
                let cleared = buffer_text(&render_scrolling_overlay_at(
                    &mut terminal,
                    &mut model,
                    width,
                    height,
                ));
                assert!(cleared.contains(if page == Page::Apps {
                    "Notebook"
                } else {
                    "Peer"
                }));
                assert!(!cleared.contains("No matching"));
                assert_eq!(model.selection(), 0);
                assert!(provider.operation.is_none() && provider.pairing_rx.is_none());
            }
        }
    }

    #[test]
    fn connection_request_direction_controls_visible_response_actions() {
        let incoming_peer = "cd".repeat(32);
        let outgoing_peer = "ef".repeat(32);
        for (width, height) in [(128, 36), (80, 24), (50, 18), (40, 18)] {
            for incoming in [false, true] {
                for filtered in [false, true] {
                    let mut provider = Provider::new().expect("runtime");
                    let mut model = Model::new();
                    model.public_key = "ab".repeat(32);
                    model.set_page(Page::People);
                    model.snapshot.connection_requests =
                        [(true, &incoming_peer), (false, &outgoing_peer)]
                            .into_iter()
                            .map(|(incoming, peer)| ConnectionRequestRecord {
                                id: format!("request-{incoming}"),
                                public_key: peer.clone(),
                                incoming,
                                message: None,
                                created_at: 1,
                            })
                            .collect();
                    let peer = if incoming {
                        &incoming_peer
                    } else {
                        &outgoing_peer
                    };
                    model.set_selection(if incoming { 0 } else { 1 });
                    if filtered {
                        model.search = peer.clone();
                        model.set_selection(0);
                    }
                    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                    let buffer =
                        render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
                    let visible = buffer_text(&buffer);
                    let footer = (0..width)
                        .map(|x| buffer[(x, height - 3)].symbol())
                        .collect::<String>();
                    assert!(
                        visible.contains(&short_key(peer)),
                        "{width}x{height}: {visible}"
                    );
                    assert!(
                        visible.contains("? help") && visible.contains("q quit"),
                        "{width}x{height}, incoming={incoming}, filtered={filtered}: {visible}"
                    );
                    assert_eq!(
                        footer.contains("a/r"),
                        incoming,
                        "{width}x{height}, incoming={incoming}, filtered={filtered}: {footer}"
                    );
                    assert!(footer.contains("n connect") || footer.contains("n/g"));
                    assert!(footer.contains("g group") || footer.contains("n/g"));
                    assert!(!footer.contains("m member") && !footer.contains("n/g/m"));
                    assert!(!footer.contains("d remove"));
                    if incoming {
                        assert!(visible.contains("Incoming request"));
                        if width == 128 {
                            assert!(visible.contains("A accept") && visible.contains("R decline"));
                        }
                    } else {
                        assert!(visible.contains("Outgoing · waiting"));
                        assert!(!visible.contains("A accept") && !visible.contains("R decline"));
                        if width == 128 {
                            assert!(visible.contains("Outgoing request"));
                            assert!(visible.contains("Waiting for peer response"));
                        }
                        for key in ['a', 'r'] {
                            handle_key(
                                KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE),
                                &mut model,
                                &mut provider,
                            );
                            assert!(provider.operation.is_none() && !model.operation_pending);
                            assert!(model.toast.is_none(), "outgoing response keys do no work");
                        }
                    }
                    assert_eq!(model.search, if filtered { peer.as_str() } else { "" });
                    assert_eq!(model.snapshot.connection_requests.len(), 2);
                }
            }
        }
    }

    mod request_freshness_regressions {
        use super::*;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        const SEED: [u8; 32] = [146; 32];

        // A small authenticated registry fixture, read through the production
        // loader. No Provider service, IPC, account file or peer is started.
        fn write_requests(base: &Path, pairing: bool, present: bool) {
            use blake2::{Blake2b512, Digest};
            use chacha20poly1305::{
                XChaCha20Poly1305, XNonce,
                aead::{AeadInOut, KeyInit},
            };
            let id = hex::encode([147; 32]);
            let mut state = serde_json::json!({
                "local_public_key": account::public_key_hex(&KeyPair::from_seed(SEED))
            });
            if present && pairing {
                state["device_pairing_requests"] = serde_json::json!([{
                    "id": id, "device_name": "Freshness tablet", "platform": "fixture",
                    "requested_at": 1, "expires_at": u64::MAX, "code_hash": "00".repeat(32)
                }]);
            } else if present {
                state["connection_requests"] = serde_json::json!([{
                    "id": id, "public_key": hex::encode([148; 32]),
                    "incoming": true, "message": "Freshness connection", "created_at": 1
                }]);
            }
            let mut hash = Blake2b512::new();
            hash.update(b"centeral/state-at-rest/v1");
            hash.update(SEED);
            let digest = hash.finalize();
            let mut key = [0; 32];
            key.copy_from_slice(&digest[..32]);
            let nonce = rand::random::<[u8; 24]>();
            let mut payload = serde_json::to_vec(&state).unwrap();
            let tag = XChaCha20Poly1305::new((&key).into())
                .encrypt_inout_detached(&XNonce::from(nonce), b"", payload.as_mut_slice().into())
                .unwrap();
            let mut bytes = b"CTRAL1".to_vec();
            bytes.extend_from_slice(&nonce);
            bytes.extend_from_slice(&payload);
            bytes.extend_from_slice(&tag);
            std::fs::create_dir_all(base.join("service")).unwrap();
            std::fs::write(base.join("service/registry.json"), bytes).unwrap();
        }

        fn fixture(base: &Path, pairing: bool) -> (Provider, Model) {
            write_requests(base, pairing, true);
            let mut provider = Provider::new().unwrap();
            let mut model = Model::new();
            model.public_key = account::public_key_hex(&KeyPair::from_seed(SEED));
            model.base_path = base.to_path_buf();
            model.provider_online = true;
            model.set_page(if pairing { Page::Account } else { Page::People });
            provider.refresh_with_account_loader(&mut model, || Ok(Some(KeyPair::from_seed(SEED))));
            assert_eq!(model.snapshot.local_public_key, model.public_key);
            assert_eq!(model.list_len(), 1);
            (provider, model)
        }

        fn submit(
            model: &mut Model,
            provider: &mut Provider,
            accept: bool,
            calls: &Arc<AtomicUsize>,
        ) {
            let calls = calls.clone();
            respond_selected_with(model, provider, accept, move |_, _, _, _| async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
        }

        #[test]
        fn response_failure_or_failed_refresh_blocks_retained_row_until_reconciled() {
            for pairing in [false, true] {
                for accept in [false, true] {
                    for outcome in 0..3 {
                        for remains in [false, true] {
                            let temp = tempfile::tempdir().unwrap();
                            let (mut provider, mut model) = fixture(temp.path(), pairing);
                            let initial_row = model.selected_row_identity();
                            let calls = Arc::new(AtomicUsize::new(0));
                            let sent = calls.clone();
                            respond_selected_with(
                                &mut model,
                                &mut provider,
                                accept,
                                move |_, actual_pairing, _, decision| async move {
                                    assert_eq!((actual_pairing, decision), (pairing, accept));
                                    sent.fetch_add(1, Ordering::SeqCst);
                                    match outcome {
                                        0 => Ok(()),
                                        1 => Err("Response reply unavailable".into()),
                                        _ => panic!("fixture response worker stopped"),
                                    }
                                },
                            );
                            wait_for_operation_task(&provider);
                            std::fs::write(
                                temp.path().join("service/registry.json"),
                                b"unreadable fixture",
                            )
                            .unwrap();
                            provider.registry_modified = None;
                            let reads = std::cell::Cell::new(0);
                            provider.poll_operation_with(&mut model, |provider, model| {
                                provider.refresh_with_account_loader(model, || {
                                    reads.set(reads.get() + 1);
                                    Ok(Some(KeyPair::from_seed(SEED)))
                                });
                            });
                            assert!(provider.operation.is_none() && !model.operation_pending);
                            assert_eq!(model.selected_row_identity(), initial_row);
                            assert_eq!(
                                model.list_len(),
                                1,
                                "failed read retains the displayed row"
                            );
                            let notice = model.toast.clone();
                            submit(&mut model, &mut provider, !accept, &calls);
                            let duplicate = provider.operation.is_some();
                            if duplicate {
                                wait_for_operation_task(&provider);
                                provider.poll_operation_with(&mut model, |_, _| {});
                            }
                            assert!(
                                !duplicate,
                                "a response row retained after failed reconciliation must not dispatch again"
                            );
                            assert_eq!(calls.load(Ordering::SeqCst), 1);
                            assert_eq!(reads.get(), 1, "even an uncertain response must refresh");
                            assert_eq!(
                                model.toast, notice,
                                "blocked retry preserves the original outcome"
                            );

                            // A wrong or missing current account cannot release the restriction.
                            for unavailable in [false, true] {
                                provider.refresh_with_account_loader(&mut model, || {
                                    Ok(unavailable.then(|| KeyPair::from_seed([149; 32])))
                                });
                                submit(&mut model, &mut provider, accept, &calls);
                                assert!(provider.operation.is_none());
                            }

                            // Browsing and an unrelated draft remain usable while recovery retries.
                            let page = model.page;
                            handle_key(
                                KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
                                &mut model,
                                &mut provider,
                            );
                            assert_eq!(model.page, Page::Apps);
                            model.set_page(Page::People);
                            open_form(&mut model, FormKind::Connect);
                            let Some(Overlay::Form(form)) = model.overlay.as_mut() else {
                                panic!("unrelated connection form remains available");
                            };
                            form.values[0] = "unsent draft".into();
                            provider.refresh_with_account_loader(&mut model, || {
                                Err("Read still unavailable".into())
                            });
                            assert!(
                                matches!(&model.overlay, Some(Overlay::Form(form)) if form.values[0] == "unsent draft")
                            );
                            model.overlay = None;
                            model.set_page(page);

                            write_requests(temp.path(), pairing, remains);
                            provider.refresh_with_account_loader(&mut model, || {
                                Ok(Some(KeyPair::from_seed(SEED)))
                            });
                            submit(&mut model, &mut provider, accept, &calls);
                            assert_eq!(
                                provider.operation.is_some(),
                                remains,
                                "only a genuinely remaining row can retry"
                            );
                            if remains {
                                wait_for_operation_task(&provider);
                                provider.poll_operation_with(&mut model, |provider, model| {
                                    provider.refresh_with_account_loader(model, || {
                                        Ok(Some(KeyPair::from_seed(SEED)))
                                    });
                                });
                            }
                            assert_eq!(calls.load(Ordering::SeqCst), if remains { 2 } else { 1 });
                        }
                    }
                }
            }
        }

        #[test]
        fn pending_read_does_not_replace_forced_post_response_read() {
            for pairing in [false, true] {
                for accept in [false, true] {
                    let temp = tempfile::tempdir().unwrap();
                    let (mut provider, mut model) = fixture(temp.path(), pairing);
                    let (release, released) = tokio::sync::oneshot::channel::<()>();
                    respond_selected_with(
                        &mut model,
                        &mut provider,
                        accept,
                        move |_, _, _, _| async move {
                            let _ = released.await;
                            Ok(())
                        },
                    );
                    let task = provider.operation.as_ref().unwrap().task.id();
                    // A periodic read really succeeds while the response is held.
                    provider.registry_modified = None;
                    let reads = std::cell::Cell::new(0);
                    provider.refresh_with_account_loader(&mut model, || {
                        reads.set(reads.get() + 1);
                        Ok(Some(KeyPair::from_seed(SEED)))
                    });
                    assert_eq!(reads.get(), 1);
                    let modified = provider.registry_modified;
                    assert!(modified.is_some());
                    assert_eq!(registry_modified(temp.path()), modified);
                    let calls = Arc::new(AtomicUsize::new(0));
                    submit(&mut model, &mut provider, !accept, &calls);
                    assert_eq!(provider.operation.as_ref().unwrap().task.id(), task);
                    release.send(()).unwrap();
                    wait_for_operation_task(&provider);
                    provider.poll_operation_with(&mut model, |provider, model| {
                        provider.refresh_with_account_loader(model, || {
                            reads.set(reads.get() + 1);
                            Ok(Some(KeyPair::from_seed(SEED)))
                        });
                    });
                    assert_eq!(
                        registry_modified(temp.path()),
                        modified,
                        "fixture metadata did not change"
                    );
                    assert_eq!(
                        reads.get(),
                        2,
                        "completion requires a new read even with the same mtime"
                    );
                    submit(&mut model, &mut provider, accept, &calls);
                    assert!(provider.operation.is_some(), "fresh retained row may retry");
                    wait_for_operation_task(&provider);
                    provider.poll_operation_with(&mut model, |_, _| {});
                    assert_eq!(calls.load(Ordering::SeqCst), 1);
                }
            }
        }

        #[test]
        fn rejected_response_preserves_admission_and_stale_rows_explain_recovery() {
            for pairing in [false, true] {
                let temp = tempfile::tempdir().unwrap();
                let (mut provider, mut model) = fixture(temp.path(), pairing);
                let (release, released) = tokio::sync::oneshot::channel::<()>();
                provider.start_operation(&mut model, None, async move {
                    let _ = released.await;
                    Err("Unrelated operation failed".into())
                });
                let task = provider.operation.as_ref().unwrap().task.id();
                let calls = Arc::new(AtomicUsize::new(0));
                submit(&mut model, &mut provider, true, &calls);
                assert_eq!(provider.operation.as_ref().unwrap().task.id(), task);
                release.send(()).unwrap();
                wait_for_operation_task(&provider);
                provider.poll_operation_with(&mut model, |_, _| {
                    panic!("unrelated error does not refresh")
                });
                submit(&mut model, &mut provider, true, &calls);
                assert!(
                    provider.operation.is_some(),
                    "rejected response must not retire eligibility"
                );
                wait_for_operation_task(&provider);
                provider.poll_operation_with(&mut model, |provider, model| {
                    provider.refresh_with_account_loader(model, || Err("Read unavailable".into()));
                });
                let row = model.selected_row_identity().unwrap();
                if pairing {
                    model.ready_invite = Some("fixture ready invite".into());
                    model.snapshot.device_pairing_requests[0].device_name =
                        "Long fixture device ".repeat(5);
                }
                for (width, height) in [(128, 36), (50, 18)] {
                    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                    model.overlay = None;
                    let visible = buffer_text(&render_scrolling_overlay_at(
                        &mut terminal,
                        &mut model,
                        width,
                        height,
                    ));
                    assert!(
                        !visible.contains("a/r"),
                        "stale rows must not advertise response shortcuts"
                    );
                    assert!(visible.to_lowercase().contains("requests updating"));
                    assert!(visible.contains("help") && visible.contains("quit"));
                    if pairing {
                        assert!(visible.contains("invite") && visible.contains("logout"));
                    }
                    model.overlay = Some(Overlay::Details {
                        account: model.public_key.clone(),
                        row: row.clone(),
                        scroll: 0,
                    });
                    let visible = buffer_text(&render_scrolling_overlay_at(
                        &mut terminal,
                        &mut model,
                        width,
                        height,
                    ));
                    assert!(
                        visible.contains("retrying automatically"),
                        "details explain automatic recovery"
                    );
                    assert!(
                        !visible.contains("A accept")
                            && !visible.contains("A approve")
                            && !visible.contains("R decline")
                    );
                }
            }
        }
    }

    #[test]
    fn request_response_routing_preserves_pairing_and_clears_settled_actions() {
        use centeral_sdk::protocol::{AccountRecord, DevicePairingRequestRecord};

        for incoming in [false, true] {
            for accept in [false, true] {
                let mut provider = Provider::new().expect("runtime");
                let mut model = Model::new();
                model.public_key = "ab".repeat(32);
                model.snapshot.local_public_key = model.public_key.clone();
                model.set_page(Page::People);
                let peer = "cd".repeat(32);
                model
                    .snapshot
                    .connection_requests
                    .push(ConnectionRequestRecord {
                        id: "selected-request".into(),
                        public_key: peer.clone(),
                        incoming,
                        message: None,
                        created_at: 1,
                    });
                let mut settled = model.snapshot.clone();
                settled.connection_requests.clear();
                if accept {
                    settled.people.push(AccountRecord {
                        public_key: peer.clone(),
                        display_name: Some("Connected peer".into()),
                        status: ConnectionStatus::Connected,
                        connected_at: Some(2),
                    });
                }
                if incoming {
                    // Exercise the production selection, worker and completion path
                    // with only the management call replaced; no account or IPC I/O.
                    let (sent, received) = std::sync::mpsc::channel();
                    respond_selected_with(
                        &mut model,
                        &mut provider,
                        accept,
                        move |_, pairing, id, decision| {
                            sent.send((pairing, id, decision))
                                .expect("record selected response");
                            std::future::ready(Ok(()))
                        },
                    );
                    assert!(model.operation_pending);
                    wait_for_operation_task(&provider);
                    assert_eq!(
                        received.try_recv().unwrap(),
                        (false, "selected-request".into(), accept)
                    );
                    provider.poll_operation_with(&mut model, |_, model| {
                        model.replace_snapshot_preserving_selection(settled);
                    });
                } else {
                    // An ordinary remote decision removes the outgoing pending row.
                    model.replace_snapshot_preserving_selection(settled);
                }
                assert!(provider.operation.is_none() && !model.operation_pending);
                assert!(model.snapshot.connection_requests.is_empty());
                for key in ['a', 'r'] {
                    handle_key(
                        KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE),
                        &mut model,
                        &mut provider,
                    );
                    assert!(
                        provider.operation.is_none(),
                        "settled rows cannot respond again"
                    );
                }
                for (width, height) in [(128, 36), (50, 18)] {
                    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                    let visible = buffer_text(&render_scrolling_overlay_at(
                        &mut terminal,
                        &mut model,
                        width,
                        height,
                    ));
                    assert!(visible.contains(if accept {
                        "Connected peer"
                    } else {
                        "No people or groups"
                    }));
                    for stale in [
                        "Incoming request",
                        "Outgoing",
                        "A accept",
                        "R decline",
                        "a/r",
                    ] {
                        assert!(!visible.contains(stale), "{width}x{height}: {stale}");
                    }
                }
            }
        }

        for accept in [false, true] {
            let mut provider = Provider::new().expect("runtime");
            let mut model = Model::new();
            model.public_key = "ab".repeat(32);
            model.set_page(Page::Account);
            model
                .snapshot
                .device_pairing_requests
                .push(DevicePairingRequestRecord {
                    id: "device-request".into(),
                    device_name: "Test device".into(),
                    platform: "test".into(),
                    requested_at: 1,
                    expires_at: 100,
                });
            let (sent, received) = std::sync::mpsc::channel();
            respond_selected_with(
                &mut model,
                &mut provider,
                accept,
                move |_, pairing, id, decision| {
                    sent.send((pairing, id, decision))
                        .expect("record pairing response");
                    std::future::ready(Ok(()))
                },
            );
            wait_for_operation_task(&provider);
            assert_eq!(
                received.try_recv().unwrap(),
                (true, "device-request".into(), accept)
            );
            provider.poll_operation_with(&mut model, |_, model| {
                let mut settled = model.snapshot.clone();
                settled.device_pairing_requests.clear();
                model.replace_snapshot_preserving_selection(settled);
            });
            for key in ['a', 'r'] {
                handle_key(
                    KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(provider.operation.is_none());
            }
        }
    }

    #[test]
    fn selected_row_footer_keeps_global_actions_at_width_boundaries() {
        for filtered in [false, true] {
            let mut model = details_fixture();
            model.set_page(Page::Apps);
            if filtered {
                model.search = "org.details".into();
            }
            let selected = model.selected_row_identity().expect("selected app");
            let mut terminal = Terminal::new(TestBackend::new(128, 24)).unwrap();
            // Include both sides of each compact-label boundary, including
            // the old one-column-short navigation and Details thresholds.
            for width in [20, 24, 25, 32, 33, 39, 40, 42, 43, 56, 57, 80, 128] {
                let buffer = render_scrolling_overlay_at(&mut terminal, &mut model, width, 24);
                let global = (0..width)
                    .map(|x| buffer[(x, 22)].symbol())
                    .collect::<String>();
                for action in ["/", "? help", "q quit"] {
                    assert!(
                        global.contains(action),
                        "missing {action} at {width} columns, filtered={filtered}: {global}"
                    );
                }
                if width >= 25 {
                    assert!(global.contains("Enter"), "{width}: {global}");
                }
                if width >= 33 {
                    assert!(global.contains("Enter details"), "{width}: {global}");
                }
                if width >= 40 {
                    assert!(global.contains("/ search"), "{width}: {global}");
                }
                if width >= 57 {
                    assert!(global.contains("1–5 navigate"), "{width}: {global}");
                }
                assert_eq!(model.selected_row_identity().as_ref(), Some(&selected));
                assert_eq!(model.search, if filtered { "org.details" } else { "" });
                assert!(model.overlay.is_none() && !model.should_quit);
            }
        }
    }

    #[test]
    fn full_peer_id_filter_preserves_complete_actions_and_selected_peer() {
        use centeral_sdk::protocol::{AccountRecord, ConnectionStatus};
        let peer = "bc".repeat(32);
        for (width, height) in [(128, 36), (80, 24), (50, 24), (40, 24), (28, 24)] {
            let mut provider = Provider::new().expect("runtime");
            let mut model = Model::new();
            model.public_key = "ab".repeat(32);
            model.snapshot.people.push(AccountRecord {
                public_key: peer.clone(),
                display_name: Some("Connected peer".into()),
                status: ConnectionStatus::Connected,
                connected_at: Some(1),
            });
            model.set_page(Page::People);
            handle_key(
                KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            for character in peer.chars() {
                handle_key(
                    KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
            }
            handle_key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert_eq!(model.search, peer);
            assert!(!model.searching && model.list_len() == 1 && model.selection() == 0);
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let buffer = render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
            let visible = buffer_text(&buffer);
            let footer = (0..width)
                .map(|x| buffer[(x, height - 3)].symbol())
                .collect::<String>();
            assert!(visible.contains("Connected peer"));
            assert!(footer.contains("/…") && footer.contains("bcbcbcbc"));
            if width >= 50 {
                for action in ["n connect", "g group", "d remove"] {
                    assert!(
                        footer.contains(action),
                        "missing {action} in {width}x{height}: {footer}"
                    );
                }
            } else if width == 40 {
                assert!(footer.contains("n/g  d remove"), "{footer}");
            } else {
                assert!(!footer.contains('·') && !footer.contains("n/g"));
            }
            let global = (0..width)
                .map(|x| buffer[(x, height - 2)].symbol())
                .collect::<String>();
            for action in ["Enter", "/", "? help", "q quit"] {
                assert!(global.contains(action), "{width}x{height}: {global}");
            }
            if width >= 40 {
                assert!(global.contains("Enter details") && global.contains("/ search"));
            }
            let selected = model.selected_row_identity().expect("filtered peer");
            handle_key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(
                matches!(model.overlay.as_ref(), Some(Overlay::Details { row, .. })
                if row == &selected)
            );
            handle_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(model.overlay.is_none() && !model.should_quit);
            assert_eq!(model.selected_row_identity().as_ref(), Some(&selected));
            assert_eq!(model.search, peer);
            assert_eq!(model.snapshot.people[0].public_key, peer);
            assert!(!footer.contains("m member") && !footer.contains("n/g/m"));
            assert!(
                !footer.contains("a/r"),
                "connected peers have no pending response"
            );
            assert!(provider.operation.is_none() && provider.pairing_rx.is_none());
        }
    }

    #[test]
    fn people_group_and_empty_selection_show_only_applicable_shortcuts() {
        use centeral_sdk::protocol::GroupRecord;
        let query = "cd".repeat(32);
        for (width, height) in [(128, 36), (50, 24), (40, 24), (18, 24)] {
            for has_group in [false, true] {
                for filtered in [false, true] {
                    let mut model = Model::new();
                    model.public_key = "ab".repeat(32);
                    model.set_page(Page::People);
                    if has_group {
                        model.snapshot.groups.push(GroupRecord {
                            id: query.clone(),
                            name: "Selected group".into(),
                            members: vec![],
                            resources: vec![],
                            created_at: 0,
                        });
                    }
                    if filtered {
                        model.search = query.clone();
                    }
                    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                    let buffer =
                        render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
                    let footer = (0..width)
                        .map(|x| buffer[(x, height - 3)].symbol())
                        .collect::<String>();
                    let expected = if width == 18 {
                        "1–5 pages / search"
                    } else if has_group {
                        if width == 40 || (filtered && width == 50) {
                            "n/g/m  d remove"
                        } else {
                            "n connect  g group  m member  d remove"
                        }
                    } else {
                        "n connect  g group"
                    };
                    assert!(
                        footer.contains(expected),
                        "{width}x{height}, group={has_group}, filtered={filtered}: {footer}"
                    );
                    if width == 18 {
                        let visible = buffer_text(&buffer);
                        assert!(visible.contains("Resize terminal"));
                        assert!(visible.contains("? help q quit"));
                    }
                    assert_eq!(
                        footer.contains("m member") || footer.contains("n/g/m"),
                        has_group && width != 18
                    );
                    assert_eq!(footer.contains("d remove"), has_group && width != 18);
                    assert!(buffer_text(&buffer).contains("? help"));
                    assert!(!footer.contains("a/r"));
                    assert_eq!(model.list_len(), usize::from(has_group));
                    assert_eq!(model.search, if filtered { query.as_str() } else { "" });
                    assert!(model.overlay.is_none());
                }
            }
        }
    }

    #[test]
    fn long_search_keeps_shortcuts_visible_without_changing_query_or_editing() {
        for (width, height) in [(128, 36), (80, 24), (50, 24)] {
            let mut provider = Provider::new().expect("runtime");
            let mut model = Model::new();
            model.public_key = "ab".repeat(32);
            model.set_page(Page::People);
            let query = format!("{}界e\u{301}👩\u{200d}💻Z", "ab".repeat(32));
            model.search = query.clone();
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let buffer = render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
            let visible = buffer_text(&buffer);
            let footer = (0..width)
                .map(|x| buffer[(x, height - 3)].symbol())
                .collect::<String>();
            // The wide footer fits this query after unavailable actions are omitted.
            // Narrow footers reserve their actual content width for the same tail.
            let expected_query = match width {
                128 => format!("/{query}"),
                80 => format!("/…{}", input_tail(&query, 51)),
                50 => format!("/…{}", input_tail(&query, 21)),
                _ => unreachable!(),
            };
            assert!(
                without_whitespace(&footer).contains(&without_whitespace(&expected_query)),
                "{width}x{height}: {footer}"
            );
            assert_eq!(footer.contains("/…"), width != 128);
            assert!(visible.contains("/ search  ? help  q quit"));
            assert!(without_whitespace(&visible).contains("界e\u{301}👩\u{200d}💻Z"));
            assert_eq!(model.search, query);
            handle_key(
                KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            handle_key(
                KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            let mut expected = query.clone();
            expected.pop();
            assert_eq!(model.search, expected);
            let visible = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            ));
            assert!(visible.contains('█') && visible.contains("Esc/Enter done"));
            assert!(!visible.contains("/ search  ? help  q quit"));
            handle_key(
                KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            expected.push('?');
            assert_eq!(model.search, expected);
            assert!(model.overlay.is_none() && !model.should_quit);
            handle_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(!model.searching && model.search == expected);
            let visible = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            ));
            assert!(visible.contains("/ search  ? help  q quit"));
        }
    }

    #[test]
    fn inactive_tunnel_target_id_elides_without_changing_acl_or_editable_value() {
        use centeral_sdk::protocol::{Target, TunnelRecord, TunnelTransport};

        let target_id = "437a772297f093d901bd44a6cb78e4650b56f6bae54538ace974ab960b5f26bf";
        for (width, height) in [(128, 36), (50, 24)] {
            let mut provider = Provider::new().expect("runtime");
            let mut model = Model::new();
            model.public_key = "ab".repeat(32);
            model.set_page(Page::Tunnels);
            model.snapshot.tunnels.push(TunnelRecord {
                endpoint_protocol: Default::default(),
                owner_app: "org.fixture".into(),
                id: "fixture-tcp".into(),
                display_name: "Fixture TCP".into(),
                transport: TunnelTransport::Tcp,
                host: "127.0.0.1".into(),
                port: 12345,
                allowed: Vec::new(),
            });
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            for (count, wording) in [
                (0, "Tcp · 0 targets"),
                (1, "Tcp · 1 target"),
                (2, "Tcp · 2 targets"),
            ] {
                model.snapshot.tunnels[0].allowed = (0..count)
                    .map(|index| Target::Account {
                        public_key: if index == 0 {
                            target_id.to_string()
                        } else {
                            "ef".repeat(32)
                        },
                    })
                    .collect();
                let visible = buffer_text(&render_scrolling_overlay_at(
                    &mut terminal,
                    &mut model,
                    width,
                    height,
                ));
                assert!(visible.contains(wording), "{width}x{height}: {visible}");
                assert!(!visible.contains("1 targets"));
            }
            model.snapshot.tunnels[0].allowed.truncate(1);
            handle_key(
                KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                if matches!(form.kind, FormKind::TunnelAccess) && form.active == 2));
            handle_key(
                KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            for character in target_id.chars() {
                handle_key(
                    KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
            }
            handle_key(
                KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                if form.active == 4 && form.values[3] == target_id));
            let inactive = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            ));
            let target_row = inactive
                .lines()
                .skip_while(|line| !line.contains("Target ID"))
                .nth(1)
                .expect("the target value follows its visible label");
            assert!(
                target_row.contains(&target_id[..8])
                    && target_row.contains('…')
                    && target_row.contains(&target_id[target_id.len() - 8..]),
                "{width}x{height} inactive target: {target_row}"
            );
            assert!(!target_row.contains(target_id));

            handle_key(
                KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
                &mut model,
                &mut provider,
            );
            assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                if form.active == 3 && form.values[3] == target_id));
            let active = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            ));
            let active_row = active
                .lines()
                .skip_while(|line| !line.contains("Target ID"))
                .nth(1)
                .expect("editing keeps the target label and value visible");
            assert!(
                active_row.contains(&format!("{}█", &target_id[target_id.len() - 8..])),
                "{width}x{height} editable target: {active_row}"
            );
            assert!(!active_row.contains('…'));
            handle_key(
                KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                if form.values[3] == target_id[..target_id.len() - 1]));
            assert!(matches!(model.snapshot.tunnels[0].allowed.as_slice(),
                [Target::Account { public_key }] if public_key == target_id));
            assert!(provider.operation.is_none() && provider.pairing_rx.is_none());
        }
    }

    #[test]
    fn join_form_keeps_keyboard_actions_and_fields_visible_after_validation_errors() {
        for (width, height) in [(128, 36), (50, 18), (32, 18), (28, 18)] {
            let mut provider = Provider::new().expect("runtime");
            let mut model = Model::new();
            handle_key(
                KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
            let initial = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            ));
            assert!(initial.contains("Pairing code") && initial.contains("Device name"));
            assert!(initial.contains("Esc back"));
            assert!(initial.contains("Enter join") || initial.contains("↵ OK"));
            for with_name in [false, true] {
                if with_name {
                    handle_key(
                        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
                        &mut model,
                        &mut provider,
                    );
                    for character in "Desk".chars() {
                        handle_key(
                            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                            &mut model,
                            &mut provider,
                        );
                    }
                    assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                        if form.active == 1 && form.values[1] == "Desk" && form.error.is_none()));
                }
                // Empty-code validation runs through the real Enter handler,
                // before any pairing task or account storage can be touched.
                handle_key(
                    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                    if form.error.as_deref() == Some("Pairing code or invite is required")
                        && !form.pending && !form.restore_saved && form.values[0].is_empty()));
                assert!(provider.pairing_rx.is_none() && provider.operation.is_none());
                let visible = buffer_text(&render_scrolling_overlay_at(
                    &mut terminal,
                    &mut model,
                    width,
                    height,
                ));
                // The field label and discoverable full-error control remain
                // visible without displacing either editable field or footer.
                assert!(visible.contains("Pairing code"));
                assert!(visible.contains("F2 error"));
                assert!(visible.contains("Device name"));
                assert_eq!(visible.contains("Desk"), with_name);
                assert!(visible.contains("Esc back"));
                if width == 28 {
                    assert!(visible.contains("↵ OK Esc back"));
                } else {
                    assert!(visible.contains("Enter join"));
                }
                if width >= 50 {
                    assert!(visible.contains("Tab field"));
                }
                assert!(!visible.contains("Enter restore") && !visible.contains("Esc cancel"));
            }
            handle_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(model.overlay.is_none() && !model.should_quit);
            assert!(provider.pairing_rx.is_none() && provider.operation.is_none());
        }
    }

    #[test]
    fn join_pairing_failure_retains_visible_draft_until_explicit_retry_succeeds() {
        let mut provider = Provider::new().expect("runtime");
        let mut model = Model::new();
        open_form(&mut model, FormKind::JoinDevice);
        let values = vec![
            " CNT-AAAA-BBBB-CCCC-DDDD-EEEE ".to_string(),
            " My terminal ".to_string(),
        ];
        if let Some(Overlay::Form(form)) = model.overlay.as_mut() {
            form.values = values.clone();
            form.error = Some("previous error".into());
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        submit_form_with_pairing(
            &mut model,
            &mut provider,
            |_, _| async { panic!("joining must not use generic RPC") },
            |provider, payload, name| {
                assert_eq!(payload, "CNT-AAAA-BBBB-CCCC-DDDD-EEEE");
                assert_eq!(name, "My terminal");
                provider.pairing_rx = Some(receiver);
                Ok(())
            },
        );
        assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
            if form.pending && form.error.is_none() && form.values == values));
        for (width, height, caption) in [
            (
                128,
                36,
                "Waiting · Esc discard · Ctrl+C quit after completion",
            ),
            (
                58,
                20,
                "Waiting · Esc discard · Ctrl+C quit after completion",
            ),
            (57, 20, "Esc discard · Ctrl+C quit after completion"),
            (48, 20, "Esc discard · Ctrl+C quit after completion"),
            (47, 20, "Waiting · Esc discard"),
            (27, 20, "Waiting · Esc discard"),
            (26, 20, "Esc discard"),
            (20, 8, "Esc discard"),
        ] {
            let mut terminal =
                Terminal::new(TestBackend::new(width, height)).expect("pending terminal");
            let pending = render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
            let visible = buffer_text(&pending);
            assert!(visible.contains(caption), "{width}x{height}: {visible}");
            assert!(!visible.contains("Esc hide"));
            assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                if form.pending && form.active == 0 && form.values == values));
            assert!(provider.pairing_rx.is_some());
        }
        for key in [
            KeyCode::Char('x'),
            KeyCode::Backspace,
            KeyCode::Tab,
            KeyCode::Enter,
        ] {
            handle_key(
                KeyEvent::new(key, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                if form.pending && form.active == 0 && form.values == values));
        }
        submit_form_with_pairing(
            &mut model,
            &mut provider,
            |_, _| async { panic!("pending pairing must not submit") },
            |_, _, _| panic!("pending pairing must not be duplicated"),
        );
        assert!(provider.poll_pairing().is_none());
        // This controlled result represents rejection after local validation.
        // It never invokes default-profile enrollment recovery or networking.
        let error = "Device approval was declined";
        sender
            .send(Err(error.into()))
            .expect("owned pairing receiver");
        let result = provider.poll_pairing().expect("pairing failure");
        finish_pairing_result(&mut model, result, |_, _| {
            panic!("failed pairing cannot start Provider")
        });
        assert!(provider.pairing_rx.is_none());
        assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
            if !form.pending && form.values == values && form.error.as_deref() == Some(error)));
        assert!(model.toast.is_none());
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        for _ in 0..2 {
            let visible = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                80,
                24,
            ));
            assert!(visible.contains("CNT-AAAA-BBBB-CCCC-DDDD-EEEE"));
            assert!(visible.contains("My terminal"));
            assert!(visible.contains(error));
            model.tick += 100;
            model.toast = None;
        }
        handle_key(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
            if !form.pending && form.error.is_none() && form.values[0] == " CNT-AAAA-BBBB-CCCC-DDDD-EEEE" && form.values[1] == values[1]));
        let (sender, receiver) = std::sync::mpsc::channel();
        submit_form_with_pairing(
            &mut model,
            &mut provider,
            |_, _| async { panic!("retry must use pairing") },
            |provider, payload, name| {
                assert_eq!(payload, "CNT-AAAA-BBBB-CCCC-DDDD-EEEE");
                assert_eq!(name, "My terminal");
                provider.pairing_rx = Some(receiver);
                Ok(())
            },
        );
        sender
            .send(Ok(KeyPair::from_seed([83; 32])))
            .expect("retained receiver");
        let result = provider.poll_pairing().expect("successful retry");
        let mut starts = 0;
        finish_pairing_result(&mut model, result, |model, _| {
            starts += 1;
            assert!(
                model.overlay.is_none(),
                "clear capability before Provider startup"
            );
            Ok(())
        });
        assert_eq!(starts, 1);
        assert!(model.overlay.is_none() && provider.pairing_rx.is_none());
    }

    #[test]
    fn dismissed_join_form_never_reappears_after_pairing_completion() {
        for show_help in [false, true] {
            for successful in [false, true] {
                let mut provider = Provider::new().expect("runtime");
                let mut model = Model::new();
                open_form(&mut model, FormKind::JoinDevice);
                if let Some(Overlay::Form(form)) = model.overlay.as_mut() {
                    form.values =
                        vec!["CNT-AAAA-BBBB-CCCC-DDDD-EEEE".into(), "PRIVATE-NAME".into()];
                }
                let (sender, receiver) = std::sync::mpsc::channel();
                submit_form_with_pairing(
                    &mut model,
                    &mut provider,
                    |_, _| async { panic!("joining must not use generic RPC") },
                    |provider, _, _| {
                        provider.pairing_rx = Some(receiver);
                        Ok(())
                    },
                );
                handle_key(
                    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(model.overlay.is_none() && provider.pairing_rx.is_some());
                handle_key(
                    KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(
                    model.overlay.is_none(),
                    "pending ownership rejects replacement forms"
                );
                if show_help {
                    handle_key(
                        KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
                        &mut model,
                        &mut provider,
                    );
                    assert!(matches!(model.overlay, Some(Overlay::Help(0))));
                }
                let completion = if successful {
                    Ok(KeyPair::from_seed([84; 32]))
                } else {
                    Err("Device approval was declined".into())
                };
                sender
                    .send(completion)
                    .expect("receiver remains owned after dismissal");
                let result = provider.poll_pairing().expect("late completion");
                let mut starts = 0;
                finish_pairing_result(&mut model, result, |_, _| {
                    starts += 1;
                    Ok(())
                });
                assert_eq!(starts, usize::from(successful));
                assert!(provider.pairing_rx.is_none() && provider.poll_pairing().is_none());
                if show_help {
                    assert!(matches!(model.overlay, Some(Overlay::Help(0))));
                } else {
                    assert!(model.overlay.is_none());
                }
                model.toast = None;
                let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
                let visible = buffer_text(&render_scrolling_overlay_at(
                    &mut terminal,
                    &mut model,
                    80,
                    24,
                ));
                assert!(
                    !visible.contains("CNT-AAAA-BBBB-CCCC-DDDD-EEEE")
                        && !visible.contains("PRIVATE-NAME")
                );
                if show_help {
                    handle_key(
                        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                        &mut model,
                        &mut provider,
                    );
                }
                handle_key(
                    KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form))
                    if matches!(form.kind, FormKind::JoinDevice) && !form.pending
                        && form.values.iter().all(String::is_empty)));
            }
        }
    }

    #[test]
    fn short_code_overlays_scroll_to_the_complete_value_and_clamp_after_resize() {
        fn render(
            terminal: &mut Terminal<TestBackend>,
            model: &mut Model,
            width: u16,
            height: u16,
        ) -> Buffer {
            terminal.backend_mut().resize(width, height);
            terminal
                .draw(|frame| draw(frame, model, false))
                .expect("code overlay");
            terminal.backend().buffer().clone()
        }

        let secret = format!("{}bc", "a".repeat(62));
        let invite = format!("INVITE-START{}INVITE-END", "x".repeat(200));
        for (overlay, first, last) in [
            (Overlay::Secret(secret.clone(), 0), "aaaaaaaa", "bc"),
            (
                Overlay::Invite(invite.clone(), 0),
                "INVITE-START",
                "INVITE-END",
            ),
        ] {
            let mut model = Model::new();
            let mut provider = Provider::new().expect("provider runtime");
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
            model.overlay = Some(overlay.clone());
            for width in [80, 32] {
                let _ = render(&mut terminal, &mut model, width, 8);
                handle_overlay_key(
                    KeyEvent::new(KeyCode::Home, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                let first_page = render(&mut terminal, &mut model, width, 8);
                assert!(buffer_text(&first_page).contains(first));
                assert!(buffer_text(&first_page).contains("scroll"));
                handle_overlay_key(
                    KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                let last_page = render(&mut terminal, &mut model, width, 8);
                assert!(buffer_text(&last_page).contains(last));
                assert!(matches!(
                    model.overlay.as_ref(),
                    Some(Overlay::Secret(value, _) | Overlay::Invite(value, _))
                        if value == &secret || value == &invite
                ));
            }
            let expanded = render(&mut terminal, &mut model, 80, 24);
            assert!(buffer_text(&expanded).contains(first));
            assert!(buffer_text(&expanded).contains(last));
            assert!(matches!(
                model.overlay.as_ref(),
                Some(Overlay::Secret(_, 0) | Overlay::Invite(_, 0))
            ));
            handle_overlay_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(model.overlay.is_none());
            model.overlay = Some(overlay);
            let reopened = render(&mut terminal, &mut model, 80, 8);
            assert!(buffer_text(&reopened).contains(first));
        }
    }

    #[test]
    fn secret_overlay_refuses_terminal_clipboard_copy() {
        let mut model = Model::new();
        model.overlay = Some(Overlay::Secret("secret".into(), 0));

        copy_overlay(&mut model);

        assert!(matches!(
            model.overlay.as_ref(),
            Some(Overlay::Secret(value, _)) if value == "secret"
        ));
        assert!(model.toast.as_ref().is_some_and(|(message, _, is_error)| {
            message == "Recovery key copy is disabled in terminal mode" && *is_error
        }));
    }

    #[test]
    fn invite_overlay_refuses_terminal_clipboard_copy() {
        let mut model = Model::new();
        model.overlay = Some(Overlay::Invite("pairing-capability".into(), 0));

        copy_overlay(&mut model);

        assert!(matches!(
            model.overlay.as_ref(),
            Some(Overlay::Invite(value, _)) if value == "pairing-capability"
        ));
        assert!(model.toast.as_ref().is_some_and(|(message, _, is_error)| {
            message == "Device invite copy is disabled in terminal mode" && *is_error
        }));
    }

    #[test]
    fn terminal_copy_reports_request_and_write_or_flush_failures() {
        struct Writer {
            bytes: Vec<u8>,
            write_limit: Option<usize>,
            fail_flush: bool,
            flush_calls: usize,
        }
        impl Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let count = self.write_limit.map_or(bytes.len(), |limit| {
                    limit.saturating_sub(self.bytes.len()).min(bytes.len())
                });
                if count == 0 && !bytes.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "synthetic write failure",
                    ));
                }
                self.bytes.extend_from_slice(&bytes[..count]);
                Ok(count)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.flush_calls += 1;
                if self.fail_flush {
                    Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "synthetic flush failure",
                    ))
                } else {
                    Ok(())
                }
            }
        }

        // A synthetic public identifier and an in-memory writer: no terminal,
        // native clipboard, credentials, service, or network is involved.
        let expected = b"\x1b]52;c;cHVibGljLWlk\x07";
        for (write_limit, fail_flush) in [
            (None, false),
            (Some(0), false),
            (Some(8), false),
            (None, true),
        ] {
            let mut model = Model::new();
            model.notice("Previous notice", false);
            let mut writer = Writer {
                bytes: Vec::new(),
                write_limit,
                fail_flush,
                flush_calls: 0,
            };
            copy_value_with_writer("public-id", &mut model, &mut writer);
            let (notice, _, error) = model.toast.as_ref().expect("copy feedback");
            if let Some(limit) = write_limit {
                assert_eq!(writer.bytes.as_slice(), &expected[..limit]);
                assert_eq!(writer.flush_calls, 0);
                assert!(*error);
                assert_eq!(
                    notice,
                    "Could not send clipboard request: synthetic write failure"
                );
            } else {
                assert_eq!(writer.bytes.as_slice(), expected.as_slice());
                assert_eq!(writer.flush_calls, 1);
                assert_eq!(*error, fail_flush);
                assert_eq!(
                    notice,
                    if fail_flush {
                        "Could not send clipboard request: synthetic flush failure"
                    } else {
                        "Clipboard request sent to terminal"
                    }
                );
            }
            assert!(model.public_key.is_empty() && model.overlay.is_none() && !model.should_quit);
        }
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
        assert_eq!(model.filtered_apps().collect::<Vec<_>>(), vec![0]);
        model.search = "storage".into();
        assert_eq!(model.filtered_apps().collect::<Vec<_>>(), vec![1]);
    }

    fn assert_rendered_foreground(buffer: &Buffer, label: &str, foreground: Color) {
        let symbols: Vec<_> = label.chars().map(|ch| ch.to_string()).collect();
        let mut matches = 0;
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                if usize::from(x) + symbols.len() > usize::from(buffer.area.width)
                    || !symbols.iter().enumerate().all(|(offset, symbol)| {
                        buffer[(x + offset as u16, y)].symbol() == symbol.as_str()
                    })
                {
                    continue;
                }
                matches += 1;
                for (offset, symbol) in symbols.iter().enumerate() {
                    if symbol.trim().is_empty() {
                        continue;
                    }
                    let cell = &buffer[(x + offset as u16, y)];
                    assert_eq!(cell.fg, foreground, "{label} at ({x}, {y})");
                    assert!(!cell.modifier.contains(Modifier::DIM), "{label} is dimmed");
                }
            }
        }
        assert!(matches > 0, "missing {label}\n{}", buffer_text(buffer));
    }

    fn assert_rendered_color_pair(
        buffer: &Buffer,
        label: &str,
        foreground: Color,
        background: Color,
    ) {
        assert_rendered_foreground(buffer, label, foreground);
        let symbols: Vec<_> = label.chars().map(|ch| ch.to_string()).collect();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                if usize::from(x) + symbols.len() > usize::from(buffer.area.width)
                    || !symbols.iter().enumerate().all(|(offset, symbol)| {
                        buffer[(x + offset as u16, y)].symbol() == symbol.as_str()
                    })
                {
                    continue;
                }
                for (offset, symbol) in symbols.iter().enumerate() {
                    if !symbol.trim().is_empty() {
                        assert_eq!(
                            buffer[(x + offset as u16, y)].bg,
                            background,
                            "{label} background at ({x}, {y})",
                        );
                    }
                }
            }
        }
    }

    // Stock urxvt 5865a435 ANSI 9/10/12 and its 256-color cube/grayscale.
    // Resolve rendered cells, not Palette fields; Reset uses each fixture's real
    // default foreground/background. Custom terminal themes remain user-owned.
    fn assert_rendered_stock_contrast(
        buffer: &ratatui::buffer::Buffer,
        label: &str,
        defaults: Option<([u8; 3], [u8; 3])>,
    ) {
        let rgb = |color: Color, foreground: bool| match color {
            Color::Reset => {
                let (fg, bg) = defaults.expect("explicit color pair must not reset");
                if foreground { fg } else { bg }
            }
            Color::Rgb(r, g, b) => [r, g, b],
            Color::Black => [0, 0, 0],
            Color::White => [255, 255, 255],
            Color::LightRed => [255, 0, 0],
            Color::LightGreen => [0, 255, 0],
            Color::LightBlue => [0, 0, 255],
            Color::Indexed(index @ 16..=231) => {
                let cube = [0, 95, 135, 175, 215, 255];
                let index = usize::from(index - 16);
                [cube[index / 36], cube[index / 6 % 6], cube[index % 6]]
            }
            Color::Indexed(index @ 232..=255) => [8 + 10 * (index - 232); 3],
            other => panic!("unmodelled stock color {other:?}"),
        };
        let luminance = |rgb: [u8; 3]| {
            let linear = rgb.map(|channel| {
                let value = f64::from(channel) / 255.0;
                if value <= 0.04045 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            });
            linear[0] * 0.2126 + linear[1] * 0.7152 + linear[2] * 0.0722
        };
        let symbols: Vec<_> = label.chars().map(|ch| ch.to_string()).collect();
        let mut matches = 0;
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                if usize::from(x) + symbols.len() > usize::from(buffer.area.width)
                    || !symbols.iter().enumerate().all(|(offset, symbol)| {
                        buffer[(x + offset as u16, y)].symbol() == symbol.as_str()
                    })
                {
                    continue;
                }
                matches += 1;
                for (offset, symbol) in symbols.iter().enumerate() {
                    if symbol.trim().is_empty() {
                        continue;
                    }
                    let cell = &buffer[(x + offset as u16, y)];
                    let fg = luminance(rgb(cell.fg, true));
                    let bg = luminance(rgb(cell.bg, false));
                    let contrast = (fg.max(bg) + 0.05) / (fg.min(bg) + 0.05);
                    assert!(
                        contrast >= 4.5,
                        "{label} at ({x}, {y}): {:?}/{:?} contrast {contrast:.3}:1",
                        cell.fg,
                        cell.bg,
                    );
                }
            }
        }
        assert!(matches > 0, "missing rendered contrast target {label}");
    }

    fn stock_contrast_defaults(value: Option<&str>) -> Option<([u8; 3], [u8; 3])> {
        match value {
            Some("15;0") => Some(([255; 3], [0; 3])),
            Some("15;8" | "15;default;8") => Some(([255; 3], [77; 3])),
            Some("0;15") | None | Some("invalid") => Some(([0; 3], [255; 3])),
            _ => None,
        }
    }

    #[test]
    fn unknown_terminal_form_hints_preserve_field_contrast() {
        for (value, light, known) in [
            (None, false, false),
            (Some("invalid"), false, false),
            (Some("15;12"), false, false),
            (Some("15;default;12"), false, false),
            (Some("15;8"), false, false),
            (Some("15;default;8"), false, false),
            (Some("15;17"), false, false),
            (Some("15;232"), false, false),
            (Some("15;0"), false, true),
            (Some("0;15"), true, true),
        ] {
            let palette = Palette::from_colorfgbg(value);
            let accent = if known { palette.accent } else { Color::Reset };
            let danger = if known { palette.danger } else { Color::Reset };
            for (width, height, hint) in [
                (106, 34, "Tab field · Enter submit · Esc back"),
                (32, 18, "Enter submit · Esc back"),
                (20, 13, "↵ OK Esc back"),
            ] {
                let mut model = Model::new();
                model.public_key = "ab".repeat(32);
                open_form(&mut model, FormKind::Connect);
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                for state in 0..4 {
                    let Some(Overlay::Form(form)) = model.overlay.as_mut() else {
                        panic!("connect form")
                    };
                    form.values[0] = if state == 0 { "" } else { "draft" }.into();
                    form.error = (state == 2).then(|| "Bad ID".into());
                    form.pending = state == 3;
                    terminal
                        .draw(|frame| {
                            let area = frame.area();
                            frame.render_widget(
                                Block::new()
                                    .style(Style::new().bg(palette.canvas).fg(palette.text)),
                                area,
                            );
                            let _ = draw_overlay(
                                frame,
                                area,
                                model.overlay.as_ref().unwrap(),
                                palette,
                                &model,
                            );
                        })
                        .unwrap();
                    let buffer = terminal.backend().buffer();
                    assert_rendered_color_pair(
                        buffer,
                        if state == 3 { "Working" } else { hint },
                        accent,
                        Color::Reset,
                    );
                    if state == 2 {
                        assert_rendered_color_pair(buffer, "F2 error", accent, Color::Reset);
                        assert_rendered_color_pair(
                            buffer,
                            if width == 20 { "Bad" } else { "Bad ID" },
                            danger,
                            Color::Reset,
                        );
                    }
                    assert_rendered_color_pair(
                        buffer,
                        if state == 0 {
                            "█"
                        } else if state == 3 {
                            "draft"
                        } else {
                            "draft█"
                        },
                        Color::Indexed(if light { 16 } else { 231 }),
                        Color::Indexed(if light { 254 } else { 236 }),
                    );
                    if let Some(defaults) = stock_contrast_defaults(value) {
                        assert_rendered_stock_contrast(
                            buffer,
                            if state == 3 { "Working" } else { hint },
                            Some(defaults),
                        );
                        if state == 2 {
                            assert_rendered_stock_contrast(buffer, "F2 error", Some(defaults));
                            assert_rendered_stock_contrast(
                                buffer,
                                if width == 20 { "Bad" } else { "Bad ID" },
                                Some(defaults),
                            );
                        }
                    }
                    assert_rendered_stock_contrast(
                        buffer,
                        if state == 0 {
                            "█"
                        } else if state == 3 {
                            "draft"
                        } else {
                            "draft█"
                        },
                        None,
                    );
                    assert_rendered_color_pair(buffer, "╭", palette.faint, Color::Reset);
                    assert_eq!(
                        buffer[(0, 0)].bg,
                        Color::Indexed(if light { 250 } else { 232 })
                    );
                    assert_eq!(
                        buffer[(0, 0)].fg,
                        Color::Indexed(if light { 238 } else { 244 })
                    );
                }
            }
        }
    }

    #[test]
    fn terminal_palette_keeps_canvas_actions_readable() {
        for (value, known, defaults) in [
            (None, false, ([0; 3], [255; 3])),
            (Some("invalid"), false, ([0; 3], [255; 3])),
            (Some("15;8"), false, ([255; 3], [77; 3])),
            (Some("15;default;8"), false, ([255; 3], [77; 3])),
            (Some("15;12"), false, ([255; 3], [0, 0, 255])),
            (Some("15;0"), true, ([255; 3], [0; 3])),
            (Some("0;15"), true, ([0; 3], [255; 3])),
        ] {
            let palette = Palette::from_colorfgbg(value);
            for (width, height, case, label) in [
                (80, 12, "welcome_error", "Notice failed"),
                (20, 8, "welcome_success", "Notice ready"),
                (40, 10, "cramped", "Resize terminal"),
                (80, 24, "incoming", "Incoming request"),
                (50, 24, "incoming", "Incoming request"),
                (50, 24, "outgoing", "Outgoing · waiting"),
                (80, 24, "policy", "OPEN"),
                (50, 10, "compact_policy", "MUTUAL"),
                (50, 3, "minimal_policy", "MUTUAL"),
                (80, 24, "pairing", "Approve Details pairing?"),
                (50, 24, "pairing", "Approve Details pairing?"),
                (40, 2, "invite", "Creating invite..."),
                (40, 2, "search", "SEARCH  query█"),
            ] {
                let mut model = details_fixture();
                let color = match case {
                    "welcome_error" | "welcome_success" => {
                        let error = case == "welcome_error";
                        model.toast = Some((label.into(), Instant::now(), error));
                        if error { palette.danger } else { palette.ok }
                    }
                    _ => palette.accent,
                };
                match case {
                    "incoming" | "outgoing" => {
                        model.set_page(Page::People);
                        model.set_selection(1);
                        model.snapshot.connection_requests[0].incoming = case == "incoming";
                    }
                    "policy" | "compact_policy" | "minimal_policy" | "pairing" => {
                        model.set_page(Page::Account);
                        model.set_selection(1);
                        model.snapshot.connection_policy = if case == "policy" {
                            ConnectionPolicy::Open
                        } else {
                            ConnectionPolicy::Mutual
                        };
                    }
                    "invite" => {
                        model.set_page(Page::Account);
                        model.invite_pending = true;
                    }
                    "search" => {
                        model.searching = true;
                        model.search = "query".into();
                    }
                    _ => {}
                }
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                // The first row is unselected first, then selected: a fallback
                // must not reset the explicit foreground of the selected row.
                let selections: &[usize] =
                    if width < 68 && matches!(case, "incoming" | "outgoing" | "pairing") {
                        &[1, 0]
                    } else {
                        &[1]
                    };
                for &selection in selections {
                    model.set_selection(selection);
                    terminal
                        .draw(|frame| {
                            let area = frame.area();
                            frame.render_widget(
                                Block::new()
                                    .style(Style::new().bg(palette.canvas).fg(palette.text)),
                                area,
                            );
                            match case {
                                "welcome_error" | "welcome_success" => {
                                    draw_welcome(frame, area, &model, palette, false);
                                }
                                "cramped" => draw_cramped_workspace(frame, area, &model, palette),
                                "incoming" | "outgoing" => {
                                    draw_people(frame, area, &model, palette)
                                }
                                "policy" | "compact_policy" | "minimal_policy" | "pairing" => {
                                    draw_account(frame, area, &model, palette);
                                }
                                "invite" | "search" => draw_keybar(frame, area, &model, palette),
                                _ => unreachable!(),
                            }
                        })
                        .unwrap();
                    let buffer = terminal.backend().buffer();
                    if selection == 0 {
                        assert_rendered_color_pair(
                            buffer,
                            label,
                            Color::Indexed(if palette.light { 16 } else { 231 }),
                            Color::Indexed(if palette.light { 254 } else { 236 }),
                        );
                    } else {
                        assert_rendered_color_pair(
                            buffer,
                            label,
                            if known { color } else { Color::Reset },
                            Color::Reset,
                        );
                    }
                    assert_rendered_stock_contrast(buffer, label, Some(defaults));
                }
            }
        }
    }

    #[test]
    fn unknown_terminal_palette_preserves_explicit_color_pairs() {
        let colors = |palette: Palette| {
            [
                palette.canvas,
                palette.raised,
                palette.elevated,
                palette.shadow,
                palette.text,
                palette.soft,
                palette.faint,
                palette.accent,
                palette.danger,
                palette.ok,
                palette.elevated_text(),
            ]
        };
        for (value, light, known, soft) in [
            (None, false, false, Color::Reset),
            (Some(""), false, false, Color::Reset),
            (Some("not-a-color"), false, false, Color::Reset),
            (Some("15;"), false, false, Color::Reset),
            (Some("0;256"), false, false, Color::Reset),
            (Some("15;12"), false, false, Color::Reset),
            (Some("15;default;12"), false, false, Color::Reset),
            (Some("15;1"), false, false, Color::Reset),
            (Some("15;17"), false, false, Color::Reset),
            (Some("15;232"), false, false, Color::Reset),
            (Some("15;0"), false, true, Color::Gray),
            (Some("0;8"), false, false, Color::Reset),
            (Some("0;default;8"), false, false, Color::Reset),
            (Some("15;8"), false, false, Color::Reset),
            (Some("15;default;8"), false, false, Color::Reset),
            (Some("15;default;0"), false, true, Color::Gray),
            (Some("0;7"), true, true, Color::DarkGray),
            (Some("0;15"), true, true, Color::DarkGray),
            (Some("15"), true, true, Color::DarkGray),
            (Some("0;0;15"), true, true, Color::DarkGray),
        ] {
            let actual = Palette::from_colorfgbg(value);
            let mut expected = Palette::for_background(light);
            expected.background_known = known;
            expected.soft = soft;
            assert_eq!(actual.light, expected.light, "{value:?}");
            assert_eq!(
                actual.background_known, expected.background_known,
                "{value:?}"
            );
            assert_eq!(colors(actual), colors(expected), "{value:?}");
        }
    }

    #[test]
    fn unknown_terminal_palette_keeps_wide_text_readable() {
        for value in [None, Some(""), Some("invalid")] {
            let palette = Palette::from_colorfgbg(value);
            let mut model = Model::new();
            model.public_key = "ab".repeat(32);
            model.transition = 8;
            let mut terminal = Terminal::new(TestBackend::new(128, 48)).unwrap();
            for pending in [true, false] {
                model.operation_pending = pending;
                model.provider_online = !pending;
                model.dht_online = !pending;
                terminal
                    .draw(|frame| {
                        let area = frame.area();
                        frame.render_widget(
                            Block::new().style(Style::new().bg(palette.canvas).fg(palette.text)),
                            area,
                        );
                        draw_wide(frame, area, &model, palette);
                    })
                    .unwrap();
                let buffer = terminal.backend().buffer();
                for label in [
                    "Apps",
                    "People",
                    "Tunnels",
                    "Account",
                    "HyperDHT",
                    "Connected accounts",
                    "Active peer paths",
                    "Requests waiting",
                    "IPC",
                    "Registered apps",
                    "Managed resources",
                    "Hyperdrives",
                ] {
                    assert_rendered_foreground(buffer, label, Color::Reset);
                }
                if pending {
                    assert_rendered_foreground(
                        buffer,
                        "Working · browsing is available",
                        Color::Reset,
                    );
                    assert_rendered_foreground(
                        buffer,
                        "Ctrl+C quits after completion",
                        Color::Reset,
                    );
                }
                let selected = navigation_areas(buffer.area)[0];
                let cell = &buffer[(selected.x + 4, selected.y)];
                assert_eq!(cell.symbol(), "O");
                assert_eq!(cell.fg, Color::Indexed(231));
                assert_eq!(cell.bg, Color::Indexed(236));
            }
            model.overlay = Some(Overlay::Help(0));
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    frame.render_widget(
                        Block::new().style(Style::new().bg(palette.canvas).fg(palette.text)),
                        area,
                    );
                    draw_wide(frame, area, &model, palette);
                    let _ = draw_overlay(
                        frame,
                        area,
                        model.overlay.as_ref().unwrap(),
                        palette,
                        &model,
                    );
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert_rendered_foreground(buffer, "KEYBOARD", Color::Reset);
            assert_eq!(buffer[(0, 0)].bg, Color::Indexed(232));
            assert_eq!(buffer[(0, 0)].fg, Color::Indexed(244));
        }
    }

    #[test]
    fn unknown_terminal_details_keep_semantic_text_readable() {
        use centeral_sdk::protocol::GroupRole;

        for (value, known) in [
            (None, false),
            (Some("invalid"), false),
            (Some("15;12"), false),
            (Some("15;default;12"), false),
            (Some("15;8"), false),
            (Some("15;default;8"), false),
            (Some("15;17"), false),
            (Some("15;232"), false),
            (Some("15;0"), true),
            (Some("0;15"), true),
        ] {
            let palette = Palette::from_colorfgbg(value);
            assert_eq!(palette.background_known, known);
            let mut model = details_fixture();
            model.transition = 8;
            model.snapshot.groups[0].members[0].role = GroupRole::Admin;
            let mut terminal = Terminal::new(TestBackend::new(128, 48)).unwrap();
            for (page, selection, row, current, side, full, color) in [
                (
                    Page::Apps,
                    0,
                    RowIdentity::App("org.details".into()),
                    false,
                    "DRIVE",
                    "DRIVE",
                    palette.accent,
                ),
                (
                    Page::People,
                    0,
                    RowIdentity::Request("request".into()),
                    false,
                    "A accept   R decline",
                    "Close details to use row actions.",
                    palette.accent,
                ),
                (
                    Page::People,
                    1,
                    RowIdentity::Group("details-group".into()),
                    false,
                    "Admin",
                    "Admin",
                    palette.accent,
                ),
                (
                    Page::People,
                    2,
                    RowIdentity::Person("de".repeat(32)),
                    false,
                    "Connected",
                    "Connected",
                    palette.accent,
                ),
                (
                    Page::Tunnels,
                    0,
                    RowIdentity::Tunnel("org.details".into(), "details-tunnel".into()),
                    false,
                    "Tcp  127.0.0.1:45678",
                    "Tcp  127.0.0.1:45678",
                    palette.accent,
                ),
                (
                    Page::Account,
                    0,
                    RowIdentity::Pairing("pairing".into()),
                    false,
                    "A approve   R decline",
                    "Close details to use row actions.",
                    palette.accent,
                ),
                (
                    Page::Account,
                    1,
                    RowIdentity::Device("details-device".into()),
                    false,
                    "D revoke",
                    "Close details to use row actions.",
                    palette.danger,
                ),
                (
                    Page::Account,
                    1,
                    RowIdentity::Device("details-device".into()),
                    true,
                    "Current device",
                    "Current device",
                    palette.ok,
                ),
            ] {
                model.snapshot.devices[0].current = current;
                model.set_page(page);
                model.set_selection(selection);
                for overlay in [false, true] {
                    terminal
                        .draw(|frame| {
                            let area = frame.area();
                            frame.render_widget(
                                Block::new()
                                    .style(Style::new().bg(palette.canvas).fg(palette.text)),
                                area,
                            );
                            if overlay {
                                let _ = draw_overlay(
                                    frame,
                                    area,
                                    &Overlay::Details {
                                        account: model.public_key.clone(),
                                        row: row.clone(),
                                        scroll: 0,
                                    },
                                    palette,
                                    &model,
                                );
                            } else {
                                draw_wide(frame, area, &model, palette);
                            }
                        })
                        .unwrap();
                    let buffer = terminal.backend().buffer();
                    let label = if overlay { full } else { side };
                    let expected = if !known || (overlay && full != side) {
                        Color::Reset
                    } else {
                        color
                    };
                    assert_rendered_foreground(buffer, label, expected);
                    if label == "Admin" {
                        if let Some(defaults) = stock_contrast_defaults(value) {
                            assert_rendered_stock_contrast(buffer, label, Some(defaults));
                        }
                        let mut found = false;
                        for y in 0..buffer.area.height {
                            for x in 0..buffer.area.width.saturating_sub(4) {
                                if "Admin".chars().enumerate().all(|(i, ch)| {
                                    buffer[(x + i as u16, y)].symbol() == ch.to_string()
                                }) {
                                    found = true;
                                    for i in 0..5 {
                                        assert_eq!(buffer[(x + i, y)].bg, Color::Reset);
                                    }
                                }
                            }
                        }
                        assert!(found);
                    }
                    if overlay {
                        assert_eq!(
                            buffer[(0, 0)].bg,
                            Color::Indexed(if palette.light { 250 } else { 232 })
                        );
                        assert_eq!(
                            buffer[(0, 0)].fg,
                            Color::Indexed(if palette.light { 238 } else { 244 })
                        );
                    }
                }
            }
            for (error, message, color) in [
                (false, "Provider ready", palette.ok),
                (true, "Provider failed", palette.danger),
            ] {
                terminal
                    .draw(|frame| {
                        let area = frame.area();
                        frame.render_widget(
                            Block::new().style(Style::new().bg(palette.canvas).fg(palette.text)),
                            area,
                        );
                        draw_toast(frame, area, message, error, palette, false);
                    })
                    .unwrap();
                let buffer = terminal.backend().buffer();
                assert_rendered_foreground(buffer, message, color);
                assert_eq!(buffer[(104, 43)].symbol(), "P");
                assert_eq!(buffer[(104, 43)].bg, palette.elevated);
                assert_rendered_stock_contrast(buffer, message, None);
            }
        }
    }

    #[test]
    fn semantic_text_uses_terminal_foreground_in_overview() {
        let palette = Palette::detect();
        assert_eq!(palette.text, Color::Reset);
        for (width, height) in [(128, 48), (80, 48), (50, 48)] {
            let mut model = Model::new();
            model.public_key = "ab".repeat(32);
            model.connected_paths = 27;
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            for online in [false, true] {
                model.dht_online = online;
                model.provider_online = online;
                terminal
                    .draw(|frame| draw(frame, &mut model, false))
                    .unwrap();
                let buffer = terminal.backend().buffer();
                for label in [
                    "APPS",
                    "GROUPS",
                    "CONNECTIONS",
                    "TUNNELS",
                    "CONNECTION",
                    "PROVIDER",
                    "27",
                    "0",
                    if online { "Ready" } else { "Offline" },
                    if online { "Attached" } else { "Unavailable" },
                ] {
                    assert_rendered_foreground(buffer, label, palette.text);
                }
            }
        }
    }

    #[test]
    fn semantic_text_uses_terminal_foreground_in_metadata() {
        use centeral_sdk::protocol::{
            DevicePairingRequestRecord, GroupMember, GroupRecord, GroupRole, TunnelRecord,
            TunnelTransport,
        };

        let palette = Palette::detect();
        for width in [128, 80, 50] {
            let mut model = Model::new();
            model.public_key = "ab".repeat(32);
            model.snapshot.apps = ["org.files", "org.other"]
                .into_iter()
                .map(|id| AppRecord {
                    id: id.into(),
                    display_name: id.into(),
                    protocols: vec![],
                })
                .collect();
            model.snapshot.resources.push(ResourceRecord {
                key: ResourceKey {
                    app_id: "org.files".into(),
                    resource_id: "home".into(),
                },
                display_name: "Home drive".into(),
                kind: ResourceKind::Hyperdrive,
                public_key: "resource-key".into(),
                metadata: Default::default(),
            });
            model.snapshot.groups = [1, 0]
                .into_iter()
                .map(|count| GroupRecord {
                    id: format!("group-{count}"),
                    name: format!("Group {count}"),
                    created_at: 0,
                    members: (0..count)
                        .map(|_| GroupMember {
                            public_key: "cd".repeat(32),
                            role: GroupRole::Member,
                        })
                        .collect(),
                    resources: vec![],
                })
                .collect();
            model.snapshot.tunnels = [TunnelTransport::Tcp, TunnelTransport::Udp]
                .into_iter()
                .enumerate()
                .map(|(index, transport)| TunnelRecord {
                    endpoint_protocol: Default::default(),
                    owner_app: "org.files".into(),
                    id: format!("tunnel-{index}"),
                    display_name: format!("Tunnel {index}"),
                    transport,
                    host: "127.0.0.1".into(),
                    port: 12345,
                    allowed: vec![],
                })
                .collect();
            model.snapshot.device_pairing_requests = ["Linux", "Android"]
                .into_iter()
                .map(|platform| DevicePairingRequestRecord {
                    id: platform.into(),
                    device_name: "New device".into(),
                    platform: platform.into(),
                    requested_at: 0,
                    expires_at: 1,
                })
                .collect();
            let mut terminal = Terminal::new(TestBackend::new(width, 48)).unwrap();
            for (page, first, second, detail) in [
                (
                    Page::Apps,
                    "org.files",
                    "org.other",
                    vec!["1 RESOURCE", "resource-key"],
                ),
                (
                    Page::People,
                    "Group · 1 member",
                    "Group · 0 members",
                    vec!["MEMBERS", "0 shared resources"],
                ),
                (
                    Page::Tunnels,
                    "Tcp · 0 targets",
                    "Udp · 0 targets",
                    vec!["by org.files", "EXPOSED TO"],
                ),
                (Page::Account, "Linux", "Android", vec![]),
            ] {
                model.set_page(page);
                model.set_selection(0);
                terminal
                    .draw(|frame| draw(frame, &mut model, false))
                    .unwrap();
                let buffer = terminal.backend().buffer();
                // Selected list rows use an explicit foreground: check the unselected row.
                assert_rendered_foreground(buffer, second, palette.text);
                if width >= 80 {
                    for label in detail {
                        assert_rendered_foreground(buffer, label, palette.text);
                    }
                }
                model.set_selection(1);
                terminal
                    .draw(|frame| draw(frame, &mut model, false))
                    .unwrap();
                assert_rendered_foreground(terminal.backend().buffer(), first, palette.text);
            }
        }
    }

    #[test]
    fn workspace_header_distinguishes_provider_state_from_pending_work() {
        let palette = Palette::detect();
        for (width, height) in [(20, 13), (28, 18), (50, 18), (80, 24), (128, 36)] {
            for page in [Page::Apps, Page::People, Page::Tunnels, Page::Account] {
                let mut model = Model::new();
                model.public_key = "ab".repeat(32);
                model.set_page(page);
                model.provider_online = true;
                model.dht_online = false;
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                let online = render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
                let visible = buffer_text(&online);
                for label in [page.label(), "Provider online", "? help", "q quit"] {
                    assert!(
                        visible.contains(label),
                        "missing {label} at {width}x{height}: {visible}"
                    );
                }
                assert_rendered_foreground(&online, "Provider online", palette.text);
                model.tick = 1;
                assert_eq!(
                    render_scrolling_overlay_at(&mut terminal, &mut model, width, height),
                    online,
                    "idle online header must remain still at {width}x{height}"
                );

                // Local attachment, not peer-network readiness, determines this status.
                model.provider_online = false;
                model.dht_online = true;
                model.tick = 2;
                let offline = render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
                let visible = buffer_text(&offline);
                assert!(
                    visible.contains("Provider offline"),
                    "{width}x{height}: {visible}"
                );
                assert!(!visible.contains("Provider online"));
                assert_rendered_foreground(&offline, "Provider offline", palette.text);
                model.tick = 3;
                assert_eq!(
                    render_scrolling_overlay_at(&mut terminal, &mut model, width, height),
                    offline,
                    "idle offline header must remain still at {width}x{height}"
                );

                for (operation, label) in [(true, "Working"), (false, "Invite pending")] {
                    model.operation_pending = operation;
                    model.invite_pending = !operation;
                    model.tick = 4;
                    let busy =
                        render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
                    let visible = buffer_text(&busy);
                    for expected in [page.label(), "Provider offline", label] {
                        assert!(
                            visible.contains(expected),
                            "missing {expected} at {width}x{height}: {visible}"
                        );
                    }
                    model.tick = 5;
                    assert_ne!(
                        render_scrolling_overlay_at(&mut terminal, &mut model, width, height),
                        busy,
                        "pending work must animate at {width}x{height}"
                    );
                    model.operation_pending = false;
                    model.invite_pending = false;
                    model.tick = 6;
                    assert_eq!(
                        render_scrolling_overlay_at(&mut terminal, &mut model, width, height),
                        offline,
                        "completed work must restore the idle view at {width}x{height}"
                    );
                }
                model.provider_online = true;
                model.dht_online = false;
                model.tick = 7;
                assert_eq!(
                    render_scrolling_overlay_at(&mut terminal, &mut model, width, height),
                    online
                );
                assert_eq!(model.page, page);
                assert!(model.search.is_empty() && model.overlay.is_none() && !model.should_quit);
            }
        }
    }

    #[test]
    fn compact_account_summary_preserves_policy_identity_and_device_access() {
        let mut provider = Provider::new().expect("runtime");
        let mut model = details_fixture();
        model.public_key = "0123456789abcdef".repeat(4);
        model.snapshot.local_public_key = model.public_key.clone();
        model.snapshot.device_pairing_requests.clear();
        let mut second = model.snapshot.devices[0].clone();
        second.id = "backup-device".into();
        second.name = "Backup device".into();
        model.snapshot.devices.push(second);
        model.set_page(Page::Account);
        handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        let selected = model.selected_row_identity().unwrap();
        assert_eq!(selected, RowIdentity::Device("backup-device".into()));
        let public_key = model.public_key.clone();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        for policy in [ConnectionPolicy::Open, ConnectionPolicy::Mutual] {
            model.snapshot.connection_policy = policy;
            let policy_text = match policy {
                ConnectionPolicy::Open => "OPEN",
                ConnectionPolicy::Mutual => "MUTUAL",
            };
            for (width, height) in [(80, 24), (50, 18), (50, 15), (50, 13), (20, 13), (80, 24)] {
                let buffer = render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
                let visible = buffer_text(&buffer);
                for text in [policy_text, "0123", "cdef", "? help", "q quit"] {
                    assert!(
                        visible.contains(text),
                        "missing {text} at {width}x{height}: {visible}"
                    );
                }
                if height >= 18 {
                    for text in ["POLICY", "o policy"] {
                        assert!(
                            visible.contains(text),
                            "missing {text} at {width}x{height}: {visible}"
                        );
                    }
                }
                if height >= 15 {
                    assert!(
                        visible.contains("Backup device"),
                        "{width}x{height}: {visible}"
                    );
                }
                if width == 80 {
                    assert!(visible.contains("PUBLIC CONNECTION ID"));
                }
                assert_eq!(model.public_key, public_key);
                assert_eq!(model.snapshot.connection_policy, policy);
                assert_eq!(model.selected_row_identity().as_ref(), Some(&selected));
                handle_key(
                    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(
                    matches!(&model.overlay, Some(Overlay::Details { account, row, .. })
                    if account == &public_key && row == &selected)
                );
                render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
                handle_key(
                    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert_eq!(
                    render_scrolling_overlay_at(&mut terminal, &mut model, width, height),
                    buffer
                );
                assert!(provider.operation.is_none() && model.overlay.is_none());
            }
        }
    }

    #[test]
    fn tunnels_empty_state_survives_compact_resize() {
        let mut model = details_fixture();
        model.set_page(Page::Tunnels);
        let tunnels = std::mem::take(&mut model.snapshot.tunnels);
        let palette = Palette::detect();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        for (width, height) in [
            (80, 24),
            (50, 18),
            (71, 18),
            (72, 18),
            (50, 13),
            (128, 36),
            (80, 24),
        ] {
            let buffer = render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
            let visible = buffer_text(&buffer);
            assert!(
                visible.contains("No active tunnels"),
                "empty Tunnels body at {width}x{height}: {visible}"
            );
            assert_rendered_foreground(&buffer, "No active tunnels", palette.text);
            for label in ["Tunnels", "? help", "q quit"] {
                assert!(
                    visible.contains(label),
                    "missing {label} at {width}x{height}"
                );
            }
            assert_eq!(model.page, Page::Tunnels);
            assert!(model.snapshot.tunnels.is_empty());
            assert!(model.selected_row_identity().is_none());
            assert!(model.search.is_empty() && model.overlay.is_none() && !model.should_quit);
        }

        // Normal tunnel rows still replace the empty state at both layouts.
        model.snapshot.tunnels = tunnels;
        let selected = model.selected_row_identity().unwrap();
        for (width, height) in [(50, 18), (80, 24)] {
            let buffer = render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
            let visible = buffer_text(&buffer);
            assert!(
                visible.contains("Details tunnel"),
                "{width}x{height}: {visible}"
            );
            assert!(!visible.contains("No active tunnels"));
            assert_eq!(model.selected_row_identity().as_ref(), Some(&selected));
        }
        model.search = "no-such-tunnel".into();
        for (width, height) in [(50, 18), (80, 24)] {
            let buffer = render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
            let visible = buffer_text(&buffer);
            assert!(
                visible.contains("No matching tunnels"),
                "{width}x{height}: {visible}"
            );
            assert!(!visible.contains("No active tunnels"));
            assert_eq!(model.snapshot.tunnels.len(), 1);
            assert_eq!(model.search, "no-such-tunnel");
        }
    }

    #[test]
    fn semantic_text_preserves_empty_states_and_inactive_contrast() {
        let palette = Palette::detect();
        let mut model = Model::new();
        let mut welcome = Terminal::new(TestBackend::new(80, 24)).unwrap();
        welcome
            .draw(|frame| draw(frame, &mut model, false))
            .unwrap();
        assert_rendered_foreground(
            welcome.backend().buffer(),
            "PRIVATE P2P CONTROL PLANE",
            palette.text,
        );
        model.public_key = "ab".repeat(32);
        for width in [128, 80] {
            let mut terminal = Terminal::new(TestBackend::new(width, 36)).unwrap();
            for (page, label) in [
                (Page::Tunnels, "No active tunnels"),
                (Page::Account, "No devices"),
            ] {
                model.set_page(page);
                terminal
                    .draw(|frame| draw(frame, &mut model, false))
                    .unwrap();
                assert_rendered_foreground(terminal.backend().buffer(), label, palette.text);
            }
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        model.overlay = Some(Overlay::Invite("synthetic invite".into(), 0));
        terminal
            .draw(|frame| draw(frame, &mut model, false))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_rendered_foreground(buffer, "DEVICE INVITE", palette.text);
        assert_rendered_foreground(buffer, "╭", palette.faint);

        terminal
            .draw(|frame| {
                let area = frame.area();
                draw_keybar(frame, area, &model, palette);
            })
            .unwrap();
        assert_rendered_foreground(terminal.backend().buffer(), "? help", palette.faint);
        model.overlay = None;
        terminal
            .draw(|frame| {
                let area = frame.area();
                draw_keybar(frame, area, &model, palette);
            })
            .unwrap();
        assert_rendered_foreground(terminal.backend().buffer(), "? help", palette.text);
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
            .draw(|frame| draw(frame, &mut model, false))
            .expect("draw");
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("Centeral"));
        assert!(text.contains("Hyperdrives"));
        model.set_page(Page::Apps);
        terminal
            .draw(|frame| draw(frame, &mut model, false))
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
            .draw(|frame| draw(frame, &mut model, false))
            .expect("draw");
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("Overview"));
        assert!(text.contains("Account"));

        // A typed Restore seed stays masked and retained through tiny-frame draws.
        let mut provider = Provider::new().expect("provider runtime");
        model = Model::new();
        handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(matches!(
            &model.overlay,
            Some(Overlay::Form(form))
                if matches!(form.kind, FormKind::Restore) && form.values == vec![String::from("a")]
        ));
        for (width, height) in [(7, 22), (58, 5), (1, 1)] {
            let mut tiny =
                Terminal::new(TestBackend::new(width, height)).expect("tiny Restore terminal");
            tiny.draw(|frame| draw(frame, &mut model, false))
                .expect("draw Restore after tiny resize");
        }
        assert!(matches!(
            &model.overlay,
            Some(Overlay::Form(form))
                if matches!(form.kind, FormKind::Restore) && form.values == vec![String::from("a")]
        ));
        terminal
            .draw(|frame| draw(frame, &mut model, false))
            .expect("draw Restore after resize back");
        let restored = buffer_text(terminal.backend().buffer());
        assert!(restored.contains("Recovery key"));
        assert!(restored.contains('•'));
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

    fn details_fixture() -> Model {
        use centeral_sdk::protocol::{
            AccountRecord, DevicePairingRequestRecord, GroupMember, GroupRecord, GroupRole,
            TunnelRecord, TunnelTransport,
        };
        let mut model = Model::new();
        model.public_key = "ab".repeat(32);
        model.snapshot.local_public_key = model.public_key.clone();
        model.snapshot.apps.push(AppRecord {
            id: "org.details".into(),
            display_name: "Details app".into(),
            protocols: vec![],
        });
        model.snapshot.resources.push(ResourceRecord {
            key: ResourceKey {
                app_id: "org.details".into(),
                resource_id: "resource".into(),
            },
            display_name: "Important resource".into(),
            kind: ResourceKind::Hyperdrive,
            public_key: "resource-public-identity".into(),
            metadata: Default::default(),
        });
        model
            .snapshot
            .connection_requests
            .push(ConnectionRequestRecord {
                id: "request".into(),
                public_key: "cd".repeat(32),
                incoming: true,
                message: None,
                created_at: 0,
            });
        model.snapshot.groups.push(GroupRecord {
            id: "details-group".into(),
            name: "Details group".into(),
            created_at: 0,
            members: vec![GroupMember {
                public_key: "ef".repeat(32),
                role: GroupRole::Member,
            }],
            resources: vec![],
        });
        model.snapshot.people.push(AccountRecord {
            public_key: "de".repeat(32),
            display_name: Some("Details person".into()),
            status: ConnectionStatus::Connected,
            connected_at: Some(1),
        });
        model.snapshot.tunnels.push(TunnelRecord {
            endpoint_protocol: Default::default(),
            owner_app: "org.details".into(),
            id: "details-tunnel".into(),
            display_name: "Details tunnel".into(),
            transport: TunnelTransport::Tcp,
            host: "127.0.0.1".into(),
            port: 45678,
            allowed: vec![Target::AccountDevice {
                public_key: "0123456789abcdef".repeat(4),
                device_id: "fedcba9876543210".repeat(4),
            }],
        });
        model
            .snapshot
            .device_pairing_requests
            .push(DevicePairingRequestRecord {
                id: "pairing".into(),
                device_name: "Details pairing".into(),
                platform: "Pairing platform".into(),
                requested_at: 0,
                expires_at: 1,
            });
        model.snapshot.devices.push(DeviceRecord {
            id: "details-device".into(),
            name: "Details device".into(),
            platform: "Device platform".into(),
            added_at: 0,
            last_seen_at: 0,
            current: false,
            revoked: false,
        });
        model
    }

    fn multi_page_selection_fixture() -> Model {
        let mut model = details_fixture();
        for index in 1..=2 {
            let mut app = model.snapshot.apps[0].clone();
            app.id = format!("org.details.{index}");
            app.display_name = format!("Details app {index}");
            model.snapshot.apps.push(app);
            let mut group = model.snapshot.groups[0].clone();
            group.id = format!("details-group-{index}");
            group.name = format!("Details group {index}");
            model.snapshot.groups.push(group);
            let mut tunnel = model.snapshot.tunnels[0].clone();
            // Same tunnel ID, different owner: identity must include both.
            tunnel.owner_app = format!("org.details.{index}");
            tunnel.display_name = format!("Details tunnel {index}");
            model.snapshot.tunnels.push(tunnel);
            let mut device = model.snapshot.devices[0].clone();
            device.id = format!("details-device-{index}");
            device.name = format!("Details device {index}");
            model.snapshot.devices.push(device);
        }
        model
    }

    fn navigate_test_page(model: &mut Model, provider: &mut Provider, page: Page) {
        handle_key(
            KeyEvent::new(
                KeyCode::Char(char::from(b'1' + page.index() as u8)),
                KeyModifiers::NONE,
            ),
            model,
            provider,
        );
        assert_eq!(model.page, page);
    }

    #[test]
    fn page_selections_follow_identity_across_inactive_refresh_and_removal() {
        let mut provider = Provider::new().expect("runtime");
        let mut model = multi_page_selection_fixture();
        let pages = [Page::Apps, Page::People, Page::Tunnels, Page::Account];
        let mut identities = Vec::new();
        for page in pages {
            navigate_test_page(&mut model, &mut provider, page);
            model.set_selection(model.list_len() - 1);
            identities.push(model.selected_row_identity().unwrap());
        }
        navigate_test_page(&mut model, &mut provider, Page::Overview);
        let mut refreshed = model.snapshot.clone();
        refreshed.apps.rotate_right(1);
        refreshed.tunnels.remove(0);
        refreshed.connection_requests.clear();
        refreshed.groups.clear();
        refreshed.device_pairing_requests.clear();
        refreshed.devices.remove(0);
        model.replace_snapshot_preserving_selection(refreshed);
        for (page, identity) in pages.into_iter().zip(identities) {
            navigate_test_page(&mut model, &mut provider, page);
            assert_eq!(model.selected_row_identity(), Some(identity.clone()));
            assert!(model.selection() < model.list_len());
            handle_key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(
                matches!(&model.overlay, Some(Overlay::Details { row, .. }) if row == &identity)
            );
            handle_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
        }

        // Removing the selected first row chooses the nearest surviving row.
        navigate_test_page(&mut model, &mut provider, Page::Overview);
        let mut removed = model.snapshot.clone();
        removed.apps.retain(|app| app.id != "org.details.2");
        model.replace_snapshot_preserving_selection(removed);
        navigate_test_page(&mut model, &mut provider, Page::Apps);
        assert_eq!(model.selection(), 0);
        assert_eq!(
            model.selected_row_identity(),
            Some(RowIdentity::App("org.details".into()))
        );

        // Empty inactive lists clear stale indexes before any action can use them.
        navigate_test_page(&mut model, &mut provider, Page::Overview);
        let mut empty = model.snapshot.clone();
        empty.apps.clear();
        empty.tunnels.clear();
        empty.people.clear();
        empty.devices.clear();
        model.replace_snapshot_preserving_selection(empty);
        for page in pages {
            navigate_test_page(&mut model, &mut provider, page);
            assert_eq!(model.selection(), 0);
            assert_eq!(model.selected_row_identity(), None);
            handle_key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(model.overlay.is_none());
        }
        assert!(provider.operation.is_none() && provider.pairing_rx.is_none());
    }

    #[test]
    fn filtered_page_return_preserves_identity_without_cross_account_reuse() {
        let mut provider = Provider::new().expect("runtime");
        for page in [Page::Apps, Page::People, Page::Tunnels, Page::Account] {
            let mut model = multi_page_selection_fixture();
            navigate_test_page(&mut model, &mut provider, page);
            for code in [KeyCode::Char('/'), KeyCode::Char('2'), KeyCode::Enter] {
                handle_key(
                    KeyEvent::new(code, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
            }
            assert_eq!(model.search, "2");
            assert_eq!(model.list_len(), 1);
            let identity = model.selected_row_identity().unwrap();
            navigate_test_page(&mut model, &mut provider, Page::Overview);
            assert!(model.search.is_empty());
            let mut refreshed = model.snapshot.clone();
            refreshed.apps.rotate_right(1);
            refreshed.groups.rotate_right(1);
            refreshed.tunnels.rotate_right(1);
            refreshed.devices.rotate_right(1);
            model.replace_snapshot_preserving_selection(refreshed);
            navigate_test_page(&mut model, &mut provider, page);
            assert_eq!(
                model.selected_row_identity(),
                Some(identity.clone()),
                "{page:?}"
            );
            handle_key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(
                matches!(&model.overlay, Some(Overlay::Details { row, .. }) if row == &identity)
            );
        }

        // An active search must not filter an inactive page's saved selection.
        let mut model = multi_page_selection_fixture();
        navigate_test_page(&mut model, &mut provider, Page::People);
        model.set_selection(model.list_len() - 1);
        let person = model.selected_row_identity();
        navigate_test_page(&mut model, &mut provider, Page::Apps);
        for code in [KeyCode::Char('/'), KeyCode::Char('2'), KeyCode::Enter] {
            handle_key(
                KeyEvent::new(code, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
        }
        let mut refreshed = model.snapshot.clone();
        refreshed.groups.clear();
        refreshed.connection_requests.clear();
        model.replace_snapshot_preserving_selection(refreshed);
        navigate_test_page(&mut model, &mut provider, Page::People);
        assert_eq!(model.selected_row_identity(), person);

        let mut model = multi_page_selection_fixture();
        navigate_test_page(&mut model, &mut provider, Page::Apps);
        model.set_selection(2);
        navigate_test_page(&mut model, &mut provider, Page::Overview);
        let mut changed_account = model.snapshot.clone();
        changed_account.local_public_key = "ef".repeat(32);
        model.public_key = changed_account.local_public_key.clone();
        changed_account.apps.reverse();
        model.replace_snapshot_preserving_selection(changed_account);
        navigate_test_page(&mut model, &mut provider, Page::Apps);
        assert_eq!(model.selection(), 2);
        assert_eq!(
            model.selected_row_identity(),
            Some(RowIdentity::App("org.details".into()))
        );
    }

    #[test]
    fn form_error_view_exposes_complete_message_and_restores_draft_after_resize() {
        let error = format!(
            "Could not write /owned/{}/device-seed\nCaused by: Permission denied (os error 13)\nKeep this complete root cause.",
            "long-unbroken-Δ-directory/".repeat(18),
        );
        let mut provider = Provider::new().expect("runtime");
        for width in [20, 80] {
            for close in [
                KeyCode::Esc,
                KeyCode::Enter,
                KeyCode::F(2),
                KeyCode::Char('q'),
            ] {
                let mut model = Model::new();
                open_form(&mut model, FormKind::Tunnel);
                let Some(Overlay::Form(form)) = model.overlay.as_mut() else {
                    panic!("form")
                };
                form.active = 1;
                form.values[1] = "owned-very-long-draft-Δ-tail".into();
                form.error = Some(error.clone());
                let original_form = format!("{form:?}");
                let mut terminal = Terminal::new(TestBackend::new(width, 8)).unwrap();
                let before = render_scrolling_overlay_at(&mut terminal, &mut model, width, 8);
                assert!(buffer_text(&before).contains("F2 error"));
                assert!(buffer_text(&before).contains('█'));
                handle_key(
                    KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(matches!(
                    &model.overlay,
                    Some(Overlay::FormError { scroll: 0, .. })
                ));
                let observed = read_short_overlay_to_end(
                    &mut terminal,
                    &mut model,
                    &mut provider,
                    width,
                    if width == 20 {
                        "↑↓ Esc back"
                    } else {
                        "↑↓ scroll · Esc/Enter back"
                    },
                );
                assert!(
                    without_whitespace(&observed)
                        .contains(&without_whitespace(&format!("Error details\n\n{error}"))),
                    "Every error character must be reachable, width {width}"
                );
                handle_key(
                    KeyEvent::new(KeyCode::Home, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(matches!(
                    &model.overlay,
                    Some(Overlay::FormError { scroll: 0, .. })
                ));
                handle_key(
                    KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(
                    matches!(&model.overlay, Some(Overlay::FormError { scroll, .. }) if *scroll > 0)
                );
                handle_key(
                    KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(matches!(
                    &model.overlay,
                    Some(Overlay::FormError { scroll: 0, .. })
                ));
                handle_key(
                    KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                let resized = render_scrolling_overlay_at(&mut terminal, &mut model, 128, 48);
                assert!(buffer_text(&resized).contains("Keep this complete root cause."));
                assert!(matches!(
                    &model.overlay,
                    Some(Overlay::FormError { scroll: 0, .. })
                ));
                handle_key(
                    KeyEvent::new(close, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                let Some(Overlay::Form(form)) = model.overlay.as_ref() else {
                    panic!("restored form")
                };
                assert_eq!(format!("{form:?}"), original_form);
                assert_eq!(
                    render_scrolling_overlay_at(&mut terminal, &mut model, width, 8),
                    before
                );
                assert!(
                    provider.operation.is_none()
                        && provider.pairing_rx.is_none()
                        && !model.should_quit
                );
                handle_key(
                    KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                let Some(Overlay::Form(form)) = model.overlay.as_ref() else {
                    panic!("edited form")
                };
                assert_eq!(form.active, 1);
                assert_eq!(
                    form.values,
                    ["", "owned-very-long-draft-Δ-tailz", "", "tcp"]
                );
                assert!(form.error.is_none());
            }
        }
    }

    #[test]
    fn form_error_view_respects_pending_state_and_keeps_keyboard_input_in_modal() {
        let mut provider = Provider::new().expect("runtime");
        let mut model = Model::new();
        open_form(&mut model, FormKind::Restore);
        handle_key(
            KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(matches!(&model.overlay, Some(Overlay::Form(form)) if form.error.is_none()));
        let Some(Overlay::Form(form)) = model.overlay.as_mut() else {
            panic!("form")
        };
        form.error = Some("Saved account requires a local retry".into());
        form.restore_saved = true;
        form.pending = true;
        handle_key(
            KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        let Some(Overlay::Form(form)) = model.overlay.as_mut() else {
            panic!("pending form stays open")
        };
        form.pending = false;
        let original_form = format!("{form:?}");
        handle_key(
            KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        for code in [KeyCode::Char('x'), KeyCode::Tab, KeyCode::Backspace] {
            handle_key(
                KeyEvent::new(code, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
        }
        assert!(
            matches!(&model.overlay, Some(Overlay::FormError { form, .. }) if format!("{form:?}") == original_form)
        );
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(
            matches!(&model.overlay, Some(Overlay::Form(form)) if format!("{form:?}") == original_form)
        );
        handle_key(
            KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut model,
            &mut provider,
        );
        assert!(model.should_quit);
        assert!(provider.operation.is_none() && provider.pairing_rx.is_none());
    }

    #[test]
    fn responsive_welcome_keeps_actions_visible_with_retry_and_live_notices() {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        for (width, height) in [(20, 8), (80, 12), (39, 24), (40, 18), (50, 18), (80, 24)] {
            for retry in [false, true] {
                let mut model = Model::new();
                model.account_open_retry_available = retry;
                let visible = buffer_text(&render_scrolling_overlay_at(
                    &mut terminal,
                    &mut model,
                    width,
                    height,
                ));
                for action in [" ENTER ", "Create", "Restore", "Join", "? help", "q quit"] {
                    assert!(
                        visible.contains(action),
                        "{width}×{height}, retry={retry}: missing {action}\n{visible}"
                    );
                }
                assert_eq!(visible.contains("Ctrl-R"), retry);
                assert!(model.public_key.is_empty() && model.overlay.is_none());
                assert_eq!(model.account_open_retry_available, retry);
            }
        }
        // Exercise the real failure state and complete draw composition: its
        // live toast must not paint over the compact account actions.
        let mut model = Model::new();
        model.account_open_failed("Read failed");
        let notice = model.toast.clone();
        for (width, height) in [(20, 8), (80, 12), (39, 24)] {
            let visible = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            ));
            for label in [
                "Read failed",
                "Ctrl-R",
                "Create",
                "Restore",
                "Join",
                "? help",
                "q quit",
            ] {
                assert!(
                    visible.contains(label),
                    "{width}×{height}: missing {label}\n{visible}"
                );
            }
            assert_eq!(model.toast, notice);
        }
        for (width, height) in [(19, 8), (20, 7)] {
            let visible = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            ));
            assert!(visible.contains("Resize to 20×8") && visible.contains("? help q quit"));
            assert!(!visible.contains("Create") && !visible.contains("Ctrl-R"));
            assert_eq!(model.toast, notice);
        }
    }

    #[test]
    fn responsive_welcome_pairing_preserves_input_gate_and_visible_help() {
        let mut provider = Provider::new().expect("runtime");
        let mut model = Model::new();
        model.account_open_retry_available = true;
        let (sender, receiver) = std::sync::mpsc::channel();
        provider.pairing_rx = Some(receiver);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        for (width, height) in [(20, 8), (80, 12), (50, 18), (80, 24)] {
            terminal.backend_mut().resize(width, height);
            terminal
                .draw(|frame| draw(frame, &mut model, provider.pairing_rx.is_some()))
                .unwrap();
            let visible = buffer_text(terminal.backend().buffer());
            assert!(
                visible.contains("Waiting")
                    && visible.contains("approval")
                    && visible.contains("paused")
            );
            assert!(visible.contains("? help") && visible.contains("q quit"));
            for unavailable in [" ENTER ", "Create", "Restore", "Join", "Ctrl-R"] {
                assert!(
                    !visible.contains(unavailable),
                    "{width}×{height}: {unavailable}"
                );
            }
            for key in [
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
                KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            ] {
                handle_key_with_create(key, &mut model, &mut provider, |_, _| {
                    panic!("pairing forbids creation")
                });
                assert!(model.overlay.is_none() && model.public_key.is_empty());
            }
            // The blocked-key notice is also composed into the compact screen
            // without hiding waiting/paused status or the reachable help/quit.
            if width == 20 || height == 12 {
                terminal
                    .draw(|frame| draw(frame, &mut model, true))
                    .unwrap();
                let visible = buffer_text(terminal.backend().buffer());
                assert!(visible.contains("Waiting") && visible.contains("paused"));
                assert!(visible.contains("? help") && visible.contains("q quit"));
            }
            model.toast = None;
        }
        handle_key(
            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(matches!(model.overlay, Some(Overlay::Help(_))));
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(model.overlay.is_none() && !model.should_quit);
        handle_key(
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(model.should_quit && provider.pairing_rx.is_some());
        assert!(provider.operation.is_none() && provider.service.is_none());
        drop(sender);
        provider.pairing_rx = None;
    }

    #[test]
    fn welcome_resize_preserves_restore_join_drafts_and_keyboard_routes() {
        let mut provider = Provider::new().expect("runtime");
        for open in ['r', 'j'] {
            let mut model = Model::new();
            let mut terminal = Terminal::new(TestBackend::new(20, 8)).unwrap();
            render_scrolling_overlay_at(&mut terminal, &mut model, 20, 8);
            let mut creations = 0;
            for key in [KeyCode::Enter, KeyCode::Char('c')] {
                handle_key_with_create(
                    KeyEvent::new(key, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                    |_, _| creations += 1,
                );
            }
            assert_eq!(creations, 2);
            assert!(model.public_key.is_empty() && model.overlay.is_none());
            handle_key(
                KeyEvent::new(KeyCode::Char(open), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(matches!(&model.overlay, Some(Overlay::Form(form)) if
                matches!((&form.kind, open), (FormKind::Restore, 'r') | (FormKind::JoinDevice, 'j'))));
            for character in "synthetic-draft".chars() {
                handle_key(
                    KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
            }
            if open == 'j' {
                handle_key(
                    KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                for character in "Desk".chars() {
                    handle_key(
                        KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                        &mut model,
                        &mut provider,
                    );
                }
            }
            let original = format!("{:?}", model.overlay);
            let wide = render_scrolling_overlay_at(&mut terminal, &mut model, 80, 24);
            assert!(buffer_text(&wide).contains('█'));
            for (width, height) in [(20, 8), (80, 12), (39, 24), (80, 24)] {
                let visible = render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
                assert!(buffer_text(&visible).contains('█'));
                assert_eq!(format!("{:?}", model.overlay), original);
                assert!(model.public_key.is_empty() && !model.should_quit);
                if (width, height) == (80, 24) {
                    assert_eq!(visible, wide);
                }
            }
            handle_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            handle_key(
                KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(matches!(model.overlay, Some(Overlay::Help(_))));
            handle_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            handle_key(
                KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(model.should_quit);
            assert!(
                provider.operation.is_none()
                    && provider.service.is_none()
                    && provider.pairing_rx.is_none()
            );
        }
    }

    #[test]
    fn welcome_enter_badge_uses_readable_palette_foreground() {
        for light in [false, true] {
            for (width, height) in [(80, 24), (80, 12), (20, 8)] {
                let palette = Palette::for_background(light);
                let foreground = if light { Color::White } else { Color::Black };
                let model = Model::new();
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                terminal
                    .draw(|frame| draw_welcome(frame, frame.area(), &model, palette, false))
                    .unwrap();
                let buffer = terminal.backend().buffer();
                // Match the padded badge, not the ENTER substring in CENTERAL.
                assert_rendered_foreground(buffer, " ENTER ", foreground);
                assert_rendered_stock_contrast(buffer, " ENTER ", None);
                let mut badges = 0;
                for y in 0..height {
                    for x in 0..=width - 7 {
                        if (0..7)
                            .map(|offset| buffer[(x + offset, y)].symbol())
                            .collect::<String>()
                            == " ENTER "
                        {
                            badges += 1;
                            for offset in 0..7 {
                                let cell = &buffer[(x + offset, y)];
                                assert_eq!(cell.bg, palette.accent);
                                assert!(cell.modifier.contains(Modifier::BOLD));
                            }
                        }
                    }
                }
                assert_eq!(badges, 1, "light={light}, {width}×{height}");
            }
        }
    }

    #[test]
    fn blocking_overlays_dim_styled_backdrop_and_preserve_modal_legibility() {
        let mut model = details_fixture();
        let mut provider = Provider::new().unwrap();
        open_form(&mut model, FormKind::Connect);
        let Some(Overlay::Form(form)) = model.overlay.as_mut() else {
            panic!("form")
        };
        form.values[0] = "unchanged draft".into();
        form.error = Some("Local fixture failure".into());
        let form_overlay = model.overlay.clone().unwrap();
        handle_key(
            KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(matches!(model.overlay, Some(Overlay::FormError { .. })));
        let form_error = model.overlay.clone().unwrap();
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert_eq!(
            format!("{:?}", model.overlay.as_ref().unwrap()),
            format!("{form_overlay:?}")
        );
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        let overlays = [
            Overlay::Details {
                account: model.public_key.clone(),
                row: RowIdentity::App("org.details".into()),
                scroll: 0,
            },
            form_overlay,
            form_error,
            Overlay::Help(0),
            Overlay::Confirm {
                title: "Confirm fixture".into(),
                detail: "Fixture detail".into(),
                action: DeleteAction::Group("details-group".into()),
                scroll: 0,
            },
            Overlay::Secret("synthetic recovery".into(), 0),
            Overlay::Invite("synthetic invite".into(), 0),
        ];
        for (value, light, known) in [
            (None, false, false),
            (Some("invalid"), false, false),
            (Some("15;0"), false, true),
            (Some("0;15"), true, true),
        ] {
            let palette = Palette::from_colorfgbg(value);
            let accent = if known { palette.accent } else { Color::Reset };
            let danger = if known { palette.danger } else { Color::Reset };
            let foreground = Color::Indexed(if light { 238 } else { 244 });
            let background = Color::Indexed(if light { 250 } else { 232 });
            for (width, height) in [(80, 24), (128, 34)] {
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                for overlay in &overlays {
                    let modal_labels = match overlay {
                        Overlay::Details { .. } => vec![
                            ("Details app", palette.text),
                            ("org.details", palette.text),
                            ("Important resource", palette.soft),
                            ("Esc/Enter back", accent),
                        ],
                        Overlay::Form(_) => vec![
                            ("Connect to account", palette.text),
                            (
                                "unchanged draft",
                                Color::Indexed(if light { 16 } else { 231 }),
                            ),
                            ("Local fixture failure", danger),
                            ("F2 error", accent),
                        ],
                        Overlay::FormError { .. } => vec![
                            ("Error details", palette.text),
                            ("Local fixture failure", palette.text),
                            ("Esc/Enter back", accent),
                        ],
                        Overlay::Help(_) => {
                            vec![("KEYBOARD", palette.soft), ("close help", accent)]
                        }
                        Overlay::Confirm { .. } => vec![
                            ("Confirm fixture", palette.soft),
                            ("Enter/y confirm", danger),
                        ],
                        Overlay::Secret(_, _) => vec![
                            ("synthetic recovery", palette.text),
                            ("Clipboard disabled", accent),
                        ],
                        Overlay::Invite(_, _) => vec![
                            ("synthetic invite", palette.text),
                            ("Clipboard disabled", accent),
                        ],
                    };
                    for show_overlay in [false, true, false] {
                        terminal
                            .draw(|frame| {
                                let area = frame.area();
                                frame.render_widget(
                                    Paragraph::new("Underlying connection ID").style(
                                        Style::new()
                                            .fg(palette.accent)
                                            .add_modifier(Modifier::BOLD),
                                    ),
                                    Rect::new(0, 0, width, 1),
                                );
                                frame.render_widget(
                                    Paragraph::new("Inactive help").style(
                                        Style::new().fg(palette.faint).add_modifier(Modifier::DIM),
                                    ),
                                    Rect::new(0, height - 1, width, 1),
                                );
                                if show_overlay {
                                    let _ = draw_overlay(frame, area, overlay, palette, &model);
                                }
                            })
                            .unwrap();
                        let buffer = terminal.backend().buffer();
                        if show_overlay {
                            for label in ["Underlying connection ID", "Inactive help"] {
                                assert_rendered_foreground(buffer, label, foreground);
                            }
                            for position in [(0, 0), (0, height - 1)] {
                                let cell = &buffer[position];
                                assert_eq!(cell.bg, background);
                                assert!(!cell.modifier.intersects(Modifier::BOLD | Modifier::DIM));
                            }
                            for &(label, color) in &modal_labels {
                                assert_rendered_color_pair(
                                    buffer,
                                    label,
                                    color,
                                    if label == "unchanged draft" {
                                        Color::Indexed(if light { 254 } else { 236 })
                                    } else {
                                        Color::Reset
                                    },
                                );
                            }
                        } else {
                            assert_eq!(buffer[(0, 0)].fg, palette.accent);
                            assert!(buffer[(0, 0)].modifier.contains(Modifier::BOLD));
                            assert_eq!(buffer[(0, height - 1)].fg, palette.faint);
                            assert!(buffer[(0, height - 1)].modifier.contains(Modifier::DIM));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn f2_error_modal_dims_actual_workspace_and_restores_the_owned_draft() {
        let mut provider = Provider::new().unwrap();
        for (width, height, panel) in [
            (80, 24, Rect::new(6, 1, 68, 22)),
            (128, 34, Rect::new(30, 6, 68, 22)),
        ] {
            let mut model = details_fixture();
            model.set_page(Page::People);
            model.set_selection(1);
            model.snapshot.groups[0].id = "visible-group-id-".repeat(4);
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let before = render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
            let palette = Palette::detect();
            // Informative canvas text uses the terminal's foreground when its
            // background is unknown; require a real exposed witness either way.
            let workspace_accent = palette.canvas_text(palette.accent);
            let exposed_styled_cells = (0..height)
                .flat_map(|y| (0..width).map(move |x| (x, y)))
                .filter(|&(x, y)| {
                    let cell = &before[(x, y)];
                    !(x >= panel.x && x < panel.right() && y >= panel.y && y < panel.bottom())
                        && cell.fg == workspace_accent
                        && !cell.symbol().trim().is_empty()
                })
                .count();
            assert!(
                exposed_styled_cells > 0,
                "fixture needs exposed styled text at {width}x{height}; light={}, background_known={}, accent={:?}, rendered_accent={workspace_accent:?}",
                palette.light,
                palette.background_known,
                palette.accent,
            );
            open_form(&mut model, FormKind::Connect);
            let Some(Overlay::Form(form)) = model.overlay.as_mut() else {
                panic!("form")
            };
            form.values[0] = "owned unfinished draft".into();
            form.error = Some("Public connection ID is required".into());
            let original = format!("{:?}", model.overlay);
            handle_key(
                KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(matches!(model.overlay, Some(Overlay::FormError { .. })));
            let modal = render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
            let foreground = Color::Indexed(if is_light(palette) { 238 } else { 244 });
            let background = Color::Indexed(if is_light(palette) { 250 } else { 232 });
            let mut retained_styled_cells = 0;
            for y in 0..height {
                for x in 0..width {
                    if x >= panel.x && x < panel.right() && y >= panel.y && y < panel.bottom() {
                        continue;
                    }
                    let cell = &modal[(x, y)];
                    assert_eq!(cell.fg, foreground, "backdrop ({x}, {y})");
                    assert_eq!(cell.bg, background);
                    assert!(!cell.modifier.intersects(Modifier::BOLD | Modifier::DIM));
                    let underlying = &before[(x, y)];
                    if underlying.fg == workspace_accent
                        && !underlying.symbol().trim().is_empty()
                        && underlying.symbol() == cell.symbol()
                    {
                        retained_styled_cells += 1;
                    }
                }
            }
            assert!(
                retained_styled_cells > 0,
                "actual styled workspace text stays readable at {width}x{height}; light={}, background_known={}, accent={:?}, rendered_accent={workspace_accent:?}, exposed={exposed_styled_cells}",
                palette.light,
                palette.background_known,
                palette.accent,
            );
            assert_rendered_foreground(&modal, "Public connection ID is required", palette.text);
            assert_rendered_foreground(
                &modal,
                "Esc/Enter back",
                if palette.background_known {
                    palette.accent
                } else {
                    Color::Reset
                },
            );
            handle_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert_eq!(format!("{:?}", model.overlay), original);
            handle_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert!(model.overlay.is_none());
            assert_eq!(
                render_scrolling_overlay_at(&mut terminal, &mut model, width, height),
                before
            );
            assert!(provider.operation.is_none() && provider.pairing_rx.is_none());
        }
    }

    #[test]
    fn details_overlay_reaches_each_row_across_layout_boundaries() {
        for (width, height) in [(70, 24), (91, 24), (92, 24), (128, 34)] {
            let mut provider = Provider::new().unwrap();
            let mut model = details_fixture();
            let snapshot = serde_json::to_value(&model.snapshot).unwrap();
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            for (page, selected, title, content) in [
                (Page::Apps, 0, "Details app", "Important resource"),
                (
                    Page::People,
                    0,
                    "Incoming request",
                    "Close details to use row actions.",
                ),
                (Page::People, 1, "Details group", "MEMBERS"),
                (Page::People, 2, "Details person", "Connected"),
                (Page::Tunnels, 0, "Details tunnel", "127.0.0.1:45678"),
                (Page::Account, 0, "Details pairing", "Pairing platform"),
                (Page::Account, 1, "Details device", "Device platform"),
            ] {
                model.set_page(page);
                model.set_selection(selected);
                let before = render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
                assert!(
                    buffer_text(&before).contains("Enter details"),
                    "{width}: {page:?}"
                );
                handle_key(
                    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(matches!(model.overlay, Some(Overlay::Details { .. })));
                let visible = buffer_text(&render_scrolling_overlay_at(
                    &mut terminal,
                    &mut model,
                    width,
                    height,
                ));
                assert!(visible.contains(title), "{width}: {title}\n{visible}");
                assert!(visible.contains(content), "{width}: {content}\n{visible}");
                assert!(visible.contains("Esc/Enter back"));
                if page == Page::Tunnels {
                    // These middle segments do not survive compact key elision.
                    assert!(visible.contains("89abcdef01234567"), "{visible}");
                    assert!(visible.contains("76543210fedcba98"), "{visible}");
                }
                // Read-only details must never dispatch the underlying row action.
                handle_key(
                    KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(matches!(model.overlay, Some(Overlay::Details { .. })));
                handle_key(
                    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
                assert!(model.overlay.is_none());
                assert_eq!(model.page, page);
                assert_eq!(model.selection(), selected);
            }
            assert_eq!(serde_json::to_value(&model.snapshot).unwrap(), snapshot);
            assert!(provider.operation.is_none() && provider.pairing_rx.is_none());
            handle_key(
                KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            assert_eq!(model.page, Page::Overview);
        }
    }

    #[test]
    fn details_overlay_scrolls_long_content_and_keeps_identity_after_refresh() {
        use centeral_sdk::protocol::GroupRecord;

        fn press(model: &mut Model, provider: &mut Provider, code: KeyCode, formats: usize) {
            APP_DETAILS_FORMATS.with(|calls| {
                calls.set(0);
                handle_key(KeyEvent::new(code, KeyModifiers::NONE), model, provider);
                assert_eq!(calls.get(), formats, "while handling {code:?}");
            });
        }

        let mut provider = Provider::new().unwrap();
        let mut model = details_fixture();
        model.set_page(Page::Apps);
        for index in 0..40 {
            model.snapshot.resources.push(ResourceRecord {
                key: ResourceKey {
                    app_id: "org.details".into(),
                    resource_id: format!("item-{index}"),
                },
                display_name: format!("Long resource {index}"),
                kind: ResourceKind::Hyperdrive,
                public_key: format!("resource-{index}-TAIL"),
                metadata: Default::default(),
            });
        }
        let mut terminal = Terminal::new(TestBackend::new(70, 24)).unwrap();
        render_scrolling_overlay_at(&mut terminal, &mut model, 70, 24);
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        APP_DETAILS_FORMATS.with(|calls| calls.set(0));
        let first = buffer_text(&render_scrolling_overlay_at(
            &mut terminal,
            &mut model,
            70,
            24,
        ));
        APP_DETAILS_FORMATS.with(|calls| assert_eq!(calls.get(), 1));
        assert!(!first.contains("resource-39-TAIL"));
        handle_key(
            KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        for (width, height) in [(70, 24), (40, 16), (91, 24), (92, 24), (128, 34)] {
            render_scrolling_overlay_at(&mut terminal, &mut model, width, height);
            handle_key(
                KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
            let tail = buffer_text(&render_scrolling_overlay_at(
                &mut terminal,
                &mut model,
                width,
                height,
            ));
            assert!(
                tail.contains("resource-39-TAIL"),
                "{width}x{height}\n{tail}"
            );
        }
        assert!(matches!(model.overlay, Some(Overlay::Details { scroll, .. }) if scroll > 0));
        press(&mut model, &mut provider, KeyCode::Home, 0);
        assert!(matches!(model.overlay, Some(Overlay::Details { scroll: 0, .. })));
        let top = buffer_text(&render_scrolling_overlay_at(
            &mut terminal,
            &mut model,
            70,
            24,
        ));
        assert!(top.contains("Details app") && !top.contains("resource-39-TAIL"));
        handle_key(
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        // Even an unbound key reconciles the offset with current content before another draw.
        let Some(Overlay::Details { scroll: paged, .. }) = model.overlay else {
            panic!("expected open app details");
        };
        assert!(paged > 0);
        let mut shorter = model.snapshot.clone();
        shorter.resources.truncate(10);
        model.replace_snapshot_preserving_selection(shorter);
        press(&mut model, &mut provider, KeyCode::F(3), 1);
        assert!(matches!(model.overlay,
            Some(Overlay::Details { scroll, .. }) if scroll > 0 && scroll < paged));
        // The next draw must clamp the stored offset against the fresh, shorter body.
        let mut shrunk = model.snapshot.clone();
        shrunk.resources.retain(|resource| resource.key.app_id != "org.details");
        model.replace_snapshot_preserving_selection(shrunk);
        assert!(matches!(model.overlay, Some(Overlay::Details { scroll, .. }) if scroll > 0));
        APP_DETAILS_FORMATS.with(|calls| calls.set(0));
        let short = buffer_text(&render_scrolling_overlay_at(
            &mut terminal, &mut model, 70, 24,
        ));
        APP_DETAILS_FORMATS.with(|calls| assert_eq!(calls.get(), 1));
        assert!(short.contains("Details app") && short.contains("0 RESOURCES"), "{short}");
        assert!(matches!(model.overlay, Some(Overlay::Details { scroll: 0, .. })));
        for close in [KeyCode::Enter, KeyCode::Char('q'), KeyCode::Esc] {
            if model.overlay.is_none() {
                handle_key(
                    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                    &mut model,
                    &mut provider,
                );
            }
            assert!(matches!(model.overlay.as_ref(),
                Some(Overlay::Details { row: RowIdentity::App(id), .. }) if id == "org.details"));
            press(&mut model, &mut provider, close, 0);
            assert!(model.overlay.is_none() && !model.should_quit);
        }

        model.set_page(Page::People);
        model.search = "Details group".into();
        model.snapshot.groups.push(GroupRecord {
            id: "other".into(),
            name: "Details group other".into(),
            members: vec![],
            resources: vec![],
            created_at: 0,
        });
        model.set_selection(0);
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        let mut updated = model.snapshot.clone();
        updated.groups[0].name = "Details group updated".into();
        updated.groups.swap(0, 1);
        model.replace_snapshot_preserving_selection(updated);
        let changed = buffer_text(&render_scrolling_overlay_at(
            &mut terminal,
            &mut model,
            92,
            24,
        ));
        assert!(
            changed.contains("Details group updated") && !changed.contains("Details group other")
        );
        assert_eq!(model.selection(), 1);
        let mut removed = model.snapshot.clone();
        removed.groups.retain(|group| group.id != "details-group");
        model.replace_snapshot_preserving_selection(removed);
        let unavailable = buffer_text(&render_scrolling_overlay_at(
            &mut terminal,
            &mut model,
            70,
            24,
        ));
        assert!(
            unavailable.contains("Details unavailable")
                && !unavailable.contains("Details group other")
        );
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert_eq!(model.search, "Details group");
        assert_eq!(model.selection(), 0);
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        model.public_key = "12".repeat(32);
        let other_account = buffer_text(&render_scrolling_overlay_at(
            &mut terminal,
            &mut model,
            70,
            24,
        ));
        assert!(other_account.contains("Details unavailable"));
    }

    #[test]
    fn details_enter_preserves_search_form_and_empty_state_precedence() {
        let mut provider = Provider::new().unwrap();
        let mut model = details_fixture();
        model.set_page(Page::Apps);
        let mut terminal = Terminal::new(TestBackend::new(70, 24)).unwrap();
        let narrow = buffer_text(&render_scrolling_overlay_at(
            &mut terminal,
            &mut model,
            20,
            24,
        ));
        for action in ["/", "? help", "q quit"] {
            assert!(narrow.contains(action), "missing {action}: {narrow}");
        }
        let selected = model.selected_row_identity().expect("selected app");
        handle_key(
            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(matches!(model.overlay, Some(Overlay::Help(_))));
        let help = without_whitespace(&read_short_overlay_to_end(
            &mut terminal,
            &mut model,
            &mut provider,
            20,
            "↑↓ Esc/q close",
        ));
        assert!(help.contains("EnterReadselecteddetails(Escreturns)"));
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        render_scrolling_overlay_at(&mut terminal, &mut model, 20, 24);
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(
            matches!(model.overlay.as_ref(), Some(Overlay::Details { row, .. })
            if row == &selected)
        );
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(model.overlay.is_none() && !model.should_quit);
        assert_eq!(model.selected_row_identity().as_ref(), Some(&selected));
        assert!(model.search.is_empty());
        render_scrolling_overlay_at(&mut terminal, &mut model, 70, 24);
        handle_key(
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        for ch in "org.details".chars() {
            handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &mut model,
                &mut provider,
            );
        }
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(!model.searching && model.overlay.is_none());
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(matches!(model.overlay, Some(Overlay::Details { .. })));
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert_eq!(model.search, "org.details");
        model.search = "no-match".into();
        render_scrolling_overlay_at(&mut terminal, &mut model, 70, 24);
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(model.overlay.is_none());
        model.snapshot.apps.clear();
        model.search.clear();
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(model.overlay.is_none());
        model.set_page(Page::People);
        handle_key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert!(matches!(model.overlay.as_ref(), Some(Overlay::Form(form)) if form.pending));
        wait_for_operation_task(&provider);
        provider.poll_operation_with(&mut model, |_, _| panic!("empty input cannot refresh"));
        assert!(
            matches!(model.overlay.as_ref(), Some(Overlay::Form(form)) if form.error.is_some() && !form.pending)
        );
        assert!(provider.operation.is_none() && provider.pairing_rx.is_none());
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &mut model,
            &mut provider,
        );
        assert_eq!(model.selection(), 1);
    }

    fn wait_for_pairing_task(provider: &Provider) {
        provider.runtime.block_on(async {
            tokio::time::timeout(ATTACHMENT_TIMEOUT, async {
                while !provider
                    .pairing_task
                    .as_ref()
                    .expect("owned pairing task")
                    .is_finished()
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("controlled pairing task completed");
        });
    }

    #[test]
    fn pairing_owned_task_delivers_one_completion_without_starting_provider() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut provider = Provider::new().expect("runtime");
        let completed = Arc::new(AtomicUsize::new(0));
        let completed_by_task = completed.clone();
        let keypair = KeyPair::from_seed([122; 32]);
        let expected_key = keypair.public_key;
        provider
            .start_pairing_with(async move {
                completed_by_task.fetch_add(1, Ordering::SeqCst);
                Ok(keypair)
            })
            .expect("start controlled pairing");
        let task_id = provider.pairing_task.as_ref().expect("owned task").id();
        assert_eq!(
            provider.start_pairing_with(async { Err("duplicate pairing".into()) }),
            Err(PAIRING_IN_PROGRESS.into())
        );
        assert_eq!(provider.pairing_task.as_ref().unwrap().id(), task_id);

        wait_for_pairing_task(&provider);
        assert_eq!(
            provider
                .poll_pairing()
                .expect("one result")
                .unwrap()
                .public_key,
            expected_key
        );
        assert_eq!(completed.load(Ordering::SeqCst), 1);
        assert!(provider.pairing_rx.is_none() && provider.pairing_task.is_none());
        assert!(provider.poll_pairing().is_none());
        assert!(provider.service.is_none() && provider.service_restart.is_none());
        assert!(provider.operation.is_none() && provider.swarm.is_none());
    }

    #[test]
    fn pairing_owned_task_stays_owned_after_result_send_until_wrapper_finishes() {
        let mut provider = Provider::new().expect("runtime");
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let (sent, observed_send) = std::sync::mpsc::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        // Deliberately hold the wrapper after its result send. This synthetic
        // schedule covers the gap that start_pairing_with normally makes tiny.
        provider.pairing_rx = Some(result_rx);
        provider.pairing_task = Some(provider.runtime.spawn(async move {
            result_tx
                .send(Err("synthetic pairing result".into()))
                .expect("retained result receiver");
            sent.send(()).expect("observe result send");
            let _ = released.await;
        }));
        observed_send
            .recv_timeout(ATTACHMENT_TIMEOUT)
            .expect("result was sent before task return");
        let task_id = provider.pairing_task.as_ref().unwrap().id();
        assert!(!provider.pairing_task.as_ref().unwrap().is_finished());

        let mut provider = std::thread::scope(move |scope| {
            // Drop releases the task even if a failed assertion unwinds before
            // the scoped polling thread is joined.
            let task_release = release;
            let (polled, observed_poll) = std::sync::mpsc::channel();
            let poller = scope.spawn(move || {
                for _ in 0..3 {
                    assert!(provider.poll_pairing().is_none());
                    assert!(provider.pairing_rx.is_some());
                    assert_eq!(provider.pairing_task.as_ref().unwrap().id(), task_id);
                }
                polled.send(()).expect("observe nonblocking polling");
                provider
            });
            observed_poll
                .recv_timeout(ATTACHMENT_TIMEOUT)
                .expect("polling returns while task is still held");
            task_release.send(()).expect("release pairing wrapper");
            poller.join().expect("poller did not panic")
        });

        wait_for_pairing_task(&provider);
        assert!(
            matches!(provider.poll_pairing(), Some(Err(error)) if error == "synthetic pairing result")
        );
        assert!(provider.pairing_rx.is_none() && provider.pairing_task.is_none());
        assert!(provider.poll_pairing().is_none());
        assert!(provider.service.is_none() && provider.service_restart.is_none());
    }

    #[test]
    fn pairing_owned_task_session_exit_waits_after_session_guard_drops() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct SessionGuardWitness {
            restored: Arc<AtomicBool>,
            observed: std::sync::mpsc::Sender<()>,
        }

        impl Drop for SessionGuardWitness {
            fn drop(&mut self) {
                self.restored.store(true, Ordering::SeqCst);
                let _ = self.observed.send(());
            }
        }

        for pairing_result in ["success", "error", "panic"] {
            for session_error in [false, true] {
                let mut provider = Provider::new().expect("runtime");
                let mut model = Model::new();
                let restored = Arc::new(AtomicBool::new(false));
                let restored_at_completion = restored.clone();
                let completed = Arc::new(AtomicUsize::new(0));
                let completed_by_task = completed.clone();
                let (started, observed_start) = std::sync::mpsc::channel();
                let (release, released) = tokio::sync::oneshot::channel();
                provider
                    .start_pairing_with(async move {
                        started.send(()).expect("observe pairing task start");
                        let _ = released.await;
                        assert!(
                            restored_at_completion.load(Ordering::SeqCst),
                            "session-owned guard drops before pairing completion"
                        );
                        completed_by_task.fetch_add(1, Ordering::SeqCst);
                        match pairing_result {
                            "success" => Ok(KeyPair::from_seed([158; 32])),
                            "error" => Err("synthetic pairing result".into()),
                            _ => panic!("synthetic pairing panic"),
                        }
                    })
                    .expect("start controlled pairing");
                observed_start
                    .recv_timeout(ATTACHMENT_TIMEOUT)
                    .expect("controlled pairing task started");
                let task_id = provider.pairing_task.as_ref().unwrap().id();

                let (mut provider, model, result) = std::thread::scope(move |scope| {
                    let task_release = release;
                    let (restored_tx, observed_restore) = std::sync::mpsc::channel();
                    let (finished, observed_finish) = std::sync::mpsc::channel();
                    let owner = scope.spawn(move || {
                        let result = provider.run_session(|provider| {
                            // The real run_terminal_session owns TerminalGuard.
                            // This witness tests the same session-return ordering
                            // without changing the test runner's terminal modes.
                            let _session_guard = SessionGuardWitness {
                                restored,
                                observed: restored_tx,
                            };
                            handle_key(
                                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                                &mut model,
                                provider,
                            );
                            assert!(model.should_quit);
                            assert!(provider.pairing_rx.is_some());
                            assert_eq!(provider.pairing_task.as_ref().unwrap().id(), task_id);
                            assert!(
                                provider.service.is_none() && provider.service_restart.is_none()
                            );
                            if session_error {
                                Err("synthetic terminal-session error")
                            } else {
                                Ok("session finished")
                            }
                        });
                        let _ = finished.send(());
                        (provider, model, result)
                    });
                    observed_restore
                        .recv_timeout(ATTACHMENT_TIMEOUT)
                        .expect("session guard dropped");
                    assert!(matches!(
                        observed_finish.recv_timeout(Duration::from_millis(20)),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    ));
                    task_release.send(()).expect("release accepted pairing");
                    observed_finish
                        .recv_timeout(ATTACHMENT_TIMEOUT)
                        .expect("session owner completed after pairing");
                    owner.join().expect("session owner did not panic")
                });
                if session_error || pairing_result != "success" {
                    let error = result.expect_err("pairing failure must survive exit");
                    assert_eq!(
                        error.primary,
                        session_error.then_some("synthetic terminal-session error")
                    );
                    if pairing_result == "success" {
                        assert!(error.failures.is_empty());
                    } else {
                        assert_eq!(error.failures.len(), 1);
                        assert!(error.failures[0].contains(if pairing_result == "error" {
                            "synthetic pairing result"
                        } else {
                            "synthetic pairing panic"
                        }));
                    }
                } else {
                    assert_eq!(result.unwrap(), "session finished");
                }
                assert!(model.should_quit && model.public_key.is_empty());
                assert_eq!(completed.load(Ordering::SeqCst), 1);
                assert!(provider.pairing_rx.is_none() && provider.pairing_task.is_none());
                assert!(provider.poll_pairing().is_none());
                assert!(provider.service.is_none() && provider.service_restart.is_none());
                assert!(provider.operation.is_none() && provider.swarm.is_none());
            }
        }
    }
}
