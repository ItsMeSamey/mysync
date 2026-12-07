//! Durable caller intents. Refresh never creates a listener. These receipts
//! describe Provider ownership; list absence and transport errors prove no cleanup.
use super::*;
use centeral_sdk::protocol::{
    PersistentForwardOperationPhase as Phase, PersistentForwardOperationRecord as Receipt,
    PersistentForwardOperationRequest as Spec, PersistentForwardState, SessionOperationId,
    TransportForwardOperationRecord, UdpForwardCloseOutcome,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ForwardJournal {
    #[serde(default = "legacy_version", skip_serializing_if = "is_legacy_version")]
    version: u8,
    namespace: String,
    next_sequence: u64,
    pub(super) entries: BTreeMap<String, Intent>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Intent {
    operation_id: SessionOperationId,
    remote: RemoteTunnel,
    spec: Spec,
    receipt: Option<SavedReceipt>,
    close_requested: bool,
    /// Runtime permission only: restored intents must first find their durable
    /// original Provider record; a missing record does not authorize replay.
    #[serde(skip)]
    admitted_here: bool,
}

fn legacy_version() -> u8 {
    1
}
fn is_legacy_version(version: &u8) -> bool {
    *version == 1
}
fn tcp_transport() -> TunnelTransport {
    TunnelTransport::Tcp
}
fn is_tcp(transport: &TunnelTransport) -> bool {
    *transport == TunnelTransport::Tcp
}

impl Default for ForwardJournal {
    fn default() -> Self {
        Self {
            version: 1,
            namespace: String::new(),
            next_sequence: 0,
            entries: BTreeMap::new(),
        }
    }
}

/// Missing transport is the exact old TCP receipt shape; UDP is never decoded through a TCP projection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SavedReceipt {
    #[serde(default = "tcp_transport", skip_serializing_if = "is_tcp")]
    transport: TunnelTransport,
    #[serde(flatten)]
    operation: Receipt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    udp_close: Option<UdpForwardCloseOutcome>,
}
impl std::ops::Deref for SavedReceipt {
    type Target = Receipt;
    fn deref(&self) -> &Self::Target {
        &self.operation
    }
}
impl std::ops::DerefMut for SavedReceipt {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.operation
    }
}
impl From<Receipt> for SavedReceipt {
    fn from(operation: Receipt) -> Self {
        Self {
            transport: TunnelTransport::Tcp,
            operation,
            udp_close: None,
        }
    }
}
impl From<TransportForwardOperationRecord> for SavedReceipt {
    fn from(value: TransportForwardOperationRecord) -> Self {
        Self {
            transport: value.transport,
            operation: value.operation,
            udp_close: value.udp_close,
        }
    }
}
impl SavedReceipt {
    fn matches_transport(&self, transport: TunnelTransport) -> bool {
        self.transport == transport
            && match transport {
                TunnelTransport::Tcp => self.udp_close.is_none(),
                TunnelTransport::Udp => {
                    self.operation.close.is_none()
                        && self.udp_close.as_ref().is_none_or(|close| {
                            !close.forward_id.is_empty()
                                && (!close.local_session_closes_accepted
                                    || (close.pending_associations.is_empty()
                                        && close.untracked_cleanup_associations == 0))
                                && self
                                    .forward
                                    .as_ref()
                                    .is_none_or(|forward| forward.id == close.forward_id)
                        })
                }
            }
    }
    fn valid_terminal_claim(&self) -> bool {
        self.transport != TunnelTransport::Udp
            || !matches!(self.phase, Phase::Closed | Phase::Failed | Phase::Cancelled)
            || terminal(self)
    }
    fn udp_forward_id(&self) -> Option<&str> {
        self.forward
            .as_ref()
            .map(|forward| forward.id.as_str())
            .or_else(|| {
                self.udp_close
                    .as_ref()
                    .map(|close| close.forward_id.as_str())
            })
    }
}
fn terminal(receipt: &SavedReceipt) -> bool {
    if !receipt.matches_transport(receipt.transport) {
        return false;
    }
    match receipt.phase {
        Phase::Closed => match receipt.transport {
            TunnelTransport::Tcp => receipt.close.as_ref().is_some_and(|close| {
                close.local_closed
                    && close.remote_confirmed
                    && close.pending_connections.is_empty()
                    && close.untracked_cleanup_connections == 0
            }),
            TunnelTransport::Udp => receipt
                .udp_close
                .as_ref()
                .is_some_and(UdpForwardCloseOutcome::is_locally_closed),
        },
        Phase::Failed | Phase::Cancelled => {
            receipt.forward.is_none() && receipt.close.is_none() && receipt.udp_close.is_none()
        }
        _ => false,
    }
}

impl ForwardJournal {
    pub(super) fn format_version(&self) -> u8 {
        self.version
    }
    pub(super) fn mark_recovered(&mut self) {
        for intent in self.entries.values_mut() {
            intent.admitted_here = false;
            if let Some(receipt) = intent.receipt.as_mut() {
                receipt.provider_current = false;
            }
        }
    }

    pub(super) fn validate(&self, account: &str) -> Result<(), String> {
        if !matches!(self.version, 1 | 2)
            || self.entries.len() > MAX_FORWARDS
            || (!self.namespace.is_empty()
                && (!valid_hex(&self.namespace, 32) || self.next_sequence == 0))
            || (self.namespace.is_empty() && (!self.entries.is_empty() || self.next_sequence != 0))
        {
            return Err("Invalid listener recovery state; the original file is preserved".into());
        }
        for (id, intent) in &self.entries {
            if intent.operation_id.namespace != self.namespace
                || intent.operation_id.sequence == 0
                || intent.operation_id.sequence >= self.next_sequence
                || *id != intent.operation_id.sequence.to_string()
                || !valid_remote(&intent.remote)
                || (self.version == 1 && intent.remote.transport != TunnelTransport::Tcp)
                || intent.spec.tunnel_id != intent.remote.tunnel_id
                || intent.spec.local_port != 0
                || intent.receipt.as_ref().is_some_and(|receipt| {
                    !receipt.matches_transport(intent.remote.transport)
                        || !receipt.valid_terminal_claim()
                        || receipt.operation_id != intent.operation_id
                        || receipt.account_public_key != account
                        || receipt.provider_instance.is_empty()
                        || receipt
                            .request
                            .as_ref()
                            .is_some_and(|spec| spec != &intent.spec)
                        || (receipt.request.is_none() && receipt.phase != Phase::Cancelled)
                })
                || intent.spec.target
                    != if intent.remote.account_id == account {
                        Target::device(&intent.remote.device_id)
                    } else {
                        Target::account_device(&intent.remote.account_id, &intent.remote.device_id)
                    }
            {
                return Err("Invalid listener intent; the original file is preserved".into());
            }
        }
        Ok(())
    }

    fn allocate(&mut self, remote: RemoteTunnel, account: &str) -> Result<String, String> {
        if self.entries.len() >= MAX_FORWARDS {
            return Err("Close an existing listener before opening another".into());
        }
        if remote.transport == TunnelTransport::Udp {
            self.version = 2;
        }
        if self.namespace.is_empty() {
            self.namespace = hex::encode(rand::random::<[u8; 16]>());
            self.next_sequence = 1;
        }
        let sequence = self.next_sequence;
        self.next_sequence = sequence
            .checked_add(1)
            .ok_or("Listener sequence exhausted")?;
        let id = sequence.to_string();
        let target = if remote.account_id == account {
            Target::device(&remote.device_id)
        } else {
            Target::account_device(&remote.account_id, &remote.device_id)
        };
        let spec = Spec {
            target,
            tunnel_id: remote.tunnel_id.clone(),
            local_port: 0,
        };
        self.entries.insert(
            id.clone(),
            Intent {
                operation_id: SessionOperationId {
                    namespace: self.namespace.clone(),
                    sequence,
                },
                remote,
                spec,
                receipt: None,
                close_requested: false,
                admitted_here: true,
            },
        );
        Ok(id)
    }

    pub(super) fn rows(&self) -> Vec<Forward> {
        self.entries
            .iter()
            .map(|(id, intent)| {
                let receipt = intent.receipt.as_ref();
                let forward = receipt.and_then(|receipt| receipt.forward.as_ref());
                let current = receipt.is_some_and(|receipt| receipt.provider_current);
                let address_available = !intent.close_requested
                    && current
                    && receipt.is_some_and(|receipt| receipt.phase == Phase::Open)
                    && forward
                        .is_some_and(|forward| forward.state == PersistentForwardState::Listening);
                let status = if intent.close_requested {
                    if receipt.is_some_and(terminal) {
                        if intent.remote.transport == TunnelTransport::Udp {
                            "UDP port stopped; saving cleanup receipt".into()
                        } else {
                            "Closed; saving cleanup receipt".into()
                        }
                    } else if intent.remote.transport == TunnelTransport::Udp {
                        "UDP cleanup pending — retry Stop".into()
                    } else {
                        "Cleanup pending — retry Close to confirm both ends".into()
                    }
                } else if let Some(receipt) = receipt {
                    if !receipt.provider_current && !terminal(receipt) {
                        "Original Provider is unavailable; cleanup is unconfirmed".into()
                    } else {
                        match receipt.phase {
                            Phase::Open => forward.map_or_else(
                                || "Listener status unavailable".into(),
                                |forward| {
                                    let state = match forward.state {
                                        PersistentForwardState::Listening => "Listening",
                                        PersistentForwardState::Closing => "Closing",
                                        PersistentForwardState::CleanupPending => "Cleanup pending",
                                        PersistentForwardState::Closed => "Closed",
                                    };
                                    format!(
                                        "{} · {} active{} · {} accepted · {} pending cleanup",
                                        state,
                                        forward.active_connections,
                                        if intent.remote.transport == TunnelTransport::Udp {
                                            " UDP clients"
                                        } else {
                                            ""
                                        },
                                        forward.accepted_connections,
                                        forward
                                            .pending_cleanup_connections
                                            .saturating_add(forward.untracked_cleanup_connections)
                                    )
                                },
                            ),
                            Phase::Pending => "Opening; retry uses the same saved operation".into(),
                            Phase::Closing => "Closing; cleanup confirmation pending".into(),
                            Phase::Closed => {
                                if intent.remote.transport == TunnelTransport::Udp {
                                    "UDP port stopped".into()
                                } else {
                                    "Closed at both ends".into()
                                }
                            }
                            Phase::Failed => {
                                if intent.remote.transport == TunnelTransport::Udp {
                                    "UDP port could not open; Stop dismisses this receipt".into()
                                } else {
                                    "Listener could not open; Close dismisses this receipt".into()
                                }
                            }
                            Phase::Cancelled => "Cancelled before admission".into(),
                            Phase::Interrupted => {
                                "Original Provider is unavailable; cleanup is unconfirmed".into()
                            }
                        }
                    }
                } else {
                    "Opening outcome unknown; no new listener will be created by Refresh".into()
                };
                Forward {
                    transport: intent.remote.transport,
                    id: id.clone(),
                    host: forward.map_or_else(String::new, |f| f.host.clone()),
                    port: forward.map_or(0, |f| f.port),
                    display_name: intent.remote.display_name.clone(),
                    status,
                    recorded_error: if intent.remote.transport == TunnelTransport::Tcp {
                        forward.and_then(|record| record.last_error.clone())
                    } else {
                        None
                    },
                    address_available,
                    can_retry: intent.admitted_here
                        && !intent.close_requested
                        && receipt.is_none_or(|r| r.provider_current && r.phase == Phase::Pending),
                }
            })
            .collect()
    }
}

#[cfg(test)]
impl Forward {
    pub(in crate::app) fn render_fixture_tcp_public_feedback(
        accepted_connections: u64,
        last_error: Option<&str>,
    ) -> Self {
        let account = "a".repeat(64);
        let mut journal = ForwardJournal {
            namespace: "b".repeat(32),
            next_sequence: 1,
            ..Default::default()
        };
        let id = journal
            .allocate(
                RemoteTunnel {
                    account_id: account.clone(),
                    device_id: "c".repeat(64),
                    service_id: "d".repeat(32),
                    tunnel_id: "e".repeat(32),
                    display_name: "SSH control".into(),
                    transport: TunnelTransport::Tcp,
                },
                &account,
            )
            .unwrap();
        let intent = journal.entries.get_mut(&id).unwrap();
        intent.receipt = Some(
            Receipt {
                operation_id: intent.operation_id.clone(),
                account_public_key: account,
                provider_instance: "fixture-instance".into(),
                provider_current: true,
                request: Some(intent.spec.clone()),
                phase: Phase::Open,
                forward: Some(centeral_sdk::protocol::PersistentForwardRecord {
                    id: "fixture-tcp-forward".into(),
                    target: intent.spec.target.clone(),
                    tunnel_id: intent.spec.tunnel_id.clone(),
                    host: "127.0.0.1".into(),
                    port: 34527,
                    state: PersistentForwardState::Listening,
                    active_connections: 0,
                    accepted_connections,
                    pending_cleanup_connections: 0,
                    untracked_cleanup_connections: 0,
                    last_error: last_error.map(str::to_owned),
                }),
                close: None,
                error: None,
            }
            .into(),
        );
        journal.rows().pop().unwrap()
    }
}

impl Inner {
    pub(super) async fn open_forward(&mut self, remote: RemoteTunnel) -> Result<(), String> {
        // Do not silently create another listener when the prior click lost its reply.
        if self
            .forward_operations
            .entries
            .values()
            .any(|intent| intent.remote == remote)
        {
            return Err("This service already has a saved listener operation. Use its Retry or Close control".into());
        }
        let id = self.forward_operations.allocate(remote, &self.account_id)?;
        // Failure retains the ID and intent in memory. Retrying must save it again.
        self.save().await?;
        self.retry_operation(&id).await
    }

    pub(super) async fn retry_operation(&mut self, id: &str) -> Result<(), String> {
        let intent = self
            .forward_operations
            .entries
            .get(id)
            .cloned()
            .ok_or("Listener intent is no longer available")?;
        if !intent.admitted_here
            || intent.close_requested
            || intent
                .receipt
                .as_ref()
                .is_some_and(|r| !r.provider_current || r.phase != Phase::Pending)
        {
            return Err(
                "Refresh this saved operation or close it; it cannot be reopened automatically"
                    .into(),
            );
        }
        self.save().await?; // durable exact identity and fingerprint before every dispatch
        let receipt: SavedReceipt = match intent.remote.transport {
            TunnelTransport::Tcp => self
                .client
                .open_persistent_tcp_forward_operation(
                    intent.operation_id,
                    &self.account_id,
                    intent.spec.target,
                    &intent.spec.tunnel_id,
                    intent.spec.local_port,
                )
                .await
                .map_err(describe)?
                .into(),
            TunnelTransport::Udp => self
                .client
                .open_persistent_forward_operation(
                    intent.operation_id,
                    &self.account_id,
                    intent.spec.target,
                    &intent.spec.tunnel_id,
                    intent.spec.local_port,
                    TunnelTransport::Udp,
                )
                .await
                .map_err(describe)?
                .into(),
        };
        let opened = receipt.provider_current && receipt.phase == Phase::Open;
        self.accept_receipt(id, receipt)?;
        self.save().await?;
        if opened {
            Ok(())
        } else {
            Err(
                "Listener opening is not confirmed. Review the saved operation before retrying"
                    .into(),
            )
        }
    }

    fn accept_receipt(&mut self, id: &str, receipt: SavedReceipt) -> Result<(), String> {
        let intent = self
            .forward_operations
            .entries
            .get_mut(id)
            .ok_or("Listener intent is no longer available")?;
        if !receipt.matches_transport(intent.remote.transport)
            || !receipt.valid_terminal_claim()
            || receipt.operation_id != intent.operation_id
            || receipt.account_public_key != self.account_id
            || receipt
                .request
                .as_ref()
                .is_some_and(|request| request != &intent.spec)
            || (receipt.request.is_none() && receipt.phase != Phase::Cancelled)
            || intent
                .receipt
                .as_ref()
                .is_some_and(|old| old.provider_instance != receipt.provider_instance)
            || (intent.remote.transport == TunnelTransport::Udp
                && intent
                    .receipt
                    .as_ref()
                    .and_then(SavedReceipt::udp_forward_id)
                    .is_some_and(|id| receipt.udp_forward_id() != Some(id)))
        {
            return Err(
                "Listener receipt does not match the saved owner; recovery state is preserved"
                    .into(),
            );
        }
        intent.admitted_here = receipt.provider_current && receipt.phase == Phase::Pending;
        intent.receipt = Some(receipt);
        Ok(())
    }

    pub(super) async fn poll_operations(&mut self) -> Result<(), String> {
        let ids = self
            .forward_operations
            .entries
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for id in ids {
            let operation = self.forward_operations.entries[&id].operation_id.clone();
            let receipt: Option<SavedReceipt> =
                match self.forward_operations.entries[&id].remote.transport {
                    TunnelTransport::Tcp => self
                        .client
                        .get_persistent_tcp_forward_operation(operation, &self.account_id)
                        .await
                        .map_err(describe)?
                        .map(Into::into),
                    TunnelTransport::Udp => self
                        .client
                        .get_persistent_forward_operation(
                            operation,
                            &self.account_id,
                            TunnelTransport::Udp,
                        )
                        .await
                        .map_err(describe)?
                        .map(Into::into),
                };
            if let Some(receipt) = receipt {
                let changed =
                    self.forward_operations.entries[&id].receipt.as_ref() != Some(&receipt);
                self.accept_receipt(&id, receipt)?;
                if changed {
                    self.save().await?;
                }
            }
            // None is absence of a receipt, never permission to retry Open on a
            // replacement Provider or proof that any previous socket closed.
        }
        Ok(())
    }

    pub(super) async fn close_operation(&mut self, id: &str) -> Result<(), String> {
        let intent = self
            .forward_operations
            .entries
            .get_mut(id)
            .ok_or("Listener intent is no longer available")?;
        intent.close_requested = true;
        let operation = intent.operation_id.clone();
        let transport = intent.remote.transport;
        self.save().await?;
        let receipt: SavedReceipt = match transport {
            TunnelTransport::Tcp => self
                .client
                .close_persistent_tcp_forward_operation(operation, &self.account_id)
                .await
                .map_err(describe)?
                .into(),
            TunnelTransport::Udp => self
                .client
                .close_persistent_forward_operation(
                    operation,
                    &self.account_id,
                    TunnelTransport::Udp,
                )
                .await
                .map_err(describe)?
                .into(),
        };
        self.accept_receipt(id, receipt)?;
        self.save().await?;
        if !self
            .forward_operations
            .entries
            .get(id)
            .ok_or("Listener intent disappeared before cleanup confirmation")?
            .receipt
            .as_ref()
            .is_some_and(terminal)
        {
            return Err(
                "Listener cleanup is pending; its original owner and receipt are retained".into(),
            );
        }
        let retained = self
            .forward_operations
            .entries
            .remove(id)
            .ok_or("Listener intent disappeared before durable retirement")?;
        if let Err(error) = self.save().await {
            self.forward_operations.entries.insert(id.into(), retained);
            return Err(error);
        }
        let through = self
            .forward_operations
            .entries
            .values()
            .map(|intent| intent.operation_id.sequence)
            .min()
            .unwrap_or(self.forward_operations.next_sequence)
            .saturating_sub(1);
        if through > 0 {
            // Only a contiguous prefix whose terminal receipts were saved and
            // removed locally can be retired. Lost retirement reply is harmless;
            // later retirement retries the same or higher monotonically saved fence.
            let retired = if self.forward_operations.version == 2 {
                self.client
                    .retire_persistent_forward_operations_through(
                        &self.forward_operations.namespace,
                        through,
                        &self.account_id,
                    )
                    .await
            } else {
                self.client
                    .retire_persistent_tcp_forward_operations_through(
                        &self.forward_operations.namespace,
                        through,
                        &self.account_id,
                    )
                    .await
            };
            if retired.is_err() {
                let notice = "Closed listener receipts remain at the Provider; retirement will be retried after a later close";
                if !self.notices.iter().any(|existing| existing == notice) {
                    self.notices.push(notice.into());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::{
        PersistentForwardRecord, UdpForwardPendingAssociation, UdpRemoteSocketJoin,
    };

    fn account() -> String {
        "a".repeat(64)
    }
    fn remote(transport: TunnelTransport) -> RemoteTunnel {
        RemoteTunnel {
            account_id: account(),
            device_id: "fixture-device".into(),
            service_id: "b".repeat(32),
            tunnel_id: "c".repeat(32),
            display_name: "Fixture service".into(),
            transport,
        }
    }
    fn receipt(intent: &Intent) -> SavedReceipt {
        SavedReceipt {
            transport: intent.remote.transport,
            operation: Receipt {
                operation_id: intent.operation_id.clone(),
                account_public_key: account(),
                provider_instance: "fixture-instance".into(),
                provider_current: true,
                request: Some(intent.spec.clone()),
                phase: Phase::Open,
                forward: Some(PersistentForwardRecord {
                    id: "fixture-forward".into(),
                    target: intent.spec.target.clone(),
                    tunnel_id: intent.spec.tunnel_id.clone(),
                    host: "127.0.0.1".into(),
                    port: 12345,
                    state: PersistentForwardState::Listening,
                    active_connections: 2,
                    accepted_connections: 3,
                    pending_cleanup_connections: 0,
                    untracked_cleanup_connections: 0,
                    last_error: None,
                }),
                close: None,
                error: None,
            },
            udp_close: None,
        }
    }
    fn closed_udp() -> SavedReceipt {
        let mut journal = ForwardJournal::default();
        let id = journal
            .allocate(remote(TunnelTransport::Udp), &account())
            .unwrap();
        let mut value = receipt(&journal.entries[&id]);
        value.phase = Phase::Closed;
        value.forward.as_mut().unwrap().state = PersistentForwardState::Closed;
        value.udp_close = Some(UdpForwardCloseOutcome {
            forward_id: "fixture-forward".into(),
            local_listener_joined: true,
            local_workers_joined: true,
            local_session_closes_accepted: true,
            rejected_admissions: 0,
            remote_socket_join: UdpRemoteSocketJoin::NotObserved,
            pending_associations: vec![],
            untracked_cleanup_associations: 0,
            last_error: None,
        });
        value
    }

    #[test]
    fn legacy_tcp_journal_and_receipt_keep_their_serialized_shape() {
        let mut journal = ForwardJournal::default();
        let id = journal
            .allocate(remote(TunnelTransport::Tcp), &account())
            .unwrap();
        let saved = receipt(&journal.entries[&id]);
        assert_eq!(
            serde_json::to_value(&saved).unwrap(),
            serde_json::to_value(&saved.operation).unwrap()
        );
        journal.entries.get_mut(&id).unwrap().receipt = Some(saved);
        let encoded = serde_json::to_value(&journal).unwrap();
        assert!(encoded.get("version").is_none());
        let mut decoded: ForwardJournal = serde_json::from_value(encoded.clone()).unwrap();
        decoded.validate(&account()).unwrap();
        assert_eq!(serde_json::to_value(&decoded).unwrap(), encoded);
        assert_eq!(
            decoded.rows()[0].status,
            "Listening · 2 active · 3 accepted · 0 pending cleanup"
        );
        decoded.mark_recovered();
        assert!(!decoded.rows()[0].can_retry && !decoded.rows()[0].address_available);
    }

    #[test]
    fn first_udp_reservation_preserves_tcp_entries_and_keeps_mixed_version() {
        let mut journal = ForwardJournal::default();
        let tcp = journal
            .allocate(remote(TunnelTransport::Tcp), &account())
            .unwrap();
        let before = serde_json::to_value(&journal.entries[&tcp]).unwrap();
        let namespace = journal.namespace.clone();
        let udp = journal
            .allocate(remote(TunnelTransport::Udp), &account())
            .unwrap();
        assert_eq!(journal.format_version(), 2);
        assert_eq!(journal.namespace, namespace);
        assert_eq!(
            serde_json::to_value(&journal.entries[&tcp]).unwrap(),
            before
        );
        assert_eq!(journal.entries[&udp].operation_id.sequence, 2);
        journal.validate(&account()).unwrap();
        let mut encoded = serde_json::to_value(&journal).unwrap();
        encoded["version"] = serde_json::json!(1);
        assert!(
            serde_json::from_value::<ForwardJournal>(encoded)
                .unwrap()
                .validate(&account())
                .is_err()
        );
        journal.entries.clear();
        assert_eq!(
            journal.format_version(),
            2,
            "mixed retirement remains selected after rows are removed"
        );
    }

    #[test]
    fn udp_terminal_requires_every_local_cleanup_obligation() {
        let mut closed = closed_udp();
        closed.udp_close.as_mut().unwrap().rejected_admissions = 7;
        assert!(terminal(&closed));
        assert!(closed.close.is_none());
        let mut encoded = serde_json::to_value(&closed).unwrap();
        encoded["udp_close"]["remote_socket_join"] = serde_json::json!("confirmed");
        assert!(serde_json::from_value::<SavedReceipt>(encoded).is_err());
        for missing in 0..5 {
            let mut partial = closed.clone();
            let close = partial.udp_close.as_mut().unwrap();
            match missing {
                0 => close.local_listener_joined = false,
                1 => close.local_workers_joined = false,
                2 => close.local_session_closes_accepted = false,
                3 => close.untracked_cleanup_associations = 1,
                _ => close
                    .pending_associations
                    .push(UdpForwardPendingAssociation {
                        association_id: "opaque-association".into(),
                        operation_id: SessionOperationId {
                            namespace: "e".repeat(32),
                            sequence: 1,
                        },
                        session_id: None,
                    }),
            }
            assert!(!terminal(&partial));
            assert!(!partial.valid_terminal_claim());
            partial.phase = Phase::Closing;
            assert!(
                partial.valid_terminal_claim(),
                "pending cleanup must remain recoverable"
            );
        }
    }

    #[test]
    fn udp_reconstruction_retains_identity_and_never_authorizes_retry_or_address() {
        let mut journal = ForwardJournal::default();
        let id = journal
            .allocate(remote(TunnelTransport::Udp), &account())
            .unwrap();
        let saved = receipt(&journal.entries[&id]);
        let operation = saved.operation_id.clone();
        journal.entries.get_mut(&id).unwrap().receipt = Some(saved);
        assert!(journal.rows()[0].status.contains("2 active UDP clients"));
        let mut restored: ForwardJournal =
            serde_json::from_slice(&serde_json::to_vec(&journal).unwrap()).unwrap();
        restored.mark_recovered();
        restored.validate(&account()).unwrap();
        let row = restored.rows().remove(0);
        assert_eq!(row.transport, TunnelTransport::Udp);
        assert!(!row.address_available && !row.can_retry);
        let receipt = restored.entries[&id].receipt.as_ref().unwrap();
        assert_eq!(receipt.operation_id, operation);
        assert!(!receipt.provider_current && !terminal(receipt));
    }

    #[test]
    fn udp_journal_rejects_transport_mismatch_and_incomplete_terminal_claim() {
        let mut journal = ForwardJournal::default();
        let id = journal
            .allocate(remote(TunnelTransport::Udp), &account())
            .unwrap();
        let mut saved = receipt(&journal.entries[&id]);
        saved.transport = TunnelTransport::Tcp;
        journal.entries.get_mut(&id).unwrap().receipt = Some(saved.clone());
        assert!(journal.validate(&account()).is_err());
        saved.transport = TunnelTransport::Udp;
        saved.phase = Phase::Closed;
        journal.entries.get_mut(&id).unwrap().receipt = Some(saved);
        assert!(journal.validate(&account()).is_err());
        for (transport, expected) in [
            (
                TunnelTransport::Udp,
                "UDP port could not open; Stop dismisses this receipt",
            ),
            (
                TunnelTransport::Tcp,
                "Listener could not open; Close dismisses this receipt",
            ),
        ] {
            let mut journal = ForwardJournal::default();
            let id = journal.allocate(remote(transport), &account()).unwrap();
            let mut failed = receipt(&journal.entries[&id]);
            failed.phase = Phase::Failed;
            failed.forward = None;
            journal.entries.get_mut(&id).unwrap().receipt = Some(failed);
            journal.validate(&account()).unwrap();
            let row = journal.rows().remove(0);
            assert_eq!(row.status, expected);
            assert!(!row.address_available && !row.can_retry);
        }
    }

    #[test]
    fn udp_cancellation_is_not_a_fabricated_socket_closure() {
        let mut cancelled = closed_udp();
        cancelled.phase = Phase::Cancelled;
        cancelled.request = None;
        cancelled.forward = None;
        assert!(!terminal(&cancelled));
        cancelled.udp_close = None;
        assert!(terminal(&cancelled));
        assert!(cancelled.matches_transport(TunnelTransport::Udp));
        assert!(!cancelled.matches_transport(TunnelTransport::Tcp));
    }
}
