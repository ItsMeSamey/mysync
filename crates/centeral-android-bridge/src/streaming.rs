//! Private first-party Android desktop viewer bridge.
#![deny(unsafe_code)]

#[path = "frame_mailbox.rs"]
mod frame_mailbox;

use centeral_sdk::protocol::Target;
use centeral_streaming::backend::{
    InputAdmission, InputReleaseReport, ShutdownReport, ViewerBackend,
};
use centeral_streaming::controller::WorkspaceController;
use centeral_streaming::controller_route::SelectedRoute;
use centeral_streaming::types::{ProviderContext, StreamBinding};
use frame_mailbox::{Admission, Frame, FrameMailbox};
use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::{JByteArray, JClass, JString};
use jni::sys::{jboolean, jbyteArray, jlong, jstring};
use jni::{Env, EnvUnowned};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;

const MAX_REQUEST_BYTES: usize = 4096;
const MAX_INPUT_BYTES: usize = 4096;
const MAX_PARAMETER_SET: usize = 64 * 1024;
const STOP_WAIT: Duration = Duration::from_secs(10);
const MAX_STOP_RECEIPTS: usize = 32;

#[derive(Clone)]
struct Owner {
    account_id: String,
    provider_generation: String,
    account_generation: u64,
    stream_id: String,
    stream_generation: u64,
}

impl Owner {
    fn json(&self) -> Value {
        json!({
            "account_id": self.account_id,
            "provider_generation": self.provider_generation,
            "account_generation": self.account_generation,
            "stream_id": self.stream_id,
            "stream_generation": self.stream_generation,
        })
    }
}

struct StartRequest {
    remote_account: String,
    remote_device_id: Option<String>,
    attempt_id: String,
    want_control: bool,
    route: SelectedRoute,
}

impl StartRequest {
    fn parse(raw: &str) -> Result<Self, String> {
        if raw.len() > MAX_REQUEST_BYTES {
            return Err("Desktop request is too large".into());
        }
        let value: Value = serde_json::from_str(raw)
            .map_err(|_| "Desktop request is not valid JSON".to_owned())?;
        let remote_account = value
            .get("remote_account")
            .and_then(Value::as_str)
            .filter(|id| valid_account(id))
            .ok_or_else(|| "Select a connected account for desktop viewing".to_owned())?
            .to_ascii_lowercase();
        let attempt_id = value
            .get("attempt_id")
            .and_then(Value::as_str)
            .filter(|id| {
                !id.is_empty()
                    && id.len() <= 128
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
            })
            .ok_or_else(|| "Desktop attempt identifier is invalid".to_owned())?
            .to_owned();
        // No SDP, route address, endpoint token, or caller-selected application ID
        // crosses this API. The shared controller owns authenticated negotiation.
        if value.get("sdp").is_some()
            || value.get("peer_routes").is_some()
            || value.get("app_id").is_some()
        {
            return Err("Desktop transport settings are managed by Centeral".into());
        }
        Ok(Self {
            remote_account,
            remote_device_id: value
                .get("remote_device_id")
                .map(|id| {
                    id.as_str()
                        .filter(|id| {
                            !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)
                        })
                        .map(str::to_owned)
                        .ok_or_else(|| "Desktop device identifier is invalid".to_owned())
                })
                .transpose()?,
            attempt_id,
            want_control: value
                .get("want_control")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            route: match value.get("route") {
                None => SelectedRoute::Direct,
                Some(Value::String(route)) if route == "direct" => SelectedRoute::Direct,
                Some(Value::String(route)) if route == "provider_relay" => {
                    SelectedRoute::ProviderRelay
                }
                Some(_) => {
                    return Err("Select Direct or Centeral relay for this desktop request".into());
                }
            },
        })
    }

    fn target(&self, local_account: &str) -> Result<Target, String> {
        match (
            &self.remote_device_id,
            self.remote_account.eq_ignore_ascii_case(local_account),
        ) {
            (Some(device_id), true) => Ok(Target::device(device_id.clone())),
            (Some(device_id), false) => Ok(Target::account_device(
                self.remote_account.clone(),
                device_id.clone(),
            )),
            (None, false) => Ok(Target::Account {
                public_key: self.remote_account.clone(),
            }),
            (None, true) => Err("Select a linked device for desktop viewing".into()),
        }
    }
}

fn valid_account(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn publish_stop_attempt(requests: &watch::Sender<u64>, attempt: u64) {
    requests.send_modify(|current| *current = (*current).max(attempt));
}

#[derive(Clone, Default)]
struct StopResult {
    attempt: u64,
    joined: bool,
    cleanup_pending: bool,
    error: Option<String>,
    input_release: Option<InputReleaseReport>,
    cleanup_errors: Vec<String>,
}

enum StopReceiptState {
    Reserved,
    Completed(StopResult),
    Acknowledged,
}

// This owner survives provider replacement without retaining its runtime, media,
// or credentials. Explicit acknowledgement releases its bounded map slot.
struct StopReceipt {
    owner: Owner,
    state: Mutex<StopReceiptState>,
}

impl StopReceipt {
    fn new(owner: Owner) -> Self {
        Self {
            owner,
            state: Mutex::new(StopReceiptState::Reserved),
        }
    }

    fn publish(&self, result: &StopResult) -> Result<(), String> {
        if !result.joined {
            return Err("An unfinished desktop cannot publish a completion receipt".into());
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| "Desktop completion receipt is unavailable".to_owned())?;
        if matches!(*state, StopReceiptState::Reserved) {
            *state = StopReceiptState::Completed(result.clone());
        }
        // A concurrent stop caller can still own Entry after acknowledgement.
        // It must not resurrect a receipt already consumed by the original owner.
        Ok(())
    }

    fn completed_json(&self) -> Result<Option<String>, String> {
        let state = self
            .state
            .lock()
            .map_err(|_| "Desktop completion receipt is unavailable".to_owned())?;
        Ok(match &*state {
            StopReceiptState::Completed(result) => Some(stop_result_json(&self.owner, result)),
            StopReceiptState::Reserved | StopReceiptState::Acknowledged => None,
        })
    }
}

#[derive(Default)]
struct StopReceipts {
    slots: Mutex<BTreeMap<String, Arc<StopReceipt>>>,
}

struct ReceiptAdmission {
    receipts: Arc<StopReceipts>,
    handle: String,
    receipt: Arc<StopReceipt>,
    committed: bool,
}

impl Drop for ReceiptAdmission {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.receipts.cancel_start(&self.handle, &self.receipt);
        }
    }
}

impl StopReceipts {
    fn reserve(&self, handle: &str, receipt: Arc<StopReceipt>) -> Result<(), String> {
        let mut slots = self
            .slots
            .lock()
            .map_err(|_| "Desktop completion receipts are unavailable".to_owned())?;
        if slots.len() >= MAX_STOP_RECEIPTS {
            return Err("Finish closing earlier desktop sessions before starting another".into());
        }
        if slots.contains_key(handle) {
            return Err("Desktop session identifier is already in use".into());
        }
        slots.insert(handle.to_owned(), receipt);
        Ok(())
    }

    fn cancel_start(&self, handle: &str, receipt: &Arc<StopReceipt>) -> Result<(), String> {
        let mut slots = self
            .slots
            .lock()
            .map_err(|_| "Desktop completion receipts are unavailable".to_owned())?;
        if slots
            .get(handle)
            .is_some_and(|current| Arc::ptr_eq(current, receipt))
        {
            let state = receipt
                .state
                .lock()
                .map_err(|_| "Desktop completion receipt is unavailable".to_owned())?;
            if !matches!(*state, StopReceiptState::Reserved) {
                return Err("Desktop completion already exists for this start".into());
            }
            slots.remove(handle);
        }
        Ok(())
    }

    fn completed_json(&self, handle: &str) -> Result<Option<String>, String> {
        validate_handle(handle)?;
        let receipt = self
            .slots
            .lock()
            .map_err(|_| "Desktop completion receipts are unavailable".to_owned())?
            .get(handle)
            .cloned();
        receipt
            .map(|receipt| receipt.completed_json())
            .transpose()
            .map(Option::flatten)
    }

    fn acknowledge(&self, handle: &str) -> Result<(), String> {
        validate_handle(handle)?;
        let mut slots = self
            .slots
            .lock()
            .map_err(|_| "Desktop completion receipts are unavailable".to_owned())?;
        if let Some(receipt) = slots.get(handle) {
            let mut state = receipt
                .state
                .lock()
                .map_err(|_| "Desktop completion receipt is unavailable".to_owned())?;
            match &*state {
                StopReceiptState::Reserved => {
                    return Err("Desktop shutdown has not completed".into());
                }
                StopReceiptState::Completed(_) | StopReceiptState::Acknowledged => {
                    *state = StopReceiptState::Acknowledged
                }
            }
        }
        // Retrying an acknowledgement is harmless; it never proves a join.
        slots.remove(handle);
        Ok(())
    }
}

fn stop_receipts() -> Arc<StopReceipts> {
    static RECEIPTS: OnceLock<Arc<StopReceipts>> = OnceLock::new();
    RECEIPTS
        .get_or_init(|| Arc::new(StopReceipts::default()))
        .clone()
}

fn validate_handle(handle: &str) -> Result<(), String> {
    if handle.len() != 64 || !handle.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Err("Desktop session handle is invalid".into())
    } else {
        Ok(())
    }
}

fn stop_result_json(owner: &Owner, result: &StopResult) -> String {
    let error = result.error.as_deref().or_else(|| {
        result
            .cleanup_pending
            .then_some("Desktop cleanup remains unconfirmed")
    });
    json!({"owner":owner.json(),"joined":result.joined,
        "cleanup_pending":result.cleanup_pending,"error":error,
        "input_release":result.input_release,"cleanup_errors":result.cleanup_errors})
    .to_string()
}

type ParameterSets = (Option<Vec<u8>>, Option<Vec<u8>>);

struct Entry {
    owner: Owner,
    stop_receipt: Arc<StopReceipt>,
    remote_account: String,
    target: Target,
    route: SelectedRoute,
    runtime: Arc<tokio::runtime::Runtime>,
    controller: Mutex<Option<Arc<WorkspaceController>>>,
    frame_binding: Mutex<Option<StreamBinding>>,
    frames: Mutex<FrameMailbox>,
    parameter_sets: Mutex<ParameterSets>,
    state: Mutex<(&'static str, Option<String>)>,
    terminal_error: Mutex<Option<String>>,
    worker_failure: Mutex<Option<String>>,
    cleanup_report: Mutex<Option<ShutdownReport>>,
    admitted: AtomicBool,
    stop_counter: AtomicU64,
    stop_request: watch::Sender<u64>,
    stop_result: watch::Sender<StopResult>,
    stop_serial: tokio::sync::Mutex<()>,
    job: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Entry {
    fn new(
        owner: Owner,
        remote_account: String,
        target: Target,
        route: SelectedRoute,
        runtime: Arc<tokio::runtime::Runtime>,
    ) -> Self {
        Self {
            stop_receipt: Arc::new(StopReceipt::new(owner.clone())),
            owner,
            remote_account,
            target,
            route,
            runtime,
            controller: Mutex::new(None),
            frame_binding: Mutex::new(None),
            frames: Mutex::new(FrameMailbox::default()),
            parameter_sets: Mutex::new((None, None)),
            state: Mutex::new(("negotiating", None)),
            terminal_error: Mutex::new(None),
            worker_failure: Mutex::new(None),
            cleanup_report: Mutex::new(None),
            admitted: AtomicBool::new(true),
            stop_counter: AtomicU64::new(0),
            stop_request: watch::channel(0).0,
            stop_result: watch::channel(StopResult::default()).0,
            stop_serial: tokio::sync::Mutex::new(()),
            job: tokio::sync::Mutex::new(None),
        }
    }

    fn set_state(&self, state: &'static str, error: Option<String>) {
        if let Some(error) = &error
            && let Ok(mut terminal) = self.terminal_error.lock()
        {
            terminal.get_or_insert_with(|| error.clone());
        }
        if let Ok(mut current) = self.state.lock() {
            *current = (state, error);
        }
    }

    fn controller(&self) -> Result<Arc<WorkspaceController>, String> {
        self.attached_controller()?
            .ok_or_else(|| "The desktop transport is not ready".to_owned())
    }

    fn attached_controller(&self) -> Result<Option<Arc<WorkspaceController>>, String> {
        if !self.admitted.load(Ordering::Acquire) {
            return Err("The desktop session is stopping".into());
        }
        // Keep the slot guard while classifying an absent controller. Otherwise
        // attach could publish Some and then connected while this stale None
        // snapshot is still being classified as a terminal/non-negotiating state.
        let controller = self
            .controller
            .lock()
            .map_err(|_| "Desktop state is unavailable".to_owned())?;
        if controller.is_none() {
            if let Some(error) = self
                .terminal_error
                .lock()
                .map_err(|_| "Desktop state is unavailable".to_owned())?
                .clone()
            {
                return Err(error);
            }
            let (state, error) = self
                .state
                .lock()
                .map_err(|_| "Desktop state is unavailable".to_owned())?
                .clone();
            if let Some(error) = error {
                return Err(error);
            }
            if state != "negotiating" {
                return Err("The desktop session is no longer attaching".to_owned());
            }
            if !self.admitted.load(Ordering::Acquire) {
                return Err("The desktop session is stopping".into());
            }
        }
        Ok(controller.clone())
    }

    fn request_stop(&self) -> u64 {
        self.admitted.store(false, Ordering::Release);
        if let Ok(mut frames) = self.frames.lock() {
            frames.close();
        }
        let attempt = self.stop_counter.fetch_add(1, Ordering::AcqRel) + 1;
        publish_stop_attempt(&self.stop_request, attempt);
        attempt
    }

    async fn run(
        self: Arc<Self>,
        context: super::MobileRequest,
        account_generation: u64,
        want_control: bool,
    ) {
        let mut provider_shutdown = context.shutdown;
        if *provider_shutdown.borrow() {
            self.admitted.store(false, Ordering::Release);
            self.set_state("closed", Some("The Provider account changed".into()));
            self.stop_result.send_replace(StopResult {
                joined: true,
                ..StopResult::default()
            });
            return;
        }
        let provider = ProviderContext {
            account_id: self.owner.account_id.clone(),
            generation: account_generation,
            endpoint: context.endpoint,
        };
        let attached = WorkspaceController::attach(provider, Arc::new(ViewerBackend::new())).await;
        let mut workspace = match attached {
            Ok(workspace) => workspace,
            Err(error) => {
                self.set_state("failed", Some(error));
                self.admitted.store(false, Ordering::Release);
                self.stop_result.send_replace(StopResult {
                    joined: true,
                    ..StopResult::default()
                });
                return;
            }
        };
        let controller = workspace.controller();
        if let Ok(mut current) = self.controller.lock() {
            *current = Some(controller.clone());
        }

        let mut requests = self.stop_request.subscribe();
        if self.admitted.load(Ordering::Acquire) && !*provider_shutdown.borrow() {
            let result = tokio::select! {
                result = controller.request_view_target_via(self.target.clone(), want_control, self.route) => result,
                _ = requests.changed() => Ok(()),
                _ = provider_shutdown.changed() => Ok(()),
            };
            if let Err(error) = result {
                self.set_state("failed", Some(error));
                self.request_stop();
            }
        }
        let mut ticker = tokio::time::interval(Duration::from_millis(8));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut status_ticker = tokio::time::interval(Duration::from_millis(200));
        status_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_attempt = 0;
        loop {
            let requested = *requests.borrow_and_update();
            let provider_stopped = *provider_shutdown.borrow_and_update();
            if requested > last_attempt || provider_stopped {
                self.admitted.store(false, Ordering::Release);
                let _ = controller.pause_control();
                let result = workspace.shutdown().await.and_then(|report| {
                    if let Ok(mut retained) = self.cleanup_report.lock() {
                        *retained = Some(report.clone());
                    }
                    if report.joined {
                        Ok(report)
                    } else {
                        Err("Desktop media cleanup is incomplete".into())
                    }
                });
                if let Some(report) = workspace.last_shutdown_report()
                    && let Ok(mut retained) = self.cleanup_report.lock()
                {
                    *retained = Some(report);
                }
                match result {
                    Ok(report) => {
                        let terminal = self
                            .terminal_error
                            .lock()
                            .ok()
                            .and_then(|error| error.clone());
                        let cleanup = cleanup_error(&report);
                        let error = match (terminal, cleanup) {
                            (Some(terminal), Some(cleanup)) => {
                                Some(format!("{terminal}; {cleanup}"))
                            }
                            (error, None) | (None, error) => error,
                        };
                        self.set_state(
                            if error.is_some() { "failed" } else { "closed" },
                            error.clone(),
                        );
                        self.stop_result.send_replace(StopResult {
                            attempt: requested,
                            joined: true,
                            cleanup_pending: report.cleanup_pending,
                            error,
                            input_release: report.input_release,
                            cleanup_errors: report.errors,
                        });
                        return;
                    }
                    Err(error) => {
                        self.set_state("failed", Some(error.clone()));
                        self.stop_result.send_replace(StopResult {
                            attempt: requested,
                            joined: false,
                            error: Some(error),
                            ..StopResult::default()
                        });
                        last_attempt = requested;
                        // Retain the actual workspace after a failed join. A later
                        // explicit stop retries cleanup rather than dropping its jobs.
                        while requests.changed().await.is_ok() {
                            if *requests.borrow() > last_attempt {
                                break;
                            }
                        }
                        if requests.has_changed().is_err() {
                            return;
                        }
                        continue;
                    }
                }
            }
            tokio::select! {
                biased;
                _ = requests.changed() => {}
                _ = provider_shutdown.changed() => {}
                _ = status_ticker.tick() => {
                    let snapshot = controller.snapshot();
                    match snapshot.phase.as_str() {
                        "failed" => {
                            self.set_state("failed", Some(snapshot.error
                                .unwrap_or_else(|| "The remote desktop session failed".into())));
                            self.request_stop();
                            continue;
                        }
                        "ended" => { self.request_stop(); continue; }
                        _ => {}
                    }
                }
                _ = ticker.tick() => {
                    for _ in 0..3 {
                        let Some(frame) = controller.take_frame() else { break };
                        if !frame.binding.local_account.eq_ignore_ascii_case(&self.owner.account_id)
                            || !frame.binding.remote_account.eq_ignore_ascii_case(&self.remote_account)
                        {
                            self.set_state("failed", Some("The desktop stream owner changed".into()));
                            self.request_stop();
                            break;
                        }
                        let binding_matches = self.frame_binding.lock().is_ok_and(|mut binding| {
                            match binding.as_ref() {
                                Some(expected) => expected == &frame.binding,
                                None => {
                                    *binding = Some(frame.binding.clone());
                                    true
                                }
                            }
                        });
                        if !binding_matches {
                            self.set_state("failed", Some("The desktop stream was replaced".into()));
                            self.request_stop();
                            break;
                        }
                        if frame.keyframe {
                            match parameter_sets(&frame.bytes) {
                                Ok((Some(sps), Some(pps))) => {
                                    if let Ok(mut current) = self.parameter_sets.lock() {
                                        *current = (Some(sps), Some(pps));
                                    }
                                }
                                Ok((None, None)) => {}
                                Ok(_) => {
                                    self.set_state("failed", Some("The desktop decoder configuration is incomplete".into()));
                                    self.request_stop();
                                    break;
                                }
                                Err(error) => {
                                    self.set_state("failed", Some(error));
                                    self.request_stop();
                                    break;
                                }
                            }
                        }
                        let admission = self.frames.lock().map(|mut frames| frames.push(Frame {
                            bytes: frame.bytes,
                            timestamp_90khz: frame.pts90k,
                            keyframe: frame.keyframe,
                            reset_decoder: frame.reset_decoder,
                            received_at: frame.received_at,
                        }));
                        match admission {
                            Ok(Admission::RequestKeyframe) => {
                                if let Err(error) = controller.request_keyframe() {
                                    self.set_state("failed", Some(error));
                                    self.request_stop();
                                }
                            }
                            Ok(Admission::Queued) => self.set_state("connected", None),
                            Ok(_) => {}
                            Err(_) => {
                                self.set_state("failed", Some("Desktop frame queue is unavailable".into()));
                                self.request_stop();
                            }
                        }
                    }
                }
            }
        }
    }

    async fn stop(&self) -> StopResult {
        let _serial = self.stop_serial.lock().await;
        if let Some(error) = self
            .worker_failure
            .lock()
            .ok()
            .and_then(|failure| failure.clone())
        {
            return StopResult {
                joined: false,
                error: Some(error),
                ..StopResult::default()
            };
        }
        let mut results = self.stop_result.subscribe();
        let mut current = results.borrow().clone();
        let worker_finished = self
            .job
            .lock()
            .await
            .as_ref()
            .is_some_and(tokio::task::JoinHandle::is_finished);
        if worker_finished {
            current = results.borrow().clone();
        }
        if !current.joined && !worker_finished {
            let attempt = self.request_stop();
            let waited = tokio::time::timeout(STOP_WAIT, async {
                loop {
                    let result = results.borrow_and_update().clone();
                    if result.joined || result.attempt >= attempt {
                        return result;
                    }
                    if results.changed().await.is_err() {
                        return StopResult {
                            attempt,
                            joined: false,
                            error: Some("Desktop cleanup status closed unexpectedly".into()),
                            ..StopResult::default()
                        };
                    }
                }
            })
            .await;
            current = waited.unwrap_or_else(|_| StopResult {
                attempt,
                joined: false,
                error: Some("Desktop cleanup is still running".into()),
                ..StopResult::default()
            });
        }
        let job = {
            let mut slot = self.job.lock().await;
            if current.joined
                || slot
                    .as_ref()
                    .is_some_and(tokio::task::JoinHandle::is_finished)
            {
                slot.take()
            } else {
                None
            }
        };
        if let Some(job) = job {
            let failed = job.await.is_err();
            let completed = results.borrow().clone();
            if !failed && completed.joined {
                current = completed;
            }
            let unexpected = failed || !current.joined;
            if unexpected {
                current.joined = false;
                let error = "Desktop worker ended without proving media cleanup".to_owned();
                current.error = Some(error.clone());
                if let Ok(mut failure) = self.worker_failure.lock() {
                    *failure = Some(error.clone());
                }
                self.set_state("failed", Some(error));
                self.stop_result.send_replace(current.clone());
            }
        }
        if current.joined {
            self.admitted.store(false, Ordering::Release);
            if let Ok(mut frames) = self.frames.lock() {
                frames.close();
            }
        }
        if current.error.is_none() {
            current.error = self
                .terminal_error
                .lock()
                .ok()
                .and_then(|error| error.clone());
        }
        if let Some(report) = self
            .cleanup_report
            .lock()
            .ok()
            .and_then(|report| report.clone())
        {
            current.cleanup_pending = report.cleanup_pending;
            if current.error.is_none() {
                current.error = cleanup_error(&report);
            }
            current.input_release = report.input_release;
            current.cleanup_errors = report.errors;
        }
        current
    }

    fn status(&self) -> Result<Value, String> {
        let (state, local_error) = self
            .state
            .lock()
            .map_err(|_| "Desktop state is unavailable".to_owned())?
            .clone();
        let snapshot = self
            .controller
            .lock()
            .map_err(|_| "Desktop state is unavailable".to_owned())?
            .as_ref()
            .map(|controller| controller.snapshot());
        let session = snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.session.as_ref());
        let (sps, pps) = self
            .parameter_sets
            .lock()
            .map_err(|_| "Desktop decoder settings are unavailable".to_owned())?
            .clone();
        let video = match (
            session.map(|session| session.width),
            session.map(|session| session.height),
            session.map(|session| session.fps),
            sps,
            pps,
        ) {
            (Some(width), Some(height), Some(fps), Some(sps), Some(pps))
                if width > 0 && height > 0 && fps > 0 =>
            {
                json!({"width":width,"height":height,"fps":fps,
                       "sps_annex_b":sps,"pps_annex_b":pps})
            }
            _ => Value::Null,
        };
        Ok(json!({
            "owner": self.owner.json(),
            "state": state,
            "status": session.map(|session| session.status.as_str()),
            "error": local_error.or_else(|| snapshot.as_ref().and_then(|snapshot| snapshot.error.clone())),
            "remote_name": self.remote_account,
            "video": video,
            "control_permitted": session.is_some_and(|session| session.control_permitted),
            "control_active": self.admitted.load(Ordering::Acquire) && session.is_some_and(|session| session.control_active),
            "control_ready": self.admitted.load(Ordering::Acquire) && session.is_some_and(|session| session.control_ready),
            "committed_text": session.is_some_and(|session| session.committed_text),
            "key_repeat": session.is_some_and(|session| session.key_repeat),
            "input_release": snapshot.as_ref().and_then(|snapshot| snapshot.release_report.as_ref()),
            "requested_route": self.route,
            "active_route": session.filter(|_| state == "connected").map(|session| session.route),
        }))
    }

    fn frame_delivery_failed(&self) {
        let request = self.frames.lock().map(|mut frames| frames.lose_chain());
        if matches!(request, Ok(Admission::RequestKeyframe))
            && let Ok(controller) = self.controller()
            && let Err(error) = controller.request_keyframe()
        {
            self.set_state("failed", Some(error));
            self.request_stop();
        }
    }
}

pub(super) struct DesktopRegistry {
    entries: Mutex<BTreeMap<String, Arc<Entry>>>,
    receipts: Arc<StopReceipts>,
    closing: AtomicBool,
}

// Account lifecycle operations temporarily lease MobileRuntime out of MOBILE.
// Existing handles keep their exact registry during that lease; new starts are
// still excluded by MOBILE_LIFECYCLE and the registry's admission state.
static LEASED_REGISTRY: Mutex<Option<Arc<DesktopRegistry>>> = Mutex::new(None);

pub(super) fn leased_registry() -> &'static Mutex<Option<Arc<DesktopRegistry>>> {
    &LEASED_REGISTRY
}

impl DesktopRegistry {
    pub(super) fn new() -> Self {
        Self::with_receipts(stop_receipts())
    }

    fn with_receipts(receipts: Arc<StopReceipts>) -> Self {
        Self {
            entries: Mutex::new(BTreeMap::new()),
            receipts,
            closing: AtomicBool::new(false),
        }
    }

    fn entry(&self, handle: &str) -> Result<Arc<Entry>, String> {
        validate_handle(handle)?;
        self.entries
            .lock()
            .map_err(|_| "Desktop registry is unavailable".to_owned())?
            .get(handle)
            .cloned()
            .ok_or_else(|| "Desktop session is no longer available".into())
    }

    fn start(
        &self,
        context: super::MobileRequest,
        account_id: String,
        account_generation: u64,
        stream_generation: u64,
        request: StartRequest,
    ) -> Result<Value, String> {
        if self.closing.load(Ordering::Acquire) {
            return Err("Desktop sessions are shutting down".into());
        }
        let target = request.target(&account_id)?;
        let owner = Owner {
            account_id,
            provider_generation: context.provider_generation.clone(),
            account_generation,
            stream_id: request.attempt_id,
            stream_generation,
        };
        let runtime = context.runtime.clone();
        let entry = Arc::new(Entry::new(
            owner.clone(),
            request.remote_account,
            target,
            request.route,
            runtime.clone(),
        ));
        let handle = hex::encode(rand::random::<[u8; 32]>());
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| "Desktop registry is unavailable".to_owned())?;
        if !entries.is_empty() {
            return Err("Stop the current desktop session before starting another".into());
        }
        // Retain the job slot before spawning. No worker can start if completion
        // storage is full, and there is no fallible admission step after reserve.
        let mut job_slot = entry
            .job
            .try_lock()
            .map_err(|_| "Desktop worker could not be retained".to_owned())?;
        let mut admission = ReceiptAdmission {
            receipts: self.receipts.clone(),
            handle: handle.clone(),
            receipt: entry.stop_receipt.clone(),
            committed: false,
        };
        self.receipts.reserve(&handle, entry.stop_receipt.clone())?;
        let job_entry = entry.clone();
        let job = runtime.spawn(async move {
            job_entry
                .run(context, account_generation, request.want_control)
                .await;
        });
        *job_slot = Some(job);
        drop(job_slot);
        entries.insert(handle.clone(), entry);
        admission.committed = true;
        Ok(json!({"handle":handle,"owner":owner.json(),"state":"negotiating"}))
    }

    pub(super) fn stop_all(&self, runtime: &Arc<tokio::runtime::Runtime>) -> Result<(), String> {
        let entries: Vec<_> = self
            .entries
            .lock()
            .map_err(|_| "Desktop registry is unavailable".to_owned())?
            .iter()
            .map(|(handle, entry)| (handle.clone(), entry.clone()))
            .collect();
        for (handle, entry) in entries {
            let result = runtime.block_on(entry.stop());
            if !result.joined {
                return Err(result
                    .error
                    .unwrap_or_else(|| "Desktop cleanup is incomplete".into()));
            }
            entry.stop_receipt.publish(&result)?;
            self.entries
                .lock()
                .map_err(|_| "Desktop registry is unavailable".to_owned())?
                .remove(&handle);
            let report = ShutdownReport {
                joined: result.joined,
                cleanup_pending: result.cleanup_pending,
                input_release: result.input_release,
                errors: result.cleanup_errors,
            };
            if let Some(error) = cleanup_error(&report) {
                return Err(error);
            }
        }
        Ok(())
    }

    pub(super) fn request_stop_all(&self) {
        self.closing.store(true, Ordering::Release);
        if let Ok(entries) = self.entries.lock() {
            for entry in entries.values() {
                entry.request_stop();
            }
        }
    }
}

fn registry() -> Result<Arc<DesktopRegistry>, String> {
    registry_from_holders(super::mobile(), leased_registry())
}

fn registry_from_holders(
    holder: &Mutex<Option<super::MobileRuntime>>,
    leased: &Mutex<Option<Arc<DesktopRegistry>>>,
) -> Result<Arc<DesktopRegistry>, String> {
    let guard = holder
        .lock()
        .map_err(|_| "mobile provider lock is unavailable".to_owned())?;
    if let Some(runtime) = guard.as_ref() {
        return Ok(runtime.desktop.clone());
    }
    leased
        .lock()
        .map_err(|_| "Desktop lifecycle registry is unavailable".to_owned())?
        .clone()
        .ok_or_else(|| "The Provider account is changing".to_owned())
}

fn start(
    expected_account: &str,
    account_generation: jlong,
    stream_generation: jlong,
    request: &str,
) -> Result<String, String> {
    if !valid_account(expected_account) || account_generation < 0 || stream_generation < 0 {
        return Err("Desktop owner is invalid".into());
    }
    let request = StartRequest::parse(request)?;
    let _lifecycle = super::MOBILE_LIFECYCLE
        .lock()
        .map_err(|_| "mobile lifecycle lock is unavailable".to_owned())?;
    let (context, registry) = {
        let mut guard = super::mobile()
            .lock()
            .map_err(|_| "mobile provider lock is unavailable".to_owned())?;
        let mobile = guard
            .as_mut()
            .ok_or_else(|| "Centeral has not been bootstrapped".to_owned())?;
        let context = mobile
            .request_context_for_account(expected_account)?
            .ok_or_else(|| "The Provider account changed. Reopen Desktops.".to_owned())?;
        (context, mobile.desktop.clone())
    };
    registry
        .start(
            context,
            expected_account.to_ascii_lowercase(),
            account_generation as u64,
            stream_generation as u64,
            request,
        )
        .map(|value| value.to_string())
}

fn action(handle: &str, input: Option<&str>) -> Result<String, String> {
    let registry = registry()?;
    let entry = registry.entry(handle)?;
    let controller = entry.controller()?;
    let result = match input {
        Some(payload) if payload.len() <= MAX_INPUT_BYTES => {
            return Ok(input_admission_json(
                controller.try_input_admission(payload.as_bytes().to_vec()),
            ));
        }
        Some(_) => return Err("Desktop input packet is too large".into()),
        None => controller.request_keyframe(),
    };
    match result {
        Ok(()) => Ok(json!({"queued":true,"error":Value::Null}).to_string()),
        // A generic failure is not a proven pre-admission queue-full result.
        // The caller must stop instead of replaying potentially delivered input.
        Err(error) => Ok(json!({"queued":false,"error":error}).to_string()),
    }
}

fn input_admission_json(result: InputAdmission) -> String {
    match result {
        InputAdmission::Accepted => json!({"queued":true,"error":Value::Null}),
        InputAdmission::NotReady => json!({"queued":false,"error":Value::Null}),
        InputAdmission::Closed(error) => json!({"queued":false,"error":error}),
    }
    .to_string()
}

fn control(handle: &str, active: bool) -> Result<String, String> {
    let entry = registry()?.entry(handle)?;
    control_entry(&entry, active)
}

fn control_entry(entry: &Entry, active: bool) -> Result<String, String> {
    let Some(controller) = entry.attached_controller()? else {
        // Start returns a retained handle before asynchronous attach completes.
        // No control action has reached a controller in this branch. Keep the
        // caller's queued pause/resume pending; never claim a release completed.
        return Ok(input_admission_json(InputAdmission::NotReady));
    };
    let result = if active {
        controller.resume_control()
    } else {
        controller.pause_control()
    };
    Ok(match result {
        Ok(()) => json!({"queued":true,"error":Value::Null}),
        Err(error) => json!({"queued":false,"error":error}),
    }
    .to_string())
}

fn stop(handle: &str) -> Result<String, String> {
    stop_with_lookup(handle, &stop_receipts(), registry)
}

fn stop_with_lookup(
    handle: &str,
    receipts: &StopReceipts,
    lookup: impl FnOnce() -> Result<Arc<DesktopRegistry>, String>,
) -> Result<String, String> {
    if let Some(completed) = receipts.completed_json(handle)? {
        return Ok(completed);
    }
    let (registry, entry) =
        match lookup().and_then(|registry| registry.entry(handle).map(|entry| (registry, entry))) {
            Ok(current) => current,
            Err(error) => {
                // stop_all publishes before removal; cover the race after the first
                // receipt lookup without mistaking an unknown handle for a join.
                return receipts.completed_json(handle)?.ok_or(error);
            }
        };
    let result = entry.runtime.block_on(entry.stop());
    if result.joined {
        entry.stop_receipt.publish(&result)?;
        registry
            .entries
            .lock()
            .map_err(|_| "Desktop registry is unavailable".to_owned())?
            .remove(handle);
    }
    Ok(stop_result_json(&entry.owner, &result))
}

fn acknowledge_stop(handle: &str) -> Result<String, String> {
    stop_receipts().acknowledge(handle)?;
    Ok(json!({"acknowledged":true}).to_string())
}

fn cleanup_error(report: &ShutdownReport) -> Option<String> {
    let mut errors = report.errors.clone();
    if let Some(release) = &report.input_release {
        errors.extend(release.errors.iter().cloned());
        if release.unreleased_keys != 0
            || release.unreleased_buttons != 0
            || release.unreleased_transient != 0
        {
            errors.push(format!(
                "Input release remains unconfirmed: {} keys, {} buttons, {} text events",
                release.unreleased_keys, release.unreleased_buttons, release.unreleased_transient
            ));
        }
    }
    if report.cleanup_pending && errors.is_empty() {
        errors.push("Desktop cleanup remains unconfirmed".into());
    }
    (!errors.is_empty()).then(|| errors.join("; "))
}

/// Preserve parameter NALs without interpreting codec syntax. The decoder and
/// negotiated dimensions remain authoritative for the video format.
fn parameter_sets(bytes: &[u8]) -> Result<ParameterSets, String> {
    let mut starts = Vec::new();
    let mut offset = 0;
    while offset + 3 <= bytes.len() {
        let prefix = if bytes.get(offset..offset + 4) == Some(&[0, 0, 0, 1]) {
            4
        } else if bytes.get(offset..offset + 3) == Some(&[0, 0, 1]) {
            3
        } else {
            offset += 1;
            continue;
        };
        if starts.len() == 4096 {
            return Err("Desktop access unit contains too many NAL units".into());
        }
        starts.push((offset, prefix));
        offset += prefix;
    }
    let mut sps = None;
    let mut pps = None;
    for (index, &(begin, prefix)) in starts.iter().enumerate() {
        let end = starts.get(index + 1).map_or(bytes.len(), |(next, _)| *next);
        let nal = bytes
            .get(begin + prefix..end)
            .ok_or_else(|| "Desktop parameter set is truncated".to_owned())?;
        let Some(header) = nal.first() else { continue };
        if matches!(header & 0x1f, 7 | 8) {
            if nal.len() + 4 > MAX_PARAMETER_SET {
                return Err("Desktop parameter set is too large".into());
            }
            let mut value = Vec::with_capacity(nal.len() + 4);
            value.extend_from_slice(&[0, 0, 0, 1]);
            value.extend_from_slice(nal);
            if header & 0x1f == 7 {
                sps = Some(value)
            } else {
                pps = Some(value)
            }
        }
    }
    Ok((sps, pps))
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_desktop_NativeDesktopBridge_nativeDesktopStart<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    account: JString<'a>,
    account_generation: jlong,
    stream_generation: jlong,
    request: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = super::rust_string(env, &account).and_then(|account| {
            super::rust_string(env, &request).and_then(|request| {
                start(&account, account_generation, stream_generation, &request)
            })
        });
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_desktop_NativeDesktopBridge_nativeDesktopStatus<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    handle: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = super::rust_string(env, &handle).and_then(|handle| {
            registry()?
                .entry(&handle)?
                .status()
                .map(|value| value.to_string())
        });
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_desktop_NativeDesktopBridge_nativeDesktopKeyframe<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    handle: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = super::rust_string(env, &handle).and_then(|handle| action(&handle, None));
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_desktop_NativeDesktopBridge_nativeDesktopInput<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    handle: JString<'a>,
    payload: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = super::rust_string(env, &handle).and_then(|handle| {
            super::rust_string(env, &payload).and_then(|payload| action(&handle, Some(&payload)))
        });
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_desktop_NativeDesktopBridge_nativeDesktopControl<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    handle: JString<'a>,
    active: jboolean,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = super::rust_string(env, &handle).and_then(|handle| control(&handle, active));
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_desktop_NativeDesktopBridge_nativeDesktopStop<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    handle: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = super::rust_string(env, &handle).and_then(|handle| stop(&handle));
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_desktop_NativeDesktopBridge_nativeDesktopAcknowledgeStop<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    handle: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = super::rust_string(env, &handle).and_then(|handle| acknowledge_stop(&handle));
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_desktop_NativeDesktopBridge_nativeDesktopPollFrame<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    handle: JString<'a>,
) -> jbyteArray {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| -> jni::errors::Result<jbyteArray> {
        let result = super::rust_string(env, &handle).and_then(|handle| registry()?.entry(&handle));
        let entry = match result {
            Ok(entry) => entry,
            Err(error) => {
                let _ = super::java_string(env, Err(error));
                return Ok(std::ptr::null_mut());
            }
        };
        let packet = entry
            .frames
            .lock()
            .map_err(|_| "Desktop frame queue is unavailable".to_owned())
            .and_then(|mut frames| {
                frames.take_packet(entry.owner.stream_generation, Instant::now())
            });
        match packet {
            Ok(Some(packet)) => match env.byte_array_from_slice(&packet) {
                Ok(array) => Ok(JByteArray::into_raw(array)),
                Err(error) => {
                    entry.frame_delivery_failed();
                    Err(error)
                }
            },
            Ok(None) => Ok(std::ptr::null_mut()),
            Err(error) => {
                entry.frame_delivery_failed();
                let _ = super::java_string(env, Err(error));
                Ok(std::ptr::null_mut())
            }
        }
    };
    env.with_env(operation)
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_runtime() -> Arc<tokio::runtime::Runtime> {
        Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
        )
    }

    fn completed_fixture(runtime: Arc<tokio::runtime::Runtime>, result: StopResult) -> Arc<Entry> {
        let remote_account = "cd".repeat(32);
        let entry = Arc::new(Entry::new(
            Owner {
                account_id: "ab".repeat(32),
                provider_generation: "original-provider-generation".into(),
                account_generation: 7,
                stream_id: "completion-handoff".into(),
                stream_generation: 9,
            },
            remote_account.clone(),
            Target::Account {
                public_key: remote_account,
            },
            SelectedRoute::Direct,
            runtime,
        ));
        // A fake already-closed worker result; no capture, transport or provider.
        entry.stop_result.send_replace(result);
        entry
    }

    #[test]
    fn completed_stop_survives_registry_replacement_with_exact_release_report() {
        let runtime = test_runtime();
        let receipts = Arc::new(StopReceipts::default());
        let registry = DesktopRegistry::with_receipts(receipts.clone());
        let handle = "12".repeat(32);
        let result = StopResult {
            joined: true,
            error: Some("Input release was not confirmed".into()),
            input_release: Some(InputReleaseReport {
                unreleased_keys: 1,
                errors: vec!["Owned control route closed before acknowledgement".into()],
                ..InputReleaseReport::default()
            }),
            cleanup_errors: vec!["Release acknowledgement missing".into()],
            ..StopResult::default()
        };
        let entry = completed_fixture(runtime.clone(), result.clone());
        let expected = stop_result_json(&entry.owner, &result);
        receipts
            .reserve(&handle, entry.stop_receipt.clone())
            .unwrap();
        registry
            .entries
            .lock()
            .unwrap()
            .insert(handle.clone(), entry.clone());
        assert!(registry.stop_all(&runtime).is_err());
        assert!(registry.entries.lock().unwrap().is_empty());
        drop(registry);
        drop(entry);
        drop(runtime);
        assert_eq!(
            stop_with_lookup(&handle, &receipts, || panic!(
                "completed stop must not need a current provider"
            ))
            .unwrap(),
            expected,
        );
        assert_eq!(
            stop_with_lookup(&handle, &receipts, || Err("provider replaced".into())).unwrap(),
            expected,
        );
    }

    #[test]
    fn retirement_between_stop_receipt_lookup_and_entry_lookup_is_reconciled() {
        let runtime = test_runtime();
        let receipts = Arc::new(StopReceipts::default());
        let registry = Arc::new(DesktopRegistry::with_receipts(receipts.clone()));
        let handle = "34".repeat(32);
        let result = StopResult {
            joined: true,
            ..StopResult::default()
        };
        let entry = completed_fixture(runtime.clone(), result.clone());
        let expected = stop_result_json(&entry.owner, &result);
        receipts
            .reserve(&handle, entry.stop_receipt.clone())
            .unwrap();
        registry
            .entries
            .lock()
            .unwrap()
            .insert(handle.clone(), entry);
        let actual = stop_with_lookup(&handle, &receipts, || {
            registry.stop_all(&runtime).unwrap();
            Ok(registry.clone())
        })
        .unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn acknowledgement_prevents_a_late_owned_publisher_from_recreating_receipt() {
        let runtime = test_runtime();
        let receipts = Arc::new(StopReceipts::default());
        let handle = "56".repeat(32);
        let result = StopResult {
            joined: true,
            ..StopResult::default()
        };
        let entry = completed_fixture(runtime, result.clone());
        receipts
            .reserve(&handle, entry.stop_receipt.clone())
            .unwrap();
        assert!(receipts.acknowledge(&handle).is_err());
        entry.stop_receipt.publish(&result).unwrap();
        assert!(receipts.completed_json(&handle).unwrap().is_some());
        receipts.acknowledge(&handle).unwrap();
        entry.stop_receipt.publish(&result).unwrap();
        assert!(receipts.completed_json(&handle).unwrap().is_none());
        assert!(receipts.slots.lock().unwrap().is_empty());
        receipts.acknowledge(&handle).unwrap();
        assert!(
            stop_with_lookup(&handle, &receipts, || Err("No such live session".into())).is_err()
        );
        assert!(
            stop_with_lookup(&"78".repeat(32), &receipts, || Err(
                "No such live session".into()
            ))
            .is_err()
        );
    }

    #[test]
    fn completion_capacity_never_evicts_an_unacknowledged_receipt() {
        let runtime = test_runtime();
        let receipts = Arc::new(StopReceipts::default());
        let result = StopResult {
            joined: true,
            ..StopResult::default()
        };
        for index in 0..MAX_STOP_RECEIPTS {
            let entry = completed_fixture(runtime.clone(), result.clone());
            let handle = format!("{index:064x}");
            receipts
                .reserve(&handle, entry.stop_receipt.clone())
                .unwrap();
            entry.stop_receipt.publish(&result).unwrap();
        }
        let next = completed_fixture(runtime.clone(), result);
        let next_handle = "9a".repeat(32);
        assert!(
            receipts
                .reserve(&next_handle, next.stop_receipt.clone())
                .is_err()
        );
        let first = format!("{:064x}", 0);
        assert!(receipts.completed_json(&first).unwrap().is_some());
        receipts.acknowledge(&first).unwrap();
        receipts
            .reserve(&next_handle, next.stop_receipt.clone())
            .unwrap();
        assert_eq!(receipts.slots.lock().unwrap().len(), MAX_STOP_RECEIPTS);
        assert!(
            receipts
                .completed_json(&format!("{:064x}", 1))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn failed_start_releases_only_its_own_reserved_completion_slot() {
        let runtime = test_runtime();
        let receipts = Arc::new(StopReceipts::default());
        let entry = completed_fixture(runtime, StopResult::default());
        let handle = "bc".repeat(32);
        receipts
            .reserve(&handle, entry.stop_receipt.clone())
            .unwrap();
        {
            let _admission = ReceiptAdmission {
                receipts: receipts.clone(),
                handle: handle.clone(),
                receipt: entry.stop_receipt.clone(),
                committed: false,
            };
        }
        assert!(receipts.slots.lock().unwrap().is_empty());
        assert!(receipts.completed_json(&handle).unwrap().is_none());
        assert!(
            stop_with_lookup(&handle, &receipts, || Err("Start did not complete".into())).is_err()
        );
    }

    #[test]
    fn an_existing_registry_survives_a_lifecycle_lease_and_restoration() {
        let runtime = test_runtime();
        let desktop = Arc::new(DesktopRegistry::new());
        let holder = Mutex::new(Some(crate::MobileRuntime {
            files_dir: "unused-desktop-lease-test".into(),
            endpoint_path: "unused-desktop-lease-test/centeral-ipc.json".into(),
            runtime,
            desktop: desktop.clone(),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            mesh: Arc::new(crate::device_mesh::Registry::default()),
            provider: None,
            provider_account: None,
            swarm: None,
            request_shutdown: None,
            provider_generation: None,
        }));
        let leased = Mutex::new(None);
        let lease = crate::MobileLease::take_with_registry(&holder, &leased).unwrap();
        assert!(holder.lock().unwrap().is_none());
        assert!(Arc::ptr_eq(
            &desktop,
            &registry_from_holders(&holder, &leased).unwrap()
        ));
        drop(lease);
        assert!(holder.lock().unwrap().is_some());
        assert!(leased.lock().unwrap().is_none());
        assert!(Arc::ptr_eq(
            &desktop,
            &registry_from_holders(&holder, &leased).unwrap()
        ));
    }

    #[test]
    fn a_completed_start_failure_keeps_its_reason_in_the_stop_result() {
        let runtime = test_runtime();
        let remote_account = "cd".repeat(32);
        let entry = Entry::new(
            Owner {
                account_id: "ab".repeat(32),
                provider_generation: "opaque-provider-generation".into(),
                account_generation: 1,
                stream_id: "attempt-7".into(),
                stream_generation: 2,
            },
            remote_account.clone(),
            Target::Account {
                public_key: remote_account,
            },
            SelectedRoute::Direct,
            runtime.clone(),
        );
        entry.set_state("failed", Some("Desktop approval was declined".into()));
        entry.stop_result.send_replace(StopResult {
            joined: true,
            ..StopResult::default()
        });
        let stopped = runtime.block_on(entry.stop());
        assert!(stopped.joined);
        assert_eq!(
            stopped.error.as_deref(),
            Some("Desktop approval was declined")
        );
    }

    fn starting_control_entry() -> Entry {
        let remote_account = "cd".repeat(32);
        Entry::new(
            Owner {
                account_id: "ab".repeat(32),
                provider_generation: "pending-controller-provider".into(),
                account_generation: 7,
                stream_id: "surface-pause-before-attach".into(),
                stream_generation: 12,
            },
            remote_account.clone(),
            Target::Account {
                public_key: remote_account,
            },
            SelectedRoute::ProviderRelay,
            test_runtime(),
        )
    }

    #[test]
    fn initial_control_waits_for_async_controller_without_admission() {
        // Start has returned its retained Entry handle, but asynchronous controller
        // attachment is deliberately not advanced. Android Surface creation has
        // already queued ReleaseAll; both this pause and a premature resume must
        // prove non-admission instead of becoming a fatal JNI exception.
        let entry = starting_control_entry();
        for active in [false, true] {
            let response = control_entry(&entry, active)
                .expect("An admitted session still attaching its controller must not throw");
            let value: Value = serde_json::from_str(&response).unwrap();
            assert_eq!(value["queued"], false);
            assert!(value["error"].is_null());
            assert!(entry.controller.lock().unwrap().is_none());
            assert!(entry.admitted.load(Ordering::Acquire));
            assert_eq!(entry.stop_counter.load(Ordering::Acquire), 0);
        }
    }

    #[test]
    fn failed_attach_is_not_retryable_initial_nonadmission() {
        let entry = starting_control_entry();
        entry.set_state("failed", Some("Owned fixture attach failed".into()));
        for active in [false, true] {
            assert_eq!(
                control_entry(&entry, active).unwrap_err(),
                "Owned fixture attach failed"
            );
        }
        assert!(entry.controller.lock().unwrap().is_none());
    }

    #[test]
    fn stopped_control_is_not_retryable_initial_nonadmission() {
        let entry = starting_control_entry();
        entry.request_stop();
        assert!(control_entry(&entry, false).is_err());
        assert!(control_entry(&entry, true).is_err());
    }

    #[test]
    fn only_proven_input_nonadmission_is_retryable() {
        for (admission, queued, has_error) in [
            (InputAdmission::Accepted, true, false),
            (InputAdmission::NotReady, false, false),
            (
                InputAdmission::Closed("The route closed".into()),
                false,
                true,
            ),
        ] {
            let response: Value = serde_json::from_str(&input_admission_json(admission)).unwrap();
            assert_eq!(response["queued"], queued);
            assert_eq!(!response["error"].is_null(), has_error);
        }
    }

    #[test]
    fn a_joined_declined_session_does_not_block_provider_retirement() {
        let runtime = test_runtime();
        let remote_account = "cd".repeat(32);
        let entry = Arc::new(Entry::new(
            Owner {
                account_id: "ab".repeat(32),
                provider_generation: "opaque-provider-generation".into(),
                account_generation: 1,
                stream_id: "attempt-10".into(),
                stream_generation: 4,
            },
            remote_account.clone(),
            Target::Account {
                public_key: remote_account,
            },
            SelectedRoute::Direct,
            runtime.clone(),
        ));
        entry.set_state("failed", Some("Desktop approval was declined".into()));
        entry.stop_result.send_replace(StopResult {
            joined: true,
            ..StopResult::default()
        });
        let registry = DesktopRegistry::new();
        registry
            .entries
            .lock()
            .unwrap()
            .insert("ef".repeat(32), entry.clone());
        registry.stop_all(&runtime).unwrap();
        assert!(registry.entries.lock().unwrap().is_empty());
        assert_eq!(
            entry.terminal_error.lock().unwrap().as_deref(),
            Some("Desktop approval was declined")
        );
    }

    #[test]
    fn a_finished_panicked_worker_is_reported_without_a_shutdown_timeout() {
        let runtime = test_runtime();
        let remote_account = "cd".repeat(32);
        let entry = Entry::new(
            Owner {
                account_id: "ab".repeat(32),
                provider_generation: "opaque-provider-generation".into(),
                account_generation: 1,
                stream_id: "attempt-9".into(),
                stream_generation: 3,
            },
            remote_account.clone(),
            Target::Account {
                public_key: remote_account,
            },
            SelectedRoute::Direct,
            runtime.clone(),
        );
        runtime.block_on(async {
            let worker = tokio::spawn(async { panic!("owned test worker failure") });
            *entry.job.lock().await = Some(worker);
            tokio::time::timeout(Duration::from_secs(1), async {
                while !entry.job.lock().await.as_ref().unwrap().is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            for _ in 0..2 {
                let result = tokio::time::timeout(Duration::from_secs(1), entry.stop())
                    .await
                    .unwrap();
                assert!(!result.joined);
                assert_eq!(
                    result.error.as_deref(),
                    Some("Desktop worker ended without proving media cleanup")
                );
            }
            assert!(entry.job.lock().await.is_none());
        });
    }

    #[test]
    fn joined_media_still_reports_unconfirmed_input_release() {
        let report = ShutdownReport {
            joined: true,
            input_release: Some(InputReleaseReport {
                unreleased_keys: 1,
                unreleased_buttons: 2,
                ..InputReleaseReport::default()
            }),
            errors: vec![],
            ..ShutdownReport::default()
        };
        assert_eq!(
            cleanup_error(&report).as_deref(),
            Some("Input release remains unconfirmed: 1 keys, 2 buttons, 0 text events")
        );
    }

    #[test]
    fn joined_media_still_reports_pending_cleanup_without_release_errors() {
        let report = ShutdownReport {
            joined: true,
            cleanup_pending: true,
            ..ShutdownReport::default()
        };
        assert_eq!(
            cleanup_error(&report).as_deref(),
            Some("Desktop cleanup remains unconfirmed")
        );
    }

    #[test]
    fn pending_cleanup_survives_stop_and_registry_retirement() {
        let runtime = test_runtime();
        let receipts = Arc::new(StopReceipts::default());
        let registry = DesktopRegistry::with_receipts(receipts.clone());
        let handle = "56".repeat(32);
        let entry = completed_fixture(
            runtime.clone(),
            StopResult {
                joined: true,
                ..StopResult::default()
            },
        );
        *entry.cleanup_report.lock().unwrap() = Some(ShutdownReport {
            joined: true,
            cleanup_pending: true,
            ..ShutdownReport::default()
        });
        receipts
            .reserve(&handle, entry.stop_receipt.clone())
            .unwrap();
        registry
            .entries
            .lock()
            .unwrap()
            .insert(handle.clone(), entry);
        assert_eq!(
            registry.stop_all(&runtime).unwrap_err(),
            "Desktop cleanup remains unconfirmed"
        );
        assert!(registry.entries.lock().unwrap().is_empty());
        let receipt: Value =
            serde_json::from_str(&receipts.completed_json(&handle).unwrap().unwrap()).unwrap();
        assert_eq!(receipt["joined"], true);
        assert_eq!(receipt["cleanup_pending"], true);
        assert_eq!(receipt["error"], "Desktop cleanup remains unconfirmed");
        receipts.acknowledge(&handle).unwrap();
        assert!(receipts.completed_json(&handle).unwrap().is_none());
    }

    #[test]
    fn linked_and_external_devices_keep_distinct_provider_targets() {
        let local = "ab".repeat(32);
        let remote = "cd".repeat(32);
        let mut value = json!({"remote_account":local,"remote_device_id":"owned-device","attempt_id":"attempt-8"});
        let request = StartRequest::parse(&value.to_string()).unwrap();
        assert!(
            matches!(request.target(&local).unwrap(), Target::Device { device_id } if device_id == "owned-device")
        );
        value["remote_account"] = json!(remote);
        let request = StartRequest::parse(&value.to_string()).unwrap();
        assert!(
            matches!(request.target(&local).unwrap(), Target::AccountDevice { public_key, device_id } if public_key == remote && device_id == "owned-device")
        );
        value["remote_account"] = json!(local);
        value.as_object_mut().unwrap().remove("remote_device_id");
        assert!(
            StartRequest::parse(&value.to_string())
                .unwrap()
                .target(&local)
                .is_err()
        );
    }

    #[test]
    fn start_accepts_only_account_selection_and_non_authoritative_attempt_id() {
        let account = "ab".repeat(32);
        let request =
            json!({"remote_account":account,"attempt_id":"attempt-7","want_control":true});
        let parsed = StartRequest::parse(&request.to_string()).unwrap();
        assert_eq!(parsed.attempt_id, "attempt-7");
        for forbidden in ["sdp", "peer_routes", "app_id"] {
            let mut value = request.clone();
            value[forbidden] = json!("ignored is not accepted");
            assert!(StartRequest::parse(&value.to_string()).is_err());
        }
    }

    #[test]
    fn desktop_route_choice_is_explicit_and_bounded() {
        let mut value = json!({"remote_account":"ab".repeat(32),"attempt_id":"route-1"});
        assert_eq!(
            StartRequest::parse(&value.to_string()).unwrap().route,
            SelectedRoute::Direct
        );
        value["route"] = json!("provider_relay");
        assert_eq!(
            StartRequest::parse(&value.to_string()).unwrap().route,
            SelectedRoute::ProviderRelay
        );
        value["route"] = json!("direct");
        assert_eq!(
            StartRequest::parse(&value.to_string()).unwrap().route,
            SelectedRoute::Direct
        );
        for invalid in [json!("automatic"), json!("DIRECT"), json!(17), Value::Null] {
            value["route"] = invalid;
            assert!(StartRequest::parse(&value.to_string()).is_err());
        }
    }

    #[test]
    fn late_older_stop_publication_does_not_hide_a_newer_waiter_epoch() {
        let (requests, observed) = watch::channel(0);
        publish_stop_attempt(&requests, 2);
        publish_stop_attempt(&requests, 1);
        assert_eq!(*observed.borrow(), 2);
        publish_stop_attempt(&requests, 3);
        assert_eq!(*observed.borrow(), 3);
    }

    #[test]
    fn parameter_headers_are_normalized_without_touching_slice_payloads() {
        let bytes = [
            0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 4, 0, 0, 1, 0x65, 5, 6,
        ];
        let (sps, pps) = parameter_sets(&bytes).unwrap();
        assert_eq!(sps.unwrap(), [0, 0, 0, 1, 0x67, 1, 2]);
        assert_eq!(pps.unwrap(), [0, 0, 0, 1, 0x68, 3, 4]);
    }

    #[test]
    fn decoder_configuration_is_bounded_even_in_a_valid_sized_access_unit() {
        let mut bytes = vec![0, 0, 0, 1, 0x67];
        bytes.resize(MAX_PARAMETER_SET + 1, 1);
        assert!(parameter_sets(&bytes).is_err());
    }
}
