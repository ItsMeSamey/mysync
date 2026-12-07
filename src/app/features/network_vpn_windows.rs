//! Windows ownership for the ordinary Internet pane. Never abort an admitted run.
use super::super::Context;
use crate::app::{
    keyboard,
    semantics::{self, Accessibility, Metadata, Target},
};
use centeral::service::{
    ServiceRuntime, WindowsActivationBootstrap, WindowsDesktopBootstrap, WindowsDnsRecoveryOutcome,
    WindowsExitAction, WindowsExitOptions,
};
use centeral_sdk::{
    Client,
    protocol::{ConnectionMetricRecord, ConnectionRoute, ConnectionStatus, DeviceRecord},
    vpn::{ClientDnsPolicy, ExitDestinationPolicy},
};
use centeral_vpn::client::{self, DisconnectIntent, Failure, Status, SystemDnsReview};
use futures::FutureExt;
use iced::{
    Element, Length, Subscription, Task,
    widget::{button, column, row, scrollable, text},
};
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, UNIX_EPOCH},
};
use tokio::{
    sync::{Notify, watch},
    task::JoinHandle,
    time::{Instant, timeout},
};

#[cfg(not(feature = "qa-app-id"))]
const APP_ID: &str = "com.smallthingz.centeral.network";
#[cfg(feature = "qa-app-id")]
const APP_ID: &str = "com.smallthingz.centeral.network.qa";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exit {
    name: String,
    account: String,
    device: String,
    generation: u64,
}

#[derive(Clone, Debug)]
pub enum Action {
    Refresh,
    Select(Exit),
    PickDns(Ipv4Addr),
    ReviewConnect,
    ReviewRecovery,
    Confirm,
    Cancel,
    Stop,
    Retry,
}

#[derive(Clone, Debug)]
pub enum Message {
    Act(u64, u64, Action),
    Tick,
    WorkPublished,
    Exits(u64, Result<Vec<Exit>, String>),
    Bootstrap(
        u64,
        Exit,
        Result<(WindowsDesktopBootstrap, Option<SystemDnsReview>), String>,
    ),
}

#[derive(Clone)]
pub struct SemanticTarget {
    owner: u64,
    revision: u64,
    action: Action,
}

#[derive(Clone)]
enum Review {
    Connect(
        Exit,
        WindowsDesktopBootstrap,
        Ipv4Addr,
        Option<SystemDnsReview>,
    ),
    Recovery,
}

#[derive(Default)]
pub struct State {
    context: Option<Context>,
    runtime: Option<ServiceRuntime>,
    epoch: u64,
    revision: u64,
    exits: Vec<Exit>,
    selected: Option<Exit>,
    bootstrap: Option<WindowsDesktopBootstrap>,
    dns: Option<Ipv4Addr>,
    system_dns: Option<SystemDnsReview>,
    review: Option<Review>,
    reading: bool,
    worker: Option<Arc<Worker>>,
    error: Option<String>,
    notice: Option<String>,
    shutdown_error: Option<String>,
}

struct Worker {
    epoch: u64,
    launch: Mutex<Launch>,
    user: watch::Sender<bool>,
    owner: watch::Sender<Option<DisconnectIntent>>,
    status: watch::Receiver<Status>,
    retry: Notify,
    report: Mutex<Report>,
    recovery: bool,
}

enum Launch {
    Deferred,
    Running(JoinHandle<()>),
    NeverStarted,
    Unobserved,
}
#[derive(Clone, Default)]
struct Report {
    message: Option<String>,
    pending: bool,
    done: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

struct Deferred(Arc<Worker>);
impl Drop for Deferred {
    fn drop(&mut self) {
        let mut state = lock(&self.0.launch);
        if matches!(*state, Launch::Deferred) {
            *state = Launch::NeverStarted;
        }
    }
}

impl Worker {
    fn stop(&self) {
        self.user.send_replace(true);
        self.owner
            .send_replace(Some(DisconnectIntent::DisableRequested));
        self.retry.notify_one();
    }
    fn set(&self, message: Option<String>, pending: bool, done: bool) {
        *lock(&self.report) = Report {
            message,
            pending,
            done,
        };
    }
}

pub fn set_context_with_runtime(
    state: &mut State,
    context: Context,
    runtime: ServiceRuntime,
) -> Task<Message> {
    if state.context.as_ref() == Some(&context) {
        return Task::none();
    }
    let _ = set_context(state, None);
    state.context = Some(context);
    state.runtime = Some(runtime);
    state.notice = None;
    refresh(state)
}

pub fn set_context(state: &mut State, context: Option<Context>) -> Task<Message> {
    if state.context == context {
        return Task::none();
    }
    state.epoch = state.epoch.wrapping_add(1);
    state.revision = state.revision.wrapping_add(1);
    state.context = context;
    state.runtime = None;
    state.exits.clear();
    state.selected = None;
    state.bootstrap = None;
    state.dns = None;
    state.system_dns = None;
    state.review = None;
    state.reading = false;
    state.error = None;
    if let Some(worker) = &state.worker {
        worker.stop();
    }
    Task::none()
}

pub fn suspend_context(state: &mut State) -> Task<Message> {
    set_context(state, None)
}
pub fn set_picker_visible(_: &mut State, _: bool) {}
pub fn is_quiescent(state: &State) -> bool {
    state.worker.is_none()
}
pub fn shutdown_error(state: &State) -> Option<&str> {
    state.shutdown_error.as_deref()
}
pub fn retry_shutdown(state: &mut State) -> Task<Message> {
    if let Some(owner) = &state.worker {
        owner.stop();
    }
    state.shutdown_error = None;
    Task::none()
}
pub fn semantic_revision(state: &State) -> u64 {
    state.revision
}
pub fn review_open(state: &State) -> bool {
    state.review.is_some()
}
pub fn keyboard_focus_scope(state: &State) -> Option<iced::widget::Id> {
    state
        .review
        .as_ref()
        .map(|_| iced::widget::Id::from(control_id(state, "confirm")))
}
pub fn dismiss_review(state: &mut State) -> Task<Message> {
    if state.review.take().is_some() {
        state.revision = state.revision.wrapping_add(1);
    }
    Task::none()
}
pub fn is_user_action(message: &Message) -> bool {
    matches!(message, Message::Act(..))
}
pub fn opens_devices(_: &State, _: &Message) -> bool {
    false
}
pub fn resolve_semantic(state: &State, target: SemanticTarget) -> Option<Message> {
    (target.owner == state.epoch
        && target.revision == state.revision
        && enabled(state, &target.action))
    .then(|| Message::Act(target.owner, target.revision, target.action))
}
pub fn subscription(state: &State) -> Subscription<Message> {
    if state.worker.is_some() {
        iced::time::every(Duration::from_millis(250)).map(|_| Message::Tick)
    } else {
        Subscription::none()
    }
}

fn refresh(state: &mut State) -> Task<Message> {
    let Some(context) = state.context.clone() else {
        return Task::none();
    };
    let epoch = state.epoch;
    state.reading = true;
    state.error = None;
    state.selected = None;
    state.bootstrap = None;
    state.dns = None;
    state.system_dns = None;
    Task::perform(
        async move {
            timeout(Duration::from_secs(8), discover(&context))
                .await
                .unwrap_or_else(|_| Err("The connection service did not respond".into()))
        },
        move |result| Message::Exits(epoch, result),
    )
}

async fn discover(context: &Context) -> Result<Vec<Exit>, String> {
    let source = Client::from_pinned_endpoint(APP_ID, context.endpoint.clone())
        .map_err(|_| "Connection service unavailable")?;
    let source = source
        .pin_provider_generation()
        .await
        .map_err(|_| "Connection service unavailable")?;
    if source
        .identity()
        .await
        .map_err(|_| "Connection service unavailable")?
        .0
        != context.account_id
    {
        return Err("The connection service account changed".into());
    }
    let (devices, people, metrics) = tokio::try_join!(
        source.devices(),
        source.people(),
        source.connection_metrics()
    )
    .map_err(|_| "Could not read available exit devices")?;
    let mut current = devices
        .iter()
        .filter(|device| device.current && !device.revoked);
    let active = current
        .next()
        .filter(|_| current.next().is_none())
        .ok_or("The current account device is unverified")?;
    let mut exits = Vec::new();
    for metric in &metrics {
        if !eligible(metric, &metrics, &devices, &context.account_id, &active.id) {
            continue;
        }
        let name = if metric.account_public_key == context.account_id {
            devices
                .iter()
                .find(|device| device.id == metric.device_id)
                .map(|device| device.name.clone())
        } else {
            people
                .iter()
                .find(|person| {
                    person.public_key == metric.account_public_key
                        && person.status == ConnectionStatus::Connected
                })
                .map(|person| {
                    person
                        .display_name
                        .clone()
                        .unwrap_or_else(|| "Connected person".into())
                })
        };
        if let Some(name) = name {
            exits.push(Exit {
                name: if name.trim().is_empty() {
                    "Unnamed device".into()
                } else {
                    name
                },
                account: metric.account_public_key.clone(),
                device: metric.device_id.clone(),
                generation: metric.generation,
            });
        }
    }
    exits.sort_by(|a, b| (&a.name, &a.device).cmp(&(&b.name, &b.device)));
    Ok(exits)
}

fn eligible(
    metric: &ConnectionMetricRecord,
    metrics: &[ConnectionMetricRecord],
    devices: &[DeviceRecord],
    account: &str,
    local: &str,
) -> bool {
    metric.generation != 0
        && metric.route == ConnectionRoute::Direct
        && metric.transport_socket.is_some()
        && metrics
            .iter()
            .filter(|other| {
                other.account_public_key == metric.account_public_key
                    && other.device_id == metric.device_id
            })
            .count()
            == 1
        && (metric.account_public_key != account
            || (metric.device_id != local
                && devices
                    .iter()
                    .filter(|device| {
                        device.id == metric.device_id && !device.current && !device.revoked
                    })
                    .count()
                    == 1))
}

async fn observe_system_dns(context: &Context, exit: &Exit) -> Option<SystemDnsReview> {
    let source = Client::from_pinned_endpoint(APP_ID, context.endpoint.clone()).ok()?;
    let devices = source.devices().await.ok()?;
    let mut current = devices
        .iter()
        .filter(|device| device.current && !device.revoked);
    let local = current.next().filter(|_| current.next().is_none())?;
    loop {
        let started = Instant::now();
        let report = source
            .observe_vpn_host_availability(
                &context.account_id,
                &local.id,
                exit.account.clone(),
                exit.device.clone(),
            )
            .await
            .ok()??;
        if report.generation != exit.generation {
            return None;
        }
        if started.elapsed() < Duration::from_millis(report.valid_for_millis) {
            return SystemDnsReview::observed(&local.id, &exit.account, &exit.device, &report);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn enabled(state: &State, action: &Action) -> bool {
    match action {
        Action::Stop => state
            .worker
            .as_ref()
            .is_some_and(|owner| !*owner.user.borrow()),
        Action::Retry => state
            .worker
            .as_ref()
            .is_some_and(|owner| lock(&owner.report).pending),
        Action::Confirm | Action::Cancel => {
            state.review.is_some() && state.context.is_some() && state.worker.is_none()
        }
        _ if state.context.is_none()
            || state.runtime.is_none()
            || state.worker.is_some()
            || state.review.is_some() =>
        {
            false
        }
        Action::Refresh => !state.reading,
        Action::Select(exit) => !state.reading && state.exits.contains(exit),
        Action::PickDns(dns) => state
            .bootstrap
            .as_ref()
            .is_some_and(|bootstrap| bootstrap.resolvers.contains(dns)),
        Action::ReviewConnect => {
            !state.reading
                && state.selected.is_some()
                && state.bootstrap.is_some()
                && state.dns.is_some()
        }
        Action::ReviewRecovery => true,
    }
}

pub fn update(state: &mut State, message: Message) -> Task<Message> {
    let task = match message {
        Message::Act(epoch, revision, action)
            if epoch == state.epoch && revision == state.revision && enabled(state, &action) =>
        {
            match action {
                Action::Refresh => refresh(state),
                Action::Select(exit) => {
                    state.selected = Some(exit.clone());
                    state.bootstrap = None;
                    state.dns = None;
                    state.system_dns = None;
                    state.reading = true;
                    state.error = None;
                    let runtime = state.runtime.clone().expect("enabled Provider");
                    let context = state.context.clone().expect("enabled account");
                    let selected = exit.clone();
                    Task::perform(
                        async move {
                            let bootstrap = runtime.windows_desktop_bootstrap(
                                &context.account_id,
                                &selected.device,
                                selected.generation,
                            );
                            let observation = timeout(
                                Duration::from_millis(750),
                                observe_system_dns(&context, &selected),
                            );
                            let (bootstrap, observation) = tokio::join!(bootstrap, observation);
                            bootstrap.map(|value| (value, observation.ok().flatten()))
                        },
                        move |result| Message::Bootstrap(epoch, exit.clone(), result),
                    )
                }
                Action::PickDns(dns) => {
                    state.dns = Some(dns);
                    Task::none()
                }
                Action::ReviewConnect => {
                    state.review = Some(Review::Connect(
                        state.selected.clone().unwrap(),
                        state.bootstrap.clone().unwrap(),
                        state.dns.unwrap(),
                        state.system_dns.clone(),
                    ));
                    Task::none()
                }
                Action::ReviewRecovery => {
                    state.review = Some(Review::Recovery);
                    Task::none()
                }
                Action::Confirm => start(state),
                Action::Cancel => {
                    state.review = None;
                    Task::none()
                }
                Action::Stop | Action::Retry => {
                    if let Some(worker) = &state.worker {
                        worker.stop();
                    }
                    state.shutdown_error = None;
                    Task::none()
                }
            }
        }
        Message::Exits(epoch, result) if epoch == state.epoch => {
            state.reading = false;
            match result {
                Ok(exits) => state.exits = exits,
                Err(error) => {
                    state.exits.clear();
                    state.error = Some(error);
                }
            }
            Task::none()
        }
        Message::Bootstrap(epoch, exit, result)
            if epoch == state.epoch && state.selected.as_ref() == Some(&exit) =>
        {
            state.reading = false;
            match result {
                Ok((bootstrap, system_dns)) => {
                    state.bootstrap = Some(bootstrap);
                    state.system_dns = system_dns;
                }
                Err(error) => state.error = Some(error),
            }
            Task::none()
        }
        Message::Tick | Message::WorkPublished => {
            poll_work(state);
            return Task::none();
        }
        _ => return Task::none(),
    };
    state.revision = state.revision.wrapping_add(1);
    task
}

fn start(state: &mut State) -> Task<Message> {
    let review = state.review.take().expect("review was affirmed");
    let runtime = state.runtime.clone().expect("bound original runtime");
    let context = state.context.clone().expect("bound original account");
    let (user, user_stop) = watch::channel(false);
    let (owner, owner_revoked) = watch::channel(None);
    let (status, status_rx) = watch::channel(Status::Connecting);
    let worker = Arc::new(Worker {
        epoch: state.epoch,
        launch: Mutex::new(Launch::Deferred),
        user,
        owner,
        status: status_rx,
        retry: Notify::new(),
        report: Mutex::default(),
        recovery: matches!(&review, Review::Recovery),
    });
    state.worker = Some(worker.clone());
    state.error = None;
    state.notice = None;
    let deferred = Deferred(worker.clone());
    Task::perform(
        async move {
            let guard = deferred;
            if !*worker.user.borrow() {
                let retained = worker.clone();
                let task = tokio::spawn(async move {
                    match review {
                        Review::Recovery => recover(runtime, &retained).await,
                        Review::Connect(exit, bootstrap, dns, system_dns) => {
                            connect(
                                runtime,
                                context,
                                exit,
                                bootstrap,
                                dns,
                                system_dns,
                                client::LifecycleSignals {
                                    user_stop,
                                    owner_revoked,
                                    status,
                                },
                                &retained,
                            )
                            .await
                        }
                    }
                });
                *lock(&worker.launch) = Launch::Running(task);
            }
            drop(guard);
        },
        |()| Message::WorkPublished,
    )
}

async fn connect(
    runtime: ServiceRuntime,
    context: Context,
    exit: Exit,
    review: WindowsDesktopBootstrap,
    dns: Ipv4Addr,
    system_dns: Option<SystemDnsReview>,
    signals: client::LifecycleSignals,
    worker: &Worker,
) {
    let scoped = async {
        let exits = discover(&context).await?;
        if !exits.contains(&exit) {
            return Err("The selected connection changed. Review the exit again".into());
        }
        let actual = runtime
            .windows_desktop_bootstrap(&context.account_id, &exit.device, exit.generation)
            .await?;
        if actual != review || !actual.resolvers.contains(&dns) {
            return Err("Physical DNS settings changed. Review the connection again".into());
        }
        Ok::<(), String>(())
    };
    if let Err(error) = timeout(Duration::from_secs(10), scoped)
        .await
        .unwrap_or_else(|_| Err("Could not recheck the selected exit".into()))
    {
        worker.set(Some(error), false, true);
        return;
    }
    if *worker.user.borrow() {
        worker.set(None, false, true);
        return;
    }
    let Ok(now) = UNIX_EPOCH.elapsed() else {
        worker.set(Some("System time is unavailable".into()), false, true);
        return;
    };
    let options = WindowsExitOptions {
        dns_policy: ClientDnsPolicy::ExitOnly,
        expires_at_unix_seconds: now.as_secs().saturating_add(900),
        action: WindowsExitAction::ConnectIpv4Only {
            bootstrap: WindowsActivationBootstrap {
                server: SocketAddr::from((dns, 53)),
                questions: review.questions,
            },
            route_observation: review.sample,
        },
    };
    let request = client::Request {
        own_account: context.account_id,
        owner_epoch: context.generation,
        exit_account: exit.account,
        exit_device: exit.device,
        access: ExitDestinationPolicy::InternetOnly,
        system_dns,
    };
    let result = runtime
        .connect_windows_exit_from_user_action(APP_ID, context.endpoint, request, options, signals)
        .await;
    let mut completion = match result {
        Ok(completion) => completion,
        Err(error) => {
            worker.set(failure(error), false, true);
            return;
        }
    };
    while !completion.complete {
        worker.set(
            Some("The original IPv4 connection still needs cleanup".into()),
            true,
            false,
        );
        worker.retry.notified().await;
        if *worker.user.borrow() {
            completion.complete = completion.cleanup.disable().await;
        }
    }
    worker.set(
        completion.cleanup.outcome.terminal.and_then(failure),
        false,
        true,
    );
}

async fn recover(runtime: ServiceRuntime, worker: &Worker) {
    if *worker.user.borrow() {
        worker.set(None, false, true);
        return;
    }
    let original = match runtime.start_windows_local_dns_recovery_from_user_action_with_stop(
        APP_ID,
        Instant::now() + Duration::from_secs(120),
        worker.user.subscribe(),
    ) {
        Ok(original) => original,
        Err(_) => {
            worker.set(
                Some("Could not start local DNS recovery".into()),
                false,
                true,
            );
            return;
        }
    };
    loop {
        match original.wait(Instant::now() + Duration::from_secs(5)).await {
            Ok(WindowsDnsRecoveryOutcome::Reconciled) => {
                worker.set(
                    Some("Previous Windows DNS policy is cleared".into()),
                    false,
                    true,
                );
                return;
            }
            Ok(WindowsDnsRecoveryOutcome::Declined) => {
                worker.set(Some("DNS recovery declined".into()), false, true);
                return;
            }
            Ok(WindowsDnsRecoveryOutcome::Pending) => {
                worker.set(
                    Some("Previous Windows DNS policy still needs recovery".into()),
                    false,
                    true,
                );
                return;
            }
            Err(error) => match original.is_retained() {
                Ok(true) if error.kind() == std::io::ErrorKind::TimedOut => {
                    let text = if *worker.user.borrow() {
                        "Waiting for the original recovery helper to close"
                    } else {
                        "Waiting for the original Windows DNS recovery helper"
                    };
                    worker.set(Some(text.into()), false, false);
                }
                Ok(false) => {
                    let text = if *worker.user.borrow() {
                        "DNS recovery stopped"
                    } else {
                        "Windows DNS recovery did not return a verified result"
                    };
                    worker.set(Some(text.into()), false, true);
                    return;
                }
                Ok(true) | Err(_) => {
                    worker.set(
                        Some("The original Windows DNS recovery helper has not settled".into()),
                        true,
                        false,
                    );
                    worker.retry.notified().await;
                }
            },
        }
    }
}

fn failure(error: Failure) -> Option<String> {
    match error {
        Failure::Cancelled=>None,
        Failure::WindowsDnsCleanupNeeded=>Some("Recover previous Windows DNS policy before connecting".into()),
        Failure::WindowsDnsJournalInaccessible=>Some("The original Windows DNS journal could not be verified".into()),
        Failure::DnsPolicyUnavailable{..}=>Some("Windows could not verify the exit DNS policy".into()),
        Failure::AddressFamilyMismatch{..}=>Some("The approved exit does not offer the requested IPv4-only configuration".into()),
        Failure::DnsReviewChanged=>Some("The exit device's DNS offer changed. Select the device and review the connection again.".into()),
        Failure::Journal|Failure::CleanupPending=>Some("A previous connection still needs verified cleanup".into()),
        other=>Some(format!("IPv4 connection failed ({other:?})")),
    }
}

fn poll_work(state: &mut State) {
    let Some(worker) = state.worker.clone() else {
        return;
    };
    let mut launch = lock(&worker.launch);
    let joined = match &mut *launch {
        Launch::NeverStarted => Some(Ok(())),
        Launch::Running(task) if task.is_finished() => task.now_or_never(),
        _ => None,
    };
    let report = lock(&worker.report).clone();
    let finished = match joined {
        Some(Ok(())) if report.done || matches!(*launch, Launch::NeverStarted) => true,
        Some(_) => {
            *launch = Launch::Unobserved;
            state.shutdown_error =
                Some("The original Windows Internet worker did not confirm cleanup".into());
            false
        }
        None => false,
    };
    if finished {
        if worker.epoch == state.epoch {
            state.notice = report.message;
        }
        state.worker = None;
        state.shutdown_error = None;
        state.revision = state.revision.wrapping_add(1);
    } else if report.pending && state.context.is_none() {
        state.shutdown_error = report.message;
    }
}

fn control_id(state: &State, key: &str) -> String {
    format!("centeral-win-vpn:{}:{key}", state.epoch)
}
fn action_button<'a>(
    state: &State,
    owner: &Accessibility,
    key: &str,
    label: String,
    action: Action,
) -> Element<'a, Message> {
    let enabled = enabled(state, &action);
    let target = enabled.then(|| {
        Target::NetworkVpn(SemanticTarget {
            owner: state.epoch,
            revision: state.revision,
            action: action.clone(),
        })
    });
    let id = iced::widget::Id::from(control_id(state, key));
    let message = enabled.then_some(Message::Act(state.epoch, state.revision, action));
    let content = button(text(label.clone()))
        .padding([7, 12])
        .on_press_maybe(message.clone());
    semantics::control(
        owner,
        id.clone(),
        label,
        Metadata::button(),
        target,
        keyboard::keyboard_control_with_temporary_disable(id, message, false, content),
    )
}

pub fn view<'a>(state: &'a State, owner: &'a Accessibility) -> Element<'a, Message> {
    let mut body=column![text("Internet routing").size(24),text("Connect eligible IPv4 traffic through a device after it approves. IPv6 keeps its existing routes.")].spacing(10);
    if let Some(review) = &state.review {
        body=match review {
            Review::Connect(exit,bootstrap,dns,system_dns)=> {
                body=body.push(text(format!("Connect to {} for up to 15 minutes",exit.name)));
                body=body.push(crate::app::semantics_groups::text(control_id(state,"review-exit-identity"),
                    iced_winit::accessibility::TextRole::Status, format!("Account {}. Device {}.",exit.account,exit.device), false,
                    text(format!("Account {} · Device {}",exit.account.chars().take(8).collect::<String>(),exit.device.chars().take(8).collect::<String>()))));
                if let Some(system_dns)=system_dns {
                    let scope=format!("Use the selected exit device's Android system DNS for this IPv4 internet connection. Tunnel DNS address {}.",system_dns.offer.endpoint);
                    body=body.push(crate::app::semantics_groups::text(control_id(state,"review-system-dns"),
                        iced_winit::accessibility::TextRole::Status,scope.clone(),false,text(scope)));
                }
                body
                .push(text(format!("Allow Centeral bootstrap DNS through {dns} on the original physical adapter for {}",
                    bootstrap.questions.iter().map(|(name,_)|name.as_str()).collect::<Vec<_>>().join(", "))))
                .push(text("The other device must approve this request. Windows may ask permission to configure this connection."))
            }
            Review::Recovery=>body.push(text("Recover previous Windows DNS policy"))
                .push(text("An elevated helper will check this profile's original DNS policy. This does not open a connection.")),
        };
        body = body.push(
            row![
                action_button(state, owner, "cancel", "Cancel".into(), Action::Cancel),
                action_button(
                    state,
                    owner,
                    "confirm",
                    if matches!(review, Review::Recovery) {
                        "Recover DNS"
                    } else {
                        "Connect IPv4"
                    }
                    .into(),
                    Action::Confirm
                )
            ]
            .spacing(8),
        );
    } else if let Some(worker) = &state.worker {
        let report = lock(&worker.report).clone();
        let status = match &*worker.status.borrow() {
            Status::Connecting => "Preparing IPv4 connection…",
            Status::WaitingForExitApproval => "Waiting for exit approval…",
            Status::Configured | Status::RoutingReady => "Verifying IPv4 routing and DNS…",
            Status::Connected => "IPv4 connected through the approved exit",
            Status::Suspended(_) => "IPv4 connection suspended",
            Status::CleanupPending => "Waiting for original connection cleanup…",
            Status::Stopped => "IPv4 connection stopped",
            Status::Failed(_) => "IPv4 connection failed",
        };
        let headline = if worker.epoch != state.epoch {
            "Waiting for the previous connection or recovery to close…".into()
        } else {
            report.message.unwrap_or_else(|| {
                if worker.recovery {
                    "Recovering Windows DNS policy…".into()
                } else {
                    status.into()
                }
            })
        };
        body = body.push(text(headline));
        if worker.epoch == state.epoch {
            let label = if worker.recovery {
                "Cancel recovery"
            } else {
                "Disconnect IPv4"
            };
            body = body.push(action_button(
                state,
                owner,
                "stop",
                label.into(),
                Action::Stop,
            ));
        }
        if report.pending {
            body = body.push(action_button(
                state,
                owner,
                "retry",
                "Retry cleanup".into(),
                Action::Retry,
            ));
        }
    } else {
        body = body.push(
            row![
                action_button(
                    state,
                    owner,
                    "refresh",
                    "Refresh candidate devices".into(),
                    Action::Refresh
                ),
                action_button(
                    state,
                    owner,
                    "recovery",
                    "Recover previous Windows DNS".into(),
                    Action::ReviewRecovery
                )
            ]
            .spacing(8),
        );
        if state.reading {
            body = body.push(text("Checking the connection service…"));
        } else if state.exits.is_empty() {
            body = body.push(text(
                "No directly connected candidate devices are available.",
            ));
        }
        for exit in &state.exits {
            let label = if state.selected.as_ref() == Some(exit) {
                format!("{} · Selected", exit.name)
            } else {
                exit.name.clone()
            };
            body = body.push(action_button(
                state,
                owner,
                &format!("exit-{}", exit.device),
                label,
                Action::Select(exit.clone()),
            ));
        }
        if let Some(bootstrap) = &state.bootstrap {
            body = body.push(text(
                "Choose a DNS server configured on the original physical adapter",
            ));
            for resolver in &bootstrap.resolvers {
                let label = if state.dns == Some(*resolver) {
                    format!("{resolver} · Selected")
                } else {
                    resolver.to_string()
                };
                body = body.push(action_button(
                    state,
                    owner,
                    &format!("dns-{resolver}"),
                    label,
                    Action::PickDns(*resolver),
                ));
            }
            body = body.push(action_button(
                state,
                owner,
                "review",
                "Review IPv4 connection".into(),
                Action::ReviewConnect,
            ));
        }
    }
    if let Some(error) = state
        .error
        .as_ref()
        .or(state.notice.as_ref())
        .or(state.shutdown_error.as_ref())
    {
        body = body.push(text(error));
    }
    scrollable(body.width(Length::Fill))
        .height(Length::Fill)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_before_deferred_dispatch_never_creates_a_worker() {
        let worker = Arc::new(Worker {
            epoch: 0,
            launch: Mutex::new(Launch::Deferred),
            user: watch::channel(false).0,
            owner: watch::channel(None).0,
            status: watch::channel(Status::Connecting).1,
            retry: Notify::new(),
            report: Mutex::default(),
            recovery: false,
        });
        let deferred = Deferred(worker.clone());
        worker.stop();
        drop(deferred);
        assert!(matches!(*lock(&worker.launch), Launch::NeverStarted));
        assert!(*worker.user.borrow());
        assert_eq!(
            *worker.owner.borrow(),
            Some(DisconnectIntent::DisableRequested)
        );
        let mut state = State {
            worker: Some(worker),
            ..State::default()
        };
        poll_work(&mut state);
        assert!(is_quiescent(&state));
    }
}
