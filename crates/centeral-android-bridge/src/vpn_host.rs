//! Retains each approved Android incoming packet lane at the original Provider.
#![deny(unsafe_code)]

use centeral::service::android_exit_host::{
    AndroidExitCandidate, AndroidExitHostController, AndroidExitOffer, AndroidExitReview,
};
use centeral_sdk::{
    Client,
    protocol::{Event, SessionStatus},
    vpn::{ExitDestinationPolicy, ExitNetwork},
    vpn_packet_lane::{
        IncomingVpnPacketAdmission, IncomingVpnPacketApproval, IncomingVpnPacketBinding,
        MAX_WAIT_MS, VERSION, VpnPacketLane,
    },
};
use jni::{
    Env, EnvUnowned,
    objects::{JClass, JString},
    sys::jstring,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use super::{MobileRequest, vpn_packets::APP_ID};

type Result<T> = std::result::Result<T, String>;
const MAX_CONTROL_BYTES: usize = 8192;
const MAX_OPERATIONS: usize = 64;
const EVENT_LIMIT: u32 = 256;
const NEGOTIATION_LIMIT: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    account: String,
    provider_generation: String,
    account_generation: u64,
    operation: String,
}

fn parse<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T> {
    if raw.len() > MAX_CONTROL_BYTES {
        return Err("Exit host control exceeds limit".into());
    }
    serde_json::from_str(raw).map_err(|_| "Invalid typed exit host control".into())
}

impl Owner {
    fn validate(&self) -> Result<()> {
        let hex = |text: &str, len| {
            text.len() == len
                && text
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        if !hex(&self.account, 64)
            || !hex(&self.provider_generation, 64)
            || !hex(&self.operation, 32)
            || self.account_generation > i64::MAX as u64
        {
            return Err("Invalid exit host owner".into());
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", tag = "command", deny_unknown_fields)]
enum Command {
    OpenOffer {
        owner: Owner,
    },
    Advertise {
        owner: Owner,
        device: String,
        issued_at_unix_millis: u64,
        network_handle: u64,
        network_revision: u64,
        #[serde(default)]
        system_dns: Option<std::net::Ipv4Addr>,
    },
    Candidates {
        owner: Owner,
    },
    CandidateCurrent {
        owner: Owner,
        candidate: String,
    },
    Review {
        owner: Owner,
        candidate: String,
        network: ExitNetwork,
        expires_at_unix_seconds: u64,
    },
    Confirm {
        owner: Owner,
    },
    Query {
        owner: Owner,
    },
    Negotiate {
        owner: Owner,
    },
    Close {
        owner: Owner,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Selection {
    candidate: String,
    network: ExitNetwork,
    expires_at_unix_seconds: u64,
}

struct Entry {
    owner: Owner,
    session_id: String,
    selection: Selection,
    closing: AtomicBool,
    original: Mutex<Original>,
}

struct Original {
    context: MobileRequest,
    controller: AndroidExitHostController,
    review: AndroidExitReview,
    configured_at: Option<Instant>,
    event_cursor: u64,
    worker_claimed: bool,
    worker_finished: bool,
    admission: Option<IncomingVpnPacketAdmission>,
    binding: Option<IncomingVpnPacketBinding>,
    lane: Option<VpnPacketLane>,
    attach_attempted: bool,
    attach_acknowledged: bool,
    lane_closed: bool,
    withdrawn: bool,
    failure: Option<String>,
    close_failure: Option<String>,
    withdrawal_failure: Option<String>,
}

struct OfferOwner {
    context: MobileRequest,
    controller: AndroidExitHostController,
    stopping: AtomicBool,
    accepting: AtomicBool,
    publication: Mutex<()>,
    token: OnceLock<PublishedOffer>,
}

struct PublishedOffer {
    device: String,
    original: AndroidExitOffer,
}

impl OfferOwner {
    fn available(&self) -> bool {
        !self.stopping.load(Ordering::Acquire)
            && !*self.context.shutdown.borrow()
            && self.context.shutdown.has_changed().is_ok()
    }

    fn fence(&self) {
        self.stopping.store(true, Ordering::Release);
        if let Some(offer) = self.token.get() {
            offer.original.fence();
        }
    }

    fn advertise(
        &self,
        owner: &Owner,
        device: String,
        issued: u64,
        handle: u64,
        revision: u64,
        system_dns: Option<std::net::Ipv4Addr>,
    ) -> Result<Value> {
        let _publication = self
            .publication
            .lock()
            .map_err(|_| "Original exit offer publication unavailable")?;
        if !self.available() {
            return Err("Original exit offer stopped".into());
        }
        if self.token.get().is_none() {
            let original = self.context.runtime.block_on(self.controller.begin_offer(
                &owner.account,
                &device,
                handle,
                revision,
                system_dns,
            ))?;
            if !self.available() {
                return Err("Original exit offer stopped while preparing".into());
            }
            self.token
                .set(PublishedOffer {
                    device: device.clone(),
                    original,
                })
                .map_err(|_| "Original exit offer changed")?;
        }
        let retained = self.token.get().ok_or("Original exit offer token absent")?;
        // Fence either sees the installed token or causes this check to fence it.
        if !self.available() {
            retained.original.fence();
            return Err("Original exit offer stopped while installing".into());
        }
        if retained.device != device
            || !retained
                .original
                .matches_network_and_dns(handle, revision, system_dns)
        {
            return Err("Original exit offer device, Network or DNS endpoint changed".into());
        }
        self.context
            .runtime
            .block_on(self.controller.publish_offer(&retained.original, issued))?;
        if !self.available() {
            return Err("Original exit offer stopped during publication".into());
        }
        self.accepting.store(true, Ordering::Release);
        Ok(json!({"owner":owner, "advertised":true}))
    }
}

#[derive(Default)]
struct Operations {
    offers: BTreeMap<Owner, Arc<OfferOwner>>,
    active: BTreeMap<Owner, Arc<Entry>>,
    retired: BTreeMap<Owner, Value>,
    candidates: BTreeMap<Owner, BTreeMap<String, AndroidExitCandidate>>,
}

fn operations() -> &'static Mutex<Operations> {
    static OPERATIONS: OnceLock<Mutex<Operations>> = OnceLock::new();
    OPERATIONS.get_or_init(|| Mutex::new(Operations::default()))
}

fn exact(owner: &Owner) -> Result<Arc<Entry>> {
    owner.validate()?;
    operations()
        .lock()
        .map_err(|_| "Exit host ownership unavailable")?
        .active
        .get(owner)
        .cloned()
        .ok_or("Original exit host operation is absent".into())
}

impl Entry {
    fn available(&self, original: &Original) -> Result<()> {
        if self.closing.load(Ordering::Acquire)
            || *original.context.shutdown.borrow()
            || original.context.shutdown.has_changed().is_err()
        {
            return Err("Original exit host operation is stopping".into());
        }
        Ok(())
    }

    fn status(&self, original: &Original) -> Value {
        json!({"owner":self.owner, "reviewed":true, "review_current":false, "approval":original.review.approval(), "admission":original.admission, "binding":original.binding,
            "bound":original.lane.is_some(), "configured":original.configured_at.is_some(), "stopping":self.closing.load(Ordering::Acquire),
            "worker_finished":!original.worker_claimed || original.worker_finished,
            "lane_closed":original.lane_closed, "withdrawn":original.withdrawn,
            "failure":original.withdrawal_failure.as_ref().or(original.close_failure.as_ref()).or(original.failure.as_ref())})
    }

    fn review_status(&self, original: &Original) -> Result<Value> {
        let mut status = self.status(original);
        status["review_current"] = (self.available(original).is_ok()
            && original
                .context
                .runtime
                .block_on(original.controller.review_current(&original.review))?)
        .into();
        Ok(status)
    }

    fn confirm(&self) -> Result<Value> {
        let mut original = self
            .original
            .lock()
            .map_err(|_| "Original exit host state unavailable")?;
        self.available(&original)?;
        if original.admission.is_none() {
            let review = &original.review;
            let admission = original
                .context
                .runtime
                .block_on(original.controller.confirm_review(review))?;
            let matches_review =
                admission.validate().is_ok() && &admission.approval == review.approval();
            original.admission = Some(admission);
            if !matches_review {
                self.closing.store(true, Ordering::Release);
                return Err("Provider returned a different original exit approval".into());
            }
        }
        self.available(&original)?;
        Ok(self.status(&original))
    }

    fn negotiate(&self) -> Result<Value> {
        let mut original = self
            .original
            .lock()
            .map_err(|_| "Original exit host state unavailable")?;
        self.available(&original)?;
        if original.lane.is_some() {
            return Ok(self.status(&original));
        }
        let result = self.advance_negotiation(&mut original);
        if let Err(error) = &result {
            original.failure = Some(error.clone());
            self.closing.store(true, Ordering::Release);
        }
        result?;
        self.available(&original)?;
        Ok(self.status(&original))
    }

    fn advance_negotiation(&self, original: &mut Original) -> Result<()> {
        let admission = original
            .admission
            .clone()
            .ok_or("Original exit host must be confirmed first")?;
        let runtime = original.context.runtime.clone();
        let review = &original.review;
        let controller = &original.controller;
        let session = &admission.approval.session_id;
        let Some(started) = original.configured_at else {
            let (configured, before_configured) =
                runtime.block_on(controller.configured(review, &admission))?;
            self.available(original)?;
            runtime.block_on(controller.send_reviewed_control(review, &admission, &configured))?;
            original.event_cursor = before_configured;
            original.configured_at = Some(Instant::now());
            return Ok(());
        };
        if started.elapsed() >= NEGOTIATION_LIMIT {
            return Err("Original exit peer did not complete negotiation".into());
        }
        let client = Client::from_pinned_endpoint(APP_ID, original.context.endpoint.clone())
            .map_err(|e| e.to_string())?;
        let events = runtime
            .block_on(client.poll_events(original.event_cursor, EVENT_LIMIT))
            .map_err(|e| e.to_string())?;
        for event in events {
            self.available(original)?;
            if event.sequence <= original.event_cursor {
                return Err("Original exit event cursor did not advance".into());
            }
            original.event_cursor = event.sequence;
            match event.event {
                Event::SessionChanged(record)
                    if &record.id == session
                        && matches!(
                            record.status,
                            SessionStatus::Closed | SessionStatus::Rejected
                        ) =>
                {
                    return Err("Original exit session ended during negotiation".into());
                }
                Event::SessionDatagram {
                    session_id,
                    payload,
                } if &session_id == session && ready_candidate(&payload) => {
                    let (established, handshake_nonce, access) =
                        runtime.block_on(controller.established(review, &admission, &payload))?;
                    if access != ExitDestinationPolicy::InternetOnly
                        || event.sequence > i64::MAX as u64
                    {
                        return Err(
                            "Original Established binding exceeds Android exit scope".into()
                        );
                    }
                    let binding = IncomingVpnPacketBinding {
                        version: VERSION,
                        admission,
                        handshake_nonce,
                        access,
                        after_sequence: event.sequence,
                    };
                    binding.validate().map_err(|error| error.to_string())?;
                    self.available(original)?;
                    runtime.block_on(controller.send_reviewed_control(
                        review,
                        &binding.admission,
                        &established,
                    ))?;
                    self.available(original)?;
                    original.attach_attempted = true;
                    original.binding = Some(binding.clone());
                    original.lane = Some(
                        runtime
                            .block_on(VpnPacketLane::connect_incoming(
                                original.context.endpoint.clone(),
                                APP_ID.into(),
                                binding,
                            ))
                            .map_err(|error| error.to_string())?,
                    );
                    original.attach_acknowledged = true;
                    // Stop at the exact Ready record; the binary lane owns all later records.
                    return Ok(());
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn exchange(&self, packets: Vec<Vec<u8>>) -> Result<Vec<Vec<u8>>> {
        let mut original = self
            .original
            .lock()
            .map_err(|_| "Original exit host state unavailable")?;
        self.available(&original)?;
        let runtime = original.context.runtime.clone();
        let wait = if packets.is_empty() { MAX_WAIT_MS } else { 0 };
        let lane = original
            .lane
            .as_mut()
            .ok_or("Original exit host lane is not attached")?;
        let result = runtime
            .block_on(lane.exchange(packets, wait))
            .map_err(|error| error.to_string());
        if let Err(error) = &result {
            original.failure = Some(error.clone());
            self.closing.store(true, Ordering::Release);
        }
        self.available(&original)?;
        result
    }

    fn close(&self) -> Result<Value> {
        self.closing.store(true, Ordering::Release);
        let mut original = self
            .original
            .lock()
            .map_err(|_| "Original exit host state unavailable")?;
        if original.worker_claimed && !original.worker_finished {
            return Err("Original exit socket worker still owes its close receipt".into());
        }
        if let Some(mut lane) = original.lane.take() {
            match original.context.runtime.block_on(lane.close()) {
                Ok(()) => original.lane_closed = true,
                Err(error) => original.close_failure = Some(error.to_string()),
            }
        } else if !original.attach_attempted {
            original.lane_closed = true;
        } else if !original.lane_closed && original.close_failure.is_none() {
            original.close_failure =
                Some("Original binary lane close could not be acknowledged".into());
        }
        if !original.withdrawn {
            if let Some(admission) = &original.admission {
                let review = &original.review;
                let result = original
                    .context
                    .runtime
                    .block_on(original.controller.withdraw(review, admission));
                if let Err(error) = result {
                    original.withdrawal_failure = Some(error.clone());
                    return Err(error);
                }
            }
            original.withdrawal_failure = None;
            original.withdrawn = true;
        }
        let mut status = self.status(&original);
        if !original.lane_closed {
            let admission = original
                .admission
                .as_ref()
                .ok_or("Missing original lane admission")?;
            use centeral::service::android_exit_host::IncomingLaneRetirement;
            match original
                .controller
                .original_lane_retired(&original.review, admission)?
            {
                IncomingLaneRetirement::HandlerExited => status["lane_retired"] = true.into(),
                IncomingLaneRetirement::NeverAdmitted if !original.attach_acknowledged => {
                    status["lane_never_admitted_after_withdrawal"] = true.into();
                }
                _ => return Ok(status), // Hold the owner until its original admitted reader ends.
            }
        }
        let mut entries = operations()
            .lock()
            .map_err(|_| "Exit host ownership unavailable")?;
        status["offer_closed"] = (!entries.offers.contains_key(&self.owner)).into();
        if entries
            .active
            .get(&self.owner)
            .is_some_and(|entry| std::ptr::eq(entry.as_ref(), self))
        {
            entries.active.remove(&self.owner);
            entries.retired.insert(self.owner.clone(), status.clone());
        }
        Ok(status)
    }
}

/// One typed Rust socket worker takes this capability. Its packet bytes never cross JNI.
pub(super) struct OriginalExitLane {
    entry: Arc<Entry>,
    binding: IncomingVpnPacketBinding,
}

impl OriginalExitLane {
    pub(super) fn binding(&self) -> &IncomingVpnPacketBinding {
        &self.binding
    }

    /// Snapshot the protected endpoints of the same original Provider. The socket
    /// worker denies a destination when this proof is unavailable or has changed.
    pub(super) fn protected_ipv4(&self) -> Result<BTreeSet<Ipv4Addr>> {
        let original = self
            .entry
            .original
            .lock()
            .map_err(|_| "Original exit host state unavailable")?;
        self.entry.available(&original)?;
        let protected = original.controller.protected_ipv4()?;
        self.entry.available(&original)?;
        Ok(protected)
    }

    pub(super) fn exchange(&mut self, packets: Vec<Vec<u8>>) -> Result<Vec<Vec<u8>>> {
        self.entry.exchange(packets)
    }

    pub(super) fn request_stop(&self) {
        self.entry.closing.store(true, Ordering::Release);
    }

    /// Call only after the same worker has closed and drained its original sockets.
    /// Keep this capability for cleanup retries when a socket close is uncertain.
    pub(super) fn finish(&mut self) -> Result<()> {
        self.request_stop();
        self.entry
            .original
            .lock()
            .map_err(|_| "Original exit host state unavailable")?
            .worker_finished = true;
        Ok(())
    }
}

impl Drop for OriginalExitLane {
    fn drop(&mut self) {
        self.request_stop();
    }
}

pub(super) fn claim_lane(raw_owner: &str) -> Result<OriginalExitLane> {
    let owner = parse(raw_owner)?;
    let entry = exact(&owner)?;
    let binding = {
        let mut original = entry
            .original
            .lock()
            .map_err(|_| "Original exit host state unavailable")?;
        entry.available(&original)?;
        if original.worker_claimed || original.lane.is_none() {
            return Err("Original exit host lane absent or already claimed".into());
        }
        let binding = original
            .binding
            .clone()
            .ok_or("Original exit host binding absent")?;
        original.worker_claimed = true;
        binding
    };
    Ok(OriginalExitLane { entry, binding })
}

// This filter merely selects a poll record for validation by the original Provider.
// The Provider decodes the entire control and matches the scope and nonce.
fn ready_candidate(payload: &[u8]) -> bool {
    payload
        .strip_prefix(b"CVPC\x01")
        .filter(|bytes| bytes.len() <= 2048)
        .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
        .is_some_and(|control| control.get("kind").and_then(Value::as_str) == Some("ready"))
}

fn original_context(
    provider: &mut super::MobileRuntime,
    owner: &Owner,
) -> Result<(MobileRequest, AndroidExitHostController)> {
    let context = provider
        .request_context_for_account(&owner.account)?
        .ok_or("Exit host account changed")?;
    if context.provider_generation != owner.provider_generation
        || *context.shutdown.borrow()
        || context.shutdown.has_changed().is_err()
    {
        return Err("Original exit host Provider changed or stopped".into());
    }
    let controller = provider
        .provider
        .as_ref()
        .ok_or("Centeral Provider is unavailable")?
        .android_exit_host_controller()?;
    Ok((context, controller))
}

fn open_offer(owner: Owner) -> Result<Value> {
    owner.validate()?;
    let mut mobile = super::mobile()
        .lock()
        .map_err(|_| "Mobile Provider unavailable")?;
    let (context, controller) = original_context(
        mobile.as_mut().ok_or("Centeral Provider is unavailable")?,
        &owner,
    )?;
    let mut entries = operations()
        .lock()
        .map_err(|_| "Exit host ownership unavailable")?;
    entries
        .retired
        .retain(|previous, _| previous.provider_generation == owner.provider_generation);
    if entries.retired.contains_key(&owner) {
        return Err("Original exit offer is retired".into());
    }
    let offer = if let Some(offer) = entries.offers.get(&owner) {
        offer.clone()
    } else {
        // Never replace an original whose publication or grant is settling.
        if !entries.offers.is_empty()
            || !entries.active.is_empty()
            || entries.retired.len() >= MAX_OPERATIONS
        {
            return Err(
                "Previous exit offer still owns publication or capacity is exhausted".into(),
            );
        }
        let offer = Arc::new(OfferOwner {
            context,
            controller,
            stopping: AtomicBool::new(false),
            accepting: AtomicBool::new(false),
            publication: Mutex::new(()),
            token: OnceLock::new(),
        });
        entries.offers.insert(owner.clone(), offer.clone());
        offer
    };
    drop(entries);
    drop(mobile);
    if !offer.available() {
        return Err("Original exit offer stopped".into());
    }
    let protected = offer.controller.protected_ipv4()?;
    if !offer.available() {
        return Err("Original exit offer stopped".into());
    }
    Ok(json!({"owner":owner, "offer_open":true, "protected_ipv4":protected}))
}

fn advertise(
    owner: Owner,
    device: String,
    issued: u64,
    handle: u64,
    revision: u64,
    system_dns: Option<std::net::Ipv4Addr>,
) -> Result<Value> {
    owner.validate()?;
    if device.len() != 64
        || !device
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || issued == 0
        || handle == 0
        || revision == 0
    {
        return Err("Invalid original exit device or Network".into());
    }
    let offer = operations()
        .lock()
        .map_err(|_| "Exit host ownership unavailable")?
        .offers
        .get(&owner)
        .cloned()
        .ok_or("Original exit offer is absent")?;
    offer.advertise(&owner, device, issued, handle, revision, system_dns)
}

fn accepting(entries: &Operations, owner: &Owner) -> bool {
    entries
        .offers
        .get(owner)
        .is_some_and(|offer| offer.available() && offer.accepting.load(Ordering::Acquire))
}

fn candidates(owner: Owner) -> Result<Value> {
    owner.validate()?;
    let (context, controller) = {
        let mut mobile = super::mobile()
            .lock()
            .map_err(|_| "Mobile Provider unavailable")?;
        original_context(
            mobile.as_mut().ok_or("Centeral Provider is unavailable")?,
            &owner,
        )?
    };
    if !accepting(
        &*operations()
            .lock()
            .map_err(|_| "Exit host ownership unavailable")?,
        &owner,
    ) {
        return Err("Original exit offer is not accepting".into());
    }
    let mut rows = BTreeMap::new();
    let mut display = Vec::new();
    for item in context.runtime.block_on(controller.candidates())? {
        if item.local_account() != owner.account {
            return Err("Original exit candidate account changed".into());
        }
        if rows.len() >= MAX_OPERATIONS {
            return Err("Original exit candidate capacity reached".into());
        }
        let token = hex::encode(rand::random::<[u8; 16]>());
        display.push(
            json!({"candidate":token, "local_account":item.local_account(), "peer":item.peer(),
                "system_dns":item.uses_android_system_dns()}),
        );
        if rows.insert(token, item).is_some() {
            return Err("Duplicate exit candidate token".into());
        }
    }
    // Reconcile original Provider before publishing the snapshot after the async call.
    let mut mobile = super::mobile()
        .lock()
        .map_err(|_| "Mobile Provider unavailable")?;
    original_context(
        mobile.as_mut().ok_or("Centeral Provider is unavailable")?,
        &owner,
    )?;
    let mut entries = operations()
        .lock()
        .map_err(|_| "Exit host ownership unavailable")?;
    if !accepting(&entries, &owner)
        || entries.active.contains_key(&owner)
        || entries.retired.contains_key(&owner)
    {
        return Err("Original exit operation already reviewed or retired".into());
    }
    entries
        .retired
        .retain(|previous, _| previous.provider_generation == owner.provider_generation);
    if entries.active.len() + entries.retired.len() >= MAX_OPERATIONS {
        return Err("Exit host operation capacity reached".into());
    }
    // An account/Provider UI supplies only its latest pending snapshot. Active
    // review capabilities and other original operations are independent.
    entries.candidates.retain(|previous, _| {
        previous.provider_generation == owner.provider_generation
            && previous.account != owner.account
    });
    if entries.candidates.len() >= MAX_OPERATIONS {
        return Err("Exit host review snapshot capacity reached".into());
    }
    entries.candidates.insert(owner.clone(), rows);
    Ok(json!({"owner":owner, "candidates":display}))
}

fn candidate_current(owner: Owner, token: String) -> Result<Value> {
    owner.validate()?;
    let (context, controller, candidate) = {
        let mut mobile = super::mobile()
            .lock()
            .map_err(|_| "Mobile Provider unavailable")?;
        let (context, controller) = original_context(
            mobile.as_mut().ok_or("Centeral Provider is unavailable")?,
            &owner,
        )?;
        let entries = operations()
            .lock()
            .map_err(|_| "Exit host ownership unavailable")?;
        let candidate = entries
            .candidates
            .get(&owner)
            .and_then(|rows| rows.get(&token))
            .filter(|_| accepting(&entries, &owner))
            .cloned();
        let Some(candidate) = candidate else {
            return Ok(json!({"owner":owner, "candidate_current":false}));
        };
        (context, controller, candidate)
    };
    let current = context
        .runtime
        .block_on(controller.candidate_current(&candidate))?;
    Ok(json!({"owner":owner, "candidate_current":current}))
}

fn prepare_review(owner: Owner, selection: Selection) -> Result<Value> {
    owner.validate()?;
    if selection.network.ipv6.is_some() {
        return Err("Android exit host supports IPv4 only".into());
    }
    let (context, controller, candidate) = {
        let mut mobile = super::mobile()
            .lock()
            .map_err(|_| "Mobile Provider unavailable")?;
        let (context, controller) = original_context(
            mobile.as_mut().ok_or("Centeral Provider is unavailable")?,
            &owner,
        )?;
        let entries = operations()
            .lock()
            .map_err(|_| "Exit host ownership unavailable")?;
        if !accepting(&entries, &owner) {
            return Err("Original exit offer is not accepting".into());
        }
        if let Some(entry) = entries.active.get(&owner).cloned() {
            drop(entries);
            drop(mobile);
            if entry.selection != selection {
                return Err("Original exit host selection changed".into());
            }
            let original = entry
                .original
                .lock()
                .map_err(|_| "Original exit host state unavailable")?;
            entry.available(&original)?;
            return entry.review_status(&original);
        }
        let candidate = entries
            .candidates
            .get(&owner)
            .and_then(|rows| rows.get(&selection.candidate))
            .cloned()
            .ok_or("Original exit candidate changed")?;
        (context, controller, candidate)
    };
    let review = context.runtime.block_on(controller.review_candidate(
        &candidate,
        selection.network.clone(),
        selection.expires_at_unix_seconds,
    ))?;
    let approval: &IncomingVpnPacketApproval = review.approval();
    if approval.account_public_key != owner.account
        || approval.peer != *candidate.peer()
        || approval.network != selection.network
        || approval.grant.expires_at_unix_seconds != selection.expires_at_unix_seconds
        || approval.grant.destination_policy != ExitDestinationPolicy::InternetOnly
    {
        return Err("Provider returned a different original exit review".into());
    }
    let session_id = approval.session_id.clone();
    // MobileLease takes the same slot before Stop. Only the visible retained
    // operation can Confirm. No grant was created while Review awaited.
    let mut mobile = super::mobile()
        .lock()
        .map_err(|_| "Mobile Provider unavailable")?;
    original_context(
        mobile.as_mut().ok_or("Centeral Provider is unavailable")?,
        &owner,
    )?;
    let mut entries = operations()
        .lock()
        .map_err(|_| "Exit host ownership unavailable")?;
    if !accepting(&entries, &owner)
        || entries.retired.contains_key(&owner)
        || entries.active.contains_key(&owner)
        || !entries
            .candidates
            .get(&owner)
            .is_some_and(|rows| rows.contains_key(&selection.candidate))
    {
        return Err("Original exit review changed while preparing".into());
    }
    entries
        .retired
        .retain(|previous, _| previous.provider_generation == owner.provider_generation);
    if entries.active.len() + entries.retired.len() >= MAX_OPERATIONS {
        return Err("Exit host operation capacity reached".into());
    }
    if entries
        .active
        .values()
        .any(|entry| entry.session_id == session_id)
    {
        return Err("Original exit host session already has an owner".into());
    }
    let system_dns_review = if approval.network.uses_android_system_dns() {
        let offer = entries
            .offers
            .get(&owner)
            .cloned()
            .ok_or("Original exit offer absent")?;
        Some((offer, review.clone()))
    } else {
        None
    };
    let entry = Arc::new(Entry {
        owner: owner.clone(),
        session_id,
        selection,
        closing: AtomicBool::new(false),
        original: Mutex::new(Original {
            context,
            controller,
            review,
            configured_at: None,
            event_cursor: 0,
            worker_claimed: false,
            worker_finished: false,
            admission: None,
            binding: None,
            lane: None,
            attach_attempted: false,
            attach_acknowledged: false,
            lane_closed: false,
            withdrawn: false,
            failure: None,
            close_failure: None,
            withdrawal_failure: None,
        }),
    });
    entries.candidates.remove(&owner);
    entries.active.insert(owner, entry.clone());
    drop(entries);
    drop(mobile);
    if let Some((offer, review)) = system_dns_review {
        let published = offer
            .token
            .get()
            .ok_or("Original exit offer has no token")?;
        // The Provider rechecks the retained proof under its offer and retirement fences.
        // No mobile registry or Entry lock is held across this callback.
        offer
            .context
            .runtime
            .block_on(offer.controller.retain_system_dns_review(
                &review,
                &published.original,
                || {
                    if entry.closing.load(Ordering::Acquire) || !offer.available() {
                        return Err("Original exit host operation is stopping".into());
                    }
                    Ok(())
                },
            ))?;
    }
    let original = entry
        .original
        .lock()
        .map_err(|_| "Original exit host state unavailable")?;
    entry.available(&original)?;
    entry.review_status(&original)
}

// Registry ownership proves no worker or lane was created for an absent entry.
// Retaining its receipt also prevents an in-flight candidate/review from publishing
// after the exact original receives Stop.
fn fence_unstarted(entries: &mut Operations, owner: Owner) -> Result<Value> {
    entries.candidates.remove(&owner);
    let reserved_other = usize::from(entries.offers.keys().any(|pending| {
        pending != &owner
            && !entries.active.contains_key(pending)
            && !entries.retired.contains_key(pending)
    }));
    if entries.active.len() + entries.retired.len() + reserved_other >= MAX_OPERATIONS {
        return Err("Exit host operation capacity reached".into());
    }
    let status = json!({"owner":owner, "reviewed":false, "review_current":false,
        "admission":null, "binding":null, "bound":false, "stopping":true,
        "worker_finished":true, "lane_closed":true, "withdrawn":true, "offer_closed":!entries.offers.contains_key(&owner), "failure":null});
    entries.retired.insert(owner, status.clone());
    Ok(status)
}

/// Stop only the original operation. There is no Provider, packet or socket wait
/// here. The original close still owns the worker receipt and lane withdrawal.
pub(super) fn fence_operation(raw_owner: &str) -> Result<()> {
    let owner: Owner = parse(raw_owner)?;
    owner.validate()?;
    fence_owner(&owner)
}

fn fence_owner(owner: &Owner) -> Result<()> {
    let mut entries = operations()
        .lock()
        .map_err(|_| "Exit host ownership unavailable")?;
    if let Some(offer) = entries.offers.get(owner) {
        offer.fence();
    }
    if let Some(entry) = entries.active.get(owner) {
        entry.closing.store(true, Ordering::Release);
    } else if !entries.retired.contains_key(owner) {
        fence_unstarted(&mut entries, owner.clone())?;
    }
    Ok(())
}

fn settle_offer(owner: &Owner) -> Result<()> {
    let offer = operations()
        .lock()
        .map_err(|_| "Exit host ownership unavailable")?
        .offers
        .get(owner)
        .cloned();
    let Some(offer) = offer else {
        return Ok(());
    };
    offer.fence();
    let _publication = offer
        .publication
        .try_lock()
        .map_err(|_| "Original exit publication is still settling")?;
    let mut entries = operations()
        .lock()
        .map_err(|_| "Exit host ownership unavailable")?;
    if entries
        .offers
        .get(owner)
        .is_some_and(|existing| Arc::ptr_eq(existing, &offer))
    {
        entries.offers.remove(owner);
    }
    if let Some(receipt) = entries.retired.get_mut(owner) {
        receipt["offer_closed"] = true.into();
    }
    Ok(())
}

fn query_or_close(owner: Owner, close: bool) -> Result<Value> {
    owner.validate()?;
    if close {
        fence_owner(&owner)?;
        settle_offer(&owner)?;
    }
    let entry = {
        let mut entries = operations()
            .lock()
            .map_err(|_| "Exit host ownership unavailable")?;
        if let Some(status) = entries.retired.get(&owner) {
            return Ok(status.clone());
        }
        if let Some(entry) = entries.active.get(&owner) {
            entry.clone()
        } else if close {
            return fence_unstarted(&mut entries, owner);
        } else {
            return Err("Original exit host operation is absent".into());
        }
    };
    if close {
        return entry.close();
    }
    let original = entry
        .original
        .lock()
        .map_err(|_| "Original exit host state unavailable")?;
    entry.review_status(&original)
}

pub(super) fn request_stop_all() {
    // Drop may run on an entered executor; it may only fence new calls here.
    if let Ok(entries) = operations().lock() {
        for offer in entries.offers.values() {
            offer.fence();
        }
        for entry in entries.active.values() {
            entry.closing.store(true, Ordering::Release);
        }
    }
}

pub(super) fn stop_all() -> Result<()> {
    request_stop_all();
    let offers: Vec<_> = operations()
        .lock()
        .map_err(|_| "Exit host ownership unavailable")?
        .offers
        .keys()
        .cloned()
        .collect();
    let mut errors = Vec::new();
    for owner in offers {
        if let Err(error) = fence_owner(&owner).and_then(|()| settle_offer(&owner)) {
            errors.push(error);
        }
    }
    let active: Vec<_> = operations()
        .lock()
        .map_err(|_| "Exit host ownership unavailable")?
        .active
        .values()
        .cloned()
        .collect();
    for entry in &active {
        entry.closing.store(true, Ordering::Release);
    }
    for entry in active {
        if let Err(error) = entry.close() {
            errors.push(error);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn dispatch(command: Command) -> Result<Value> {
    match command {
        Command::OpenOffer { owner } => open_offer(owner),
        Command::Advertise {
            owner,
            device,
            issued_at_unix_millis,
            network_handle,
            network_revision,
            system_dns,
        } => advertise(
            owner,
            device,
            issued_at_unix_millis,
            network_handle,
            network_revision,
            system_dns,
        ),
        Command::Candidates { owner } => candidates(owner),
        Command::CandidateCurrent { owner, candidate } => candidate_current(owner, candidate),
        Command::Review {
            owner,
            candidate,
            network,
            expires_at_unix_seconds,
        } => prepare_review(
            owner,
            Selection {
                candidate,
                network,
                expires_at_unix_seconds,
            },
        ),
        Command::Confirm { owner } => exact(&owner)?.confirm(),
        Command::Query { owner } => query_or_close(owner, false),
        Command::Negotiate { owner } => exact(&owner)?.negotiate(),
        Command::Close { owner } => query_or_close(owner, true),
    }
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required JNI export; implementation uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeVpnHostControl<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    raw: JString<'a>,
) -> jstring {
    super::jni_entry(&mut env, |env: &mut Env<'a>| {
        let result = super::rust_string(env, &raw)
            .and_then(|raw| dispatch(parse(&raw)?))
            .map(|value| value.to_string());
        super::java_string(env, result)
    })
}
