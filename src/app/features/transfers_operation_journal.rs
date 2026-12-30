//! Durable admission intents for the desktop file sender. No Provider RPCs live here.
//!
//! The caller must retain the existing exclusive transfer-history owner lock for
//! this journal's entire lifetime. Every mutation below joins its blocking job.
use super::{APP_ID, history_storage};
use centeral_sdk::{
    file_transfer::{PROTOCOL, TransferOffer},
    protocol::{SessionOperationId, SessionRecord, SessionTransport, Target},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const LANES: usize = 4;
const MAX_STATE_BYTES: usize = 128 * 1024;
const VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub account_id: String,
    pub device_id: String,
    /// Hash of the pinned endpoint generation, never its bearer credential.
    pub endpoint_marker: String,
}
impl Scope {
    fn validate(&self) -> Result<(), String> {
        if lower_hex(&self.account_id, 64)
            && lower_hex(&self.device_id, 64)
            && lower_hex(&self.endpoint_marker, 64)
        {
            Ok(())
        } else {
            Err("Invalid file-operation owner binding".into())
        }
    }
    fn same_owner(&self, other: &Self) -> bool {
        self.account_id == other.account_id && self.device_id == other.device_id
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Handle {
    pub lane: usize,
    pub operation: SessionOperationId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intent {
    pub handle: Handle,
    pub transfer_id: String,
    pub target: Target,
    pub metadata: BTreeMap<String, String>,
    pub origin: Scope,
    /// Recorded before it is trusted by the driver. The driver must validate all
    /// immutable fields against this intent before using the response.
    pub observed: Option<SessionRecord>,
    pub verified_scope: Option<Scope>,
    pub closing: bool,
    /// First durably recorded retirement dispatch intent. A later generation may
    /// not manufacture this evidence merely because Get returned None.
    pub retire_intent: Option<Scope>,
}
impl Intent {
    pub fn matches_session(&self, session: &SessionRecord) -> bool {
        !session.id.is_empty()
            && session.owner_app == APP_ID
            && session.target == self.target
            && session.protocol == PROTOCOL
            && session.transport == SessionTransport::ReliableStream
            && session.metadata == self.metadata
            && self
                .observed
                .as_ref()
                .is_none_or(|observed| same_session_identity(observed, session))
    }
    pub fn permits_scope(&self, scope: &Scope) -> bool {
        self.origin.same_owner(scope)
            && (self.origin.endpoint_marker == scope.endpoint_marker
                || self.verified_scope.as_ref() == Some(scope))
    }
    fn validate(&self, lane: usize, namespace: &str, owner: &OwnerBinding) -> Result<(), String> {
        self.origin.validate()?;
        if self.handle.lane != lane
            || self.handle.operation.namespace != namespace
            || !self.handle.operation.is_valid()
            || !owner.matches(&self.origin)
        {
            return Err("File-operation intent has an inconsistent owner or lane".into());
        }
        validate_request(&self.transfer_id, &self.target, &self.metadata)?;
        for scope in [self.verified_scope.as_ref(), self.retire_intent.as_ref()]
            .into_iter()
            .flatten()
        {
            scope.validate()?;
            if !scope.same_owner(&self.origin) {
                return Err("File-operation evidence changed account or device".into());
            }
        }
        if self.retire_intent.is_some() && !self.closing {
            return Err("Retirement intent is missing its close-admission decision".into());
        }
        if self.verified_scope.is_some()
            && !self
                .observed
                .as_ref()
                .is_some_and(|record| self.matches_session(record))
        {
            return Err(
                "Provider continuity evidence is missing its immutable session receipt".into(),
            );
        }
        Ok(())
    }
    fn same_request(&self, other: &Self) -> bool {
        self.handle == other.handle
            && self.transfer_id == other.transfer_id
            && self.target == other.target
            && self.metadata == other.metadata
            && self.origin == other.origin
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetirementEvidence {
    RetireAcknowledged,
    RetiredBarrierObserved,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub intent: Intent,
    pub proof_scope: Scope,
    pub evidence: RetirementEvidence,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerBinding {
    app_id: String,
    account_id: String,
    device_id: String,
}
impl OwnerBinding {
    fn matches(&self, scope: &Scope) -> bool {
        self.app_id == APP_ID
            && self.account_id == scope.account_id
            && self.device_id == scope.device_id
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lane {
    namespace: String,
    next_sequence: u64,
    retired_through: u64,
    pending: Option<Intent>,
    last_receipt: Option<Receipt>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Book {
    version: u32,
    owner: OwnerBinding,
    lanes: Vec<Lane>,
}
impl Book {
    fn new(scope: &Scope) -> Self {
        let mut namespaces = BTreeSet::new();
        let lanes = (0..LANES)
            .map(|_| {
                let namespace = loop {
                    let candidate = hex::encode(rand::random::<[u8; 16]>());
                    if namespaces.insert(candidate.clone()) {
                        break candidate;
                    }
                };
                Lane {
                    namespace,
                    next_sequence: 1,
                    retired_through: 0,
                    pending: None,
                    last_receipt: None,
                }
            })
            .collect();
        Self {
            version: VERSION,
            owner: OwnerBinding {
                app_id: APP_ID.into(),
                account_id: scope.account_id.clone(),
                device_id: scope.device_id.clone(),
            },
            lanes,
        }
    }
    fn validate(&self) -> Result<(), String> {
        if self.version != VERSION
            || self.owner.app_id != APP_ID
            || !lower_hex(&self.owner.account_id, 64)
            || !lower_hex(&self.owner.device_id, 64)
            || self.lanes.len() != LANES
        {
            return Err("Invalid file-operation journal owner or schema".into());
        }
        let mut namespaces = BTreeSet::new();
        let mut transfers = BTreeSet::new();
        for (index, lane) in self.lanes.iter().enumerate() {
            if !SessionOperationId::valid_namespace(&lane.namespace)
                || !namespaces.insert(&lane.namespace)
                || lane.next_sequence == 0
                || lane.retired_through >= lane.next_sequence
            {
                return Err("Invalid file-operation namespace or sequence".into());
            }
            if let Some(intent) = &lane.pending {
                intent.validate(index, &lane.namespace, &self.owner)?;
                if intent.handle.operation.sequence != lane.next_sequence - 1
                    || lane.retired_through.checked_add(1) != Some(intent.handle.operation.sequence)
                    || !transfers.insert(&intent.transfer_id)
                {
                    return Err("File-operation intent was reused or bypassed".into());
                }
            } else if lane.retired_through != lane.next_sequence - 1 {
                return Err("File-operation journal lost an unresolved intent".into());
            }
            match &lane.last_receipt {
                Some(receipt) => {
                    receipt
                        .intent
                        .validate(index, &lane.namespace, &self.owner)?;
                    receipt.proof_scope.validate()?;
                    if receipt.intent.handle.operation.sequence != lane.retired_through
                        || !receipt.intent.closing
                        || receipt.intent.retire_intent.is_none()
                        || !self.owner.matches(&receipt.proof_scope)
                        || (receipt.evidence == RetirementEvidence::RetireAcknowledged
                            && !receipt.intent.permits_scope(&receipt.proof_scope))
                    {
                        return Err("Invalid file-operation retirement receipt".into());
                    }
                }
                None if lane.retired_through != 0 => {
                    return Err("Retirement watermark has no durable local receipt".into());
                }
                None => {}
            }
        }
        Ok(())
    }
    fn intent(&self, handle: &Handle) -> Result<&Intent, String> {
        self.lanes
            .get(handle.lane)
            .and_then(|lane| lane.pending.as_ref())
            .filter(|intent| &intent.handle == handle)
            .ok_or_else(|| "This operation is no longer the lane's pending intent".into())
    }
    fn intent_mut(&mut self, handle: &Handle) -> Result<&mut Intent, String> {
        self.lanes
            .get_mut(handle.lane)
            .and_then(|lane| lane.pending.as_mut())
            .filter(|intent| &intent.handle == handle)
            .ok_or_else(|| "This operation is no longer the lane's pending intent".into())
    }
}

struct Store {
    directory: PathBuf,
    book: Book,
    /// An IPC response must not vanish from the live owner merely because the
    /// following disk write failed. Conflicting IDs are retained, never substituted.
    live_observations: BTreeMap<usize, Vec<SessionRecord>>,
    write_uncertain: bool,
}
impl Store {
    fn ensure_ready(&self) -> Result<(), String> {
        if self.write_uncertain {
            Err(
                "File-operation journal has an uncertain write; reconcile it before continuing"
                    .into(),
            )
        } else {
            Ok(())
        }
    }
    fn commit(&mut self, next: Book) -> Result<(), String> {
        next.validate()?;
        validate_successor(&self.book, &next)?;
        self.ensure_ready()?;
        self.write_uncertain = true;
        persist(&self.directory, &next)?;
        self.book = next;
        self.write_uncertain = false;
        Ok(())
    }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct AdmissionCapacity {
    pub pending: u8,
    pub exhausted: u8,
    pub free: u8,
}
impl Store {
    fn admission_capacity(&self, scope: &Scope, transfer_id: &str) -> Result<AdmissionCapacity,String> {
        self.ensure_ready()?;
        if !self.book.owner.matches(scope) {
            return Err("File-operation admission belongs to another account or device".into());
        }
        if self.book.lanes.iter().any(|lane| lane.pending.as_ref().is_some_and(|intent| intent.transfer_id == transfer_id)) {
            return Err("Resolve the previous operation for this file before opening another".into());
        }
        let mut counts=AdmissionCapacity{pending:0,exhausted:0,free:0};
        for lane in &self.book.lanes {
            if lane.pending.is_some(){counts.pending+=1;}
            else if lane.next_sequence==u64::MAX{counts.exhausted+=1;}
            else{counts.free+=1;}
        }
        Ok(counts)
    }
}
#[derive(Clone)]
pub struct Journal(Arc<Mutex<Store>>);
impl std::fmt::Debug for Journal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("FileOperationJournal { owner: <retained> }")
    }
}
impl Journal {
    /// `root` is the transfer history directory protected by the caller's lock.
    pub async fn open(root: PathBuf, scope: Scope) -> Result<Self, String> {
        scope.validate()?;
        tokio::task::spawn_blocking(move || {
            let directory = root.join("operations");
            let store = match load(&directory, &scope.account_id, Some(&scope.device_id), None)? {
                Some(store) => {
                    if !store.book.owner.matches(&scope) {
                        return Err("File-operation history belongs to another device".into());
                    }
                    store
                }
                None => {
                    create_directory(&directory)?;
                    let book = Book::new(&scope);
                    book.validate()?;
                    persist(&directory, &book)?;
                    Store {
                        directory,
                        book,
                        live_observations: BTreeMap::new(),
                        write_uncertain: false,
                    }
                }
            };
            Ok(Self(Arc::new(Mutex::new(store))))
        })
        .await
        .map_err(|error| format!("File-operation storage worker stopped: {error}"))?
    }
    /// Loads existing history only. Stored owner fields are expectations, not
    /// proof that any current Provider is authorized or alive.
    pub async fn recover(root: PathBuf, expected_account: String) -> Result<Option<Self>, String> {
        if !lower_hex(&expected_account, 64) {
            return Err("Invalid expected file-operation account".into());
        }
        tokio::task::spawn_blocking(move || {
            load(&root.join("operations"), &expected_account, None, None)
                .map(|store| store.map(|store| Self(Arc::new(Mutex::new(store)))))
        })
        .await
        .map_err(|error| format!("File-operation recovery worker stopped: {error}"))?
    }
    pub async fn reconcile_write(&self) -> Result<(), String> {
        self.mutate(move |store| {
            store.write_uncertain = true;
            let recovered = load(
                &store.directory,
                &store.book.owner.account_id,
                Some(&store.book.owner.device_id),
                Some(&store.book),
            )?
            .ok_or("The file-operation journal disappeared; retain its owner")?;
            validate_successor(&store.book, &recovered.book)?;
            store.book = recovered.book;
            store.live_observations.retain(|lane, _| {
                store
                    .book
                    .lanes
                    .get(*lane)
                    .is_some_and(|lane| lane.pending.is_some())
            });
            store.write_uncertain = false;
            Ok(())
        })
        .await
    }
    pub async fn expected_scope(&self, endpoint_marker: String) -> Result<Scope, String> {
        let store = self.lock()?;
        let scope = Scope {
            account_id: store.book.owner.account_id.clone(),
            device_id: store.book.owner.device_id.clone(),
            endpoint_marker,
        };
        scope.validate()?;
        Ok(scope)
    }
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Store>, String> {
        self.0
            .lock()
            .map_err(|_| "File-operation journal owner failed; retain cleanup ownership".into())
    }
    async fn mutate<T: Send + 'static>(
        &self,
        change: impl FnOnce(&mut Store) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let owner = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut store = owner.lock()?;
            change(&mut store)
        })
        .await
        .map_err(|error| format!("File-operation storage worker stopped: {error}"))?
    }
    pub async fn pending(&self) -> Result<Vec<Intent>, String> {
        let store = self.lock()?;
        store.ensure_ready()?;
        Ok(store
            .book
            .lanes
            .iter()
            .filter_map(|lane| lane.pending.clone())
            .collect())
    }
    pub async fn pending_for_transfer(&self, transfer_id: &str) -> Result<Option<Intent>, String> {
        let store = self.lock()?;
        store.ensure_ready()?;
        Ok(store
            .book
            .lanes
            .iter()
            .filter_map(|lane| lane.pending.as_ref())
            .find(|intent| intent.transfer_id == transfer_id)
            .cloned())
    }
    /// A distinct offer may use an idle lane without consuming unrelated debt.
    /// This read-only preflight shares the exact owner, same-ID and readiness
    /// checks with begin; the exclusive history lock remains held by the caller.
    pub fn admission_capacity(&self, scope:&Scope, transfer_id:&str)->Result<AdmissionCapacity,String>{
        scope.validate()?;
        if !lower_hex(transfer_id,32){return Err("Invalid file-operation offer identity".into());}
        self.lock()?.admission_capacity(scope,transfer_id)
    }
    pub async fn has_pending(&self) -> Result<bool, String> {
        let store = self.lock()?;
        Ok(store.write_uncertain || store.book.lanes.iter().any(|lane| lane.pending.is_some()))
    }
    /// Last known ownership only, including observations whose fsync failed.
    /// These candidates permit no admission or retirement. The driver must
    /// authenticate the current API and revalidate each session before Close.
    pub async fn cleanup_candidates(&self) -> Result<Vec<Intent>, String> {
        let store = self.lock()?;
        let mut candidates = Vec::new();
        for (index, lane) in store.book.lanes.iter().enumerate() {
            let Some(intent) = &lane.pending else {
                continue;
            };
            let mut records = store
                .live_observations
                .get(&index)
                .cloned()
                .unwrap_or_default();
            if let Some(observed) = &intent.observed
                && !records
                    .iter()
                    .any(|record| same_session_identity(record, observed))
            {
                records.push(observed.clone());
            }
            if records.is_empty() {
                candidates.push(intent.clone());
                continue;
            }
            let mut identities = BTreeMap::<String, SessionRecord>::new();
            for record in records {
                if let Some(previous) = identities.insert(record.id.clone(), record.clone())
                    && !same_session_identity(&previous, &record)
                {
                    return Err(
                        "Conflicting identities for one retained session prevent automatic cleanup"
                            .into(),
                    );
                }
                let mut candidate = intent.clone();
                candidate.observed = None;
                if !candidate.matches_session(&record) {
                    return Err("A retained Provider observation has ambiguous ownership; retain cleanup ownership".into());
                }
                candidate.observed = Some(record);
                candidates.push(candidate);
            }
        }
        Ok(candidates)
    }
    #[cfg(test)]
    pub async fn receipts(&self) -> Result<Vec<Receipt>, String> {
        let store = self.lock()?;
        store.ensure_ready()?;
        Ok(store
            .book
            .lanes
            .iter()
            .filter_map(|lane| lane.last_receipt.clone())
            .collect())
    }
    pub async fn begin(
        &self,
        transfer_id: String,
        target: Target,
        metadata: BTreeMap<String, String>,
        scope: Scope,
    ) -> Result<Intent, String> {
        scope.validate()?;
        validate_request(&transfer_id, &target, &metadata)?;
        self.mutate(move |store| {
            let capacity=store.admission_capacity(&scope,&transfer_id)?;
            let index = store.book.lanes.iter()
                .position(|lane|lane.pending.is_none()&&lane.next_sequence<u64::MAX)
                .ok_or_else(||format!("File-operation lanes unavailable: {} pending, {} exhausted, {} free",capacity.pending,capacity.exhausted,capacity.free))?;
            let lane = &store.book.lanes[index];
            let intent = Intent {
                handle: Handle {
                    lane: index,
                    operation: SessionOperationId {
                        namespace: lane.namespace.clone(),
                        sequence: lane.next_sequence,
                    },
                },
                transfer_id,
                target,
                metadata,
                origin: scope,
                observed: None,
                verified_scope: None,
                closing: false,
                retire_intent: None,
            };
            let mut next = store.book.clone();
            next.lanes[index].next_sequence += 1;
            next.lanes[index].pending = Some(intent.clone());
            store.commit(next)?;
            Ok(intent)
        })
        .await
    }
    pub async fn observe(&self, handle: &Handle, record: SessionRecord) -> Result<(), String> {
        let handle = handle.clone();
        self.mutate(move |store| {
            let existing = store.book.intent(&handle)?.observed.clone();
            let live = store.live_observations.entry(handle.lane).or_default();
            if let Some(entry) = live
                .iter_mut()
                .find(|entry| same_session_identity(entry, &record))
            {
                *entry = record.clone();
            } else {
                if live.len() >= 4 {
                    return Err(
                        "Conflicting Provider observations exceeded the retained evidence bound"
                            .into(),
                    );
                }
                live.push(record.clone());
            }
            if existing
                .as_ref()
                .is_some_and(|previous| !same_session_identity(previous, &record))
            {
                return Err(
                    "Provider changed an immutable session field for the same durable operation"
                        .into(),
                );
            }
            let mut next = store.book.clone();
            next.intent_mut(&handle)?.observed = Some(record);
            store.commit(next)
        })
        .await
    }
    #[cfg(test)]
    pub async fn live_observations(&self, handle: &Handle) -> Result<Vec<SessionRecord>, String> {
        let store = self.lock()?;
        store.book.intent(handle)?;
        Ok(store
            .live_observations
            .get(&handle.lane)
            .cloned()
            .unwrap_or_default())
    }
    pub async fn mark_verified(&self, handle: &Handle, scope: Scope) -> Result<(), String> {
        scope.validate()?;
        let handle = handle.clone();
        self.mutate(move |store| {
            let intent = store.book.intent(&handle)?;
            if !intent.origin.same_owner(&scope)
                || !intent
                    .observed
                    .as_ref()
                    .is_some_and(|record| intent.matches_session(record))
            {
                return Err(
                    "Provider continuity has not been established by an exact session receipt"
                        .into(),
                );
            }
            let mut next = store.book.clone();
            next.intent_mut(&handle)?.verified_scope = Some(scope);
            store.commit(next)
        })
        .await
    }
    pub async fn mark_closing(&self, handle: &Handle) -> Result<(), String> {
        let handle = handle.clone();
        self.mutate(move |store| {
            let mut next = store.book.clone();
            next.intent_mut(&handle)?.closing = true;
            store.commit(next)
        })
        .await
    }
    pub async fn mark_retire_intent(&self, handle: &Handle, scope: Scope) -> Result<(), String> {
        scope.validate()?;
        let handle = handle.clone();
        self.mutate(move |store| {
            store.ensure_ready()?;
            let intent = store.book.intent(&handle)?;
            if !intent.closing || !intent.permits_scope(&scope) {
                return Err(
                    "Retirement cannot manufacture continuity in an unproven Provider generation"
                        .into(),
                );
            }
            if intent.retire_intent.is_some() {
                return Ok(());
            }
            let mut next = store.book.clone();
            next.intent_mut(&handle)?.retire_intent = Some(scope);
            store.commit(next)
        })
        .await
    }
    pub async fn finish_retired(
        &self,
        handle: &Handle,
        proof_scope: Scope,
        evidence: RetirementEvidence,
    ) -> Result<(), String> {
        proof_scope.validate()?;
        let handle = handle.clone();
        self.mutate(move |store| {
            store.ensure_ready()?;
            if let Some(receipt) = store.book.lanes.get(handle.lane).and_then(|lane| lane.last_receipt.as_ref())
                && receipt.intent.handle == handle
                && store.book.lanes[handle.lane].pending.is_none()
            {
                return Ok(());
            }
            let intent = store.book.intent(&handle)?.clone();
            if !intent.closing
                || intent.retire_intent.is_none()
                || !intent.origin.same_owner(&proof_scope)
                || (evidence == RetirementEvidence::RetireAcknowledged && !intent.permits_scope(&proof_scope))
            {
                return Err("A durable retirement intent and authenticated barrier are required before releasing the lane".into());
            }
            let mut next = store.book.clone();
            let lane = &mut next.lanes[handle.lane];
            lane.retired_through = handle.operation.sequence;
            lane.last_receipt = Some(Receipt { intent, proof_scope, evidence });
            lane.pending = None;
            store.commit(next)?;
            store.live_observations.remove(&handle.lane);
            Ok(())
        })
        .await
    }
}

fn validate_request(
    transfer_id: &str,
    target: &Target,
    metadata: &BTreeMap<String, String>,
) -> Result<(), String> {
    let offer = TransferOffer::from_metadata(metadata).map_err(|error| error.to_string())?;
    let exact = match target {
        Target::Device { device_id } => lower_hex(device_id, 64),
        Target::AccountDevice {
            public_key,
            device_id,
        } => lower_hex(public_key, 64) && lower_hex(device_id, 64),
        _ => false,
    };
    if offer.id == transfer_id && exact {
        Ok(())
    } else {
        Err(
            "File-operation intent requires the same immutable offer and an exact recipient device"
                .into(),
        )
    }
}
fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}
fn same_session_identity(left: &SessionRecord, right: &SessionRecord) -> bool {
    left.id == right.id
        && left.owner_app == right.owner_app
        && left.target == right.target
        && left.protocol == right.protocol
        && left.transport == right.transport
        && left.metadata == right.metadata
        && left.created_at == right.created_at
}
fn validate_successor(previous: &Book, next: &Book) -> Result<(), String> {
    previous.validate()?;
    next.validate()?;
    if previous.owner != next.owner || previous.version != next.version {
        return Err("Operation recovery changed the durable owner".into());
    }
    for (old, new) in previous.lanes.iter().zip(&next.lanes) {
        if old.namespace != new.namespace
            || new.next_sequence < old.next_sequence
            || new.retired_through < old.retired_through
        {
            return Err("Operation recovery would reuse or replace a namespace/sequence".into());
        }
        match (&old.pending, &new.pending) {
            (None, None) if old != new => {
                return Err("Operation recovery changed an idle lane without an intent".into());
            }
            (None, Some(intent)) => {
                if new.next_sequence
                    != old
                        .next_sequence
                        .checked_add(1)
                        .ok_or("Operation sequence exhausted")?
                    || intent.handle.operation.sequence != old.next_sequence
                    || old.retired_through != new.retired_through
                    || old.last_receipt != new.last_receipt
                {
                    return Err("Operation recovery skipped admission history".into());
                }
            }
            (Some(before), Some(after)) => {
                if !before.same_request(after)
                    || new.next_sequence != old.next_sequence
                    || new.retired_through != old.retired_through
                    || new.last_receipt != old.last_receipt
                    || (before.closing && !after.closing)
                    || before
                        .retire_intent
                        .as_ref()
                        .is_some_and(|scope| after.retire_intent.as_ref() != Some(scope))
                    || before.observed.as_ref().is_some_and(|record| {
                        after
                            .observed
                            .as_ref()
                            .is_none_or(|after| !same_session_identity(record, after))
                    })
                {
                    return Err(
                        "Operation recovery changed an immutable or already observed intent".into(),
                    );
                }
            }
            (Some(before), None) => {
                let receipt = new
                    .last_receipt
                    .as_ref()
                    .ok_or("Operation recovery discarded pending work without a receipt")?;
                if receipt.intent != *before
                    || !before.closing
                    || before.retire_intent.is_none()
                    || new.retired_through != before.handle.operation.sequence
                    || new.next_sequence != old.next_sequence
                {
                    return Err("Operation recovery did not preserve its retirement receipt".into());
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn load(
    directory: &Path,
    expected_account: &str,
    expected_device: Option<&str>,
    live_baseline: Option<&Book>,
) -> Result<Option<Store>, String> {
    match std::fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err("File-operation history must be an ordinary directory".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    }
    let path = directory.join("state.json");
    let temporary = directory.join("state.next");
    regular_or_absent(&path)?;
    regular_or_absent(&temporary)?;
    let previous = if path.exists() {
        Some(read_book(&path)?)
    } else {
        None
    };
    if let Some(book) = &previous {
        ensure_owner(book, expected_account, expected_device)?;
    }
    let promoting = temporary.exists();
    let book = if promoting {
        let recovered = read_book(&temporary)?;
        ensure_owner(&recovered, expected_account, expected_device)?;
        if let Some(previous) = &previous {
            validate_successor(previous, &recovered)?;
        } else if recovered.lanes.iter().any(|lane| {
            lane.next_sequence != 1 || lane.pending.is_some() || lane.last_receipt.is_some()
        }) {
            return Err("An operation journal with prior admissions lost its committed state; preserve it for recovery".into());
        }
        if let Some(baseline) = live_baseline {
            validate_successor(baseline, &recovered)?;
        }
        history_storage::flush_existing(&temporary)?;
        history_storage::publish(&temporary, &path)?;
        Some(recovered)
    } else {
        if let (Some(baseline), Some(previous)) = (live_baseline, previous.as_ref()) {
            validate_successor(baseline, previous)?;
        }
        previous
    };
    match book {
        Some(book) => {
            // A preceding rename may have succeeded before its directory fsync failed.
            #[cfg(not(windows))]
            {
                history_storage::flush_existing(&path)?;
                history_storage::sync_directory(directory)?;
            }
            // On Windows a visible name alone cannot resolve an uncertain move.
            // Republish the validated book to obtain a fresh write-through result.
            #[cfg(windows)]
            if !promoting {
                persist(directory, &book)?;
            }
            Ok(Some(Store {
                directory: directory.into(),
                book,
                live_observations: BTreeMap::new(),
                write_uncertain: false,
            }))
        }
        None => Err(
            "Existing file-operation history has no state; refusing to replace its namespace"
                .into(),
        ),
    }
}
fn ensure_owner(
    book: &Book,
    expected_account: &str,
    expected_device: Option<&str>,
) -> Result<(), String> {
    if book.owner.account_id == expected_account
        && expected_device.is_none_or(|device| book.owner.device_id == device)
    {
        Ok(())
    } else {
        Err("File-operation journal belongs to another account".into())
    }
}
fn read_book(path: &Path) -> Result<Book, String> {
    regular_or_absent(path)?;
    let file = File::open(path).map_err(|error| error.to_string())?;
    if file.metadata().map_err(|error| error.to_string())?.len() > MAX_STATE_BYTES as u64 {
        return Err("File-operation journal exceeds its bounded size".into());
    }
    let mut bytes = Vec::new();
    file.take((MAX_STATE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > MAX_STATE_BYTES {
        return Err("File-operation journal exceeds its bounded size".into());
    }
    let book: Book = serde_json::from_slice(&bytes).map_err(|_| {
        "File-operation journal is incomplete or invalid; it was preserved".to_owned()
    })?;
    book.validate()?;
    Ok(book)
}
fn persist(directory: &Path, book: &Book) -> Result<(), String> {
    book.validate()?;
    let bytes =
        serde_json::to_vec(book).map_err(|_| "Cannot encode file-operation journal".to_owned())?;
    if bytes.len() > MAX_STATE_BYTES {
        return Err("File-operation journal exceeds its bounded size".into());
    }
    let path = directory.join("state.json");
    let temporary = directory.join("state.next");
    regular_or_absent(&path)?;
    regular_or_absent(&temporary)?;
    if temporary.exists() {
        return Err(
            "File-operation journal has an interrupted write; recover it before another mutation"
                .into(),
        );
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .map_err(|error| error.to_string())?;
    file.write_all(&bytes).map_err(|error| error.to_string())?;
    file.sync_all().map_err(|error| error.to_string())?;
    drop(file);
    history_storage::publish(&temporary, &path)
}
fn regular_or_absent(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err("File-operation journal contains a non-regular file".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}
fn create_directory(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => return Ok(()),
        Ok(_) => return Err("File-operation history must use an ordinary directory".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    let parent = path.parent().ok_or("Operation directory has no parent")?;
    if !std::fs::symlink_metadata(parent)
        .map_err(|error| error.to_string())?
        .is_dir()
    {
        return Err("The owned transfer history directory is unavailable".into());
    }
    history_storage::create_directory(path)
}

#[cfg(test)]
transfer_operation_journal_tests!();
