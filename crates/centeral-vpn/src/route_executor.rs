//! Private helper-side route/DNS executor. No public authority constructor exists yet.
//! This file is staged source only; importing it performs no network operation.
#![forbid(unsafe_code)]

use super::ip_plan::{OwnedLinkName, arguments, exact_rule, sole_exact_rule};
use super::resolved::{DnsPolicy, DnsState, ResolvedLease};
use super::route_plan::{
    AllocatedPolicyIdentity, ClientRoutePlan, DisconnectIntent, Family, RouteOperation,
};
use crate::client_helper_dispatcher::AuthenticatedUnderlayEvidence;
use crate::helper_packet_pump::PacketReadiness as VerifiedPacketReadiness;
use rustix::fs::{self, Mode, OFlags};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;
use tun_rs::AsyncDevice;

#[path = "route_executor/allocation.rs"]
pub(crate) mod allocation;

const IP: &str = "/usr/sbin/ip";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_OUTPUT: usize = 1024 * 1024;
const MAX_ERROR: usize = 16 * 1024;
const FORMAT: &str = "centeral.vpn.client-policy.v1";

/// An eventual authenticated helper actor must construct this internally, after its actual
/// Provider-owned underlay lease is Ready. There is deliberately NO GUI-callable constructor,
/// deserializer, Default, bool conversion, or test-only production coverage constructor.
///
/// Integration must hold the root allocator lock (not merely inspect its file), establish the
/// allocation in its durable ledger, open the fixed root-private per-lease journal directory,
/// and bind the exact newly created TUN and original runtime epoch before constructing this.
/// A matching route/rule row is NEVER a substitute for this authority.
pub(crate) struct VerifiedClientAuthority {
    allocator_lock: File,
    journal_directory: File,
    allocated: AllocatedPolicyIdentity,
    lease_id: String,
    binding_digest: String,
    epoch: u64,
    underlay: Arc<AuthenticatedUnderlayEvidence>,
    expires_at_unix_seconds: u64,
    deadline: tokio::time::Instant,
    device: Arc<AsyncDevice>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestedOperation {
    Install,
    Activate,
    TransportLost,
    DisableRequested,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyPhase {
    Uninstalled,
    /// DNS, both rules and unreachable fallbacks exist; forwarding waits for actual packet readiness.
    PreparedTunDown,
    /// Exact policy is installed on the enabled original TUN. This is not a reachability receipt.
    PolicyInstalled,
    /// Both families still have interception + unreachable fallback; no forwarding route.
    SuspendedFailClosed,
    /// Some installation/cleanup remains. This does NOT assert fail-closed connectivity.
    Partial,
    Disabled,
}

#[derive(Clone, Debug)]
pub struct PolicyReceipt {
    pub phase: PolicyPhase,
    pub original_operation: RequestedOperation,
    pub rule_and_route_cleanup_confirmed: bool,
    pub dns_cleanup_confirmed: bool,
    pub underlay_release_allowed: bool,
    pub errors: Vec<String>,
}

/// Noncloneable operation/join owner. Dropping a wait future does not cancel its worker or DNS
/// operation. The containing helper actor MUST retain this owner until Disabled; process-crash
/// recovery is a separate, not-yet-integrated consumer of the immutable root journal.
#[must_use = "retain through explicit disable, joined operation, and observed cleanup"]
pub struct ClientRouteLease {
    engine: Arc<Mutex<Engine>>,
    progress: watch::Receiver<String>,
    operation: Option<JoinHandle<PolicyReceipt>>,
    last_request: Option<RequestedOperation>,
    last: Option<PolicyReceipt>,
}

/// Construction failure retains the root allocation, exact TUN and original runtime binding.
/// The future helper actor decides how to retire that not-yet-installed allocation normally.
#[must_use = "the original verified authority must be retired or retried by its owning actor"]
pub(crate) struct RoutePrepareFailure {
    pub reason: String,
    authority: Box<VerifiedClientAuthority>,
}
impl RoutePrepareFailure {
    pub(crate) fn into_authority(self) -> VerifiedClientAuthority {
        *self.authority
    }
}

struct Engine {
    authority: VerifiedClientAuthority,
    plan: ClientRoutePlan,
    link: OwnedLinkName,
    dns: ResolvedLease,
    attempted: BTreeSet<String>,
    sequence: u64,
    pending: Option<PendingCommand>,
    pending_record: Option<(String, Value)>,
    progress: watch::Sender<String>,
    packet_readiness: Option<VerifiedPacketReadiness>,
    phase: PolicyPhase,
}

struct PendingCommand {
    sequence: u64,
    key: String,
    argv: Vec<String>,
    receipt: ChildReceipt,
}

#[derive(Clone, Debug, Serialize)]
struct ChildReceipt {
    started: bool,
    exit_code: Option<i32>,
    timed_out: bool,
    stdout: String,
    stderr: String,
    stdout_complete: bool,
    stderr_complete: bool,
    errors: Vec<String>,
}
impl ChildReceipt {
    fn successful(&self) -> bool {
        self.started
            && self.exit_code == Some(0)
            && !self.timed_out
            && self.stdout_complete
            && self.stderr_complete
            && self.errors.is_empty()
    }
}

impl ClientRouteLease {
    pub(crate) fn from_verified_authority(
        authority: VerifiedClientAuthority,
        plan: ClientRoutePlan,
        dns_policy: DnsPolicy,
    ) -> Result<Self, RoutePrepareFailure> {
        let prepare = || -> Result<(OwnedLinkName, ResolvedLease), String> {
            authority.validate(&plan, true)?;
            let link = OwnedLinkName {
                index: authority.device.if_index().map_err(|e| e.to_string())?,
                name: authority.device.name().map_err(|e| e.to_string())?,
            };
            if !link.valid() || link.index != plan.interface_index {
                return Err("Allocated TUN identity does not match the client policy".into());
            }
            let dns = ResolvedLease::new_owned_down_link(
                Arc::clone(&authority.device),
                plan.dns.clone(),
                dns_policy,
            )?;
            Ok((link, dns))
        };
        let (link, dns) = match prepare() {
            Ok(prepared) => prepared,
            Err(reason) => {
                return Err(RoutePrepareFailure {
                    reason,
                    authority: Box::new(authority),
                });
            }
        };
        let (progress, progress_receiver) = watch::channel("Not started".to_owned());
        Ok(Self {
            engine: Arc::new(Mutex::new(Engine {
                authority,
                plan,
                link,
                dns,
                attempted: BTreeSet::new(),
                sequence: 0,
                pending: None,
                pending_record: None,
                progress,
                packet_readiness: None,
                phase: PolicyPhase::Uninstalled,
            })),
            progress: progress_receiver,
            operation: None,
            last_request: None,
            last: None,
        })
    }

    pub fn start_install(&mut self) -> Result<(), String> {
        self.start(RequestedOperation::Install, None)
    }
    pub(crate) fn start_activate(
        &mut self,
        readiness: VerifiedPacketReadiness,
    ) -> Result<(), String> {
        self.start(RequestedOperation::Activate, Some(readiness))
    }
    pub fn start_transport_lost(&mut self) -> Result<(), String> {
        self.start(RequestedOperation::TransportLost, None)
    }
    pub fn start_disable(&mut self) -> Result<(), String> {
        self.start(RequestedOperation::DisableRequested, None)
    }
    pub fn retry(&mut self) -> Result<(), String> {
        let request = self
            .last_request
            .ok_or("No original operation is available to retry")?;
        self.start(request, None)
    }
    pub fn operation_in_flight(&self) -> bool {
        self.operation.is_some()
    }
    pub fn progress(&self) -> watch::Receiver<String> {
        self.progress.clone()
    }
    fn start(
        &mut self,
        request: RequestedOperation,
        readiness: Option<VerifiedPacketReadiness>,
    ) -> Result<(), String> {
        if self.operation.is_some() {
            return Err("Await the retained route operation first".into());
        }
        if request == RequestedOperation::Install
            && self
                .last_request
                .is_some_and(|last| last != RequestedOperation::Install)
        {
            return Err("A stopped lease cannot be reinstalled; release it first".into());
        }
        self.last_request = Some(request);
        self.last = None;
        let engine = Arc::clone(&self.engine);
        self.operation = Some(tokio::spawn(async move {
            let mut engine = engine.lock().await;
            if let Some(readiness) = readiness {
                engine.packet_readiness = Some(readiness);
            }
            engine.execute(request).await
        }));
        Ok(())
    }
    pub async fn wait_operation(&mut self) -> Result<PolicyReceipt, String> {
        let Some(task) = self.operation.as_mut() else {
            return self
                .last
                .clone()
                .ok_or_else(|| "No route operation was started".into());
        };
        // Await in place: cancellation cannot detach the JoinHandle from this owner.
        let result = task.await;
        self.operation.take();
        let receipt = result.map_err(|e| {
            format!("Route worker failed; retained owner needs reconciliation: {e}")
        })?;
        self.last = Some(receipt.clone());
        Ok(receipt)
    }
}

impl VerifiedClientAuthority {
    fn validate(&self, plan: &ClientRoutePlan, require_ready: bool) -> Result<(), String> {
        if self.allocated != plan.policy
            || self.epoch == 0
            || !hex_id(&self.lease_id, 32)
            || !hex_id(&self.binding_digest, 64)
        {
            return Err("Client policy is not bound to the retained root allocation".into());
        }
        let lock = self.allocator_lock.metadata().map_err(|e| e.to_string())?;
        let directory = self
            .journal_directory
            .metadata()
            .map_err(|e| e.to_string())?;
        if lock.uid() != 0
            || !lock.is_file()
            || lock.mode() & 0o777 != 0o600
            || lock.nlink() != 1
            || directory.uid() != 0
            || !directory.is_dir()
            || directory.mode() & 0o777 != 0o700
        {
            return Err("Root-private allocation/journal descriptors are not valid".into());
        }
        // The no-constructor authority contract requires the actual allocator flock to remain
        // held. Re-flocking here would not prove that the allocation was legitimately issued.
        if self.underlay.binding().config_digest != self.binding_digest
            || self.underlay.binding().underlay_epoch != self.epoch
            || self.underlay.policy().route_table != self.allocated.table
            || self.underlay.policy().rule_priority != self.allocated.rule_priority
            || self.underlay.policy().transport_mark != self.allocated.transport_mark
            || allocation::hex_bytes(&self.underlay.allocation_id()) != self.lease_id
        {
            return Err(
                "Original authenticated underlay does not match the retained root allocation"
                    .into(),
            );
        }
        if require_ready {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|error| error.to_string())?
                .as_secs();
            if now >= self.expires_at_unix_seconds || tokio::time::Instant::now() >= self.deadline {
                return Err("Original negotiated client configuration expired".into());
            }
            self.underlay
                .validate_current()
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

impl Engine {
    fn check_packet_readiness(&self) -> Result<(), String> {
        let proof = self
            .packet_readiness
            .as_ref()
            .ok_or("Original helper packet readiness is unavailable")?;
        if !proof.matches(
            self.authority.underlay.binding(),
            self.authority.underlay.allocation_id(),
            self.link.index,
        ) {
            return Err("Original helper packet-readiness binding is no longer live".into());
        }
        let flags = std::fs::read_to_string(format!("/sys/class/net/{}/flags", self.link.name))
            .map_err(|e| e.to_string())?;
        let flags = u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16)
            .map_err(|e| e.to_string())?;
        if flags & 1 == 0 {
            return Err("The original packet actor has not enabled its owned TUN".into());
        }
        Ok(())
    }
    fn check_link(&self, require_down: bool) -> Result<(), String> {
        if self
            .authority
            .device
            .if_index()
            .map_err(|e| e.to_string())?
            != self.link.index
            || self.authority.device.name().map_err(|e| e.to_string())? != self.link.name
        {
            return Err("The original retained TUN identity changed".into());
        }
        if require_down {
            let flags = std::fs::read_to_string(format!("/sys/class/net/{}/flags", self.link.name))
                .map_err(|e| e.to_string())?;
            let flags = u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16)
                .map_err(|e| e.to_string())?;
            if flags & 1 != 0 {
                return Err("The owned TUN must remain down during policy installation".into());
            }
        }
        Ok(())
    }

    async fn execute(&mut self, request: RequestedOperation) -> PolicyReceipt {
        let result = self.execute_inner(request).await;
        let mut errors = Vec::new();
        if let Err(error) = result {
            errors.push(error);
            self.phase = PolicyPhase::Partial;
        }
        let routes_closed = match self.snapshot().await {
            Ok(snapshot) => snapshot.owned_absent(self),
            Err(error) => {
                errors.push(error);
                false
            }
        };
        let dns_closed = self.dns.dns_cleanup_confirmed();
        let disabled = request == RequestedOperation::DisableRequested
            && errors.is_empty()
            && routes_closed
            && dns_closed
            && self.pending.is_none()
            && self.pending_record.is_none();
        if disabled {
            self.phase = PolicyPhase::Disabled;
        }
        self.progress.send_replace(format!(
            "Operation {request:?} finished in {:?}: {errors:?}",
            self.phase
        ));
        PolicyReceipt {
            phase: self.phase,
            original_operation: request,
            rule_and_route_cleanup_confirmed: routes_closed,
            dns_cleanup_confirmed: dns_closed,
            underlay_release_allowed: disabled,
            errors,
        }
    }

    async fn execute_inner(&mut self, request: RequestedOperation) -> Result<(), String> {
        self.authority.validate(
            &self.plan,
            matches!(
                request,
                RequestedOperation::Install | RequestedOperation::Activate
            ),
        )?;
        self.check_link(request == RequestedOperation::Install)?;
        self.persist_pending_result()?;
        self.persist_record()?;
        match request {
            RequestedOperation::Install => {
                if matches!(
                    self.phase,
                    PolicyPhase::Disabled | PolicyPhase::SuspendedFailClosed
                ) {
                    return Err("This original lease cannot be reactivated".into());
                }
                check_rp_filter(&self.link)?;
                self.snapshot().await?.validate(self, true)?;
                if self.dns.operation_in_flight() {
                    self.dns.wait_operation().await.map_err(|e| e.reason)?;
                }
                match self.dns.state() {
                    DnsState::Untouched => {
                        self.record(
                            "dns-configure-intent",
                            &json!({"own_ifindex":self.link.index}),
                        )?;
                        self.progress.send_replace(
                            "Waiting for the original DNS configuration operation".into(),
                        );
                        self.dns.start_configure()?;
                        let result = self.dns.wait_operation().await;
                        self.record(
                            "dns-configure-result",
                            &json!({"result":format!("{result:?}")}),
                        )?;
                        result.map_err(|e| e.reason)?;
                    }
                    DnsState::Configured => {}
                    _ => {
                        return Err(
                            "DNS is not configured; retain its original cleanup owner".into()
                        );
                    }
                }
                for operation in self.plan.install.clone() {
                    // The kernel rejects a unicast interface route on an IFF_UP-clear link.
                    // Prepare the terminal fallbacks and interception first; packet activation
                    // later adds the interface route while this safety policy remains installed.
                    if !matches!(operation, RouteOperation::AddInterfaceDefault { .. }) {
                        self.apply(operation, true, true).await?;
                    }
                }
                self.authority.validate(&self.plan, true)?;
                self.check_link(true)?;
                let snapshot = self.snapshot().await?;
                snapshot.validate(self, true)?;
                if !snapshot.suspended(self) {
                    return Err(
                        "Prepared client interception/fallback policy was not observed".into(),
                    );
                }
                self.phase = PolicyPhase::PreparedTunDown;
                Ok(())
            }
            RequestedOperation::Activate => {
                if !matches!(
                    self.phase,
                    PolicyPhase::PreparedTunDown
                        | PolicyPhase::Partial
                        | PolicyPhase::PolicyInstalled
                ) {
                    return Err("Prepare the original lease before packet activation".into());
                }
                self.check_packet_readiness()?;
                if *self.dns.state() != DnsState::Configured || self.dns.operation_in_flight() {
                    return Err("Original owned-link DNS configuration is not complete".into());
                }
                check_rp_filter(&self.link)?;
                let before = self.snapshot().await?;
                before.validate(self, true)?;
                if !(before.suspended(self) || before.installed(self)) {
                    return Err(
                        "Both family fallback/interception policies must exist before activation"
                            .into(),
                    );
                }
                for operation in self.plan.install.clone() {
                    if matches!(operation, RouteOperation::AddInterfaceDefault { .. }) {
                        self.check_packet_readiness()?;
                        self.apply(operation, true, false).await?;
                    }
                }
                self.authority.validate(&self.plan, true)?;
                self.check_packet_readiness()?;
                let after = self.snapshot().await?;
                after.validate(self, true)?;
                if !after.installed(self) {
                    return Err("Activated client policy was not observed".into());
                }
                self.phase = PolicyPhase::PolicyInstalled;
                Ok(())
            }
            RequestedOperation::TransportLost => {
                for operation in self
                    .plan
                    .disconnect_operations(DisconnectIntent::TransportLost)
                {
                    self.apply(operation, false, false).await?;
                }
                let snapshot = self.snapshot().await?;
                snapshot.validate(self, false)?;
                if !snapshot.suspended(self) {
                    return Err("Partial policy does not establish fail-closed suspension".into());
                }
                self.phase = PolicyPhase::SuspendedFailClosed;
                Ok(())
            }
            RequestedOperation::DisableRequested => {
                // Explicit disable is the only path that removes family interception. The helper
                // packet actor must stop forwarding first and retain underlay exclusion until this
                // receipt permits release. This executor never alters socket marks itself.
                for operation in self
                    .plan
                    .disconnect_operations(DisconnectIntent::DisableRequested)
                {
                    self.apply(operation, false, false).await?;
                }
                if self.dns.operation_in_flight() {
                    self.dns.wait_operation().await.map_err(|e| e.reason)?;
                }
                if !self.dns.dns_cleanup_confirmed() {
                    if *self.dns.state() == DnsState::Ambiguous {
                        return Err(
                            "Original DNS write remains ambiguous; no blind RevertLink retry"
                                .into(),
                        );
                    }
                    self.record("dns-revert-intent", &json!({"own_ifindex":self.link.index}))?;
                    self.progress
                        .send_replace("Waiting for the original DNS cleanup operation".into());
                    self.dns.start_revert()?;
                    let result = self.dns.wait_operation().await;
                    self.record(
                        "dns-revert-result",
                        &json!({"result":format!("{result:?}")}),
                    )?;
                    result.map_err(|e| e.reason)?;
                }
                Ok(())
            }
        }
    }

    async fn apply(
        &mut self,
        operation: RouteOperation,
        installing: bool,
        require_down: bool,
    ) -> Result<(), String> {
        self.authority.validate(&self.plan, installing)?;
        self.check_link(require_down)?;
        self.persist_pending_result()?;
        let before = self.snapshot().await?;
        before.validate(self, installing)?;
        let key = object_key(&operation);
        let present = before.contains(self, &operation);
        let adding = is_add(&operation);
        if present && !self.attempted.contains(key) {
            return Err(format!(
                "Object {key} was not dispatched by this retained lease"
            ));
        }
        if !present {
            self.attempted.remove(key);
        }
        if present == adding {
            return Ok(());
        }
        if !adding && !self.attempted.contains(key) {
            return Ok(());
        }
        if !adding && is_rule(&operation) {
            let policy = self.plan.policy;
            if !sole_exact_rule(
                before.rules(family(&operation)),
                policy.table,
                policy.rule_priority,
                policy.transport_mark,
            ) {
                return Err(
                    "Rule deletion refused: the whole priority is not uniquely owned".into(),
                );
            }
        }
        let argv = arguments(&operation, &self.link)?.0;
        let sequence = self.next_sequence()?;
        self.write_immutable(&format!("{sequence:016x}-intent.json"), &json!({
            "format":FORMAT,"lease":self.authority.lease_id,"binding":self.authority.binding_digest,
            "epoch":self.authority.epoch,"sequence":sequence,"object":key,"argv":argv,
            "ifindex":self.link.index,"ifname":self.link.name,"adding":adding,
        }))?;
        // A successful journal write does not mean a child was dispatched. Set attempted only
        // from the actual spawn receipt; failed/timeout children may still have applied changes.
        let receipt = run_ip(&argv, &self.progress).await;
        if receipt.started {
            self.attempted.insert(key.to_owned());
        }
        self.pending = Some(PendingCommand {
            sequence,
            key: key.to_owned(),
            argv,
            receipt,
        });
        self.persist_pending_result()?;
        let after = self.snapshot().await?;
        after.validate(self, installing)?;
        let present_after = after.contains(self, &operation);
        if !present_after {
            self.attempted.remove(key);
        }
        if present_after != adding {
            return Err(format!(
                "Exact post-command state for {key} was not observed; retain original owner"
            ));
        }
        Ok(())
    }

    fn persist_pending_result(&mut self) -> Result<(), String> {
        let Some(pending) = self.pending.as_ref() else {
            return Ok(());
        };
        self.write_immutable(&format!("{:016x}-result.json", pending.sequence), &json!({
            "format":FORMAT,"lease":self.authority.lease_id,"binding":self.authority.binding_digest,
            "epoch":self.authority.epoch,"sequence":pending.sequence,"object":pending.key,
            "argv":pending.argv,"child":pending.receipt,
        }))?;
        self.pending.take();
        Ok(())
    }
    fn next_sequence(&mut self) -> Result<u64, String> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or("Journal sequence exhausted")?;
        Ok(self.sequence)
    }
    fn record(&mut self, kind: &str, value: &Value) -> Result<(), String> {
        self.persist_record()?;
        let sequence = self.next_sequence()?;
        self.pending_record = Some((
            format!("{sequence:016x}-{kind}.json"),
            json!({
                "format":FORMAT,"lease":self.authority.lease_id,"binding":self.authority.binding_digest,
                "epoch":self.authority.epoch,"sequence":sequence,"kind":kind,"record":value,
            }),
        ));
        self.persist_record()
    }
    fn persist_record(&mut self) -> Result<(), String> {
        let Some((name, value)) = self.pending_record.as_ref() else {
            return Ok(());
        };
        self.write_immutable(name, value)?;
        self.pending_record.take();
        Ok(())
    }
    fn write_immutable(&self, name: &str, value: &Value) -> Result<(), String> {
        let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
        if bytes.len() > 2 * MAX_OUTPUT {
            return Err("Journal record exceeds its bound".into());
        }
        let directory = &self.authority.journal_directory;
        let created = fs::openat(
            directory,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        );
        match created {
            Ok(fd) => {
                let mut file = File::from(fd);
                let metadata = file.metadata().map_err(|e| e.to_string())?;
                if !metadata.is_file()
                    || metadata.uid() != 0
                    || metadata.nlink() != 1
                    || metadata.mode() & 0o777 != 0o600
                {
                    return Err(
                        "New journal record did not have exact root-private metadata".into(),
                    );
                }
                file.write_all(&bytes).map_err(|e| e.to_string())?;
                file.sync_all().map_err(|e| e.to_string())?;
            }
            Err(rustix::io::Errno::EXIST) => {
                let fd = fs::openat(
                    directory,
                    name,
                    OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                    Mode::empty(),
                )
                .map_err(|e| e.to_string())?;
                let mut file = File::from(fd);
                let metadata = file.metadata().map_err(|e| e.to_string())?;
                if !metadata.is_file()
                    || metadata.uid() != 0
                    || metadata.nlink() != 1
                    || metadata.mode() & 0o777 != 0o600
                    || metadata.len() != bytes.len() as u64
                {
                    return Err("Existing journal record is not the exact private record".into());
                }
                let mut saved = Vec::new();
                Read::by_ref(&mut file)
                    .take((2 * MAX_OUTPUT + 1) as u64)
                    .read_to_end(&mut saved)
                    .map_err(|e| e.to_string())?;
                if saved != bytes {
                    return Err(
                        "Existing journal record differs; preserve it without replay".into(),
                    );
                }
                // An earlier write may have succeeded before fsync failed. Never publish or use
                // its content merely because all bytes happen to be present after recovery.
                file.sync_all().map_err(|e| e.to_string())?;
            }
            Err(error) => return Err(error.to_string()),
        }
        directory.sync_all().map_err(|e| e.to_string())
    }
    async fn snapshot(&self) -> Result<Snapshot, String> {
        let mut values = Vec::with_capacity(4);
        for family in ["-4", "-6"] {
            values.push(
                read_json(
                    &[
                        "-j".into(),
                        "-N".into(),
                        family.into(),
                        "rule".into(),
                        "show".into(),
                    ],
                    &self.progress,
                )
                .await?,
            );
            // An empty, never-used family table can report "FIB table does not exist". Observe
            // all tables and select the allocated numeric identity instead of treating exit 2
            // as proof of absence or creating a placeholder route just to make queries work.
            let routes = read_json(
                &[
                    "-j".into(),
                    "-N".into(),
                    family.into(),
                    "route".into(),
                    "show".into(),
                    "table".into(),
                    "all".into(),
                ],
                &self.progress,
            )
            .await?;
            let mut selected = Vec::new();
            for row in routes {
                let table = match row.get("table") {
                    None => 254,
                    Some(value) => {
                        integer(Some(value)).ok_or("Unrecognized numeric route-table identity")?
                    }
                };
                if table == self.plan.policy.table {
                    selected.push(row);
                }
            }
            values.push(selected);
        }
        let mut it = values.into_iter();
        Ok(Snapshot {
            rules4: it.next().ok_or("Missing IPv4 rules")?,
            routes4: it.next().ok_or("Missing IPv4 table")?,
            rules6: it.next().ok_or("Missing IPv6 rules")?,
            routes6: it.next().ok_or("Missing IPv6 table")?,
        })
    }
}

struct Snapshot {
    rules4: Vec<Value>,
    rules6: Vec<Value>,
    routes4: Vec<Value>,
    routes6: Vec<Value>,
}
impl Snapshot {
    fn rules(&self, family: Family) -> &[Value] {
        match family {
            Family::Ipv4 => &self.rules4,
            Family::Ipv6 => &self.rules6,
        }
    }
    fn routes(&self, family: Family) -> &[Value] {
        match family {
            Family::Ipv4 => &self.routes4,
            Family::Ipv6 => &self.routes6,
        }
    }
    fn contains(&self, engine: &Engine, operation: &RouteOperation) -> bool {
        if is_rule(operation) {
            let p = engine.plan.policy;
            sole_exact_rule(
                self.rules(family(operation)),
                p.table,
                p.rule_priority,
                p.transport_mark,
            )
        } else {
            self.routes(family(operation))
                .iter()
                .filter(|row| exact_route(row, operation, &engine.link))
                .count()
                == 1
        }
    }
    fn validate(&self, engine: &Engine, installation: bool) -> Result<(), String> {
        for family in [Family::Ipv4, Family::Ipv6] {
            let policy = engine.plan.policy;
            let mut local = false;
            let mut main = false;
            let mut own_count = 0;
            for row in self.rules(family) {
                if exact_rule(
                    row,
                    policy.table,
                    policy.rule_priority,
                    policy.transport_mark,
                ) {
                    own_count += 1;
                    let key = if family == Family::Ipv4 {
                        "rule4"
                    } else {
                        "rule6"
                    };
                    if !engine.attempted.contains(key) {
                        return Err(format!("Foreign existing rule in allocated slot {key}"));
                    }
                } else if installation {
                    if standard_rule(row, 0, 255) {
                        local = true;
                    } else if standard_rule(row, 32766, 254) {
                        main = true;
                    } else if !standard_rule(row, 32767, 253) {
                        return Err(format!(
                            "Competing policy rule requires explicit integration: {row}"
                        ));
                    }
                } else if integer(row.get("priority")) == Some(policy.rule_priority)
                    || integer(row.get("table")) == Some(policy.table)
                {
                    return Err(
                        "Foreign rule now shares the allocated priority or table; preserve it"
                            .into(),
                    );
                }
            }
            if own_count > 1 {
                return Err("Duplicate rules prevent exact deletion".into());
            }
            if installation && (!local || !main) {
                return Err("Expected ordinary local/main routing rules are absent".into());
            }
            let mut seen = BTreeSet::new();
            for row in self.routes(family) {
                let Some(operation) = engine.plan.install.iter().find(|op| {
                    !is_rule(op) && self::family(op) == family && exact_route(row, op, &engine.link)
                }) else {
                    return Err(format!(
                        "Foreign or unknown route in allocated table: {row}"
                    ));
                };
                let key = object_key(operation);
                if !engine.attempted.contains(key) || !seen.insert(key) {
                    return Err(format!(
                        "Route {key} lacks unique original dispatch ownership"
                    ));
                }
            }
        }
        Ok(())
    }
    fn installed(&self, engine: &Engine) -> bool {
        engine
            .plan
            .install
            .iter()
            .all(|op| engine.attempted.contains(object_key(op)) && self.contains(engine, op))
    }
    fn suspended(&self, engine: &Engine) -> bool {
        engine.plan.install.iter().all(|op| {
            if matches!(op, RouteOperation::AddInterfaceDefault { .. }) {
                !self.contains(engine, op)
            } else {
                engine.attempted.contains(object_key(op)) && self.contains(engine, op)
            }
        })
    }
    fn owned_absent(&self, engine: &Engine) -> bool {
        self.validate(engine, false).is_ok()
            && engine
                .plan
                .install
                .iter()
                .all(|op| !self.contains(engine, op))
    }
}

fn family(op: &RouteOperation) -> Family {
    match op {
        RouteOperation::AddUnmarkedRule { family, .. }
        | RouteOperation::RemoveExactUnmarkedRule { family, .. }
        | RouteOperation::AddUnreachableDefault { family, .. }
        | RouteOperation::RemoveExactUnreachableDefault { family, .. }
        | RouteOperation::AddInterfaceDefault { family, .. }
        | RouteOperation::RemoveExactInterfaceDefault { family, .. } => *family,
    }
}
fn is_rule(op: &RouteOperation) -> bool {
    matches!(
        op,
        RouteOperation::AddUnmarkedRule { .. } | RouteOperation::RemoveExactUnmarkedRule { .. }
    )
}
fn is_add(op: &RouteOperation) -> bool {
    matches!(
        op,
        RouteOperation::AddUnmarkedRule { .. }
            | RouteOperation::AddUnreachableDefault { .. }
            | RouteOperation::AddInterfaceDefault { .. }
    )
}
fn object_key(op: &RouteOperation) -> &'static str {
    if is_rule(op) {
        if family(op) == Family::Ipv4 {
            "rule4"
        } else {
            "rule6"
        }
    } else if matches!(
        op,
        RouteOperation::AddInterfaceDefault { .. }
            | RouteOperation::RemoveExactInterfaceDefault { .. }
    ) {
        if family(op) == Family::Ipv4 {
            "tun4"
        } else {
            "tun6"
        }
    } else if family(op) == Family::Ipv4 {
        "fallback4"
    } else {
        "fallback6"
    }
}
fn integer(value: Option<&Value>) -> Option<u32> {
    match value? {
        Value::Number(n) => u32::try_from(n.as_u64()?).ok(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}
fn standard_rule(row: &Value, priority: u32, table: u32) -> bool {
    let Some(row) = row.as_object() else {
        return false;
    };
    row.keys().all(|key| {
        matches!(
            key.as_str(),
            "priority" | "src" | "dst" | "table" | "protocol"
        )
    }) && integer(row.get("priority")) == Some(priority)
        && integer(row.get("table")) == Some(table)
        && ["src", "dst"].iter().all(|key| {
            row.get(*key)
                .is_none_or(|value| value.as_str() == Some("all"))
        })
}
fn exact_route(row: &Value, op: &RouteOperation, link: &OwnedLinkName) -> bool {
    let Some(row) = row.as_object() else {
        return false;
    };
    let (table, metric, unreachable) = match op {
        RouteOperation::AddUnreachableDefault { table, metric, .. }
        | RouteOperation::RemoveExactUnreachableDefault { table, metric, .. } => {
            (*table, *metric, true)
        }
        RouteOperation::AddInterfaceDefault { table, metric, .. }
        | RouteOperation::RemoveExactInterfaceDefault { table, metric, .. } => {
            (*table, *metric, false)
        }
        _ => return false,
    };
    row.keys().all(|key| {
        matches!(
            key.as_str(),
            "type" | "dst" | "table" | "protocol" | "metric" | "dev" | "flags" | "scope" | "pref"
        )
    }) && row.get("dst").and_then(Value::as_str) == Some("default")
        && integer(row.get("protocol")) == Some(192)
        && integer(row.get("metric")) == Some(metric)
        && row
            .get("table")
            .is_none_or(|value| integer(Some(value)) == Some(table))
        && row.get("flags").is_none_or(|value| {
            value.as_array().is_some_and(|flags| {
                flags.is_empty() || (!unreachable && flags.as_slice() == [json!("linkdown")])
            })
        })
        && if unreachable || family(op) == Family::Ipv6 {
            row.get("scope").is_none_or(|value| {
                matches!(value.as_str(), Some("global" | "universe"))
                    || integer(Some(value)) == Some(0)
            })
        } else {
            row.get("scope").is_some_and(|value| {
                value.as_str() == Some("link") || integer(Some(value)) == Some(253)
            })
        }
        && row
            .get("pref")
            .is_none_or(|value| value.as_str() == Some("medium"))
        && if unreachable {
            row.get("type").and_then(Value::as_str) == Some("unreachable")
                && (!row.contains_key("dev")
                    || (family(op) == Family::Ipv6
                        && row.get("dev").and_then(Value::as_str) == Some("lo")))
        } else {
            row.get("type")
                .is_none_or(|value| value.as_str() == Some("unicast"))
                && row.get("dev").and_then(Value::as_str) == Some(link.name.as_str())
        }
}
fn hex_id(value: &str, length: usize) -> bool {
    value.len() == length && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn check_rp_filter(own_link: &OwnedLinkName) -> Result<(), String> {
    fn read_mode(name: &str) -> Result<u32, String> {
        std::fs::read_to_string(format!("/proc/sys/net/ipv4/conf/{name}/rp_filter"))
            .map_err(|e| e.to_string())?
            .trim()
            .parse::<u32>()
            .map_err(|e| e.to_string())
    }
    let global = read_mode("all")?;
    for entry in std::fs::read_dir("/sys/class/net").map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "Non-UTF8 interface name")?;
        if name == "lo" || name == own_link.name {
            continue;
        }
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        {
            return Err(
                "Unrecognized live interface name; rp_filter prerequisite unresolved".into(),
            );
        }
        let flags =
            std::fs::read_to_string(entry.path().join("flags")).map_err(|e| e.to_string())?;
        let flags = u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16)
            .map_err(|e| e.to_string())?;
        if flags & 1 != 0 && global.max(read_mode(&name)?) == 1 {
            return Err(format!(
                "Strict reverse-path filtering on {name} is incompatible with the current owned-mark backend; no sysctl was changed"
            ));
        }
    }
    Ok(())
}

async fn collect<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> (Vec<u8>, bool, Option<String>) {
    let mut output = Vec::new();
    let mut complete = true;
    let mut buffer = [0u8; 8192];
    let deadline = tokio::time::Instant::now() + COMMAND_TIMEOUT + Duration::from_secs(5);
    loop {
        let read = match tokio::time::timeout_at(deadline, reader.read(&mut buffer)).await {
            Ok(read) => read,
            Err(_) => {
                return (
                    output,
                    false,
                    Some(
                        "Owned network program output did not close before its reader deadline"
                            .into(),
                    ),
                );
            }
        };
        match read {
            Ok(0) => return (output, complete, None),
            Ok(count) => {
                let accepted = count.min(limit.saturating_sub(output.len()));
                output.extend_from_slice(&buffer[..accepted]);
                if accepted < count {
                    complete = false;
                }
            }
            Err(error) => return (output, false, Some(error.to_string())),
        }
    }
}
async fn run_ip(argv: &[String], progress: &watch::Sender<String>) -> ChildReceipt {
    run_fixed_program(IP, argv, progress).await
}
async fn run_fixed_program(
    program: &str,
    argv: &[String],
    progress: &watch::Sender<String>,
) -> ChildReceipt {
    let mut receipt = ChildReceipt {
        started: false,
        exit_code: None,
        timed_out: false,
        stdout: String::new(),
        stderr: String::new(),
        stdout_complete: true,
        stderr_complete: true,
        errors: vec![],
    };
    let program = match crate::helper_setup::trusted_network_program(std::path::Path::new(program))
    {
        Ok(program) => program,
        Err(error) => {
            receipt.errors.push(error.to_string());
            return receipt;
        }
    };
    let mut command = tokio::process::Command::new(program);
    command
        .args(argv)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            receipt.errors.push(error.to_string());
            return receipt;
        }
    };
    receipt.started = true;
    let stdout = child
        .stdout
        .take()
        .map(|reader| tokio::spawn(collect(reader, MAX_OUTPUT)));
    let stderr = child
        .stderr
        .take()
        .map(|reader| tokio::spawn(collect(reader, MAX_ERROR)));
    let status = match tokio::time::timeout(COMMAND_TIMEOUT, child.wait()).await {
        Ok(status) => status,
        Err(_) => {
            receipt.timed_out = true;
            if let Err(error) = child.start_kill() {
                receipt.errors.push(format!("Owned ip child kill: {error}"));
            }
            child.wait().await
        }
    };
    // A wait error does not release the actual child handle. Retain it in this operation and
    // expose the unresolved join; never drop it and later infer successful closure from a PID.
    let mut status = status;
    loop {
        match status {
            Ok(status) => {
                receipt.exit_code = status.code();
                break;
            }
            Err(error) => {
                progress.send_replace(format!(
                    "Owned ip child {} has an unresolved wait: {error}",
                    child.id().unwrap_or(0)
                ));
                if receipt.errors.is_empty() {
                    receipt
                        .errors
                        .push(format!("Original owned ip child wait failed: {error}"));
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
                status = child.wait().await;
            }
        }
    }
    for (task, is_stdout) in [(stdout, true), (stderr, false)] {
        match task {
            Some(task) => match task.await {
                Ok((bytes, complete, error)) => {
                    let text = String::from_utf8(bytes);
                    let valid = text.is_ok();
                    let text = text.unwrap_or_else(|error| {
                        String::from_utf8_lossy(error.as_bytes()).into_owned()
                    });
                    if is_stdout {
                        receipt.stdout = text;
                        receipt.stdout_complete = complete && valid;
                    } else {
                        receipt.stderr = text;
                        receipt.stderr_complete = complete && valid;
                    }
                    if let Some(error) = error {
                        receipt.errors.push(error);
                    }
                }
                Err(error) => receipt
                    .errors
                    .push(format!("Owned network program output task: {error}")),
            },
            None => receipt.errors.push("Owned ip pipe unavailable".into()),
        }
    }
    receipt
}
async fn read_json(
    argv: &[String],
    progress: &watch::Sender<String>,
) -> Result<Vec<Value>, String> {
    let receipt = run_ip(argv, progress).await;
    if !receipt.successful() {
        return Err(format!(
            "Fixed ip observation did not close successfully: {receipt:?}"
        ));
    }
    let value: Value = serde_json::from_str(&receipt.stdout).map_err(|e| e.to_string())?;
    value
        .as_array()
        .cloned()
        .ok_or_else(|| "Expected bounded ip JSON array".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retained_executor_future_has_a_compile_time_send_witness() {
        fn require_send<T: Send>(_: T) {}
        fn witness(engine: Arc<Mutex<Engine>>) {
            require_send(async move {
                engine
                    .lock()
                    .await
                    .execute(RequestedOperation::DisableRequested)
                    .await
            });
        }
        // Type-check the actual retained actor future without constructing authority, opening
        // a helper, creating a TUN, or running any route/DNS operation.
        let _ = witness as fn(Arc<Mutex<Engine>>);
    }
    #[test]
    fn route_matching_rejects_extra_forwarding_selectors() {
        let link = OwnedLinkName {
            index: 17,
            name: "cvpn0".into(),
        };
        let operation = RouteOperation::AddInterfaceDefault {
            family: Family::Ipv4,
            table: 50000,
            interface_index: 17,
            metric: 10,
        };
        let mut row = json!({"dst":"default","dev":"cvpn0","protocol":"192","scope":"253","metric":10,"flags":[]});
        assert!(exact_route(&row, &operation, &link));
        row["gateway"] = json!("192.0.2.1");
        assert!(!exact_route(&row, &operation, &link));
        let ipv6 = RouteOperation::AddInterfaceDefault {
            family: Family::Ipv6,
            table: 50000,
            interface_index: 17,
            metric: 10,
        };
        let remove6 = RouteOperation::RemoveExactInterfaceDefault {
            family: Family::Ipv6,
            table: 50000,
            interface_index: 17,
            metric: 10,
        };
        assert_eq!(family(&ipv6), Family::Ipv6);
        assert_eq!(family(&remove6), Family::Ipv6);
        assert_eq!(object_key(&operation), "tun4");
        let mut row6 = json!({"dst":"default","dev":"cvpn0","protocol":"192","metric":10,"flags":[],"pref":"medium"});
        assert!(exact_route(&row6, &ipv6, &link));
        assert!(!exact_route(&row6, &operation, &link));
        row6["scope"] = json!("global");
        assert!(exact_route(&row6, &ipv6, &link));
        row6["gateway"] = json!("fd90::1");
        assert!(!exact_route(&row6, &ipv6, &link));
        row6.as_object_mut().unwrap().remove("gateway");
        row6["scope"] = json!("link");
        assert!(!exact_route(&row6, &ipv6, &link));
        assert_eq!(object_key(&ipv6), "tun6");
        assert_eq!(object_key(&ipv6), object_key(&remove6));
        assert!(!exact_route(&row, &ipv6, &link));
    }
    #[test]
    fn ordinary_local_rule_cannot_hide_an_extra_selector() {
        let mut row = json!({"priority":0,"src":"all","table":"255","protocol":"2"});
        assert!(standard_rule(&row, 0, 255));
        row["iif"] = json!("foreign0");
        assert!(!standard_rule(&row, 0, 255));
    }
    #[test]
    fn down_tun_route_is_observable_without_accepting_unrelated_flags() {
        let link = OwnedLinkName {
            index: 17,
            name: "cvpn0".into(),
        };
        let operation = RouteOperation::AddInterfaceDefault {
            family: Family::Ipv4,
            table: 50000,
            interface_index: 17,
            metric: 10,
        };
        let mut row = json!({"dst":"default","dev":"cvpn0","protocol":"192","scope":"253","metric":10,"flags":["linkdown"]});
        assert!(exact_route(&row, &operation, &link));
        row["flags"] = json!(["linkdown", "onlink"]);
        assert!(!exact_route(&row, &operation, &link));
    }
    #[test]
    fn ipv6_kernel_reject_loopback_is_not_a_forwarding_route() {
        let link = OwnedLinkName {
            index: 17,
            name: "cvpn0".into(),
        };
        let operation = RouteOperation::AddUnreachableDefault {
            family: Family::Ipv6,
            table: 50000,
            metric: 32760,
        };
        let mut row = json!({"type":"unreachable","dst":"default","dev":"lo","table":"50000","protocol":"192","metric":32760,"flags":[],"pref":"medium"});
        assert!(exact_route(&row, &operation, &link));
        row["type"] = json!("unicast");
        assert!(!exact_route(&row, &operation, &link));
    }
}
