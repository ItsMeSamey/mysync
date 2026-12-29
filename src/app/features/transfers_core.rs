//! Owned one-off file transfer worker. No folder-sync resources or grants are created.
#[cfg(test)]
transfer_loopback_goodput_test!();
#[cfg(test)]
#[path = "transfers_stage_observation.rs"]
mod stage_observation;

macro_rules! observe_transfer_stage {
    ($stage:literal, $operation:expr) => {{
        #[cfg(test)]
        let _span = stage_observation::start($stage, 0);
        $operation
    }};
}
use super::Context;
#[path = "transfers_history_storage.rs"]
mod history_storage;
#[path = "transfers_operation_driver.rs"]
mod operation_driver;
// The legacy Engine owns these existing parent-dependent tests. The native
// sender uses the same journal implementation without duplicating the suite.
#[cfg(test)]
macro_rules! transfer_operation_journal_tests {
    () => {
        #[path = "transfers_operation_journal_tests.rs"]
        mod tests;
    };
}
#[path = "transfers_operation_journal.rs"]
mod operation_journal;
use centeral_sdk::{
    Client,
    file_transfer::{
        MAX_CHUNK_BYTES, PREFERRED_CHUNK_BYTES, PROTOCOL, ReceiveState, TransferBinding,
        TransferDigest, TransferFrame, TransferFrameDecoder, TransferOffer,
    },
    file_transfer_storage::{FileReceiver, MAX_DURABLE_BATCH_CHUNKS},
    protocol::{ConnectionStatus, Event, EventRecord, SessionRecord, SessionStatus, Target},
};
use operation_journal::{Journal, Scope};
#[cfg(test)]
#[path = "transfers_operation_owner_tests.rs"]
mod operation_owner_tests;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex, mpsc, oneshot, watch};

#[cfg(not(feature = "qa-app-id"))]
pub const APP_ID: &str = "com.smallthingz.centeral.files";
#[cfg(feature = "qa-app-id")]
pub const APP_ID: &str = "com.smallthingz.centeral.files.qa";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recipient {
    pub name: String,
    pub target: Target,
}
impl std::fmt::Display for Recipient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = compact_name(&self.name, 28);
        let id = match &self.target {
            Target::Device { device_id } | Target::AccountDevice { device_id, .. } => device_id,
            Target::Account { public_key } => public_key,
            Target::Group { group_id } => group_id,
        };
        write!(f, "{name} · {}", short(id))
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    Offered,
    Waiting,
    Sending,
    Receiving,
    Interrupted,
    Complete,
    Cancelled,
    Failed,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerIdentity {
    pub account_id: String,
    pub device_id: String,
}
#[derive(Clone, Debug)]
pub struct Transfer {
    pub id: String,
    pub name: String,
    pub peer: String,
    pub peer_identity: Option<PeerIdentity>,
    pub requested_target: Option<Target>,
    pub size: u64,
    pub offset: u64,
    pub incoming: bool,
    /// True only for live outgoing work after recipient acknowledgment and durable cleanup.
    pub locally_settled: bool,
    pub phase: Phase,
    pub detail: String,
    pub destination: Option<PathBuf>,
}
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub recovery_required: bool,
    pub recipients_loading: bool,
    pub recipients: Vec<Recipient>,
    pub transfers: Vec<Transfer>,
    pub error: Option<String>,
}

impl Snapshot {
    pub(super) fn order_incoming_offers_first(&mut self) {
        self.transfers
            .sort_by_key(|row| !(row.incoming && row.phase == Phase::Offered));
    }
}
#[derive(Debug)]
pub enum Command {
    Send {
        path: PathBuf,
        recipient: Recipient,
    },
    Accept {
        id: String,
        root: PathBuf,
        resume: bool,
    },
    Reject(String),
    Cancel(String),
    Resume(String),
    Refresh,
}
#[derive(Clone, Debug)]
pub enum CommandReceipt {
    Applied,
    OfferStarted { id: String },
}

struct Request {
    command: Command,
    reply: oneshot::Sender<Result<CommandReceipt, String>>,
}
struct Owner {
    _lock: File,
    root: PathBuf,
    journal: Mutex<Option<Journal>>,
    journal_required: bool,
    recovery_required: bool,
    join_failure: Mutex<Option<String>>,
    context: Context,
    residual: Arc<Mutex<Vec<String>>>,
    sender: mpsc::Sender<Request>,
    stop: Arc<AtomicBool>,
    snapshot: watch::Receiver<Snapshot>,
    join: Mutex<Option<tokio::task::JoinHandle<Result<(), String>>>>,
}
#[derive(Clone)]
pub struct Engine(Arc<Owner>);
impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FileTransferEngine { provider: <pinned> }")
    }
}
impl Engine {
    pub async fn connect(context: Context) -> Result<Self, String> {
        let endpoint = context.endpoint.clone();
        Self::connect_with(context, async move {
            Client::connect_to_endpoint(APP_ID, endpoint)
                .await
                .map_err(describe)
        })
        .await
    }
    pub(super) async fn connect_with(
        context: Context,
        connection: impl std::future::Future<Output = Result<Client, String>>,
    ) -> Result<Self, String> {
        let root = context
            .config_dir
            .join("file-transfers")
            .join(&context.account_id);
        let (root, lock) = tokio::task::spawn_blocking(move || open_history(root))
            .await
            .map_err(describe)??;
        // Once the exclusive history owner is acquired, failed recovery remains an
        // owned, non-quiescent Engine. Logout must not discard unknown admission.
        let mut journal = None;
        let mut journal_required = false;
        let setup = async {
            journal = match Journal::recover(root.clone(), context.account_id.clone()).await {
                Ok(recovered) => recovered,
                Err(error) => {
                    journal_required = true;
                    return Err(error);
                }
            };
            journal_required = journal.is_some();
            let load = root.clone();
            let restored = tokio::task::spawn_blocking(move || restore_records(&load))
                .await
                .map_err(describe)??;
            validate_history_context(&restored, &context.account_id)?;
            let client = connection.await?;
            let scope = operation_driver::live_scope(&client, &context).await?;
            let operations = match &journal {
                Some(journal) => journal.clone(),
                None => {
                    journal_required = true;
                    Journal::open(root.clone(), scope.clone()).await?
                }
            };
            journal = Some(operations.clone());
            let expected = operations
                .expected_scope(scope.endpoint_marker.clone())
                .await?;
            if expected.account_id != scope.account_id || expected.device_id != scope.device_id {
                return Err("File-transfer operation history belongs to another device".into());
            }
            client
                .register_app("Centeral Files", vec![PROTOCOL.into()])
                .await
                .map_err(describe)?;
            operation_driver::settle_all(&operations, &client, &scope).await?;
            Ok::<_, String>((client, scope, restored, operations))
        }
        .await;
        let (sender, rx) = mpsc::channel(16);
        let stop = Arc::new(AtomicBool::new(false));
        let residual = Arc::new(Mutex::new(Vec::new()));
        let (snapshot, join, recovery_required) = match setup {
            Ok((client, scope, restored, operations)) => {
                let initial = Snapshot {
                    recipients_loading: true,
                    ..Snapshot::default()
                };
                let (tx, snapshot) = watch::channel(initial.clone());
                let mut worker = Worker {
                    residual: residual.clone(),
                    client,
                    operations,
                    scope,
                    account: context.account_id.clone(),
                    root: root.clone(),
                    slots: restored,
                    after: 0,
                    snapshot: initial,
                    stop: stop.clone(),
                };
                let run = async move { worker.run(rx, tx).await };
                #[cfg(test)]
                let run = stage_observation::carry(run);
                (snapshot, Some(tokio::spawn(run)), false)
            }
            Err(error) => {
                stop.store(true, Ordering::SeqCst);
                drop(rx);
                let (_, snapshot) = watch::channel(Snapshot {
                    recovery_required: true,
                    error: Some(format!("File transfer recovery needs retry: {error}")),
                    ..Snapshot::default()
                });
                (snapshot, None, true)
            }
        };
        Ok(Self(Arc::new(Owner {
            _lock: lock,
            root,
            journal: Mutex::new(journal),
            journal_required,
            recovery_required,
            join_failure: Mutex::new(None),
            context,
            residual,
            sender,
            stop,
            snapshot,
            join: Mutex::new(join),
        })))
    }
    pub fn snapshot(&self) -> Snapshot {
        self.0.snapshot.borrow().clone()
    }
    #[cfg(test)]
    pub async fn command(&self, command: Command) -> Result<(), String> {
        self.command_with_receipt(command).await.map(|_| ())
    }
    pub async fn command_with_receipt(&self, command: Command) -> Result<CommandReceipt, String> {
        if self.0.stop.load(Ordering::SeqCst) {
            return Err("File transfers are shutting down".into());
        }
        let (reply, response) = oneshot::channel();
        self.0
            .sender
            .send(Request { command, reply })
            .await
            .map_err(|_| "File transfer worker stopped".to_owned())?;
        response
            .await
            .map_err(|_| "File transfer result is unavailable".to_owned())?
    }
    /// Stops admission, joins every disk operation, closes only owned sessions, then joins the actor.
    /// Keep this Engine until this future completes; never abort its worker.
    pub fn request_stop(&self) {
        self.0.stop.store(true, Ordering::SeqCst);
    }
    pub async fn shutdown(&self) -> Result<(), String> {
        let endpoint = self.0.context.endpoint.clone();
        self.shutdown_with(async move {
            Client::connect_to_endpoint(APP_ID, endpoint)
                .await
                .map_err(describe)
        })
        .await
    }
    pub(super) async fn shutdown_with(
        &self,
        connection: impl std::future::Future<Output = Result<Client, String>>,
    ) -> Result<(), String> {
        self.request_stop();
        let mut join = self.0.join.lock().await;
        let mut errors = Vec::new();
        if let Some(handle) = join.as_mut() {
            let result = handle.await;
            *join = None;
            match result {
                Ok(Err(error)) => errors.push(error),
                Ok(Ok(())) => {}
                Err(error) => {
                    let error = format!("File transfer worker terminated unexpectedly: {error}");
                    *self.0.join_failure.lock().await = Some(error.clone());
                    errors.push(error);
                }
            }
        }
        // A storage or actor failure must not skip best-effort exact owned closure.
        let mut journal_guard = self.0.journal.lock().await;
        if journal_guard.is_none() && self.0.recovery_required {
            match Journal::recover(self.0.root.clone(), self.0.context.account_id.clone()).await {
                Ok(None) if self.0.journal_required => {
                    errors.push("The retained operation journal is missing; admission closure remains unproven".into());
                }
                Ok(journal) => *journal_guard = journal,
                Err(error) => errors.push(error),
            }
        }
        let operations = journal_guard.clone();
        drop(journal_guard);
        if self.0.recovery_required {
            let root = self.0.root.clone();
            let account = self.0.context.account_id.clone();
            match tokio::task::spawn_blocking(move || {
                let slots = restore_records(&root)?;
                validate_history_context(&slots, &account)
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => errors.push(error),
                Err(error) => errors.push(describe(error)),
            }
        }
        let mut residual = self.0.residual.lock().await;
        let pending = match &operations {
            Some(journal) => journal.has_pending().await.unwrap_or(true),
            None => false,
        };
        if !residual.is_empty() || pending {
            let client = connection.await?;
            let scope = operation_driver::live_scope(&client, &self.0.context).await?;
            if let Some(journal) = &operations {
                let expected = journal
                    .expected_scope(scope.endpoint_marker.clone())
                    .await?;
                if expected.account_id != scope.account_id || expected.device_id != scope.device_id
                {
                    return Err("The Provider identity changed; original file-session cleanup ownership is retained".into());
                }
            }
            client
                .register_app("Centeral Files", vec![PROTOCOL.into()])
                .await
                .map_err(describe)?;
            let mut remaining = Vec::new();
            for session in residual.iter() {
                match client.close_session(session).await {
                    Ok(()) => {}
                    Err(error) => {
                        remaining.push(session.clone());
                        errors.push(describe(error));
                    }
                }
            }
            *residual = remaining;
            if let Some(journal) = &operations
                && let Err(error) = operation_driver::settle_all(journal, &client, &scope).await
            {
                errors.push(error);
            }
        }
        if let Some(error) = self.0.join_failure.lock().await.clone() {
            errors.push(error);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "File session cleanup is incomplete: {}",
                errors.join("; ")
            ))
        }
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Outgoing {
    offer: TransferOffer,
    target: Target,
    #[serde(default)]
    display_name: Option<String>,
    path: PathBuf,
    peer: Option<(String, String)>,
    completed: bool,
    #[serde(default)]
    cancelled: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum IncomingState {
    Offered,
    /// Fresh creation was selected. No remote session acceptance or payload
    /// checkpoint may be sent until Receiving has been durably published.
    Initializing,
    DestinationChosen,
    Receiving,
    Complete,
    Rejected,
    Cancelled,
    StoppedBeforeAcceptance,
}
const STOPPED_INITIALIZATION: &str =
    "Stopped before acceptance. Any setup files in the selected folder were preserved.";
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Incoming {
    binding: TransferBinding,
    /// Canonical, explicitly selected directory; never changed for this transfer.
    root: Option<PathBuf>,
    state: IncomingState,
    /// Historical committed pathname, not a promise that the user has kept its contents.
    committed: Option<PathBuf>,
    #[serde(default)]
    cleanup_pending: bool,
}
impl Incoming {
    fn offered(binding: TransferBinding) -> Self {
        Self {
            binding,
            root: None,
            state: IncomingState::Offered,
            committed: None,
            cleanup_pending: false,
        }
    }
    fn terminal(&self) -> bool {
        matches!(
            self.state,
            IncomingState::Complete
                | IncomingState::Rejected
                | IncomingState::Cancelled
                | IncomingState::StoppedBeforeAcceptance
        )
    }
    fn validate(&self) -> Result<(), String> {
        self.binding.validate().map_err(describe)?;
        if self.binding.app_id != APP_ID {
            return Err("Incoming history belongs to another application".into());
        }
        if matches!(
            self.state,
            IncomingState::Initializing
                | IncomingState::DestinationChosen
                | IncomingState::Receiving
                | IncomingState::Complete
                | IncomingState::StoppedBeforeAcceptance
        ) && self.root.is_none()
        {
            return Err("Incoming history lost its selected destination".into());
        }
        if self.root.as_ref().is_some_and(|root| !root.is_absolute()) {
            return Err("Incoming history destination must be absolute".into());
        }
        if self.cleanup_pending
            && !matches!(
                self.state,
                IncomingState::Rejected | IncomingState::Cancelled
            )
        {
            return Err("Incoming cleanup debt must retain its terminal decision".into());
        }
        if self.state == IncomingState::Complete {
            let expected = self
                .root
                .as_ref()
                .ok_or("Missing completed destination")?
                .join(&self.binding.offer.file_name);
            if self.committed.as_ref() != Some(&expected) {
                return Err("Incoming completion does not match its selected destination".into());
            }
        } else if self.committed.is_some() {
            return Err("Uncommitted incoming history contains a delivery receipt".into());
        }
        Ok(())
    }
}

struct Slot {
    source: Option<File>,
    row: Transfer,
    session: Option<String>,
    decoder: TransferFrameDecoder,
    outgoing: Option<Outgoing>,
    incoming: Option<Incoming>,
    receiver: Option<FileReceiver>,
    admission_offer: Option<SessionRecord>,
    session_accept_attempted: bool,
    binding: Option<TransferBinding>,
    inflight: VecDeque<u64>,
    sent_offset: u64,
    acknowledged: bool,
    sent_finish: bool,
}
impl Slot {
    fn outgoing(record: Outgoing) -> Self {
        let row = Transfer {
            id: record.offer.id.clone(),
            name: record.offer.file_name.clone(),
            peer: record
                .display_name
                .clone()
                .unwrap_or_else(|| target_label(&record.target)),
            requested_target: match &record.target {
                Target::Device { .. } | Target::AccountDevice { .. } => Some(record.target.clone()),
                _ => None,
            },
            peer_identity: record
                .peer
                .as_ref()
                .map(|(account_id, device_id)| PeerIdentity {
                    account_id: account_id.clone(),
                    device_id: device_id.clone(),
                }),
            size: record.offer.size,
            offset: 0,
            incoming: false,
            locally_settled: false,
            phase: if record.completed {
                Phase::Complete
            } else if record.cancelled {
                Phase::Cancelled
            } else {
                Phase::Interrupted
            },
            detail: if record.completed {
                "Saved by recipient".into()
            } else {
                "Choose Resume to reconnect this transfer".into()
            },
            destination: None,
        };
        Self {
            source: None,
            row,
            session: None,
            decoder: TransferFrameDecoder::default(),
            outgoing: Some(record),
            incoming: None,
            receiver: None,
            admission_offer: None,
            session_accept_attempted: false,
            binding: None,
            inflight: VecDeque::new(),
            sent_offset: 0,
            acknowledged: false,
            sent_finish: false,
        }
    }
}
/// Ephemeral, unacknowledged chunks from one already-returned event batch.
/// Never retained across a wait, user command, session boundary or shutdown.
struct ReceiveBatch {
    id: String,
    session: String,
    chunks: Vec<(u64, Vec<u8>)>,
}

impl Slot {
    fn incoming(record: Incoming, session: Option<String>) -> Self {
        let offer = &record.binding.offer;
        let phase = match record.state {
            IncomingState::Complete => Phase::Complete,
            IncomingState::Rejected | IncomingState::Cancelled if record.cleanup_pending => {
                Phase::Failed
            }
            IncomingState::Rejected
            | IncomingState::Cancelled
            | IncomingState::StoppedBeforeAcceptance => Phase::Cancelled,
            _ if session.is_some() => Phase::Offered,
            _ => Phase::Interrupted,
        };
        let mut detail: String = match record.state {
            IncomingState::Complete => {
                "Previously received and saved. This receipt does not resend or modify the file."
                    .into()
            }
            IncomingState::Rejected => {
                "Declined. Repeated offers for this transfer are rejected.".into()
            }
            IncomingState::Cancelled => {
                "Cancelled. Repeated offers for this transfer are rejected.".into()
            }
            IncomingState::Offered if session.is_some() => {
                "Choose a destination to accept. Nothing is saved automatically.".into()
            }
            IncomingState::Offered => {
                "Waiting for the sender to reconnect before acceptance.".into()
            }
            IncomingState::Initializing => {
                let folder = record
                    .root
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default();
                if session.is_none() {
                    format!(
                        "Setup paused before acceptance. Waiting for the sender to reconnect. Original folder: {folder}"
                    )
                } else {
                    format!(
                        "Setup paused before acceptance. Use Choose destination to try again, or Resume partial file to continue saved setup. For either option, select the original folder ({folder})."
                    )
                }
            }
            IncomingState::StoppedBeforeAcceptance => STOPPED_INITIALIZATION.into(),
            _ => format!(
                "Resume only in the original destination: {}",
                record
                    .root
                    .as_ref()
                    .map(|root| root.display().to_string())
                    .unwrap_or_default()
            ),
        };
        if record.cleanup_pending {
            detail.push_str(
                " Private partial-file cleanup is pending; retry Cancel to finish cleanup.",
            );
        }
        let row = Transfer {
            id: offer.id.clone(),
            name: offer.file_name.clone(),
            peer: "Person".into(),
            requested_target: None,
            peer_identity: Some(PeerIdentity {
                account_id: record.binding.peer_account.clone(),
                device_id: record.binding.peer_device.clone(),
            }),
            size: offer.size,
            offset: if record.state == IncomingState::Complete {
                offer.size
            } else {
                0
            },
            incoming: true,
            locally_settled: false,
            phase,
            detail,
            destination: record.committed.clone(),
        };
        Self {
            source: None,
            row,
            session,
            decoder: TransferFrameDecoder::default(),
            outgoing: None,
            incoming: Some(record.clone()),
            receiver: None,
            admission_offer: None,
            session_accept_attempted: false,
            binding: Some(record.binding),
            inflight: VecDeque::new(),
            sent_offset: 0,
            acknowledged: false,
            sent_finish: false,
        }
    }
}

struct Worker {
    operations: Journal,
    scope: Scope,
    residual: Arc<Mutex<Vec<String>>>,
    client: Client,
    account: String,
    root: PathBuf,
    slots: BTreeMap<String, Slot>,
    after: u64,
    snapshot: Snapshot,
    stop: Arc<AtomicBool>,
}
impl Worker {
    async fn run(
        &mut self,
        mut rx: mpsc::Receiver<Request>,
        tx: watch::Sender<Snapshot>,
    ) -> Result<(), String> {
        if let Err(error) = self.refresh().await {
            self.snapshot.error = Some(error);
        }
        loop {
            self.publish(&tx);
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            tokio::select! {
                request = rx.recv() => {
                    let Some(request) = request else { break };
                    let result = if self.stop.load(Ordering::SeqCst) { Err("File transfers are shutting down".into()) } else { self.command(request.command).await };
                    if let Err(error) = &result { self.snapshot.error = Some(error.clone()); }
                    let _ = request.reply.send(result);
                }
                events = self.client.wait_events_compact(self.after, 128, Duration::from_millis(250)) => {
                    match events {
                        Ok(events) => self.returned_events(events).await,
                        Err(error) => { self.snapshot.error = Some(describe(error)); tokio::time::sleep(Duration::from_millis(250)).await; }
                    }
                }
            }
        }
        rx.close();
        while let Ok(request) = rx.try_recv() {
            let _ = request.reply.send(Err(
                "File transfers stopped before this action started".into()
            ));
        }
        let mut errors = Vec::new();
        for slot in self.slots.values_mut() {
            if let Some(session) = &slot.session {
                match close_owned(&self.client, &self.residual, session).await {
                    Ok(()) => slot.session = None,
                    Err(error) => {
                        errors.push(describe(error));
                    }
                }
            }
            // Drop only after all blocking writes have joined. Partial files and journals remain resumable.
            slot.receiver = None;
            slot.source = None;
            if !matches!(slot.row.phase, Phase::Complete | Phase::Cancelled) {
                slot.row.phase = Phase::Interrupted;
            }
        }
        if let Err(error) =
            operation_driver::settle_all(&self.operations, &self.client, &self.scope).await
        {
            errors.push(error);
        }
        self.publish(&tx);
        if errors.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "File session cleanup is incomplete: {}",
                errors.join("; ")
            ))
        }
    }
    fn publish(&self, tx: &watch::Sender<Snapshot>) {
        let mut state = self.snapshot.clone();
        state.transfers = self.slots.values().map(|slot| {
            let mut row = slot.row.clone();
            if let Some(record) = &slot.outgoing {
                if let Some(recipient) = self.snapshot.recipients.iter().find(|recipient| recipient.target == record.target) { row.peer = recipient.name.clone(); }
                row.peer_identity = record.peer.as_ref().map(|(account_id, device_id)| PeerIdentity { account_id: account_id.clone(), device_id: device_id.clone() });
            } else if let Some(binding) = &slot.binding {
                let target = if binding.local_account == binding.peer_account { Target::device(binding.peer_device.clone()) } else { Target::account_device(binding.peer_account.clone(), binding.peer_device.clone()) };
                if let Some(recipient) = self.snapshot.recipients.iter().find(|recipient| recipient.target == target || matches!(&recipient.target, Target::Account { public_key } if public_key == &binding.peer_account)) { row.peer = recipient.name.clone(); }
                else if binding.local_account == binding.peer_account { row.peer = "Your device".into(); }
            }
            row
        }).collect();
        state.order_incoming_offers_first();
        let _ = tx.send(state);
    }
    async fn refresh(&mut self) -> Result<(), String> {
        self.snapshot.recipients_loading = true;
        let result = self.refresh_inner().await;
        self.snapshot.recipients_loading = false;
        result
    }
    async fn refresh_inner(&mut self) -> Result<(), String> {
        check_account(&self.client, &self.account).await?;
        let mut recipients = self
            .client
            .devices()
            .await
            .map_err(describe)?
            .into_iter()
            .filter(|device| !device.current && !device.revoked)
            .map(|device| Recipient {
                name: if device.name.trim().is_empty() {
                    "Unnamed device".into()
                } else {
                    device.name
                },
                target: Target::Device {
                    device_id: device.id,
                },
            })
            .collect::<Vec<_>>();
        let routes = self.client.connection_metrics().await.map_err(describe)?;
        for person in self
            .client
            .people()
            .await
            .map_err(describe)?
            .into_iter()
            .filter(|person| person.status == ConnectionStatus::Connected)
        {
            let name = person
                .display_name
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "Unnamed person".into());
            let devices = routes
                .iter()
                .filter(|route| route.account_public_key == person.public_key)
                .collect::<Vec<_>>();
            for device in devices {
                recipients.push(Recipient {
                    name: name.clone(),
                    target: Target::account_device(
                        person.public_key.clone(),
                        device.device_id.clone(),
                    ),
                });
            }
        }
        self.snapshot.recipients = recipients;
        Ok(())
    }
    async fn command(&mut self, command: Command) -> Result<CommandReceipt, String> {
        observe_transfer_stage!(
            "command_account_check",
            check_account(&self.client, &self.account).await
        )?;
        self.snapshot.error = None;
        match command {
            Command::Refresh => self.refresh().await?,
            Command::Send { path, recipient } => {
                observe_transfer_stage!("send_recipient_refresh", self.refresh().await)?;
                if !self.snapshot.recipients.contains(&recipient) {
                    return Err("The selected recipient is no longer available".into());
                }
                let stop = self.stop.clone();
                let name = recipient.name.clone();
                let mut record = observe_transfer_stage!(
                    "send_prepare_and_digest_join",
                    tokio::task::spawn_blocking(move || prepare(path, recipient.target, &stop))
                        .await
                )
                .map_err(describe)??;
                record.display_name = Some(name);
                observe_transfer_stage!("send_initial_history", self.save(record.clone()).await)?;
                let id = record.offer.id.clone();
                self.slots.insert(id.clone(), Slot::outgoing(record));
                self.resume(&id).await?;
                return Ok(CommandReceipt::OfferStarted { id });
            }
            Command::Resume(id) => self.resume(&id).await?,
            Command::Accept { id, root, resume } => self.accept(&id, root, resume).await?,
            Command::Reject(id) => self.cancel(&id, true).await?,
            Command::Cancel(id) => self.cancel(&id, false).await?,
        }
        Ok(CommandReceipt::Applied)
    }
    fn admit_active(&self) -> Result<(), String> {
        if self
            .slots
            .values()
            .filter(|slot| {
                matches!(
                    slot.row.phase,
                    Phase::Waiting | Phase::Sending | Phase::Receiving
                )
            })
            .count()
            >= 4
        {
            Err("Four transfers are active. Wait for one to finish or cancel one before starting another.".into())
        } else {
            Ok(())
        }
    }
    async fn save(&self, record: Outgoing) -> Result<(), String> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || save(&root, &record))
            .await
            .map_err(describe)?
    }
    async fn resume(&mut self, id: &str) -> Result<(), String> {
        self.admit_active()?;
        let slot = self.slots.get(id).ok_or("Transfer not found")?;
        if slot.session.is_some() {
            return Err("This transfer already owns a session".into());
        }
        let record = slot
            .outgoing
            .as_ref()
            .ok_or("Incoming files must be accepted from a new offer")?
            .clone();
        if record.completed || record.cancelled {
            return Err("This transfer has already finished".into());
        }
        let check = record.clone();
        let stop = self.stop.clone();
        let source = observe_transfer_stage!(
            "send_open_and_reverify_join",
            tokio::task::spawn_blocking(move || open_source(&check, &stop)).await
        )
        .map_err(describe)??;
        check_account(&self.client, &self.account).await?;
        if self.stop.load(Ordering::SeqCst) {
            return Err("File transfers are shutting down".into());
        }
        observe_transfer_stage!(
            "send_previous_session_settlement",
            operation_driver::settle_transfer(&self.operations, &self.client, &self.scope, id)
                .await
        )?;
        if self.stop.load(Ordering::SeqCst) {
            return Err("File transfers are shutting down".into());
        }
        let (_, session) = observe_transfer_stage!(
            "send_offer_admission",
            operation_driver::admit_guarded(
                &self.operations,
                &self.client,
                &self.scope,
                id.to_owned(),
                resume_target(&record, &self.account)?,
                record.offer.metadata().map_err(describe)?,
                &self.stop,
            )
            .await
        )?;
        let slot = self.slots.get_mut(id).ok_or("Transfer not found")?;
        self.residual.lock().await.push(session.id.clone());
        slot.source = Some(source);
        slot.session = Some(session.id);
        slot.decoder = TransferFrameDecoder::default();
        slot.inflight.clear();
        slot.sent_offset = 0;
        slot.acknowledged = false;
        slot.sent_finish = false;
        slot.row.phase = Phase::Waiting;
        slot.row.detail = "Request queued. Waiting for the receiving device to accept".into();
        Ok(())
    }
    async fn accept(&mut self, id: &str, root: PathBuf, resume: bool) -> Result<(), String> {
        self.admit_active()?;
        let slot = self.slots.get_mut(id).ok_or("Offer no longer available")?;
        if slot.row.phase != Phase::Offered {
            return Err("This offer is no longer waiting for acceptance".into());
        }
        let binding = slot.binding.clone().ok_or("Missing authenticated sender")?;
        let session = slot.session.clone().ok_or("Sender disconnected")?;
        let incoming = slot
            .incoming
            .clone()
            .ok_or("Incoming transfer history is unavailable")?;
        if incoming.binding != binding {
            return Err("Incoming transfer binding changed".into());
        }
        let retry = slot.receiver.is_some();
        if retry {
            let selected = tokio::fs::canonicalize(&root).await.map_err(describe)?;
            if incoming.root.as_ref() != Some(&selected) {
                return Err("This transfer is bound to its original destination; do not select a different folder".into());
            }
        } else {
            let history_root = self.root.clone();
            let (receiver, incoming) = observe_transfer_stage!(
                "accept_destination_and_history_join",
                tokio::task::spawn_blocking(move || prepare_incoming_receiver(
                    &history_root,
                    &root,
                    incoming,
                    resume
                ))
                .await
            )
            .map_err(describe)??;
            slot.incoming = Some(incoming);
            slot.receiver = Some(receiver);
        }
        let receiver = slot
            .receiver
            .as_ref()
            .ok_or("Prepared receiver is unavailable")?;
        let offset = receiver.checkpoint().next_offset;
        let committed = receiver.committed_path();
        slot.row.offset = offset;
        if self.stop.load(Ordering::SeqCst) {
            return Err("Transfer acceptance cancelled during shutdown".into());
        }
        check_account(&self.client, &self.account).await?;
        let mut accept_requested = true;
        if retry {
            let current = self
                .client
                .current_session(&session)
                .await
                .map_err(describe)?
                .ok_or("Sender disconnected before acceptance")?;
            let mut expected = slot
                .admission_offer
                .clone()
                .ok_or("Original file-transfer session is unavailable")?;
            expected.status = current.status;
            if expected != current {
                return Err("The current file-transfer session no longer matches its offer".into());
            }
            let peer = self.client.session_peer(&session).await.map_err(describe)?;
            if peer.session_id != session
                || peer.initiated_by_local
                || peer.account_public_key != binding.peer_account
                || peer.device_id != binding.peer_device
            {
                return Err("The authenticated sender no longer matches this transfer".into());
            }
            accept_requested = match current.status {
                SessionStatus::Requested => true,
                SessionStatus::Open if slot.session_accept_attempted => false,
                _ => {
                    return Err(
                        "The sender must reconnect before this transfer can continue".into(),
                    );
                }
            };
        }
        if self.stop.load(Ordering::SeqCst) {
            return Err("Transfer acceptance cancelled during shutdown".into());
        }
        if accept_requested {
            slot.session_accept_attempted = true;
            observe_transfer_stage!(
                "accept_session_ipc",
                self.client.accept_session(&session).await
            )
            .map_err(describe)?;
        }
        if let Some(path) = committed {
            slot.row.destination = Some(path);
            slot.row.phase = Phase::Complete;
            slot.row.detail = "Already saved; confirming completion to the sender".into();
            write_frame(
                &self.client,
                &session,
                TransferFrame::Checkpoint {
                    next_offset: offset,
                },
            )
            .await?;
        } else {
            slot.row.phase = Phase::Receiving;
            slot.row.detail = "Receiving file chunks; final verification follows".into();
            write_frame(
                &self.client,
                &session,
                TransferFrame::Checkpoint {
                    next_offset: offset,
                },
            )
            .await?;
        }
        Ok(())
    }
    async fn cancel(&mut self, id: &str, reject: bool) -> Result<(), String> {
        let slot = self.slots.get_mut(id).ok_or("Transfer not found")?;
        if slot.row.phase == Phase::Complete {
            return Err("A completed transfer cannot be cancelled or received again".into());
        }
        let mut storage_cleanup_error = None;
        if let Some(record) = slot.incoming.clone() {
            slot.receiver = None;
            let root = self.root.clone();
            let cancellation =
                tokio::task::spawn_blocking(move || cancel_incoming(&root, record, reject))
                    .await
                    .map_err(describe)??;
            let record = cancellation.record;
            storage_cleanup_error = cancellation.cleanup_error;
            if record.state == IncomingState::Complete {
                slot.row.phase = Phase::Complete;
                slot.row.destination = record.committed.clone();
                slot.row.detail =
                    "Previously received and saved; cancellation cannot undo delivery.".into();
                slot.incoming = Some(record);
                if let Some(session) = slot.session.clone() {
                    close_owned(&self.client, &self.residual, &session).await?;
                    slot.session = None;
                }
                return Err(
                    "The file was already saved; no destination was removed or rewritten".into(),
                );
            }
            slot.incoming = Some(record);
            slot.row.phase = Phase::Cancelled;
            slot.row.detail = if reject { "Declined" } else { "Cancelled" }.into();
        }
        if let Some(session) = slot.session.clone() {
            let closure = if reject {
                reject_owned(&self.client, &self.residual, &session).await
            } else {
                let _ = write_frame(&self.client, &session, TransferFrame::Cancel).await;
                close_owned(&self.client, &self.residual, &session).await
            };
            if let Err(error) = closure {
                slot.row.phase = Phase::Failed;
                slot.row.detail =
                    format!("Transfer admission stopped; session cleanup needs retry: {error}");
                if let Some(storage) = storage_cleanup_error {
                    slot.row
                        .detail
                        .push_str(&format!("; private partial cleanup: {storage}"));
                }
                return Err(slot.row.detail.clone());
            }
            slot.session = None;
        }
        if let Some(mut receiver) = slot.receiver.take() {
            let (receiver, result) = tokio::task::spawn_blocking(move || {
                let result = receiver.cancel().map_err(describe);
                (receiver, result)
            })
            .await
            .map_err(describe)?;
            slot.receiver = Some(receiver);
            result?;
        }
        if let Some(record) = &mut slot.outgoing {
            record.cancelled = true;
            let record = record.clone();
            let root = self.root.clone();
            tokio::task::spawn_blocking(move || save(&root, &record))
                .await
                .map_err(describe)??;
        }
        operation_driver::settle_transfer(&self.operations, &self.client, &self.scope, id).await?;
        slot.source = None;
        slot.row.phase = Phase::Cancelled;
        slot.row.detail = if slot
            .incoming
            .as_ref()
            .is_some_and(|record| record.state == IncomingState::StoppedBeforeAcceptance)
        {
            STOPPED_INITIALIZATION
        } else if reject {
            "Declined"
        } else {
            "Cancelled"
        }
        .into();
        if let Some(error) = storage_cleanup_error {
            slot.row.phase = Phase::Failed;
            slot.row.detail =
                format!("Cancelled; private partial-file cleanup needs retry: {error}");
            return Err(slot.row.detail.clone());
        }
        Ok(())
    }
    async fn returned_events(&mut self, events: Vec<EventRecord>) {
        #[cfg(all(test, not(feature = "desktop")))]
        let returned = std::time::Instant::now();
        let mut receive_batch = None;
        for event in events {
            self.after = self.after.max(event.sequence);
            if let Err(error) = self.event(event.event, &mut receive_batch).await {
                // Failed decoding/handling never leaves unacknowledged data queued.
                receive_batch = None;
                self.snapshot.error = Some(error);
            }
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
        }
        #[cfg(all(test, not(feature = "desktop")))]
        if !self.stop.load(Ordering::SeqCst)
            && let Some(batch) = &receive_batch
            && let Some((offset, bytes)) = batch.chunks.last()
            && let Some(next_offset) = offset.checked_add(bytes.len() as u64)
        {
            crate::service::file_page_observation::page_end(
                &self.account,
                &batch.session,
                self.after,
                next_offset,
                batch.chunks.len(),
                returned,
            );
        }
        if let Err(error) = self.flush_receive_batch(&mut receive_batch).await {
            self.snapshot.error = Some(error);
        }
    }

    async fn event(
        &mut self,
        event: Event,
        batch: &mut Option<ReceiveBatch>,
    ) -> Result<(), String> {
        if batch.as_ref().is_some_and(|pending| {
            !matches!(
                &event, Event::SessionData { session_id, .. } if session_id == &pending.session
            )
        }) && let Err(error) = self.flush_receive_batch(batch).await
        {
            self.snapshot.error = Some(error);
        }
        match event {
            Event::SessionRequested(session)
                if session.protocol == PROTOCOL && session.owner_app == APP_ID =>
            {
                self.offer(session).await
            }
            Event::SessionData {
                session_id,
                payload,
            } => {
                let Some(id) = self
                    .slots
                    .iter()
                    .find(|(_, slot)| slot.session.as_ref() == Some(&session_id))
                    .map(|(id, _)| id.clone())
                else {
                    return Ok(());
                };
                if self
                    .slots
                    .get(&id)
                    .is_some_and(|slot| slot.outgoing.is_none() && slot.row.phase == Phase::Failed)
                {
                    // An ACK or storage failure retires this receiving attempt,
                    // even when its normal close outcome is still unresolved.
                    return Ok(());
                }
                let frames = match self
                    .slots
                    .get_mut(&id)
                    .ok_or("Transfer disappeared")?
                    .decoder
                    .push(&payload)
                    .map_err(describe)
                {
                    Ok(frames) => frames,
                    Err(error) => {
                        self.fail_session(&id, &session_id, &error).await;
                        return Err(error);
                    }
                };
                #[cfg(all(test, not(feature = "desktop")))]
                crate::service::file_page_observation::decoded(
                    &self.account,
                    self.after,
                    &session_id,
                    &frames,
                );
                for frame in frames {
                    let can_batch = self.slots.get(&id).is_some_and(|slot| {
                        slot.outgoing.is_none()
                            && slot.receiver.is_some()
                            && slot.row.phase == Phase::Receiving
                            && slot
                                .incoming
                                .as_ref()
                                .is_some_and(|record| !record.terminal())
                    });
                    if can_batch && matches!(&frame, TransferFrame::Chunk { .. }) {
                        let TransferFrame::Chunk { offset, bytes } = frame else {
                            unreachable!()
                        };
                        let pending = batch.get_or_insert_with(|| ReceiveBatch {
                            id: id.clone(),
                            session: session_id.clone(),
                            chunks: Vec::new(),
                        });
                        pending.chunks.push((offset, bytes));
                        if pending.chunks.len() == MAX_DURABLE_BATCH_CHUNKS {
                            self.flush_receive_batch(batch).await?;
                        }
                    } else {
                        self.flush_receive_batch(batch).await?;
                        if let Err(error) = self.frame(&id, frame).await {
                            self.fail_session(&id, &session_id, &error).await;
                            return Err(error);
                        }
                    }
                }
                Ok(())
            }
            Event::SessionChanged(session) => {
                let completed_operation = self.slots.iter().find_map(|(id, slot)| {
                    (slot.outgoing.is_some()
                        && slot.session.as_ref() == Some(&session.id)
                        && matches!(
                            session.status,
                            SessionStatus::Closed | SessionStatus::Rejected
                        ))
                    .then(|| id.clone())
                });
                if matches!(
                    session.status,
                    SessionStatus::Closed | SessionStatus::Rejected
                ) {
                    self.residual.lock().await.retain(|id| id != &session.id);
                }
                if let Some(slot) = self
                    .slots
                    .values_mut()
                    .find(|slot| slot.session.as_ref() == Some(&session.id))
                    && matches!(
                        session.status,
                        SessionStatus::Closed | SessionStatus::Rejected
                    )
                {
                    self.residual.lock().await.retain(|id| id != &session.id);
                    slot.session = None;
                    slot.receiver = None;
                    slot.source = None;
                    if session.status == SessionStatus::Rejected {
                        if let Some(record) = &mut slot.outgoing {
                            record.cancelled = true;
                            let record = record.clone();
                            let root = self.root.clone();
                            tokio::task::spawn_blocking(move || save(&root, &record))
                                .await
                                .map_err(describe)??;
                        }
                        slot.row.phase = Phase::Cancelled;
                        slot.row.detail = "Declined by the recipient".into();
                    } else if !matches!(slot.row.phase, Phase::Complete | Phase::Cancelled) {
                        slot.row.phase = Phase::Interrupted;
                        slot.row.detail = "Connection ended; any durably received partial file is kept for resume".into();
                    }
                }
                if let Some(id) = completed_operation {
                    operation_driver::settle_transfer(
                        &self.operations,
                        &self.client,
                        &self.scope,
                        &id,
                    )
                    .await?;
                }
                Ok(())
            }
            Event::ConnectionChanged(_) | Event::DeviceChanged(_) => self.refresh().await,
            _ => Ok(()),
        }
    }
    async fn flush_receive_batch(
        &mut self,
        batch: &mut Option<ReceiveBatch>,
    ) -> Result<(), String> {
        let Some(pending) = batch.take() else {
            return Ok(());
        };
        if self.stop.load(Ordering::SeqCst) {
            // Dropped bytes were never written or acknowledged; the durable prefix remains resumable.
            return Ok(());
        }
        if !self
            .slots
            .get(&pending.id)
            .is_some_and(|slot| slot.session.as_deref() == Some(pending.session.as_str()))
        {
            // A stale batch must not retire or close a replacement session.
            return Err("The receiving session changed before its durable batch".into());
        }
        let result = self
            .write_receive_batch(&pending.id, &pending.session, pending.chunks)
            .await;
        if let Err(error) = &result {
            self.fail_session(&pending.id, &pending.session, error)
                .await;
        }
        result
    }

    async fn write_receive_batch(
        &mut self,
        id: &str,
        session: &str,
        chunks: Vec<(u64, Vec<u8>)>,
    ) -> Result<(), String> {
        let slot = self.slots.get_mut(id).ok_or("Transfer not found")?;
        if slot.session.as_deref() != Some(session)
            || slot.outgoing.is_some()
            || slot.row.phase != Phase::Receiving
            || !slot
                .incoming
                .as_ref()
                .is_some_and(|record| !record.terminal())
        {
            return Err("The receiving transfer changed before its durable batch".into());
        }
        let mut receiver = slot
            .receiver
            .take()
            .ok_or("The file has not been accepted")?;
        #[cfg(test)]
        let probe = stage_observation::current();
        let (receiver, result) = observe_transfer_stage!(
            "receive_storage_batch_join",
            tokio::task::spawn_blocking(move || {
                let borrowed: Vec<_> = chunks
                    .iter()
                    .map(|(offset, bytes)| (*offset, bytes.as_slice()))
                    .collect();
                #[cfg(test)]
                let mut span = probe.map(|probe| {
                    probe.start(
                        "receive_storage_batch_sdk",
                        borrowed.iter().map(|(_, bytes)| bytes.len() as u64).sum(),
                    )
                });
                let result = receiver.write_chunks(&borrowed).map_err(describe);
                #[cfg(test)]
                if result.is_ok()
                    && let Some(span) = &mut span
                {
                    span.successful_durable_write();
                }
                (receiver, result)
            })
            .await
        )
        .map_err(describe)?;
        slot.receiver = Some(receiver);
        let checkpoints = result?;
        for next_offset in checkpoints {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            slot.row.offset = next_offset;
            // Each old boundary remains required by legacy and windowed senders.
            write_frame(
                &self.client,
                session,
                TransferFrame::Checkpoint { next_offset },
            )
            .await?;
        }
        Ok(())
    }

    async fn fail_session(&mut self, id: &str, session: &str, error: &str) {
        if let Some(slot) = self.slots.get_mut(id) {
            if slot.row.destination.is_some()
                || slot
                    .outgoing
                    .as_ref()
                    .is_some_and(|record| record.completed)
            {
                slot.row.phase = Phase::Complete;
                slot.row.detail = format!("File saved. The transfer needs attention: {error}");
            } else {
                slot.row.phase = Phase::Failed;
                slot.row.detail = error.into();
            }
        }
        if close_owned(&self.client, &self.residual, session)
            .await
            .is_ok()
            && let Some(slot) = self.slots.get_mut(id)
        {
            slot.session = None;
        }
    }
    async fn offer(&mut self, session: SessionRecord) -> Result<(), String> {
        // Events survive Engine shutdown. A historical request must not attach
        // its old data stream to a restored receiver before fresh acceptance.
        let Some(current) = self
            .client
            .current_session(&session.id)
            .await
            .map_err(describe)?
        else {
            return Ok(());
        };
        let mut expected = current.clone();
        expected.status = session.status;
        if expected != session {
            return Err("The current file-transfer session no longer matches its offer".into());
        }
        if self
            .slots
            .values()
            .any(|slot| slot.session.as_ref() == Some(&session.id))
        {
            return Ok(());
        }
        match current.status {
            SessionStatus::Closed | SessionStatus::Rejected => return Ok(()),
            SessionStatus::Open => {
                return Err(
                    "An open file-transfer session has no owned receiver; reconnect the transfer"
                        .into(),
                );
            }
            SessionStatus::Requested => {}
        }
        {
            let mut owned = self.residual.lock().await;
            if !owned.contains(&session.id) {
                owned.push(session.id.clone());
            }
        }
        let parsed = async {
            let peer = self
                .client
                .session_peer(&session.id)
                .await
                .map_err(describe)?;
            if peer.initiated_by_local {
                return Ok(None);
            }
            let offer = TransferOffer::from_metadata(&session.metadata).map_err(describe)?;
            let binding = TransferBinding::for_incoming_session(
                APP_ID.into(),
                self.account.clone(),
                &peer,
                offer.clone(),
            )
            .map_err(describe)?;
            Ok::<_, String>(Some((peer, offer, binding)))
        }
        .await;
        let (_peer, offer, binding) = match parsed {
            Ok(Some(value)) => value,
            Ok(None) => {
                self.residual.lock().await.retain(|id| id != &session.id);
                return Ok(());
            }
            Err(error) => {
                let _ = reject_owned(&self.client, &self.residual, &session.id).await;
                return Err(error);
            }
        };
        let previous = self.slots.get_mut(&offer.id);
        if previous
            .as_ref()
            .is_some_and(|slot| slot.session.is_some() || slot.binding.as_ref() != Some(&binding))
        {
            let _ = reject_owned(&self.client, &self.residual, &session.id).await;
            return Err("A transfer with this identifier is already active or has a different authenticated binding".into());
        }
        let record = previous
            .and_then(|slot| {
                slot.receiver = None;
                slot.incoming.clone()
            })
            .unwrap_or_else(|| Incoming::offered(binding.clone()));
        let history_root = self.root.clone();
        let record = match tokio::task::spawn_blocking(move || {
            let recovered = reconcile_incoming(current_incoming(&history_root, record)?)?;
            save_incoming(&history_root, &recovered)?;
            Ok::<_, String>(recovered)
        })
        .await
        .map_err(describe)?
        {
            Ok(record) => record,
            Err(error) => {
                let _ = reject_owned(&self.client, &self.residual, &session.id).await;
                return Err(error);
            }
        };
        match record.state {
            IncomingState::Rejected
            | IncomingState::Cancelled
            | IncomingState::StoppedBeforeAcceptance => {
                let result = reject_owned(&self.client, &self.residual, &session.id).await;
                self.slots.insert(offer.id, Slot::incoming(record, None));
                result?;
            }
            IncomingState::Complete => {
                let id = offer.id;
                let size = offer.size;
                self.slots
                    .insert(id.clone(), Slot::incoming(record, Some(session.id.clone())));
                // Historical durable receipt: no new destination, no payload, no rewrite.
                check_account(&self.client, &self.account).await?;
                if self.stop.load(Ordering::SeqCst) {
                    return Err("Transfer receipt paused during shutdown".into());
                }
                self.client
                    .accept_session(&session.id)
                    .await
                    .map_err(describe)?;
                write_frame(
                    &self.client,
                    &session.id,
                    TransferFrame::Checkpoint { next_offset: size },
                )
                .await?;
            }
            _ => {
                let mut slot = Slot::incoming(record, Some(session.id.clone()));
                slot.admission_offer = Some(session);
                self.slots.insert(offer.id, slot);
            }
        }
        Ok(())
    }
    async fn frame(&mut self, id: &str, frame: TransferFrame) -> Result<(), String> {
        let slot = self.slots.get_mut(id).ok_or("Transfer not found")?;
        let session = slot.session.clone().ok_or("Transfer session closed")?;
        if slot.outgoing.is_some() {
            match frame {
                TransferFrame::Checkpoint { next_offset } => {
                    if slot.sent_finish {
                        return Err("Checkpoint arrived after final verification started".into());
                    }
                    validate_checkpoint(
                        slot.row.size,
                        slot.row.offset,
                        slot.inflight.front().copied(),
                        next_offset,
                    )?;
                    let record = slot.outgoing.as_mut().ok_or("Sender disappeared")?;
                    if !slot.acknowledged {
                        let peer = self.client.session_peer(&session).await.map_err(describe)?;
                        if !peer.initiated_by_local {
                            return Err("Unexpected transfer direction".into());
                        }
                        if !target_matches(
                            &record.target,
                            &self.account,
                            &peer.account_public_key,
                            &peer.device_id,
                        ) {
                            return Err("The authenticated recipient does not match the selected destination".into());
                        }
                        let identity = (peer.account_public_key, peer.device_id);
                        if record
                            .peer
                            .as_ref()
                            .is_some_and(|expected| expected != &identity)
                        {
                            return Err(
                                "The receiving device changed; start a new transfer explicitly"
                                    .into(),
                            );
                        }
                        record.peer = Some(identity);
                        let persist = record.clone();
                        let root = self.root.clone();
                        tokio::task::spawn_blocking(move || save(&root, &persist))
                            .await
                            .map_err(describe)??;
                        slot.sent_offset = next_offset;
                        slot.acknowledged = true;
                    } else {
                        slot.inflight.pop_front();
                        #[cfg(test)]
                        stage_observation::durable_checkpoint(id, next_offset);
                    }
                    slot.row.offset = next_offset;
                    slot.row.phase = Phase::Sending;
                    if next_offset == slot.row.size {
                        let check = record.clone();
                        let stop = self.stop.clone();
                        let mut source = slot
                            .source
                            .take()
                            .ok_or("Source file handle is unavailable")?;
                        let (source, result) = tokio::task::spawn_blocking(move || {
                            let result = verify_handle(&mut source, &check, &stop);
                            (source, result)
                        })
                        .await
                        .map_err(describe)?;
                        slot.source = Some(source);
                        result?;
                        write_frame(&self.client, &session, TransferFrame::Finish).await?;
                        slot.sent_finish = true;
                        slot.row.detail = "Waiting for the recipient to verify and save".into();
                    } else {
                        // At most 1 MiB per active transfer is in flight. Acknowledgments still mean durable bytes.
                        while slot.sent_offset < slot.row.size && slot.inflight.len() < 16 {
                            let offset = slot.sent_offset;
                            let mut source = slot
                                .source
                                .take()
                                .ok_or("Source file handle is unavailable")?;
                            let (source, bytes) = tokio::task::spawn_blocking(move || {
                                let result = read_chunk(&mut source, offset);
                                (source, result)
                            })
                            .await
                            .map_err(describe)?;
                            slot.source = Some(source);
                            let bytes = bytes?;
                            if self.stop.load(Ordering::SeqCst) {
                                return Err("File transfer paused for shutdown".into());
                            }
                            let next = offset
                                .checked_add(bytes.len() as u64)
                                .ok_or("File offset overflow")?;
                            if bytes.is_empty() || next > slot.row.size {
                                return Err("The source file changed during transfer".into());
                            }
                            slot.inflight.push_back(next);
                            slot.sent_offset = next;
                            write_frame(
                                &self.client,
                                &session,
                                TransferFrame::Chunk { offset, bytes },
                            )
                            .await?;
                            slot.row.detail =
                                "Sending; progress shows bytes durably received".into();
                        }
                    }
                }
                TransferFrame::Complete if slot.sent_finish => {
                    let record = slot.outgoing.as_mut().ok_or("Sender disappeared")?;
                    record.completed = true;
                    slot.row.phase = Phase::Complete;
                    slot.source = None;
                    let persist = record.clone();
                    let root = self.root.clone();
                    observe_transfer_stage!(
                        "send_complete_history_join",
                        tokio::task::spawn_blocking(move || save(&root, &persist)).await
                    )
                    .map_err(describe)??;
                    slot.row.phase = Phase::Complete;
                    slot.row.detail = "Verified and saved by the recipient".into();
                    observe_transfer_stage!(
                        "send_complete_close_ipc",
                        close_owned(&self.client, &self.residual, &session).await
                    )?;
                    observe_transfer_stage!(
                        "send_complete_operation_settlement",
                        operation_driver::settle_transfer(
                            &self.operations,
                            &self.client,
                            &self.scope,
                            id,
                        )
                        .await
                    )?;
                    slot.session = None;
                    slot.row.locally_settled = true;
                }
                TransferFrame::Cancel => return self.cancel(id, false).await,
                _ => return Err("Unexpected response in file transfer".into()),
            }
        } else {
            if slot.incoming.as_ref().is_some_and(|record| {
                matches!(
                    record.state,
                    IncomingState::Rejected
                        | IncomingState::Cancelled
                        | IncomingState::StoppedBeforeAcceptance
                )
            }) {
                return Err(
                    "This incoming transfer was cancelled or declined; new data is not accepted"
                        .into(),
                );
            }
            if slot
                .incoming
                .as_ref()
                .is_some_and(|record| record.state == IncomingState::Complete)
            {
                let response = receipt_frame(
                    slot.incoming.as_ref().ok_or("Missing delivery receipt")?,
                    frame,
                )?;
                return write_frame(&self.client, &session, response).await;
            }
            match frame {
                TransferFrame::Chunk { offset, bytes } => {
                    let mut receiver = slot
                        .receiver
                        .take()
                        .ok_or("The file has not been accepted")?;
                    #[cfg(test)]
                    let probe = stage_observation::current();
                    let (receiver, result) = observe_transfer_stage!(
                        "receive_storage_single_join",
                        tokio::task::spawn_blocking(move || {
                            #[cfg(test)]
                            let mut span = probe.map(|probe| {
                                probe.start("receive_storage_single_sdk", bytes.len() as u64)
                            });
                            let result = receiver.write_chunk(offset, &bytes).map_err(describe);
                            #[cfg(test)]
                            if result.is_ok()
                                && let Some(span) = &mut span
                            {
                                span.successful_durable_write();
                            }
                            (receiver, result)
                        })
                        .await
                    )
                    .map_err(describe)?;
                    slot.receiver = Some(receiver);
                    let next_offset = result?;
                    slot.row.offset = next_offset;
                    write_frame(
                        &self.client,
                        &session,
                        TransferFrame::Checkpoint { next_offset },
                    )
                    .await?;
                }
                TransferFrame::Finish => {
                    let mut receiver = slot
                        .receiver
                        .take()
                        .ok_or("The file has not been accepted")?;
                    let name = slot.row.name.clone();
                    let (receiver, result) = observe_transfer_stage!(
                        "receive_verify_and_commit_join",
                        tokio::task::spawn_blocking(move || {
                            let result = (|| {
                                if let Some(path) = receiver.committed_path() {
                                    return Ok(path);
                                }
                                if receiver.checkpoint().state == ReceiveState::Receiving {
                                    receiver.finish().map_err(describe)?;
                                }
                                receiver.commit(&name).map_err(describe)
                            })();
                            (receiver, result)
                        })
                        .await
                    )
                    .map_err(describe)?;
                    slot.receiver = Some(receiver);
                    let path = result?;
                    slot.row.destination = Some(path.clone());
                    slot.row.phase = Phase::Complete;
                    slot.row.detail = "File saved. Delivery confirmation is pending.".into();
                    let mut incoming = slot
                        .incoming
                        .clone()
                        .ok_or("Incoming history is unavailable")?;
                    incoming.state = IncomingState::Complete;
                    incoming.committed = Some(path.clone());
                    let history_root = self.root.clone();
                    let durable = incoming.clone();
                    observe_transfer_stage!(
                        "receive_complete_history_join",
                        tokio::task::spawn_blocking(move || save_incoming(&history_root, &durable))
                            .await
                    )
                    .map_err(describe)??;
                    slot.incoming = Some(incoming);
                    slot.row.destination = Some(path);
                    slot.row.phase = Phase::Complete;
                    slot.row.detail =
                        "Verified and saved without replacing an existing file".into();
                    write_frame(&self.client, &session, TransferFrame::Complete).await?;
                }
                TransferFrame::Cancel => return self.cancel(id, false).await,
                _ => return Err("Unexpected message from the sender".into()),
            }
        }
        Ok(())
    }
}
fn validate_checkpoint(
    size: u64,
    previous: u64,
    awaiting: Option<u64>,
    next: u64,
) -> Result<(), String> {
    if next > size || awaiting.is_some_and(|expected| next != expected || next < previous) {
        Err("The recipient returned an invalid transfer checkpoint".into())
    } else {
        Ok(())
    }
}
async fn close_owned(
    client: &Client,
    ledger: &Mutex<Vec<String>>,
    session: &str,
) -> Result<(), String> {
    client.close_session(session).await.map_err(describe)?;
    ledger.lock().await.retain(|id| id != session);
    Ok(())
}
async fn reject_owned(
    client: &Client,
    ledger: &Mutex<Vec<String>>,
    session: &str,
) -> Result<(), String> {
    client.reject_session(session).await.map_err(describe)?;
    ledger.lock().await.retain(|id| id != session);
    Ok(())
}

async fn write_frame(client: &Client, session: &str, frame: TransferFrame) -> Result<(), String> {
    #[cfg(test)]
    let stage = match &frame {
        TransferFrame::Chunk { .. } => "session_write_chunk_ipc",
        TransferFrame::Checkpoint { .. } => "session_write_checkpoint_ipc",
        TransferFrame::Finish => "session_write_finish_ipc",
        TransferFrame::Complete => "session_write_complete_ipc",
        TransferFrame::Cancel => "session_write_cancel_ipc",
    };
    let payload = frame.encode().map_err(describe)?;
    #[cfg(test)]
    let _span = stage_observation::start(stage, payload.len() as u64);
    client
        .session_write(session, payload)
        .await
        .map_err(describe)
}
async fn check_account(client: &Client, account: &str) -> Result<(), String> {
    if client.identity().await.map_err(describe)?.0 == account {
        Ok(())
    } else {
        Err("The Provider account changed; finish cleanup before restarting transfers".into())
    }
}
fn describe(error: impl std::fmt::Display) -> String {
    error.to_string()
}
fn compact_name(value: &str, limit: usize) -> String {
    let mut chars = value.chars();
    let shortened = chars.by_ref().take(limit).collect::<String>();
    if chars.next().is_some() {
        format!("{shortened}…")
    } else {
        shortened
    }
}

fn short(value: &str) -> &str {
    value.get(..12).unwrap_or(value)
}
fn target_label(target: &Target) -> String {
    match target {
        Target::Device { .. } => "Your device".into(),
        Target::Account { .. } | Target::AccountDevice { .. } => "Person".into(),
        Target::Group { .. } => "Group".into(),
    }
}
fn digest(path: &PathBuf, stop: &AtomicBool) -> Result<(u64, String), String> {
    let mut file = File::open(path).map_err(describe)?;
    digest_handle(&mut file, stop)
}
fn digest_handle(file: &mut File, stop: &AtomicBool) -> Result<(u64, String), String> {
    file.seek(SeekFrom::Start(0)).map_err(describe)?;
    let initial = file.metadata().map_err(describe)?;
    if !initial.is_file() {
        return Err("Choose a regular file".into());
    }
    let mut digest = TransferDigest::default();
    let mut bytes = vec![0; MAX_CHUNK_BYTES];
    let mut size = 0u64;
    loop {
        if stop.load(Ordering::SeqCst) {
            return Err("File preparation cancelled".into());
        }
        let count = file.read(&mut bytes).map_err(describe)?;
        if count == 0 {
            break;
        }
        size = size.checked_add(count as u64).ok_or("File size overflow")?;
        digest.update(&bytes[..count]).map_err(describe)?;
    }
    let after = file.metadata().map_err(describe)?;
    if size != initial.len()
        || after.len() != initial.len()
        || after.modified().ok() != initial.modified().ok()
    {
        return Err("The source file changed while it was being checked".into());
    }
    Ok((size, digest.sha256()))
}
fn prepare(path: PathBuf, target: Target, stop: &AtomicBool) -> Result<Outgoing, String> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("The filename cannot be shared")?
        .to_owned();
    let (size, hash) = digest(&path, stop)?;
    let offer = TransferOffer::new(name, size, hash).map_err(describe)?;
    Ok(Outgoing {
        offer,
        target,
        display_name: None,
        path,
        peer: None,
        completed: false,
        cancelled: false,
    })
}
fn open_source(record: &Outgoing, stop: &AtomicBool) -> Result<File, String> {
    let mut file = File::open(&record.path).map_err(describe)?;
    verify_handle(&mut file, record, stop)?;
    Ok(file)
}
fn verify_handle(file: &mut File, record: &Outgoing, stop: &AtomicBool) -> Result<(), String> {
    let (size, hash) = digest_handle(file, stop)?;
    if size == record.offer.size && hash == record.offer.sha256 {
        Ok(())
    } else {
        Err("The source file changed; start a new transfer".into())
    }
}
#[cfg(test)]
fn verify_source(record: &Outgoing, stop: &AtomicBool) -> Result<(), String> {
    let (size, hash) = digest(&record.path, stop)?;
    if size != record.offer.size || hash != record.offer.sha256 {
        Err("The source file changed; send it as a new transfer".into())
    } else {
        Ok(())
    }
}
fn read_chunk(file: &mut File, offset: u64) -> Result<Vec<u8>, String> {
    file.seek(SeekFrom::Start(offset)).map_err(describe)?;
    let mut bytes = vec![0; PREFERRED_CHUNK_BYTES];
    let count = file.read(&mut bytes).map_err(describe)?;
    bytes.truncate(count);
    Ok(bytes)
}
fn save(root: &std::path::Path, record: &Outgoing) -> Result<(), String> {
    record.offer.validate().map_err(describe)?;
    let path = root.join(format!("{}.json", record.offer.id));
    let temporary = root.join(format!("{}.pending", record.offer.id));
    reject_link(&path)?;
    reject_link(&temporary)?;
    if temporary.exists() {
        return Err("An interrupted transfer-history write needs recovery; the existing record has been preserved".into());
    }
    let bytes = serde_json::to_vec(record).map_err(describe)?;
    if bytes.len() > 16 * 1024 {
        return Err("Transfer record exceeds the supported history size".into());
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary).map_err(describe)?;
    file.write_all(&bytes).map_err(describe)?;
    file.sync_all().map_err(describe)?;
    drop(file);
    history_storage::publish(&temporary, &path)
}
fn create_history_directory(
    root: &std::path::Path,
    publish: &mut impl FnMut(&std::path::Path) -> Result<(), String>,
) -> Result<(), String> {
    match std::fs::symlink_metadata(root) {
        Ok(metadata) if metadata.is_dir() => return Ok(()),
        Ok(_) => return Err("Transfer history must use ordinary directories".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(describe(error)),
    }
    let parent = root
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or("Transfer history needs an existing parent directory")?;
    create_history_directory(parent, publish)?;
    publish(root)
}

fn open_history(root: PathBuf) -> Result<(PathBuf, File), String> {
    create_history_directory(&root, &mut history_storage::create_directory)?;
    if !std::fs::symlink_metadata(&root).map_err(describe)?.is_dir() {
        return Err("Transfer history must be an ordinary directory".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))
            .map_err(describe)?;
    }
    let lock_path = root.join("owner.lock");
    reject_link(&lock_path)?;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options.open(lock_path).map_err(describe)?;
    lock.try_lock()
        .map_err(|_| "File transfers are already open in another Centeral window".to_owned())?;
    Ok((root, lock))
}
fn restore_records(root: &std::path::Path) -> Result<BTreeMap<String, Slot>, String> {
    reconcile_pending(root)?;
    let mut slots = BTreeMap::new();
    for entry in std::fs::read_dir(root).map_err(describe)? {
        let entry = entry.map_err(describe)?;
        if entry.path().extension().and_then(|v| v.to_str()) != Some("json") {
            continue;
        }
        if entry
            .path()
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.starts_with("received-"))
        {
            let incoming = read_incoming(&entry.path())?;
            let id = incoming.binding.offer.id.clone();
            if slots.insert(id, Slot::incoming(incoming, None)).is_some() {
                return Err("Incoming and outgoing history use the same transfer ID; both records are preserved".into());
            }
            continue;
        }
        reject_link(&entry.path())?;
        let file = File::open(entry.path()).map_err(describe)?;
        if file.metadata().map_err(describe)?.len() > 16 * 1024 {
            return Err("Transfer history is too large to read safely".into());
        }
        let record: Outgoing = serde_json::from_reader(file).map_err(describe)?;
        record.offer.validate().map_err(describe)?;
        if entry.path().file_stem().and_then(|name| name.to_str()) != Some(record.offer.id.as_str())
        {
            return Err("Transfer history identity does not match its filename".into());
        }
        if slots
            .insert(record.offer.id.clone(), Slot::outgoing(record))
            .is_some()
        {
            return Err("Incoming and outgoing history use the same transfer ID; both records are preserved".into());
        }
    }
    Ok(slots)
}
#[cfg(test)]
fn restore(root: PathBuf) -> Result<(PathBuf, BTreeMap<String, Slot>, File), String> {
    let (root, lock) = open_history(root)?;
    let slots = restore_records(&root)?;
    Ok((root, slots, lock))
}

fn open_receiver(
    root: &std::path::Path,
    binding: TransferBinding,
    resume: bool,
) -> Result<FileReceiver, String> {
    let receiver = if resume {
        FileReceiver::reopen(root, &binding)
    } else {
        FileReceiver::create(root, binding)
    }
    .map_err(describe)?;
    accept_local_receiver(receiver)
}

fn accept_local_receiver(mut receiver: FileReceiver) -> Result<FileReceiver, String> {
    match receiver.checkpoint().state {
        ReceiveState::Offered => receiver.accept().map_err(describe)?,
        ReceiveState::Receiving | ReceiveState::Verified | ReceiveState::Committed => {}
        _ => return Err("This incoming transfer was cancelled or declined".into()),
    }
    Ok(receiver)
}

fn resume_target(record: &Outgoing, local_account: &str) -> Result<Target, String> {
    if let Some((account, device)) = &record.peer {
        return Ok(if account == local_account {
            Target::device(device.clone())
        } else {
            Target::account_device(account.clone(), device.clone())
        });
    }
    match &record.target {
        Target::Device { .. } | Target::AccountDevice { .. } => Ok(record.target.clone()),
        _ => Err("Choose a specific recipient device and send the file again".into()),
    }
}

fn target_matches(target: &Target, local: &str, account: &str, device: &str) -> bool {
    match target {
        Target::Device { device_id } => local == account && device_id == device,
        Target::Account { public_key } => public_key == account,
        Target::AccountDevice {
            public_key,
            device_id,
        } => public_key == account && device_id == device,
        Target::Group { .. } => false,
    }
}
fn validate_history_context(slots: &BTreeMap<String, Slot>, account: &str) -> Result<(), String> {
    if slots.values().any(|slot| {
        slot.incoming.as_ref().is_some_and(|record| {
            record.binding.local_account != account || record.binding.app_id != APP_ID
        })
    }) {
        Err("Incoming history belongs to another account or application".into())
    } else {
        Ok(())
    }
}
fn prepare_incoming_receiver(
    history: &std::path::Path,
    selected_root: &std::path::Path,
    mut incoming: Incoming,
    resume: bool,
) -> Result<(FileReceiver, Incoming), String> {
    incoming = current_incoming(history, incoming)?;
    if incoming.terminal() {
        return Err("This transfer already has a durable terminal receipt".into());
    }
    let selected = std::fs::canonicalize(selected_root).map_err(describe)?;
    let existing_destination = incoming.root.is_some();
    if incoming
        .root
        .as_ref()
        .is_some_and(|previous| previous != &selected)
    {
        return Err(
            "This transfer is bound to its original destination; do not select a different folder"
                .into(),
        );
    }
    incoming.root = Some(selected.clone());
    if !existing_destination && !resume {
        incoming.state = IncomingState::Initializing;
        save_incoming(history, &incoming)?;
    }
    let receiver = if !existing_destination && resume {
        incoming.state = IncomingState::DestinationChosen;
        let receiver = FileReceiver::reopen_with_reservation(&selected, &incoming.binding, || {
            save_incoming(history, &incoming).map_err(centeral_sdk::Error::Protocol)
        })
        .map_err(describe)?;
        accept_local_receiver(receiver)?
    } else if incoming.state == IncomingState::Initializing && resume {
        accept_local_receiver(
            FileReceiver::reopen_initialization(&selected, &incoming.binding).map_err(describe)?,
        )?
    } else {
        let reopen = incoming.state != IncomingState::Initializing;
        open_receiver(&selected, incoming.binding.clone(), reopen)?
    };
    if let Some(path) = receiver.committed_path() {
        incoming.state = IncomingState::Complete;
        incoming.committed = Some(path);
    } else {
        incoming.state = IncomingState::Receiving;
    }
    save_incoming(history, &incoming)?;
    Ok((receiver, incoming))
}
fn receipt_frame(record: &Incoming, frame: TransferFrame) -> Result<TransferFrame, String> {
    record.validate()?;
    if record.state == IncomingState::Complete && matches!(frame, TransferFrame::Finish) {
        Ok(TransferFrame::Complete)
    } else {
        Err(
            "This transfer already has a durable delivery receipt; new payload is not accepted"
                .into(),
        )
    }
}

fn same_terminal_decision(previous: &Incoming, next: &Incoming) -> bool {
    let mut comparable = previous.clone();
    if previous.cleanup_pending && !next.cleanup_pending {
        comparable.cleanup_pending = false;
    }
    comparable == *next
}

/// A failed admission can leave a newer reservation on disk than in the live
/// slot. Reconcile only this binding's pending write before acting on it.
fn current_incoming(history: &std::path::Path, expected: Incoming) -> Result<Incoming, String> {
    expected.validate()?;
    let path = history.join(format!("received-{}.json", expected.binding.offer.id));
    let pending = path.with_extension("pending");
    reject_link(&path)?;
    reject_link(&pending)?;
    if pending.try_exists().map_err(describe)? {
        let successor = read_incoming(&pending)?;
        validate_cached_incoming(&expected, &successor)?;
        publish_incoming_pending(&pending, &path, &successor)?;
    }
    if !path.try_exists().map_err(describe)? {
        if expected.state == IncomingState::Offered && expected.root.is_none() {
            return Ok(expected);
        }
        return Err("The original incoming transfer history is missing".into());
    }
    let saved = read_incoming(&path)?;
    validate_cached_incoming(&expected, &saved)?;
    Ok(saved)
}

fn validate_cached_incoming(cached: &Incoming, saved: &Incoming) -> Result<(), String> {
    // A cached slot can miss several durable steps. Compare reachability here;
    // the journal's main-to-pending comparison still requires a legal successor.
    if cached.binding == saved.binding
        && (cached.state == IncomingState::Offered && cached.root.is_none()
            || cached.state == IncomingState::Initializing
                && cached.root == saved.root
                && saved.terminal())
    {
        return Ok(());
    }
    validate_incoming_transition(cached, saved)
}

fn publish_incoming_pending(
    pending: &std::path::Path,
    destination: &std::path::Path,
    record: &Incoming,
) -> Result<(), String> {
    reject_link(destination)?;
    if destination.try_exists().map_err(describe)? {
        validate_incoming_transition(&read_incoming(destination)?, record)?;
    }
    history_storage::flush_existing(pending)?;
    history_storage::publish(pending, destination)
}

fn validate_incoming_transition(previous: &Incoming, next: &Incoming) -> Result<(), String> {
    previous.validate()?;
    next.validate()?;
    if previous.binding != next.binding
        || previous
            .root
            .as_ref()
            .is_some_and(|root| next.root.as_ref() != Some(root))
    {
        return Err("Conflicting incoming transfer history was preserved".into());
    }
    use IncomingState::*;
    let allowed = match previous.state {
        Offered => next.state != StoppedBeforeAcceptance,
        Initializing => matches!(
            next.state,
            Initializing | Receiving | StoppedBeforeAcceptance
        ),
        DestinationChosen => matches!(
            next.state,
            DestinationChosen | Receiving | Complete | Rejected | Cancelled
        ),
        Receiving => matches!(next.state, Receiving | Complete | Rejected | Cancelled),
        Complete | Rejected | Cancelled | StoppedBeforeAcceptance => {
            same_terminal_decision(previous, next)
        }
    };
    if !allowed {
        return Err("Conflicting incoming transfer history was preserved".into());
    }
    Ok(())
}
fn read_incoming(path: &std::path::Path) -> Result<Incoming, String> {
    reject_link(path)?;
    let file = File::open(path).map_err(describe)?;
    if file.metadata().map_err(describe)?.len() > 16 * 1024 {
        return Err("Incoming transfer history record is too large".into());
    }
    let record: Incoming = serde_json::from_reader(file).map_err(|_| {
        "Incoming history is incomplete; files are preserved for recovery".to_owned()
    })?;
    record.validate()?;
    if path.file_stem().and_then(|stem| stem.to_str())
        != Some(format!("received-{}", record.binding.offer.id).as_str())
    {
        return Err("Incoming history filename does not match its immutable identity".into());
    }
    Ok(record)
}
fn save_incoming(root: &std::path::Path, record: &Incoming) -> Result<(), String> {
    record.validate()?;
    let path = root.join(format!("received-{}.json", record.binding.offer.id));
    let temporary = root.join(format!("received-{}.pending", record.binding.offer.id));
    reject_link(&path)?;
    reject_link(&temporary)?;
    if path.exists() {
        validate_incoming_transition(&read_incoming(&path)?, record)?;
    }
    if temporary.exists() {
        return Err(
            "Incoming transfer history has an interrupted write; recovery is required".into(),
        );
    }
    let bytes = serde_json::to_vec(record).map_err(describe)?;
    if bytes.len() > 16 * 1024 {
        return Err("Incoming transfer history record is too large".into());
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary).map_err(describe)?;
    file.write_all(&bytes).map_err(describe)?;
    file.sync_all().map_err(describe)?;
    drop(file);
    history_storage::publish(&temporary, &path)
}
struct IncomingCancellation {
    record: Incoming,
    cleanup_error: Option<String>,
}
fn cancel_incoming(
    history: &std::path::Path,
    record: Incoming,
    reject: bool,
) -> Result<IncomingCancellation, String> {
    cancel_incoming_with(history, record, reject, |record| {
        if let Some(root) = &record.root {
            let mut receiver = FileReceiver::reopen(root, &record.binding).map_err(describe)?;
            if !matches!(
                receiver.checkpoint().state,
                ReceiveState::Cancelled | ReceiveState::Rejected
            ) {
                receiver.cancel().map_err(describe)?;
            }
        }
        Ok(())
    })
}
fn cancel_incoming_with(
    history: &std::path::Path,
    record: Incoming,
    reject: bool,
    cleanup: impl FnOnce(&Incoming) -> Result<(), String>,
) -> Result<IncomingCancellation, String> {
    let mut record = reconcile_incoming(current_incoming(history, record)?)?;
    if matches!(
        record.state,
        IncomingState::Initializing | IncomingState::StoppedBeforeAcceptance
    ) {
        record.state = IncomingState::StoppedBeforeAcceptance;
        save_incoming(history, &record)?;
        return Ok(IncomingCancellation {
            record,
            cleanup_error: None,
        });
    }
    if record.state == IncomingState::Complete {
        save_incoming(history, &record)?;
        return Ok(IncomingCancellation {
            record,
            cleanup_error: None,
        });
    }
    if !record.terminal() {
        record.state = if reject {
            IncomingState::Rejected
        } else {
            IncomingState::Cancelled
        };
        record.cleanup_pending = record.root.is_some();
    }
    save_incoming(history, &record)?;
    let mut cleanup_error = cleanup(&record).err();
    if cleanup_error.is_none() && record.cleanup_pending {
        let mut completed_cleanup = record.clone();
        completed_cleanup.cleanup_pending = false;
        match save_incoming(history, &completed_cleanup) {
            Ok(()) => record = completed_cleanup,
            Err(error) => {
                cleanup_error = Some(format!(
                    "Partial cleanup finished but its durable receipt is pending: {error}"
                ))
            }
        }
    }
    Ok(IncomingCancellation {
        record,
        cleanup_error,
    })
}

fn reconcile_incoming(mut record: Incoming) -> Result<Incoming, String> {
    record.validate()?;
    if record.terminal() || record.state == IncomingState::Initializing || record.root.is_none() {
        return Ok(record);
    }
    let root = record
        .root
        .as_ref()
        .ok_or("Incoming destination is unavailable")?;
    // No create fallback: a missing/ambiguous stage cannot prove whether an earlier delivery committed.
    let receiver = FileReceiver::reopen(root, &record.binding).map_err(|error| {
        format!("Recover the original incoming destination before retrying: {error}")
    })?;
    match receiver.checkpoint().state {
        ReceiveState::Committed => {
            record.state = IncomingState::Complete;
            record.committed = receiver.committed_path();
        }
        ReceiveState::Rejected => record.state = IncomingState::Rejected,
        ReceiveState::Cancelled => record.state = IncomingState::Cancelled,
        _ => {}
    }
    record.validate()?;
    Ok(record)
}

fn read_record(path: &std::path::Path) -> Result<Outgoing, String> {
    reject_link(path)?;
    let file = File::open(path).map_err(describe)?;
    if file.metadata().map_err(describe)?.len() > 16 * 1024 {
        return Err("Transfer history record is too large".into());
    }
    let record: Outgoing = serde_json::from_reader(file).map_err(|_| {
        "Interrupted transfer history is incomplete; its files are preserved for recovery"
            .to_owned()
    })?;
    record.offer.validate().map_err(describe)?;
    if path.file_stem().and_then(|name| name.to_str()) != Some(record.offer.id.as_str()) {
        return Err("Transfer history identity mismatch".into());
    }
    Ok(record)
}
fn reconcile_pending(root: &std::path::Path) -> Result<(), String> {
    for entry in std::fs::read_dir(root).map_err(describe)? {
        let path = entry.map_err(describe)?.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("pending") {
            continue;
        }
        if path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.starts_with("received-"))
        {
            let pending = read_incoming(&path)?;
            let destination = root.join(format!("received-{}.json", pending.binding.offer.id));
            publish_incoming_pending(&path, &destination, &pending)?;
            continue;
        }
        let pending = read_record(&path)?;
        let destination = root.join(format!("{}.json", pending.offer.id));
        reject_link(&destination)?;
        if destination.exists() {
            let previous = read_record(&destination)?;
            if previous.offer != pending.offer
                || previous.path != pending.path
                || previous.target != pending.target
                || previous
                    .peer
                    .as_ref()
                    .is_some_and(|peer| pending.peer.as_ref() != Some(peer))
                || (previous.completed && !pending.completed)
                || (previous.cancelled && !pending.cancelled)
            {
                return Err("Conflicting transfer history was preserved; recovery needs the original record".into());
            }
        }
        history_storage::flush_existing(&path)?;
        history_storage::publish(&path, &destination)?;
    }
    Ok(())
}

fn reject_link(path: &std::path::Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => Err("Transfer history contains a non-regular file".into()),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(describe(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Real Worker dispatch + FileReceiver + authenticated SDK Server. The handler
    // observes journal contents at the ACK boundary; it does not implement batching.
    #[derive(Default)]
    struct ReceiveRpcState {
        sessions: BTreeMap<String, SessionRecord>,
        session_reads: Vec<String>,
        peer_reads: Vec<String>,
        accepts: Vec<String>,
        fail_session_read: bool,
        fail_identity_once: bool,
        fail_after_accept_once: bool,
        journals: BTreeMap<String, PathBuf>,
        writes: Vec<(String, TransferFrame, u64)>,
        closes: Vec<String>,
        fail_ack: bool,
        fail_close: bool,
        stop_after_ack: Option<Arc<AtomicBool>>,
    }
    struct ReceiveRpc(Arc<std::sync::Mutex<ReceiveRpcState>>);
    impl centeral_sdk::Handler for ReceiveRpc {
        async fn handle(
            &self,
            app: &str,
            request: centeral_sdk::protocol::Request,
        ) -> centeral_sdk::protocol::Response {
            use centeral_sdk::protocol::{Request, Response};
            assert_eq!(app, APP_ID);
            let mut state = self.0.lock().unwrap();
            match request {
                Request::GetIdentity if std::mem::take(&mut state.fail_identity_once) => {
                    Response::Error {
                        code: "test_identity_unavailable".into(),
                        message: "Identity check unavailable".into(),
                    }
                }
                Request::GetIdentity => Response::Identity {
                    public_key: "a".repeat(64),
                    connection_policy: Default::default(),
                },
                Request::AcceptSession { session_id } => {
                    let session = state.sessions.get_mut(&session_id).unwrap();
                    assert_eq!(session.status, SessionStatus::Requested);
                    session.status = SessionStatus::Open;
                    state.accepts.push(session_id);
                    if std::mem::take(&mut state.fail_after_accept_once) {
                        Response::Error {
                            code: "test_accept_unknown".into(),
                            message: "Acceptance applied before reply failed".into(),
                        }
                    } else {
                        Response::Applied
                    }
                }
                Request::GetSession { session_id } => {
                    state.session_reads.push(session_id.clone());
                    if state.fail_session_read {
                        Response::Error {
                            code: "test_query_unavailable".into(),
                            message: "Current session read failed".into(),
                        }
                    } else {
                        match state.sessions.get(&session_id) {
                            Some(session) => Response::Session(session.clone()),
                            None => Response::Error {
                                code: "not_found".into(),
                                message: "Session absent".into(),
                            },
                        }
                    }
                }
                Request::GetSessionPeer { session_id } => {
                    state.peer_reads.push(session_id.clone());
                    Response::SessionPeer(centeral_sdk::protocol::SessionPeerRecord {
                        session_id,
                        account_public_key: "d".repeat(64),
                        device_id: "e".repeat(64),
                        initiated_by_local: false,
                    })
                }
                Request::SessionWrite {
                    session_id,
                    payload,
                } => {
                    let frame = TransferFrame::decode(&payload).unwrap();
                    let journal: serde_json::Value = serde_json::from_slice(
                        &std::fs::read(state.journals.get(&session_id).unwrap()).unwrap(),
                    )
                    .unwrap();
                    let durable = journal["receive"]["next_offset"].as_u64().unwrap();
                    let checkpoint = matches!(&frame, TransferFrame::Checkpoint { .. });
                    state.writes.push((session_id, frame, durable));
                    if checkpoint && let Some(stop) = state.stop_after_ack.take() {
                        stop.store(true, Ordering::SeqCst);
                    }
                    if state.fail_ack {
                        Response::Error {
                            code: "test_ack_unknown".into(),
                            message: "Injected ACK failure after observing request".into(),
                        }
                    } else {
                        Response::Applied
                    }
                }
                Request::CloseSession { session_id } => {
                    state.closes.push(session_id);
                    if state.fail_close {
                        Response::Error {
                            code: "test_close_unknown".into(),
                            message: "Injected unresolved normal close".into(),
                        }
                    } else {
                        Response::Applied
                    }
                }
                other => panic!("Unexpected receive-test RPC: {other:?}"),
            }
        }
    }
    struct ReceiveFixture {
        worker: Worker,
        state: Arc<std::sync::Mutex<ReceiveRpcState>>,
        shutdown: oneshot::Sender<()>,
        server: tokio::task::JoinHandle<centeral_sdk::Result<()>>,
        endpoint: PathBuf,
        _history_owner: File,
        root: tempfile::TempDir,
    }
    impl ReceiveFixture {
        async fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let endpoint = root.path().join("test-endpoint.json");
            let state = Arc::new(std::sync::Mutex::new(ReceiveRpcState::default()));
            let server = centeral_sdk::Server::bind(&endpoint, ReceiveRpc(state.clone()))
                .await
                .unwrap();
            let pinned = serde_json::from_slice(&std::fs::read(&endpoint).unwrap()).unwrap();
            let client = Client::from_pinned_endpoint(APP_ID, pinned).unwrap();
            let (shutdown, closed) = oneshot::channel();
            let server = tokio::spawn(server.run_until(async {
                let _ = closed.await;
            }));
            let (history, history_owner) = open_history(root.path().join("history")).unwrap();
            let scope = Scope {
                account_id: "a".repeat(64),
                device_id: "b".repeat(64),
                endpoint_marker: "c".repeat(64),
            };
            let operations = Journal::open(history.clone(), scope.clone()).await.unwrap();
            let worker = Worker {
                operations,
                scope,
                residual: Arc::new(Mutex::new(Vec::new())),
                client,
                account: "a".repeat(64),
                root: history,
                slots: BTreeMap::new(),
                after: 0,
                snapshot: Snapshot::default(),
                stop: Arc::new(AtomicBool::new(false)),
            };
            Self {
                worker,
                state,
                shutdown,
                server,
                endpoint,
                _history_owner: history_owner,
                root,
            }
        }
        fn receiver(&mut self, digit: char, session: &str, bytes: &[u8]) -> TransferBinding {
            let mut digest = TransferDigest::default();
            digest.update(bytes).unwrap();
            let binding = TransferBinding {
                app_id: APP_ID.into(),
                local_account: self.worker.account.clone(),
                peer_account: "d".repeat(64),
                peer_device: "e".repeat(64),
                offer: TransferOffer {
                    id: digit.to_string().repeat(32),
                    file_name: format!("received-{digit}.bin"),
                    size: bytes.len() as u64,
                    sha256: digest.sha256(),
                },
            };
            let destination = self.root.path().join(format!("destination-{digit}"));
            std::fs::create_dir(&destination).unwrap();
            let mut receiver = FileReceiver::create(&destination, binding.clone()).unwrap();
            receiver.accept().unwrap();
            let incoming = Incoming {
                binding: binding.clone(),
                root: Some(destination.clone()),
                state: IncomingState::Receiving,
                committed: None,
                cleanup_pending: false,
            };
            let mut slot = Slot::incoming(incoming, Some(session.into()));
            slot.receiver = Some(receiver);
            slot.row.phase = Phase::Receiving;
            self.worker.slots.insert(binding.offer.id.clone(), slot);
            self.state.lock().unwrap().journals.insert(
                session.into(),
                destination.join(format!(
                    ".centeral-transfer-{}/journal.json",
                    binding.offer.id
                )),
            );
            binding
        }
        fn acknowledgments(&self) -> Vec<(String, u64, u64)> {
            self.state
                .lock()
                .unwrap()
                .writes
                .iter()
                .filter_map(|(session, frame, durable)| {
                    if let TransferFrame::Checkpoint { next_offset } = frame {
                        Some((session.clone(), *next_offset, *durable))
                    } else {
                        None
                    }
                })
                .collect()
        }
        async fn finish(mut self) {
            self.worker.slots.clear();
            self.shutdown.send(()).unwrap();
            self.server.await.unwrap().unwrap();
            assert!(!self.endpoint.exists());
        }
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn live_retry_keeps_original_receiver_and_reconciles_session_acceptance() {
        for applied_before_error in [false, true] {
            let mut fixture = ReceiveFixture::new().await;
            let offer = incoming_fixture(fixture.root.path()).binding.offer;
            let session = SessionRecord {
                id: "live-retry".into(),
                owner_app: APP_ID.into(),
                target: Target::Account {
                    public_key: fixture.worker.account.clone(),
                },
                protocol: PROTOCOL.into(),
                transport: centeral_sdk::protocol::SessionTransport::ReliableStream,
                status: SessionStatus::Requested,
                metadata: offer.metadata().unwrap(),
                created_at: 1,
            };
            let folder = fixture.root.path().join("selected");
            let wrong = fixture.root.path().join("other");
            std::fs::create_dir(&folder).unwrap();
            std::fs::create_dir(&wrong).unwrap();
            let journal = folder
                .join(format!(".centeral-transfer-{}", offer.id))
                .join("journal.json");
            {
                let mut rpc = fixture.state.lock().unwrap();
                rpc.sessions.insert(session.id.clone(), session.clone());
                rpc.journals.insert(session.id.clone(), journal.clone());
            }
            fixture.worker.offer(session.clone()).await.unwrap();
            {
                let mut rpc = fixture.state.lock().unwrap();
                rpc.fail_after_accept_once = applied_before_error;
                rpc.fail_identity_once = !applied_before_error;
            }
            let first = fixture
                .worker
                .accept(&offer.id, folder.clone(), false)
                .await
                .unwrap_err();
            assert!(
                first.contains(if applied_before_error {
                    "test_accept_unknown"
                } else {
                    "test_identity_unavailable"
                }),
                "{first}"
            );
            let receipt = fixture
                .worker
                .root
                .join(format!("received-{}.json", offer.id));
            assert_eq!(
                read_incoming(&receipt).unwrap().state,
                IncomingState::Receiving
            );
            let saved = std::fs::read(&receipt).unwrap();
            let staged = std::fs::read(&journal).unwrap();
            assert!(
                fixture
                    .worker
                    .accept(&offer.id, wrong.clone(), false)
                    .await
                    .is_err()
            );
            assert_eq!(std::fs::read_dir(wrong).unwrap().count(), 0);
            assert!(fixture.acknowledgments().is_empty());
            fixture
                .worker
                .accept(&offer.id, folder.clone(), true)
                .await
                .expect("retry the same live acceptance with its owned receiver");
            assert_eq!(
                fixture.state.lock().unwrap().accepts,
                vec![session.id.clone()]
            );
            assert_eq!(fixture.acknowledgments(), vec![(session.id.clone(), 0, 0)]);
            assert_eq!(fixture.worker.slots[&offer.id].row.phase, Phase::Receiving);
            assert_eq!(std::fs::read(receipt).unwrap(), saved);
            assert_eq!(std::fs::read(journal).unwrap(), staged);
            fixture.finish().await;
        }
    }
    #[tokio::test]
    async fn retired_session_replay_preserves_receiver_until_a_current_offer() {
        let mut fixture = ReceiveFixture::new().await;
        let bytes = b"resume-data";
        let binding = fixture.receiver('a', "old-session", bytes);
        let slot = fixture.worker.slots.get_mut(&binding.offer.id).unwrap();
        slot.receiver
            .as_mut()
            .unwrap()
            .write_chunk(0, &bytes[..2])
            .unwrap();
        let record = slot.incoming.clone().unwrap();
        save_incoming(&fixture.worker.root, &record).unwrap();
        slot.receiver = None;
        slot.session = None;
        slot.row.phase = Phase::Interrupted;
        slot.row.offset = 2;
        let history = fixture
            .worker
            .root
            .join(format!("received-{}.json", binding.offer.id));
        let stage = fixture.state.lock().unwrap().journals["old-session"].clone();
        let payload = stage.with_file_name("payload.partial");
        let before = [
            std::fs::read(&history).unwrap(),
            std::fs::read(&stage).unwrap(),
            std::fs::read(&payload).unwrap(),
        ];
        let old = SessionRecord {
            id: "old-session".into(),
            owner_app: APP_ID.into(),
            target: Target::Account {
                public_key: fixture.worker.account.clone(),
            },
            protocol: PROTOCOL.into(),
            transport: centeral_sdk::protocol::SessionTransport::ReliableStream,
            status: SessionStatus::Requested,
            metadata: binding.offer.metadata().unwrap(),
            created_at: 1,
        };
        for (index, status) in [
            Some(SessionStatus::Closed),
            Some(SessionStatus::Rejected),
            None,
        ]
        .into_iter()
        .enumerate()
        {
            {
                let mut rpc = fixture.state.lock().unwrap();
                rpc.sessions.clear();
                if let Some(status) = status {
                    rpc.sessions.insert(
                        old.id.clone(),
                        SessionRecord {
                            status,
                            ..old.clone()
                        },
                    );
                }
            }
            fixture
                .worker
                .returned_events(vec![
                    EventRecord {
                        sequence: index as u64 * 2 + 1,
                        created_at: 0,
                        event: Event::SessionRequested(old.clone()),
                    },
                    receive_chunk(index as u64 * 2 + 2, &old.id, 0, &bytes[..2]),
                ])
                .await;
            assert!(fixture.worker.snapshot.error.is_none());
        }
        let mut changed = old.clone();
        changed.metadata.insert("different".into(), "offer".into());
        fixture
            .state
            .lock()
            .unwrap()
            .sessions
            .insert(old.id.clone(), changed);
        assert!(
            fixture
                .worker
                .offer(old.clone())
                .await
                .unwrap_err()
                .contains("no longer matches")
        );
        fixture.state.lock().unwrap().sessions.insert(
            old.id.clone(),
            SessionRecord {
                status: SessionStatus::Open,
                ..old.clone()
            },
        );
        assert!(
            fixture
                .worker
                .offer(old.clone())
                .await
                .unwrap_err()
                .contains("no owned receiver")
        );
        fixture.state.lock().unwrap().fail_session_read = true;
        assert!(
            fixture
                .worker
                .offer(old.clone())
                .await
                .unwrap_err()
                .contains("test_query_unavailable")
        );
        fixture.state.lock().unwrap().fail_session_read = false;
        let slot = &fixture.worker.slots[&binding.offer.id];
        assert!(slot.session.is_none() && slot.receiver.is_none());
        assert_eq!(slot.row.phase, Phase::Interrupted);
        assert_eq!(slot.row.offset, 2);
        assert!(fixture.worker.residual.lock().await.is_empty());
        assert!(fixture.state.lock().unwrap().peer_reads.is_empty());
        assert_eq!(std::fs::read(&history).unwrap(), before[0]);
        assert_eq!(std::fs::read(&stage).unwrap(), before[1]);
        assert_eq!(std::fs::read(&payload).unwrap(), before[2]);

        let current = SessionRecord {
            id: "new-session".into(),
            created_at: 2,
            ..old
        };
        fixture
            .state
            .lock()
            .unwrap()
            .sessions
            .insert(current.id.clone(), current.clone());
        fixture.worker.offer(current.clone()).await.unwrap();
        let slot = &fixture.worker.slots[&binding.offer.id];
        assert_eq!(slot.session.as_deref(), Some(current.id.as_str()));
        assert_eq!(slot.row.phase, Phase::Offered);
        assert!(
            slot.receiver.is_none(),
            "current offer still requires explicit acceptance"
        );
        assert_eq!(slot.incoming.as_ref().unwrap().binding, binding);
        assert_eq!(
            fixture.state.lock().unwrap().peer_reads,
            vec![current.id.clone()]
        );
        assert!(fixture.state.lock().unwrap().writes.is_empty());
        assert!(fixture.worker.snapshot.error.is_none());
        fixture
            .state
            .lock()
            .unwrap()
            .journals
            .insert(current.id.clone(), stage.clone());
        let destination = slot.incoming.as_ref().unwrap().root.clone().unwrap();
        fixture
            .worker
            .accept(&binding.offer.id, destination, true)
            .await
            .unwrap();
        assert_eq!(fixture.acknowledgments(), vec![(current.id.clone(), 2, 2)]);
        // A repeated event for the now-open, already-owned session preserves
        // the live receiver and does not repeat peer lookup or acceptance.
        fixture.worker.offer(current.clone()).await.unwrap();
        let slot = &fixture.worker.slots[&binding.offer.id];
        assert_eq!(slot.row.phase, Phase::Receiving);
        assert_eq!(slot.receiver.as_ref().unwrap().checkpoint().next_offset, 2);
        {
            let rpc = fixture.state.lock().unwrap();
            assert_eq!(rpc.accepts, vec![current.id.clone()]);
            assert_eq!(rpc.peer_reads, vec![current.id.clone()]);
            assert_eq!(rpc.session_reads.len(), 8);
        }
        close_owned(
            &fixture.worker.client,
            &fixture.worker.residual,
            &current.id,
        )
        .await
        .unwrap();
        assert!(fixture.worker.residual.lock().await.is_empty());
        fixture.finish().await;
    }

    fn receive_event(sequence: u64, session: &str, frame: TransferFrame) -> EventRecord {
        EventRecord {
            sequence,
            created_at: 0,
            event: Event::SessionData {
                session_id: session.into(),
                payload: frame.encode().unwrap(),
            },
        }
    }
    fn receive_chunk(sequence: u64, session: &str, offset: u64, bytes: &[u8]) -> EventRecord {
        receive_event(
            sequence,
            session,
            TransferFrame::Chunk {
                offset,
                bytes: bytes.to_vec(),
            },
        )
    }

    #[tokio::test]
    async fn receive_capacity_flushes_sixteen_before_a_returned_tail() {
        let mut fixture = ReceiveFixture::new().await;
        let payload: Vec<u8> = (0..17).collect();
        let binding = fixture.receiver('8', "capacity", &payload);
        fixture
            .worker
            .returned_events(
                payload
                    .iter()
                    .enumerate()
                    .map(|(index, byte)| {
                        receive_chunk(index as u64 + 1, "capacity", index as u64, &[*byte])
                    })
                    .collect(),
            )
            .await;
        let acknowledgments = fixture.acknowledgments();
        assert_eq!(acknowledgments.len(), 17);
        for (index, (_, boundary, durable)) in acknowledgments.iter().enumerate() {
            assert_eq!(*boundary, index as u64 + 1);
            assert_eq!(*durable, if index < 16 { 16 } else { 17 });
        }
        let slot = &fixture.worker.slots[&binding.offer.id];
        assert_eq!(slot.receiver.as_ref().unwrap().checkpoint().next_offset, 17);
        let journal = fixture.state.lock().unwrap().journals["capacity"].clone();
        assert_eq!(
            std::fs::read(journal.with_file_name("payload.partial")).unwrap(),
            payload
        );
        fixture.finish().await;
    }

    #[tokio::test]
    async fn stopped_receive_batch_discards_unacknowledged_memory_before_storage() {
        let mut fixture = ReceiveFixture::new().await;
        let binding = fixture.receiver('9', "stop-before-write", b"abc");
        let journal = fixture.state.lock().unwrap().journals["stop-before-write"].clone();
        let saved = std::fs::read(&journal).unwrap();
        let mut pending = None;
        fixture
            .worker
            .event(
                receive_chunk(1, "stop-before-write", 0, b"abc").event,
                &mut pending,
            )
            .await
            .unwrap();
        fixture.worker.stop.store(true, Ordering::SeqCst);
        fixture
            .worker
            .flush_receive_batch(&mut pending)
            .await
            .unwrap();
        assert!(pending.is_none());
        assert_eq!(std::fs::read(&journal).unwrap(), saved);
        assert!(
            std::fs::read(journal.with_file_name("payload.partial"))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            fixture.worker.slots[&binding.offer.id]
                .receiver
                .as_ref()
                .unwrap()
                .checkpoint()
                .next_offset,
            0
        );
        assert!(fixture.state.lock().unwrap().writes.is_empty());
        assert!(fixture.state.lock().unwrap().closes.is_empty());
        fixture.finish().await;
    }

    #[tokio::test]
    async fn stop_during_ack_stops_later_acknowledgments_and_returned_data_after_joined_write() {
        let mut fixture = ReceiveFixture::new().await;
        let binding = fixture.receiver('a', "stop-during-ack", b"abcdefg");
        fixture.state.lock().unwrap().stop_after_ack = Some(fixture.worker.stop.clone());
        fixture
            .worker
            .returned_events(vec![
                receive_chunk(1, "stop-during-ack", 0, b"ab"),
                receive_chunk(2, "stop-during-ack", 2, b"cd"),
                receive_chunk(3, "stop-during-ack", 4, b"ef"),
                EventRecord {
                    sequence: 4,
                    created_at: 0,
                    event: Event::GroupRemoved {
                        group_id: "flush-before-stop".into(),
                    },
                },
                receive_chunk(5, "stop-during-ack", 6, b"g"),
            ])
            .await;
        assert!(fixture.worker.stop.load(Ordering::SeqCst));
        assert_eq!(
            fixture.acknowledgments(),
            vec![("stop-during-ack".into(), 2, 6)]
        );
        assert!(fixture.state.lock().unwrap().closes.is_empty());
        assert_eq!(fixture.worker.after, 4); // The remaining returned event was not dispatched.
        let slot = fixture.worker.slots.get_mut(&binding.offer.id).unwrap();
        let destination = slot.incoming.as_ref().unwrap().root.clone().unwrap();
        assert_eq!(slot.receiver.as_ref().unwrap().checkpoint().next_offset, 6);
        // returned_events has joined the bounded disk write before exposing the ACK.
        // Reopening the actual released handle verifies its durable prefix and digest.
        slot.receiver = None;
        let mut reopened = FileReceiver::reopen(&destination, &binding).unwrap();
        assert_eq!(reopened.checkpoint().next_offset, 6);
        assert_eq!(reopened.write_chunk(6, b"g").unwrap(), 7);
        reopened.finish().unwrap();
        assert_eq!(
            std::fs::read(reopened.commit("stopped-resume.bin").unwrap()).unwrap(),
            b"abcdefg"
        );
        drop(reopened);
        fixture.finish().await;
    }

    #[tokio::test]
    async fn receive_poll_flushes_legacy_single_chunks_and_tail_without_another_event() {
        let mut fixture = ReceiveFixture::new().await;
        let binding = fixture.receiver('1', "legacy", b"abcdefg");
        for (sequence, offset, bytes) in [
            (1, 0, b"abc".as_slice()),
            (2, 3, b"def".as_slice()),
            (3, 6, b"g".as_slice()),
        ] {
            fixture
                .worker
                .returned_events(vec![receive_chunk(sequence, "legacy", offset, bytes)])
                .await;
            let expected = offset + bytes.len() as u64;
            assert_eq!(
                fixture.acknowledgments().last(),
                Some(&("legacy".into(), expected, expected))
            );
        }
        assert_eq!(fixture.acknowledgments().len(), 3);
        fixture
            .worker
            .returned_events(vec![receive_event(4, "legacy", TransferFrame::Finish)])
            .await;
        let path = fixture.worker.slots[&binding.offer.id]
            .row
            .destination
            .as_ref()
            .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"abcdefg");
        assert!(matches!(
            fixture.state.lock().unwrap().writes.last().unwrap().1,
            TransferFrame::Complete
        ));
        fixture.finish().await;
    }

    #[tokio::test]
    async fn receive_poll_batches_fragmented_chunks_but_emits_each_legacy_boundary() {
        let mut fixture = ReceiveFixture::new().await;
        fixture.receiver('2', "window", b"abcdefg");
        let encoded = TransferFrame::Chunk {
            offset: 0,
            bytes: b"abc".to_vec(),
        }
        .encode()
        .unwrap();
        let split = encoded.len() / 2;
        let mut remainder = encoded[split..].to_vec();
        remainder.extend(
            TransferFrame::Chunk {
                offset: 3,
                bytes: b"def".to_vec(),
            }
            .encode()
            .unwrap(),
        );
        fixture
            .worker
            .returned_events(vec![
                EventRecord {
                    sequence: 1,
                    created_at: 0,
                    event: Event::SessionData {
                        session_id: "window".into(),
                        payload: encoded[..split].to_vec(),
                    },
                },
                EventRecord {
                    sequence: 2,
                    created_at: 0,
                    event: Event::SessionData {
                        session_id: "window".into(),
                        payload: remainder,
                    },
                },
                receive_chunk(3, "window", 6, b"g"),
            ])
            .await;
        assert_eq!(
            fixture.acknowledgments(),
            vec![
                ("window".into(), 3, 7),
                ("window".into(), 6, 7),
                ("window".into(), 7, 7)
            ]
        );
        let mut sender_inflight = VecDeque::from([3, 6, 7]);
        let mut previous = 0;
        for (_, next, _) in fixture.acknowledgments() {
            validate_checkpoint(7, previous, sender_inflight.front().copied(), next).unwrap();
            sender_inflight.pop_front();
            previous = next;
        }
        assert!(sender_inflight.is_empty());
        fixture.finish().await;
    }

    #[tokio::test]
    async fn receive_control_and_session_switch_flush_before_following_data() {
        let mut fixture = ReceiveFixture::new().await;
        fixture.receiver('3', "first", b"abcd");
        fixture.receiver('4', "second", b"xy");
        fixture
            .worker
            .returned_events(vec![
                receive_chunk(1, "first", 0, b"a"),
                EventRecord {
                    sequence: 2,
                    created_at: 0,
                    event: Event::GroupRemoved {
                        group_id: "unrelated-control".into(),
                    },
                },
                receive_chunk(3, "first", 1, b"b"),
                receive_chunk(4, "second", 0, b"xy"),
                receive_chunk(5, "first", 2, b"cd"),
                receive_event(6, "first", TransferFrame::Finish),
            ])
            .await;
        assert_eq!(
            fixture.acknowledgments(),
            vec![
                ("first".into(), 1, 1),
                ("first".into(), 2, 2),
                ("second".into(), 2, 2),
                ("first".into(), 4, 4)
            ]
        );
        fixture.finish().await;
    }

    #[tokio::test]
    async fn failed_ack_and_close_fence_later_data_and_reopen_at_durable_batch_end() {
        let mut fixture = ReceiveFixture::new().await;
        let binding = fixture.receiver('5', "uncertain", b"abcdefghi");
        {
            let mut state = fixture.state.lock().unwrap();
            state.fail_ack = true;
            state.fail_close = true;
        }
        fixture
            .worker
            .returned_events(vec![
                receive_chunk(1, "uncertain", 0, b"abc"),
                receive_chunk(2, "uncertain", 3, b"def"),
            ])
            .await;
        assert_eq!(fixture.acknowledgments(), vec![("uncertain".into(), 3, 6)]);
        assert_eq!(fixture.state.lock().unwrap().closes, vec!["uncertain"]);
        assert_eq!(
            fixture.worker.slots[&binding.offer.id].row.phase,
            Phase::Failed
        );
        fixture
            .worker
            .returned_events(vec![
                receive_chunk(3, "uncertain", 6, b"ghi"),
                receive_event(4, "uncertain", TransferFrame::Finish),
            ])
            .await;
        assert_eq!(fixture.acknowledgments().len(), 1);
        assert_eq!(fixture.state.lock().unwrap().closes.len(), 1);
        let slot = fixture.worker.slots.get_mut(&binding.offer.id).unwrap();
        let root = slot.incoming.as_ref().unwrap().root.clone().unwrap();
        assert!(FileReceiver::reopen(&root, &binding).is_err()); // Original receiver still owns its lock.
        slot.receiver = None;
        let mut resumed = FileReceiver::reopen(&root, &binding).unwrap();
        assert_eq!(resumed.checkpoint().next_offset, 6);
        assert_eq!(resumed.write_chunk(6, b"ghi").unwrap(), 9);
        resumed.finish().unwrap();
        assert_eq!(
            std::fs::read(resumed.commit("resumed.bin").unwrap()).unwrap(),
            b"abcdefghi"
        );
        drop(resumed);
        fixture.finish().await;
    }

    #[tokio::test]
    async fn receive_storage_failure_emits_no_ack_and_normal_reopen_preserves_checkpoint() {
        let mut fixture = ReceiveFixture::new().await;
        let binding = fixture.receiver('6', "disk-failure", b"abcdef");
        let journal = fixture.state.lock().unwrap().journals["disk-failure"].clone();
        // Real filesystem failure before journal creation, after payload write/sync.
        // The SDK's create_new must fail without replacing this retained pending name.
        std::fs::write(
            journal.with_file_name("journal.next"),
            b"retained pending checkpoint",
        )
        .unwrap();
        fixture
            .worker
            .returned_events(vec![
                receive_chunk(1, "disk-failure", 0, b"abc"),
                receive_chunk(2, "disk-failure", 3, b"def"),
            ])
            .await;
        assert!(fixture.acknowledgments().is_empty());
        let slot = fixture.worker.slots.get_mut(&binding.offer.id).unwrap();
        assert_eq!(slot.row.phase, Phase::Failed);
        let root = slot.incoming.as_ref().unwrap().root.clone().unwrap();
        slot.receiver = None;
        let resumed = FileReceiver::reopen(&root, &binding).unwrap();
        assert_eq!(resumed.checkpoint().next_offset, 0);
        assert_eq!(
            std::fs::metadata(journal.with_file_name("payload.partial"))
                .unwrap()
                .len(),
            0
        );
        drop(resumed);
        fixture.finish().await;
    }

    #[tokio::test]
    async fn stale_receive_batch_never_writes_or_retires_a_replacement_session() {
        let mut fixture = ReceiveFixture::new().await;
        let binding = fixture.receiver('7', "original", b"abc");
        let mut pending = None;
        fixture
            .worker
            .event(receive_chunk(1, "original", 0, b"abc").event, &mut pending)
            .await
            .unwrap();
        fixture
            .worker
            .slots
            .get_mut(&binding.offer.id)
            .unwrap()
            .session = Some("replacement".into());
        assert!(
            fixture
                .worker
                .flush_receive_batch(&mut pending)
                .await
                .is_err()
        );
        let slot = &fixture.worker.slots[&binding.offer.id];
        assert_eq!(slot.session.as_deref(), Some("replacement"));
        assert_eq!(slot.row.phase, Phase::Receiving);
        assert_eq!(slot.receiver.as_ref().unwrap().checkpoint().next_offset, 0);
        assert!(fixture.state.lock().unwrap().writes.is_empty());
        assert!(fixture.state.lock().unwrap().closes.is_empty());
        fixture.finish().await;
    }
    #[test]
    fn first_checkpoint_can_resume_but_later_checkpoints_must_match_written_chunk() {
        assert!(validate_checkpoint(1000, 0, None, 700).is_ok());
        assert!(validate_checkpoint(1000, 700, Some(900), 900).is_ok());
        assert!(validate_checkpoint(1000, 700, Some(900), 699).is_err());
        assert!(validate_checkpoint(1000, 700, Some(900), 901).is_err());
        assert!(validate_checkpoint(1000, 0, None, 1001).is_err());
    }
    #[test]
    fn changed_source_cannot_resume_an_old_offer() {
        let root = std::env::temp_dir().join(format!(
            "centeral-transfer-source-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("note.txt");
        std::fs::write(&path, b"first").unwrap();
        let stop = AtomicBool::new(false);
        let record = prepare(
            path.clone(),
            Target::Device {
                device_id: "a".repeat(64),
            },
            &stop,
        )
        .unwrap();
        std::fs::write(&path, b"other").unwrap();
        assert!(verify_source(&record, &stop).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn preparation_obeys_shutdown_before_reading() {
        let root = std::env::temp_dir().join(format!(
            "centeral-transfer-stop-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        std::fs::write(&root, b"data").unwrap();
        assert!(digest(&root, &AtomicBool::new(true)).is_err());
        std::fs::remove_file(root).unwrap();
    }
    fn temp(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "centeral-file-{name}-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        std::fs::create_dir(&root).unwrap();
        root
    }
    fn record(root: &std::path::Path) -> Outgoing {
        let path = root.join("example.txt");
        std::fs::write(&path, b"original content").unwrap();
        prepare(
            path,
            Target::Device {
                device_id: "a".repeat(64),
            },
            &AtomicBool::new(false),
        )
        .unwrap()
    }
    #[test]
    fn sender_reads_fit_one_session_payload_and_resume_at_actual_offsets() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("source.bin");
        let expected: Vec<u8> = (0..PREFERRED_CHUNK_BYTES * 2 + 1)
            .map(|index| (index % 251) as u8)
            .collect();
        std::fs::write(&path, &expected).unwrap();
        let record = prepare(
            path,
            Target::Device {
                device_id: "a".repeat(64),
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        let mut file = open_source(&record, &AtomicBool::new(false)).unwrap();
        // A durable checkpoint need not align with either the old or new size.
        for start in [0, PREFERRED_CHUNK_BYTES as u64 + 7] {
            let mut offset = start;
            let mut observed = Vec::new();
            while offset < expected.len() as u64 {
                let bytes = read_chunk(&mut file, offset).unwrap();
                assert!(!bytes.is_empty());
                assert!(bytes.len() <= PREFERRED_CHUNK_BYTES);
                let frame = TransferFrame::Chunk {
                    offset,
                    bytes: bytes.clone(),
                };
                let encoded = frame.encode().unwrap();
                assert!(encoded.len() <= 65_536);
                assert_eq!(TransferFrame::decode(&encoded).unwrap(), frame);
                offset += bytes.len() as u64;
                observed.extend(bytes);
            }
            assert_eq!(observed, expected[start as usize..]);
            assert_eq!(offset, record.offer.size);
            assert!(read_chunk(&mut file, offset).unwrap().is_empty());
        }
        verify_handle(&mut file, &record, &AtomicBool::new(false)).unwrap();
    }

    #[test]
    fn replacing_source_path_cannot_replace_the_open_transfer_bytes() {
        let root = temp("pinned-source");
        let record = record(&root);
        let mut handle = open_source(&record, &AtomicBool::new(false)).unwrap();
        std::fs::rename(&record.path, root.join("original.txt")).unwrap();
        std::fs::write(&record.path, b"unselected private content").unwrap();
        assert_eq!(read_chunk(&mut handle, 0).unwrap(), b"original content");
        verify_handle(&mut handle, &record, &AtomicBool::new(false)).unwrap();
        drop(handle);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn authenticated_destination_must_match_selected_account_and_device() {
        assert!(target_matches(
            &Target::device("device"),
            "owner",
            "owner",
            "device"
        ));
        assert!(!target_matches(
            &Target::device("device"),
            "owner",
            "other",
            "device"
        ));
        assert!(!target_matches(
            &Target::account_device("person", "one"),
            "owner",
            "person",
            "two"
        ));
        assert!(!target_matches(
            &Target::Group {
                group_id: "group".into()
            },
            "owner",
            "person",
            "one"
        ));
    }
    #[test]
    fn terminal_history_survives_restart_and_only_one_owner_can_restore() {
        let root = temp("history");
        let mut record = record(&root);
        let history = root.join("history");
        let (_, _, lock) = restore(history.clone()).unwrap();
        record.cancelled = true;
        save(&history, &record).unwrap();
        assert!(restore(history.clone()).is_err());
        drop(lock);
        let (_, restored, lock) = restore(history).unwrap();
        assert_eq!(restored[&record.offer.id].row.phase, Phase::Cancelled);
        drop(lock);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn complete_pending_history_recovers_but_conflicting_history_is_preserved() {
        let root = temp("history-recovery");
        let mut record = record(&root);
        let history = root.join("history");
        let (_, _, lock) = restore(history.clone()).unwrap();
        save(&history, &record).unwrap();
        record.completed = true;
        let pending = history.join(format!("{}.pending", record.offer.id));
        std::fs::write(&pending, serde_json::to_vec(&record).unwrap()).unwrap();
        drop(lock);
        let (_, restored, lock) = restore(history.clone()).unwrap();
        assert_eq!(restored[&record.offer.id].row.phase, Phase::Complete);
        assert!(!pending.exists());
        record.completed = false;
        std::fs::write(&pending, serde_json::to_vec(&record).unwrap()).unwrap();
        drop(lock);
        assert!(restore(history).is_err());
        assert!(pending.exists());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn chosen_destination_reopens_partial_and_recovers_durable_delivery() {
        let root = tempfile::tempdir().unwrap();
        let history = root.path().join("history");
        let destination = root.path().join("destination");
        std::fs::create_dir(&history).unwrap();
        std::fs::create_dir(&destination).unwrap();
        let offered = incoming_fixture(root.path());
        save_incoming(&history, &offered).unwrap();
        let (mut receiver, _) =
            prepare_incoming_receiver(&history, &destination, offered.clone(), false).unwrap();
        receiver.write_chunk(0, b"original ").unwrap();
        drop(receiver);
        let (mut receiver, _) =
            prepare_incoming_receiver(&history, &destination, offered.clone(), true).unwrap();
        assert_eq!(receiver.checkpoint().next_offset, 9);
        receiver.write_chunk(9, b"content").unwrap();
        receiver.finish().unwrap();
        let saved = receiver.commit("example.txt").unwrap();
        drop(receiver);
        let (receiver, received) =
            prepare_incoming_receiver(&history, &destination, offered, true).unwrap();
        assert_eq!(received.state, IncomingState::Complete);
        assert_eq!(received.committed.as_ref(), Some(&saved));
        assert_eq!(std::fs::read(saved).unwrap(), b"original content");
        drop(receiver);
    }

    #[test]
    fn resumed_receiver_preserves_receiving_verified_and_committed_states() {
        let root = temp("receive-resume");
        let record = record(&root);
        let binding = TransferBinding {
            app_id: APP_ID.into(),
            local_account: "a".repeat(64),
            peer_account: "b".repeat(64),
            peer_device: "c".repeat(64),
            offer: record.offer.clone(),
        };
        let destination = root.join("received");
        std::fs::create_dir(&destination).unwrap();
        let mut receiver = open_receiver(&destination, binding.clone(), false).unwrap();
        receiver.write_chunk(0, b"original ").unwrap();
        drop(receiver);
        let mut receiver = open_receiver(&destination, binding.clone(), true).unwrap();
        assert_eq!(receiver.checkpoint().next_offset, 9);
        receiver.write_chunk(9, b"content").unwrap();
        receiver.finish().unwrap();
        drop(receiver);
        let mut receiver = open_receiver(&destination, binding.clone(), true).unwrap();
        assert_eq!(receiver.checkpoint().state, ReceiveState::Verified);
        let committed = receiver.commit("example.txt").unwrap();
        drop(receiver);
        let receiver = open_receiver(&destination, binding, true).unwrap();
        assert_eq!(receiver.committed_path(), Some(committed.clone()));
        assert_eq!(std::fs::read(committed).unwrap(), b"original content");
        drop(receiver);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn new_history_directories_publish_parent_first_before_use() {
        let root = temp("parent-durability");
        let nested = root.join("file-transfers").join("account");
        let mut synced = Vec::new();
        create_history_directory(&nested, &mut |path| {
            synced.push(path.parent().unwrap().to_path_buf());
            history_storage::create_directory(path)
        })
        .unwrap();
        assert_eq!(synced, vec![root.clone(), root.join("file-transfers")]);
        synced.clear();
        create_history_directory(&nested, &mut |path| {
            synced.push(path.parent().unwrap().to_path_buf());
            history_storage::create_directory(path)
        })
        .unwrap();
        assert!(synced.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }
    fn incoming_fixture(root: &std::path::Path) -> Incoming {
        let record = record(root);
        Incoming::offered(TransferBinding {
            app_id: APP_ID.into(),
            local_account: "a".repeat(64),
            peer_account: "b".repeat(64),
            peer_device: "c".repeat(64),
            offer: record.offer,
        })
    }
    #[test]
    fn durable_decline_and_cancel_survive_restart_without_destination() {
        for terminal in [IncomingState::Rejected, IncomingState::Cancelled] {
            let root = temp("incoming-tombstone");
            let mut incoming = incoming_fixture(&root);
            let history = root.join("history");
            let (_, _, lock) = restore(history.clone()).unwrap();
            save_incoming(&history, &incoming).unwrap();
            incoming.state = terminal;
            save_incoming(&history, &incoming).unwrap();
            drop(lock);
            let (_, slots, lock) = restore(history.clone()).unwrap();
            let restored = slots[&incoming.binding.offer.id].incoming.as_ref().unwrap();
            assert_eq!(restored, &incoming);
            assert!(restored.root.is_none());
            let repeated = Slot::incoming(
                reconcile_incoming(restored.clone()).unwrap(),
                Some("new-session".into()),
            );
            assert_eq!(repeated.row.phase, Phase::Cancelled);
            assert!(prepare_incoming_receiver(&history, &root, restored.clone(), false).is_err());
            assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2); // source fixture + owned history only
            drop(lock);
            std::fs::remove_dir_all(root).unwrap();
        }
    }
    #[test]
    fn receiving_destination_cannot_move_after_restart_and_partial_resume_is_preserved() {
        let root = temp("incoming-destination");
        let incoming = incoming_fixture(&root);
        let history = root.join("history");
        let (_, _, lock) = restore(history.clone()).unwrap();
        let destination = root.join("chosen");
        let other = root.join("other");
        std::fs::create_dir(&destination).unwrap();
        std::fs::create_dir(&other).unwrap();
        let (mut receiver, incoming) =
            prepare_incoming_receiver(&history, &destination, incoming, false).unwrap();
        receiver.write_chunk(0, b"original ").unwrap();
        drop(receiver);
        drop(lock);
        let (_, slots, lock) = restore(history.clone()).unwrap();
        let restored = slots[&incoming.binding.offer.id].incoming.clone().unwrap();
        assert!(prepare_incoming_receiver(&history, &other, restored.clone(), false).is_err());
        assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0);
        let (mut receiver, _) =
            prepare_incoming_receiver(&history, &destination, restored, true).unwrap();
        assert_eq!(receiver.checkpoint().next_offset, 9);
        receiver.write_chunk(9, b"content").unwrap();
        receiver.finish().unwrap();
        let path = receiver.commit("example.txt").unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"original content");
        drop(receiver);
        drop(lock);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn sdk_commit_recovers_missing_completion_history_without_a_second_destination() {
        let root = temp("incoming-commit-gap");
        let incoming = incoming_fixture(&root);
        let history = root.join("history");
        let (_, _, lock) = restore(history.clone()).unwrap();
        let destination = root.join("chosen");
        std::fs::create_dir(&destination).unwrap();
        let (mut receiver, incoming) =
            prepare_incoming_receiver(&history, &destination, incoming, false).unwrap();
        receiver.write_chunk(0, b"original content").unwrap();
        receiver.finish().unwrap();
        let path = receiver.commit("example.txt").unwrap();
        drop(receiver);
        // Simulated process loss after durable SDK commit, before controller Complete history.
        drop(lock);
        let (_, slots, lock) = restore(history.clone()).unwrap();
        let restored = slots[&incoming.binding.offer.id].incoming.clone().unwrap();
        assert_eq!(restored.state, IncomingState::Receiving);
        let recovered = reconcile_incoming(restored).unwrap();
        assert_eq!(recovered.state, IncomingState::Complete);
        save_incoming(&history, &recovered).unwrap();
        assert_eq!(recovered.committed.as_ref(), Some(&path));
        assert!(matches!(
            receipt_frame(&recovered, TransferFrame::Finish).unwrap(),
            TransferFrame::Complete
        ));
        assert!(
            receipt_frame(
                &recovered,
                TransferFrame::Chunk {
                    offset: 0,
                    bytes: b"replacement".to_vec()
                }
            )
            .is_err()
        );
        // A delivery receipt remains historical when the user edits or moves their received file.
        std::fs::write(&path, b"user changes").unwrap();
        assert_eq!(reconcile_incoming(recovered.clone()).unwrap(), recovered);
        assert_eq!(std::fs::read(&path).unwrap(), b"user changes");
        std::fs::remove_file(&path).unwrap();
        assert!(reconcile_incoming(recovered).is_ok());
        assert!(!path.exists());
        drop(lock);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn cancelled_after_commit_is_reconciled_as_historical_delivery() {
        let root = temp("incoming-cancel-commit");
        let incoming = incoming_fixture(&root);
        let history = root.join("history");
        let (_, _, lock) = restore(history.clone()).unwrap();
        let destination = root.join("chosen");
        std::fs::create_dir(&destination).unwrap();
        let (mut receiver, incoming) =
            prepare_incoming_receiver(&history, &destination, incoming, false).unwrap();
        receiver.write_chunk(0, b"original content").unwrap();
        receiver.finish().unwrap();
        let path = receiver.commit("example.txt").unwrap();
        drop(receiver);
        let recovered = cancel_incoming(&history, incoming, false).unwrap();
        assert_eq!(recovered.record.state, IncomingState::Complete);
        assert_eq!(std::fs::read(path).unwrap(), b"original content");
        drop(lock);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn terminal_binding_rejects_same_id_with_changed_peer_scope_or_metadata() {
        let root = temp("incoming-binding");
        let mut incoming = incoming_fixture(&root);
        incoming.state = IncomingState::Rejected;
        let mut changes = Vec::new();
        let mut changed = incoming.clone();
        changed.binding.peer_account = "d".repeat(64);
        changes.push(changed);
        let mut changed = incoming.clone();
        changed.binding.peer_device = "e".repeat(64);
        changes.push(changed);
        let mut changed = incoming.clone();
        changed.binding.local_account = "f".repeat(64);
        changes.push(changed);
        let mut changed = incoming.clone();
        changed.binding.app_id = "other.application".into();
        changes.push(changed);
        let mut changed = incoming.clone();
        changed.binding.offer.file_name = "another.txt".into();
        changes.push(changed);
        let mut changed = incoming.clone();
        changed.binding.offer.size += 1;
        changes.push(changed);
        let mut changed = incoming.clone();
        changed.binding.offer.sha256 = "f".repeat(64);
        changes.push(changed);
        for changed in changes {
            assert!(validate_incoming_transition(&incoming, &changed).is_err());
        }
        let mut slots = BTreeMap::new();
        slots.insert(
            incoming.binding.offer.id.clone(),
            Slot::incoming(incoming, None),
        );
        assert!(validate_history_context(&slots, &"a".repeat(64)).is_ok());
        assert!(validate_history_context(&slots, &"f".repeat(64)).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn missing_known_stage_requires_recovery_and_never_creates_a_new_destination() {
        let root = temp("incoming-missing-stage");
        let mut incoming = incoming_fixture(&root);
        let destination = root.join("chosen");
        std::fs::create_dir(&destination).unwrap();
        incoming.root = Some(std::fs::canonicalize(&destination).unwrap());
        incoming.state = IncomingState::DestinationChosen;
        assert!(reconcile_incoming(incoming.clone()).is_err());
        let history = root.join("history");
        let (_, _, lock) = restore(history.clone()).unwrap();
        save_incoming(&history, &incoming).unwrap();
        assert!(prepare_incoming_receiver(&history, &destination, incoming, true).is_err());
        assert_eq!(std::fs::read_dir(destination).unwrap().count(), 0);
        drop(lock);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn failed_first_create_reoffers_after_restart_and_retries_only_at_original_destination() {
        let temp = tempfile::tempdir().unwrap();
        let (history, owner) = open_history(temp.path().join("history")).unwrap();
        let offered = incoming_fixture(temp.path());
        save_incoming(&history, &offered).unwrap();
        let destination = temp.path().join("destination");
        let other = temp.path().join("other");
        std::fs::create_dir(&destination).unwrap();
        std::fs::create_dir(&other).unwrap();
        let slot = destination.join(format!(".centeral-transfer-{}", offered.binding.offer.id));
        std::fs::write(&slot, b"unrelated original").unwrap();
        assert!(prepare_incoming_receiver(&history, &destination, offered.clone(), false).is_err());
        assert_eq!(std::fs::read(&slot).unwrap(), b"unrelated original");
        assert!(prepare_incoming_receiver(&history, &other, offered.clone(), false).is_err());
        assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0);
        drop(owner);

        let (history, slots, _owner) = restore(history).unwrap();
        let saved = slots[&offered.binding.offer.id].incoming.clone().unwrap();
        let retained = destination.join("retained-file");
        std::fs::rename(&slot, &retained).unwrap();
        let restored = reconcile_incoming(saved).expect("re-offer before any accepted payload");
        assert_eq!(
            Slot::incoming(restored.clone(), Some("live".into()))
                .row
                .phase,
            Phase::Offered
        );
        assert!(prepare_incoming_receiver(&history, &destination, restored.clone(), true).is_err());
        assert!(!slot.exists());
        let (receiver, accepted) =
            prepare_incoming_receiver(&history, &destination, restored, false).unwrap();
        assert_eq!(receiver.checkpoint().next_offset, 0);
        assert_eq!(accepted.state, IncomingState::Receiving);
        assert_eq!(std::fs::read(retained).unwrap(), b"unrelated original");
    }

    #[cfg(unix)]
    #[test]
    fn first_create_resume_and_decline_preserve_nonempty_or_uncertain_staging() {
        let temp = tempfile::tempdir().unwrap();
        let (history, _owner) = open_history(temp.path().join("history")).unwrap();
        let offered = incoming_fixture(temp.path());
        let destination = temp.path().join("destination");
        std::fs::create_dir(&destination).unwrap();
        save_incoming(&history, &offered).unwrap();
        // A rootless explicit Resume authenticates the stage before reserving this folder.
        assert!(prepare_incoming_receiver(&history, &destination, offered.clone(), true).is_err());
        assert_eq!(
            current_incoming(&history, offered.clone()).unwrap(),
            offered
        );
        let mut receiver = FileReceiver::create(&destination, offered.binding.clone()).unwrap();
        receiver.accept().unwrap();
        assert!(prepare_incoming_receiver(&history, &destination, offered.clone(), false).is_err());
        let reserved = current_incoming(&history, offered.clone()).unwrap();
        assert_eq!(reserved.state, IncomingState::Initializing);
        let folder = destination.canonicalize().unwrap();
        let offline = Slot::incoming(reserved.clone(), None).row;
        assert_eq!(offline.phase, Phase::Interrupted);
        assert_eq!(
            offline.detail,
            format!(
                "Setup paused before acceptance. Waiting for the sender to reconnect. Original folder: {}",
                folder.display()
            )
        );
        let live = Slot::incoming(reserved.clone(), Some("live".into())).row;
        assert_eq!(live.phase, Phase::Offered);
        assert!(live.detail.contains(
            "Use Choose destination to try again, or Resume partial file to continue saved setup."
        ));
        assert!(live.detail.contains(&folder.display().to_string()));
        let stage = destination.join(format!(".centeral-transfer-{}", offered.binding.offer.id));
        receiver.write_chunk(0, b"orig").unwrap();
        drop(receiver);
        let journal = std::fs::read(stage.join("journal.json")).unwrap();
        assert!(prepare_incoming_receiver(&history, &destination, offered.clone(), true).is_err());
        let stop = cancel_incoming(&history, offered.clone(), true).unwrap();
        assert_eq!(stop.record.state, IncomingState::StoppedBeforeAcceptance);
        assert_eq!(
            Slot::incoming(stop.record.clone(), None).row.detail,
            "Stopped before acceptance. Any setup files in the selected folder were preserved."
        );
        assert!(stop.cleanup_error.is_none());
        assert_eq!(current_incoming(&history, offered).unwrap(), stop.record);
        assert_eq!(std::fs::read(stage.join("journal.json")).unwrap(), journal);
        assert_eq!(
            std::fs::read(stage.join("payload.partial")).unwrap(),
            b"orig"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pristine_initialization_resumes_and_a_later_pending_receipt_prevents_recreation() {
        let temp = tempfile::tempdir().unwrap();
        let (history, _owner) = open_history(temp.path().join("history")).unwrap();
        let offered = incoming_fixture(temp.path());
        let destination = temp.path().join("chosen");
        std::fs::create_dir(&destination).unwrap();
        save_incoming(&history, &offered).unwrap();
        let mut receiver = FileReceiver::create(&destination, offered.binding.clone()).unwrap();
        receiver.accept().unwrap();
        drop(receiver);
        assert!(prepare_incoming_receiver(&history, &destination, offered.clone(), false).is_err());
        let reservation = current_incoming(&history, offered.clone()).unwrap();
        let stage = destination.join(format!(".centeral-transfer-{}", offered.binding.offer.id));
        let next = stage.join("journal.next");
        std::fs::write(&next, b"incomplete").unwrap();
        assert!(prepare_incoming_receiver(&history, &destination, offered.clone(), true).is_err());
        assert_eq!(std::fs::read(&next).unwrap(), b"incomplete");
        std::fs::copy(stage.join("journal.json"), &next).unwrap();
        let (receiver, accepted) =
            prepare_incoming_receiver(&history, &destination, offered.clone(), true).unwrap();
        drop(receiver);
        assert!(!next.exists());
        let path = history.join(format!("received-{}.json", offered.binding.offer.id));
        std::fs::copy(&path, path.with_extension("pending")).unwrap();
        std::fs::write(&path, serde_json::to_vec(&reservation).unwrap()).unwrap();
        let preserved = destination.join("preserved-stage");
        std::fs::rename(&stage, &preserved).unwrap();
        assert!(prepare_incoming_receiver(&history, &destination, offered.clone(), false).is_err());
        assert_eq!(current_incoming(&history, offered).unwrap(), accepted);
        assert!(!stage.exists() && preserved.is_dir());
        assert!(!path.with_extension("pending").exists());
        let mut cancelled = accepted.clone();
        cancelled.state = IncomingState::Cancelled;
        std::fs::write(
            path.with_extension("pending"),
            serde_json::to_vec(&cancelled).unwrap(),
        )
        .unwrap();
        assert_eq!(
            current_incoming(&history, reservation.clone()).unwrap(),
            cancelled
        );
        assert_eq!(current_incoming(&history, reservation).unwrap(), cancelled);
    }
    #[test]
    fn incoming_pending_terminal_recovery_preserves_old_outgoing_history() {
        let root = temp("incoming-pending");
        let mut incoming = incoming_fixture(&root);
        let outgoing = record(&root);
        let history = root.join("history");
        let (_, _, lock) = restore(history.clone()).unwrap();
        save(&history, &outgoing).unwrap();
        save_incoming(&history, &incoming).unwrap();
        incoming.state = IncomingState::Rejected;
        let pending = history.join(format!("received-{}.pending", incoming.binding.offer.id));
        std::fs::write(&pending, serde_json::to_vec(&incoming).unwrap()).unwrap();
        drop(lock);
        let (_, slots, lock) = restore(history).unwrap();
        assert_eq!(
            slots[&incoming.binding.offer.id].incoming.as_ref(),
            Some(&incoming)
        );
        assert!(slots[&outgoing.offer.id].outgoing.is_some());
        assert!(!pending.exists());
        drop(lock);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn cancellation_keeps_durable_terminal_decision_when_private_cleanup_fails() {
        let root = temp("incoming-cancel-cleanup");
        let incoming = incoming_fixture(&root);
        let history = root.join("history");
        let (_, _, lock) = restore(history.clone()).unwrap();
        let destination = root.join("chosen");
        std::fs::create_dir(&destination).unwrap();
        let (mut receiver, incoming) =
            prepare_incoming_receiver(&history, &destination, incoming, false).unwrap();
        receiver.write_chunk(0, b"original ").unwrap();
        drop(receiver);
        let result = cancel_incoming_with(&history, incoming, false, |_| {
            Err("injected private cleanup failure".into())
        })
        .unwrap();
        assert_eq!(result.record.state, IncomingState::Cancelled);
        assert!(result.record.cleanup_pending);
        assert_eq!(
            result.cleanup_error.as_deref(),
            Some("injected private cleanup failure")
        );
        let id = result.record.binding.offer.id.clone();
        drop(lock);
        let (_, slots, lock) = restore(history).unwrap();
        assert_eq!(slots[&id].incoming.as_ref(), Some(&result.record));
        drop(lock);
        std::fs::remove_dir_all(root).unwrap();
    }
}
