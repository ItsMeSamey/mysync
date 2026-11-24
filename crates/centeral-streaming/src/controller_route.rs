#![forbid(unsafe_code)]

//! Explicit Provider relay negotiation for one already accepted desktop request.
//! Direct remains the default. Retrying by relay creates a fresh request and
//! obtains host consent again; this module never restarts capture automatically.

use crate::operations::Outbound;
use crate::provider_route::{
    IngressResult, OwnedProviderRoute, RouteCloseReport, RouteIngress, RouteStopAck,
    RouteStopRequest,
};
use crate::sdk_datagram::{
    APP_ID, DatagramProvider, ProviderFuture, ROUTE_PROTOCOL, RouteBinding, SdkDatagramProvider,
    SessionInitiator,
};
use crate::signaling::{self, Envelope, ReplyBinding, Signal};
use crate::transport::ProviderDatagramIo;
use crate::types::{ProviderContext, StreamBinding};
use centeral_sdk::{
    Client,
    protocol::{Event, SessionRecord, SessionStatus, SessionTransport, Target},
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

const SETUP_BOUND: Duration = Duration::from_secs(25);
const REQUEST_BOUND: Duration = Duration::from_secs(5);
const PEER_STOP_BOUND: Duration = Duration::from_secs(5);
const MAX_EARLY_RECORDS: usize = 4;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectedRoute {
    #[default]
    Direct,
    ProviderRelay,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProviderRouteSignal {
    Requested {
        stream_id: String,
        generation: u64,
        provider_session_id: String,
        nonce: String,
    },
    Ready {
        stream_id: String,
        generation: u64,
        provider_session_id: String,
        nonce: String,
    },
    Stop {
        request: RouteStopRequest,
    },
    Stopped {
        ack: RouteStopAck,
    },
}

impl std::fmt::Debug for ProviderRouteSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Requested { .. } => "ProviderRoute::Requested { .. }",
            Self::Ready { .. } => "ProviderRoute::Ready { .. }",
            Self::Stop { .. } => "ProviderRoute::Stop { .. }",
            Self::Stopped { .. } => "ProviderRoute::Stopped { .. }",
        })
    }
}

impl ProviderRouteSignal {
    pub fn stream_id(&self) -> &str {
        match self {
            Self::Requested { stream_id, .. } | Self::Ready { stream_id, .. } => stream_id,
            Self::Stop { request } => &request.stream_id,
            Self::Stopped { ack } => &ack.request.stream_id,
        }
    }
    pub fn validate(&self) -> bool {
        let (id, generation, session, nonce) = match self {
            Self::Requested {
                stream_id,
                generation,
                provider_session_id,
                nonce,
            }
            | Self::Ready {
                stream_id,
                generation,
                provider_session_id,
                nonce,
            } => (stream_id, *generation, provider_session_id, nonce),
            Self::Stop { request } => (
                &request.stream_id,
                request.generation,
                &request.provider_session_id,
                &request.nonce,
            ),
            Self::Stopped { ack } => (
                &ack.request.stream_id,
                ack.request.generation,
                &ack.request.provider_session_id,
                &ack.request.nonce,
            ),
        };
        nonce_valid(id) && generation != 0 && id_valid(session) && nonce_valid(nonce)
    }
}

fn retain_error(errors: &mut Vec<String>, error: String) {
    if errors.len() < 32 && !errors.contains(&error) {
        errors.push(error);
    }
}

fn nonce_valid(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}
fn id_valid(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

#[derive(Clone)]
pub struct RouteScope {
    pub provider: ProviderContext,
    pub stream: StreamBinding,
    pub local_device: String,
    pub remote_device: String,
    pub local_instance: String,
    pub remote_instance: String,
    pub hosting: bool,
}

impl RouteScope {
    fn binding(&self, session: String, nonce: String) -> RouteBinding {
        RouteBinding {
            provider: self.provider.clone(),
            stream: self.stream.clone(),
            local_device: self.local_device.clone(),
            remote_device: self.remote_device.clone(),
            local_instance: self.local_instance.clone(),
            remote_instance: self.remote_instance.clone(),
            provider_session_id: session,
            initiator: if self.hosting {
                SessionInitiator::Local
            } else {
                SessionInitiator::Remote
            },
            route_nonce: nonce,
        }
    }
    fn peer_matches(&self, peer: &ReplyBinding) -> bool {
        peer.account == self.stream.remote_account
            && peer.device_id == self.remote_device
            && peer.instance == self.remote_instance
    }
    fn target(&self) -> Target {
        if self.stream.local_account == self.stream.remote_account {
            Target::device(self.remote_device.clone())
        } else {
            Target::account_device(
                self.stream.remote_account.clone(),
                self.remote_device.clone(),
            )
        }
    }
}

/// Reuses the controller's one owned outbox. Completion is local SDK dispatch,
/// not a claim that the peer consumed the signal.
#[derive(Clone)]
pub struct RouteOutbox {
    critical: mpsc::Sender<Outbound>,
    scope: RouteScope,
}
impl RouteOutbox {
    pub fn new(critical: mpsc::Sender<Outbound>, scope: RouteScope) -> Self {
        Self { critical, scope }
    }
    pub async fn send(&self, signal: ProviderRouteSignal) -> Result<(), String> {
        if !signal.validate() {
            return Err("Invalid desktop relay signal".into());
        }
        let envelope = Envelope {
            version: 1,
            from_instance: self.scope.local_instance.clone(),
            to_instance: Some(self.scope.remote_instance.clone()),
            device_id: self.scope.local_device.clone(),
            body: Signal::ProviderRoute { signal },
        };
        let payload = signaling::encode(&envelope)?;
        let (completion, receipt) = oneshot::channel();
        let message = Outbound {
            target: self.scope.target(),
            payload,
            critical: true,
            cancel: None,
            completion: Some(completion),
        };
        tokio::time::timeout(REQUEST_BOUND, async {
            self.critical
                .send(message)
                .await
                .map_err(|_| "Desktop signaling worker closed".to_owned())?;
            receipt
                .await
                .map_err(|_| "Desktop relay dispatch receipt was lost".to_owned())?
        })
        .await
        .map_err(|_| "Desktop relay signaling timed out; delivery is unconfirmed".to_owned())?
    }
}

/// Production implementation uses the controller's immutable already-pinned SDK
/// client. This seam permits isolated, labelled fake-provider lifecycle tests.
pub trait RouteSessionFactory: Send + Sync {
    fn open<'a>(
        &'a self,
        binding: &'a RouteBinding,
    ) -> ProviderFuture<'a, Result<SessionRecord, String>>;
    fn accept<'a>(&'a self, binding: &'a RouteBinding) -> ProviderFuture<'a, Result<(), String>>;
    fn connect<'a>(
        &'a self,
        binding: RouteBinding,
        record: SessionRecord,
    ) -> ProviderFuture<'a, Result<Arc<dyn DatagramProvider>, String>>;
    fn close<'a>(&'a self, binding: &'a RouteBinding) -> ProviderFuture<'a, Result<(), String>>;
}

pub struct SdkRouteSessionFactory {
    client: Arc<Client>,
}
impl SdkRouteSessionFactory {
    pub fn new(client: Arc<Client>) -> Self {
        Self { client }
    }
}
impl RouteSessionFactory for SdkRouteSessionFactory {
    fn open<'a>(
        &'a self,
        binding: &'a RouteBinding,
    ) -> ProviderFuture<'a, Result<SessionRecord, String>> {
        Box::pin(async move {
            tokio::time::timeout(
                REQUEST_BOUND,
                self.client.open_session(
                    binding.expected_target(),
                    ROUTE_PROTOCOL,
                    SessionTransport::Datagram,
                    binding.metadata(),
                ),
            )
            .await
            .map_err(|_| {
                "Desktop relay request timed out; session creation is unconfirmed".to_owned()
            })?
            .map_err(|_| "Desktop Provider could not open the relay session".to_owned())
        })
    }
    fn accept<'a>(&'a self, binding: &'a RouteBinding) -> ProviderFuture<'a, Result<(), String>> {
        Box::pin(async move {
            tokio::time::timeout(
                REQUEST_BOUND,
                self.client.accept_session(&binding.provider_session_id),
            )
            .await
            .map_err(|_| {
                "Desktop relay acceptance timed out; acceptance is unconfirmed".to_owned()
            })?
            .map_err(|_| "Desktop Provider could not accept the relay session".to_owned())
        })
    }
    fn connect<'a>(
        &'a self,
        binding: RouteBinding,
        record: SessionRecord,
    ) -> ProviderFuture<'a, Result<Arc<dyn DatagramProvider>, String>> {
        Box::pin(async move {
            let provider = SdkDatagramProvider::connect(binding, &record).await?;
            Ok(Arc::new(provider) as Arc<dyn DatagramProvider>)
        })
    }
    fn close<'a>(&'a self, binding: &'a RouteBinding) -> ProviderFuture<'a, Result<(), String>> {
        Box::pin(async move {
            tokio::time::timeout(
                REQUEST_BOUND,
                self.client.close_session(&binding.provider_session_id),
            )
            .await
            .map_err(|_| "Desktop relay close timed out; closure is unconfirmed".to_owned())?
            .map_err(|_| "Desktop Provider could not confirm relay closure".to_owned())
        })
    }
}

/// Installed in the existing read_events worker before its bounded actor queue.
/// This is essential while Actor awaits media.pause/stop's RTC release ACK.
#[derive(Clone)]
pub struct RouteDispatch {
    scope: RouteScope,
    binding: RouteBinding,
    ingress: Option<RouteIngress>,
    setup_record: watch::Sender<Option<SessionRecord>>,
    peer_stop: watch::Sender<Option<RouteStopRequest>>,
}
impl RouteDispatch {
    pub fn consume(&self, event: &Event) -> bool {
        if let Event::SessionRequested(record) | Event::SessionChanged(record) = event {
            let mut binding = self.binding.clone();
            if binding.provider_session_id.is_empty() {
                binding.provider_session_id = record.id.clone();
            }
            let matches = match record.status {
                SessionStatus::Requested => binding.validate_requested(record).is_ok(),
                SessionStatus::Open => binding.validate_open(record).is_ok(),
                _ => false,
            };
            if matches {
                self.setup_record.send_replace(Some(record.clone()));
            }
        }
        match self
            .ingress
            .as_ref()
            .map(|ingress| ingress.event(&self.scope.provider, event))
        {
            // The ingress has validated both the complete Closed binding and
            // peer media terminal intent. Forwarding this record would classify
            // the same expected closure as an actor-level route failure.
            Some(IngressResult::ExpectedPeerClose) => return true,
            Some(IngressResult::Accepted | IngressResult::Dropped | IngressResult::Closed)
                if matches!(event, Event::SessionDatagram { .. }) =>
            {
                return true;
            }
            _ => {}
        }
        let Event::Message {
            from,
            protocol,
            payload,
            ..
        } = event
        else {
            return false;
        };
        if protocol != ROUTE_PROTOCOL || from != &self.scope.stream.remote_account {
            return false;
        }
        let Ok(envelope) = signaling::decode(payload) else {
            return false;
        };
        if envelope.to_instance.as_deref() != Some(&self.scope.local_instance)
            || envelope.from_instance != self.scope.remote_instance
            || envelope.device_id != self.scope.remote_device
        {
            return false;
        }
        match envelope.body {
            Signal::ProviderRoute {
                signal: ProviderRouteSignal::Stopped { ack },
            } => self.ingress.as_ref().is_some_and(|ingress| {
                ingress
                    .peer_stopped(
                        &self.scope.provider,
                        from,
                        &envelope.device_id,
                        &envelope.from_instance,
                        ack,
                    )
                    .is_ok()
            }),
            Signal::ProviderRoute {
                signal: ProviderRouteSignal::Stop { request },
            } if self.stop_matches(&request) => {
                self.peer_stop.send_if_modified(|previous| {
                    if previous.is_none() {
                        *previous = Some(request);
                        true
                    } else {
                        false
                    }
                });
                false // actor still initiates local shutdown on a peer Stop
            }
            _ => false,
        }
    }
    fn stop_matches(&self, request: &RouteStopRequest) -> bool {
        request.stream_id == self.binding.stream.session_id
            && request.generation == self.binding.stream.generation
            && request.provider_session_id == self.binding.provider_session_id
            && nonce_valid(&request.nonce)
    }
}

enum OperationResult {
    Opened(SessionRecord),
    Accepted,
    Connected(Arc<dyn DatagramProvider>),
    Closed,
}

pub struct ControllerRoute {
    scope: RouteScope,
    factory: Arc<dyn RouteSessionFactory>,
    outbox: RouteOutbox,
    binding: Option<RouteBinding>,
    record: Option<SessionRecord>,
    early_records: VecDeque<SessionRecord>,
    operation: Option<JoinHandle<Result<OperationResult, String>>>,
    route: Option<OwnedProviderRoute>,
    dispatch: Option<RouteDispatch>,
    dispatch_publisher: watch::Sender<Option<RouteDispatch>>,
    setup_record: watch::Receiver<Option<SessionRecord>>,
    setup_record_sender: watch::Sender<Option<SessionRecord>>,
    io: Option<ProviderDatagramIo>,
    peer_stop: watch::Receiver<Option<RouteStopRequest>>,
    peer_stop_sender: watch::Sender<Option<RouteStopRequest>>,
    peer_ready: bool,
    ready_sent: bool,
    accepted_requested: bool,
    delivered_io: bool,
    deadline: Instant,
    stopping: bool,
    partial_closed: bool,
    creation_uncertain: bool,
    stop_request_attempted: bool,
    stop_reply_attempted: Option<RouteStopRequest>,
    stop_reply_confirmed: bool,
    errors: Vec<String>,
}

impl ControllerRoute {
    pub fn start(
        scope: RouteScope,
        factory: Arc<dyn RouteSessionFactory>,
        outbox: RouteOutbox,
        dispatch_publisher: watch::Sender<Option<RouteDispatch>>,
    ) -> Result<Self, String> {
        // Validate every scope component before creating a job. The temporary
        // identifier is only local validation input, never sent as a session ID.
        scope
            .binding("pending".into(), signaling::fresh_nonce())
            .validate()?;
        let (peer_stop_sender, peer_stop) = watch::channel(None);
        let (setup_record_sender, setup_record) = watch::channel(None);
        let mut owner = Self {
            scope,
            factory,
            outbox,
            binding: None,
            record: None,
            early_records: VecDeque::new(),
            operation: None,
            route: None,
            dispatch: None,
            dispatch_publisher,
            setup_record,
            setup_record_sender,
            io: None,
            peer_stop,
            peer_stop_sender,
            peer_ready: false,
            ready_sent: false,
            accepted_requested: false,
            delivered_io: false,
            deadline: Instant::now() + SETUP_BOUND,
            stopping: false,
            partial_closed: false,
            creation_uncertain: false,
            stop_request_attempted: false,
            stop_reply_attempted: None,
            stop_reply_confirmed: false,
            errors: Vec::new(),
        };
        if owner.scope.hosting {
            owner.creation_uncertain = true;
            let binding = owner.scope.binding(String::new(), signaling::fresh_nonce());
            let factory = owner.factory.clone();
            owner.binding = Some(binding.clone());
            owner.publish_setup_dispatch();
            owner.operation = Some(tokio::spawn(async move {
                factory.open(&binding).await.map(OperationResult::Opened)
            }));
        }
        Ok(owner)
    }

    pub fn dispatch(&self) -> Option<RouteDispatch> {
        self.dispatch.clone()
    }
    fn publish_setup_dispatch(&mut self) {
        if let Some(binding) = &self.binding {
            let dispatch = RouteDispatch {
                scope: self.scope.clone(),
                binding: binding.clone(),
                ingress: None,
                setup_record: self.setup_record_sender.clone(),
                peer_stop: self.peer_stop_sender.clone(),
            };
            self.dispatch = Some(dispatch.clone());
            self.dispatch_publisher.send_replace(Some(dispatch));
        }
    }

    pub fn take_ready_io(&mut self) -> Option<ProviderDatagramIo> {
        if self.stopping || !self.ready_sent || !self.peer_ready {
            return None;
        }
        let io = self.io.take()?;
        self.delivered_io = true;
        Some(io)
    }
    pub fn is_ready(&self) -> bool {
        self.ready_sent && self.peer_ready
    }
    pub fn preparing(&self) -> bool {
        !self.stopping && !self.delivered_io
    }

    pub fn matches_stop_request(&self, request: &RouteStopRequest) -> bool {
        self.binding.as_ref().is_some_and(|binding| {
            request.stream_id == binding.stream.session_id
                && request.generation == binding.stream.generation
                && request.provider_session_id == binding.provider_session_id
                && nonce_valid(&request.nonce)
        })
    }

    pub fn signal(
        &mut self,
        peer: &ReplyBinding,
        signal: &ProviderRouteSignal,
    ) -> Result<(), String> {
        if !self.scope.peer_matches(peer) || !signal.validate() {
            return Err("Stale desktop relay signal".into());
        }
        match signal {
            ProviderRouteSignal::Requested {
                stream_id,
                generation,
                provider_session_id,
                nonce,
            } => {
                if self.scope.hosting
                    || self.stopping
                    || stream_id != &self.scope.stream.session_id
                    || *generation != self.scope.stream.generation
                {
                    return Err("Unexpected desktop relay request".into());
                }
                let binding = self
                    .scope
                    .binding(provider_session_id.clone(), nonce.clone());
                binding.validate()?;
                if let Some(current) = &self.binding {
                    if !current.matches_binding(&binding) {
                        return Err("Desktop relay request changed".into());
                    }
                } else {
                    self.binding = Some(binding);
                    self.publish_setup_dispatch();
                }
                self.adopt_early_record()?;
                self.advance_record()?;
            }
            ProviderRouteSignal::Ready {
                stream_id,
                generation,
                provider_session_id,
                nonce,
            } => {
                let Some(binding) = &self.binding else {
                    return Err("Desktop relay readiness preceded its request".into());
                };
                if stream_id != &binding.stream.session_id
                    || *generation != binding.stream.generation
                    || provider_session_id != &binding.provider_session_id
                    || nonce != &binding.route_nonce
                {
                    return Err("Stale desktop relay readiness".into());
                }
                self.check_setup_deadline()?;
                self.peer_ready = true;
            }
            ProviderRouteSignal::Stop { request }
            | ProviderRouteSignal::Stopped {
                ack: RouteStopAck { request, .. },
            } => {
                let binding = self
                    .binding
                    .as_ref()
                    .ok_or("Desktop relay stop preceded its binding")?;
                if request.stream_id != binding.stream.session_id
                    || request.generation != binding.stream.generation
                    || request.provider_session_id != binding.provider_session_id
                {
                    return Err("Stale desktop relay stop binding".into());
                }
            }
        }
        Ok(())
    }

    pub fn event(&mut self, event: &Event) -> Result<(), String> {
        let record = match event {
            Event::SessionRequested(record) | Event::SessionChanged(record) => record,
            _ => return Ok(()),
        };
        if record.owner_app != APP_ID
            || record.protocol != ROUTE_PROTOCOL
            || record.metadata.get("stream_id") != Some(&self.scope.stream.session_id)
        {
            return Ok(());
        }
        if let Some(binding) = &self.binding
            && !binding.provider_session_id.is_empty()
            && record.id == binding.provider_session_id
        {
            self.check_record(record)?;
            self.record = Some(record.clone());
            return self.advance_record();
        }
        // Early records are inert. No SDK Accept is issued until a matched
        // authenticated Requested signal supplies the exact ID and fresh nonce.
        if self.early_records.len() == MAX_EARLY_RECORDS {
            self.early_records.pop_front();
        }
        self.early_records.push_back(record.clone());
        Ok(())
    }

    fn check_record(&self, record: &SessionRecord) -> Result<(), String> {
        let binding = self
            .binding
            .as_ref()
            .ok_or("Desktop relay binding is missing")?;
        match record.status {
            SessionStatus::Requested => binding.validate_requested(record),
            SessionStatus::Open => binding.validate_open(record),
            _ => Err("The desktop Provider relay session closed".into()),
        }
    }
    fn adopt_early_record(&mut self) -> Result<(), String> {
        let Some(binding) = &self.binding else {
            return Ok(());
        };
        if let Some(index) = self
            .early_records
            .iter()
            .rposition(|record| record.id == binding.provider_session_id)
        {
            let record = self
                .early_records
                .remove(index)
                .expect("record index exists");
            self.check_record(&record)?;
            self.record = Some(record);
        }
        Ok(())
    }
    fn advance_record(&mut self) -> Result<(), String> {
        if self.stopping || self.operation.is_some() || self.route.is_some() {
            return Ok(());
        }
        let (Some(binding), Some(record)) = (self.binding.clone(), self.record.clone()) else {
            return Ok(());
        };
        self.check_record(&record)?;
        let factory = self.factory.clone();
        match record.status {
            SessionStatus::Requested if !self.scope.hosting && !self.accepted_requested => {
                self.accepted_requested = true;
                self.operation = Some(tokio::spawn(async move {
                    factory
                        .accept(&binding)
                        .await
                        .map(|_| OperationResult::Accepted)
                }));
            }
            SessionStatus::Open => {
                self.operation = Some(tokio::spawn(async move {
                    factory
                        .connect(binding, record)
                        .await
                        .map(OperationResult::Connected)
                }));
            }
            _ => {}
        }
        Ok(())
    }

    /// Called by the actor's existing tick. Jobs remain owned until their actual
    /// result is observed; no start future is aborted on route cancellation.
    pub async fn poll(&mut self) -> Result<(), String> {
        if self.operation.as_ref().is_some_and(JoinHandle::is_finished) {
            let result = self.operation.as_mut().expect("checked operation").await;
            self.operation.take();
            let result =
                result.map_err(|_| "Desktop relay operation worker failed".to_owned())??;
            self.completed(result).await?;
        }
        self.check_setup_deadline()
    }

    fn check_setup_deadline(&self) -> Result<(), String> {
        if !self.stopping && !self.is_ready() && Instant::now() >= self.deadline {
            return Err("Desktop Provider relay negotiation timed out".into());
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn age_setup_for_test(&mut self, age: Duration) {
        self.deadline -= age;
    }

    async fn completed(&mut self, result: OperationResult) -> Result<(), String> {
        match result {
            OperationResult::Opened(record) => {
                self.creation_uncertain = false;
                let binding = self
                    .binding
                    .as_mut()
                    .ok_or("Desktop relay binding is missing")?;
                binding.provider_session_id = record.id.clone();
                self.check_record(&record)?;
                self.record = Some(record);
                self.adopt_early_record()?;
                if !self.stopping {
                    let binding = self.binding.as_ref().expect("binding retained");
                    self.outbox
                        .send(ProviderRouteSignal::Requested {
                            stream_id: binding.stream.session_id.clone(),
                            generation: binding.stream.generation,
                            provider_session_id: binding.provider_session_id.clone(),
                            nonce: binding.route_nonce.clone(),
                        })
                        .await?;
                }
            }
            OperationResult::Accepted => {}
            OperationResult::Connected(provider) => {
                let binding = self
                    .binding
                    .clone()
                    .ok_or("Desktop relay binding is missing")?;
                let (route, ingress, io) = OwnedProviderRoute::start(binding.clone(), provider)?;
                self.dispatch = Some(RouteDispatch {
                    scope: self.scope.clone(),
                    binding: binding.clone(),
                    ingress: Some(ingress),
                    setup_record: self.setup_record_sender.clone(),
                    peer_stop: self.peer_stop_sender.clone(),
                });
                self.route = Some(route);
                self.io = Some(io);
                self.dispatch_publisher.send_replace(self.dispatch.clone());
                if !self.stopping {
                    self.check_setup_deadline()?;
                    self.outbox
                        .send(ProviderRouteSignal::Ready {
                            stream_id: binding.stream.session_id,
                            generation: binding.stream.generation,
                            provider_session_id: binding.provider_session_id,
                            nonce: binding.route_nonce,
                        })
                        .await?;
                    self.check_setup_deadline()?;
                    self.ready_sent = true;
                }
            }
            OperationResult::Closed => self.partial_closed = true,
        }
        self.advance_record()
    }

    pub fn prepare_media_stop(&self) {
        if let Some(route) = &self.route {
            route.prepare_media_stop();
        }
    }

    /// Media/input have already finished their own stop attempt. The poller and
    /// outbox remain alive for this bounded, simultaneous-stop-safe handshake.
    pub async fn close(&mut self, media_joined: bool, input_released: bool) -> RouteCloseReport {
        self.stopping = true;
        if let Some(job) = self.operation.as_mut() {
            match tokio::time::timeout(REQUEST_BOUND + Duration::from_secs(1), job).await {
                Ok(result) => {
                    self.operation.take();
                    match result {
                        Ok(Ok(result)) => {
                            if let Err(error) = self.completed(result).await {
                                retain_error(&mut self.errors, error);
                            }
                        }
                        Ok(Err(error)) => retain_error(&mut self.errors, error),
                        Err(_) => self
                            .errors
                            .push("Desktop relay operation ownership was lost".into()),
                    }
                }
                Err(_) => {
                    return RouteCloseReport {
                        cleanup_pending: true,
                        errors: vec!["Desktop relay operation has not joined".into()],
                        ..Default::default()
                    };
                }
            }
        }
        self.io.take();
        if self.creation_uncertain {
            // Only the original poller observes this exact outstanding open.
            // No repeated OpenSession, alternate endpoint or broad close occurs.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(record) = self.setup_record.borrow_and_update().clone()
                    && let Some(binding) = &mut self.binding
                {
                    let mut candidate = binding.clone();
                    candidate.provider_session_id = record.id.clone();
                    let valid = candidate.validate_requested(&record).is_ok()
                        || candidate.validate_open(&record).is_ok();
                    if valid {
                        *binding = candidate;
                        self.creation_uncertain = false;
                        self.record = Some(record);
                        break;
                    }
                }
                tokio::select! {
                    _ = self.setup_record.changed() => {},
                    _ = tokio::time::sleep_until(deadline) => break,
                }
            }
            if self.creation_uncertain
                && !self
                    .errors
                    .iter()
                    .any(|e| e == "Desktop relay session creation remains unconfirmed")
            {
                self.errors
                    .push("Desktop relay session creation remains unconfirmed".into());
            }
        }
        if let Some(route) = &mut self.route {
            let mut report = route.shutdown_local().await;
            report.errors.extend(self.errors.clone());
            if !report.local_joined {
                return report;
            }
            let own_stop = match route.stop_request() {
                Ok(request) => request,
                Err(error) => {
                    report.errors.push(error);
                    return report;
                }
            };
            if !self.stop_request_attempted {
                self.stop_request_attempted = true;
                if let Err(error) = self
                    .outbox
                    .send(ProviderRouteSignal::Stop { request: own_stop })
                    .await
                {
                    report.errors.push(error);
                }
            }
            let deadline = tokio::time::Instant::now() + PEER_STOP_BOUND;
            loop {
                let pending = self.peer_stop.borrow_and_update().clone();
                if let Some(request) = pending
                    && self.stop_reply_attempted.as_ref() != Some(&request)
                {
                    self.stop_reply_attempted = Some(request.clone());
                    match route.stopped_reply(
                        &self.scope.provider,
                        &self.scope.stream.remote_account,
                        &self.scope.remote_device,
                        &self.scope.remote_instance,
                        request,
                        media_joined,
                        input_released,
                    ) {
                        Ok(ack) => {
                            if let Err(error) =
                                self.outbox.send(ProviderRouteSignal::Stopped { ack }).await
                            {
                                report.errors.push(error);
                            } else {
                                self.stop_reply_confirmed = true;
                            }
                        }
                        Err(error) => report.errors.push(error),
                    }
                }
                let acknowledged = route.snapshot().peer_stop_acknowledged;
                if acknowledged && self.stop_reply_confirmed {
                    break;
                }
                tokio::select! {
                    _ = self.peer_stop.changed() => {}
                    _peer = route.wait_peer_stop(), if !acknowledged => {
                    }
                    _ = tokio::time::sleep_until(deadline) => break,
                }
            }
            let final_report = route.snapshot();
            report.peer_stop_acknowledged = final_report.peer_stop_acknowledged;
            report.peer_joined = final_report.peer_joined;
            report.peer_input_released = final_report.peer_input_released;
            report.cleanup_pending = final_report.cleanup_pending
                || !media_joined
                || !input_released
                || !final_report.peer_stop_acknowledged
                || !final_report.peer_joined
                || !final_report.peer_input_released
                || !self.stop_reply_confirmed;
            for error in final_report.errors {
                if !report.errors.contains(&error) && report.errors.len() < 32 {
                    report.errors.push(error);
                }
            }
            if !final_report.peer_stop_acknowledged {
                report
                    .errors
                    .push("Desktop relay peer stop was not acknowledged".into());
            }
            if !self.stop_reply_confirmed {
                report
                    .errors
                    .push("Desktop relay peer stop reply was not confirmed dispatched".into());
            }
            report
        } else {
            if !self.partial_closed {
                if let Some(binding) = self
                    .binding
                    .clone()
                    .filter(|b| !b.provider_session_id.is_empty())
                {
                    let factory = self.factory.clone();
                    self.operation = Some(tokio::spawn(async move {
                        factory
                            .close(&binding)
                            .await
                            .map(|_| OperationResult::Closed)
                    }));
                    if let Some(job) = self.operation.as_mut()
                        && let Ok(result) =
                            tokio::time::timeout(REQUEST_BOUND + Duration::from_secs(1), job).await
                    {
                        self.operation.take();
                        match result {
                            Ok(Ok(OperationResult::Closed)) => self.partial_closed = true,
                            Ok(Err(error)) => retain_error(&mut self.errors, error),
                            _ => retain_error(
                                &mut self.errors,
                                "Desktop relay close worker failed".into(),
                            ),
                        }
                    }
                } else if !self.creation_uncertain {
                    self.partial_closed = true;
                }
            }
            RouteCloseReport {
                local_joined: self.operation.is_none(),
                provider_close_acknowledged: self.partial_closed,
                cleanup_pending: self.operation.is_some()
                    || !self.partial_closed
                    || !media_joined
                    || !input_released,
                errors: self.errors.clone(),
                ..Default::default()
            }
        }
    }
}

#[cfg(test)]
#[path = "controller_route_tests.rs"]
mod tests;
