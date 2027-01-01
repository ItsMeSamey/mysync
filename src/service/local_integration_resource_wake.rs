//! A process-local pulse on the ordinary accepted resource mutation actor.
//! No socket, wire channel, durable notification cursor or ciphertext copy.
use super::*;
use std::sync::Weak;

const MAX_INTERESTS: usize = 128;
#[derive(Clone, Copy)]
enum WakeFilter { Any, WriterSlot, ControlHead }

fn control_head_resource(resource: &ResourceRecord) -> bool {
    resource.key.app_id == "app.smallthingz.control"
        && resource.key.resource_id == "account-only-v1:control.browser-sync.v1"
        && resource.kind == ResourceKind::KeyValue
}
fn control_head_key(resource: &ResourceRecord, key: &str, writer: &str) -> bool {
    control_head_resource(resource)
        && key.strip_prefix("writer/").and_then(|k| k.strip_suffix("/index")) == Some(writer)
}
/// Preserve candidate across the lifecycle lock even when no subscriber
/// exists at decode time: the first snapshot subscription may win that lock.
pub(in crate::service) fn control_head_candidate(resource: &ResourceRecord, op: &centeral_core::kv::KvOp) -> bool {
    control_head_resource(resource)
        && control_head_key(resource, &op.key, &hex::encode(op.revision.writer))
}
struct Interest {
    account: String,
    local: String,
    resource: ResourceRecord,
    filter: WakeFilter,
    // Only typed Control watches need a direct in-process event. The
    // ordinary FGS collector still shares its existing generic watch.
    control_signal: Option<Box<tokio::sync::Notify>>,
    pending: AtomicBool,
    active: AtomicBool,
}
impl Interest {
    fn matches(&self, state: &ServiceState, resource: &ResourceRecord) -> bool {
        self.active.load(Ordering::Acquire)
            && state.local_public_key == self.account
            && state.current_device_id == self.local
            && state.devices.iter().filter(|d| d.current && !d.revoked)
                .map(|d| d.id.as_str()).eq([self.local.as_str()])
            && &self.resource == resource
            && state.resources.iter().filter(|r| r.key == resource.key).eq([resource])
            && !state.pending_resource_deletions.contains(&resource.key)
            && scoped_local_owner(state, resource)
    }
}

/// Strong only in the original platform subscription. Caller identity and
/// install epoch must be checked by its retained OS adapter before each take.
pub struct ResourceWakeListener {
    service: CenteralService,
    receiver: watch::Receiver<u64>,
}
impl ResourceWakeListener {
    /// Single FGS event collector. No periodic storage query or duplicate
    /// transport. A bounded timeout permits the platform owner to retire.
    pub async fn wait(&mut self, timeout: std::time::Duration) -> Result<bool, String> {
        if self.service.local_integrations.closed.load(Ordering::Acquire) {
            return Err("Original resource wake owner retired".into());
        }
        let changed = tokio::time::timeout(timeout, self.receiver.changed()).await;
        if self.service.local_integrations.closed.load(Ordering::Acquire) {
            return Err("Original resource wake owner retired".into());
        }
        match changed {
            Ok(Ok(())) => Ok(true),
            Ok(Err(_)) => Err("Original resource wake owner retired".into()),
            Err(_) => Ok(false),
        }
    }
}
impl LocalIntegrationController {
    pub fn open_resource_wake_listener(&self) -> Result<ResourceWakeListener, String> {
        let service = self.service(false).map_err(|_| "Original Provider unavailable")?.clone();
        let receiver = service.local_integrations.resource_wake.change_receiver();
        Ok(ResourceWakeListener { service, receiver })
    }
}
pub struct ResourceWakeSubscription {
    interest: Arc<Interest>,
}
impl Drop for ResourceWakeSubscription {
    fn drop(&mut self) {
        self.interest.active.store(false, Ordering::Release);
    }
}
impl ResourceWakeSubscription {
    pub(in crate::service) async fn wait_control_head(&self) -> Result<(), &'static str> {
        let signal = self.interest.control_signal.as_ref().ok_or("Control head wake unavailable")?;
        signal.notified().await;
        if !self.interest.active.load(Ordering::Acquire) { return Err("Original Control head wake retired"); }
        Ok(())
    }
    pub(in crate::service) fn take_current(&self, state: &ServiceState) -> bool {
        if !self.interest.matches(state, &self.interest.resource) {
            self.interest.active.store(false, Ordering::Release);
            return false;
        }
        self.interest.pending.swap(false, Ordering::AcqRel)
    }
}

pub(in crate::service) struct Registry {
    interests: StdMutex<Vec<Weak<Interest>>>,
    closed: AtomicBool,
    changed: watch::Sender<u64>,
}
impl Registry {
    pub(in crate::service) fn new() -> Self {
        Self {
            interests: StdMutex::new(Vec::new()),
            closed: AtomicBool::new(false),
            changed: watch::channel(0).0,
        }
    }
    pub(in crate::service) fn subscribe(
        &self, state: &ServiceState, resource: ResourceRecord, writer_slot_only: bool,
    ) -> Result<ResourceWakeSubscription, &'static str> {
        self.subscribe_filtered(state, resource, if writer_slot_only { WakeFilter::WriterSlot } else { WakeFilter::Any })
    }
    pub(in crate::service) fn subscribe_control_heads(
        &self, state: &ServiceState, resource: ResourceRecord,
    ) -> Result<ResourceWakeSubscription, &'static str> {
        if !control_head_resource(&resource) { return Err("Control head resource invalid"); }
        self.subscribe_filtered(state, resource, WakeFilter::ControlHead)
    }
    fn subscribe_filtered(
        &self, state: &ServiceState, resource: ResourceRecord, filter: WakeFilter,
    ) -> Result<ResourceWakeSubscription, &'static str> {
        let interest = Arc::new(Interest {
            account: state.local_public_key.clone(),
            local: state.current_device_id.clone(),
            resource,
            filter,
            control_signal: matches!(filter, WakeFilter::ControlHead).then(|| Box::new(tokio::sync::Notify::new())),
            pending: AtomicBool::new(false),
            active: AtomicBool::new(true),
        });
        if !interest.matches(state, &interest.resource) {
            return Err("Original resource wake subscription unavailable");
        }
        let mut interests = self.interests.lock().map_err(|_| "Resource wake unavailable")?;
        if self.closed.load(Ordering::Acquire) { return Err("Original resource wake owner retired"); }
        interests.retain(|i| i.strong_count() != 0);
        if interests.len() >= MAX_INTERESTS {
            return Err("Resource wake subscription limit");
        }
        interests.push(Arc::downgrade(&interest));
        Ok(ResourceWakeSubscription { interest })
    }
    pub(in crate::service) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Ok(mut interests) = self.interests.lock() {
            for interest in interests.drain(..).filter_map(|i| i.upgrade()) {
                interest.active.store(false, Ordering::Release);
                if let Some(signal) = &interest.control_signal { signal.notify_one(); }
            }
        }
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }
    pub(in crate::service) fn has_interest(&self, key: &ResourceKey) -> bool {
        self.interests.lock().is_ok_and(|interests| interests.iter()
            .filter_map(Weak::upgrade)
            .any(|i| i.active.load(Ordering::Acquire) && &i.resource.key == key))
    }

    pub(in crate::service) fn capture(&self, state: &ServiceState, resource: &ResourceRecord,
        writer: [u8; 32], key: &str,
    ) -> Captured {
        let writer = hex::encode(writer);
        if self.closed.load(Ordering::Acquire) || !current_remote_writer(state, &writer) {
            return Captured(Vec::new(), writer);
        }
        #[cfg(feature = "gallery-owner-review")]
        if resource.key.app_id == gallery_owner::NAMESPACE {
            let Some(pair) = state.gallery_binding.as_ref().and_then(|b| b.current(state, resource)) else {
                return Captured(Vec::new(), writer);
            };
            if !pair.wakes(&state.current_device_id, &writer, key) {
                return Captured(Vec::new(), writer);
            }
        }
        let Ok(interests) = self.interests.lock() else { return Captured(Vec::new(), writer); };
        Captured(interests.iter().filter_map(Weak::upgrade)
            .filter(|i| i.matches(state, resource) && match i.filter { WakeFilter::Any => true, WakeFilter::WriterSlot => key == writer, WakeFilter::ControlHead => control_head_key(resource, key, &writer) }).map(|i| Arc::downgrade(&i)).collect(), writer)
    }
    pub(in crate::service) fn publish(&self, state: &ServiceState, resource: &ResourceRecord, captured: Captured) {
        if self.closed.load(Ordering::Acquire) || !current_remote_writer(state, &captured.1) { return; }
        let mut signalled = false;
        for interest in captured.0.into_iter().filter_map(|i| i.upgrade()) {
            if interest.matches(state, resource) && !interest.pending.swap(true, Ordering::AcqRel) {
                if let Some(signal) = &interest.control_signal {
                    signal.notify_one();
                } else {
                    signalled = true;
                }
            }
        }
        if signalled {
            self.changed.send_modify(|n| *n = n.wrapping_add(1));
        }
    }
    pub(in crate::service) fn change_receiver(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }
}
fn current_remote_writer(state: &ServiceState, writer: &str) -> bool {
    writer != state.current_device_id && state.devices.iter().filter(|d| d.id == writer && !d.revoked && !d.current).count() == 1
        && state.devices.iter().filter(|d| d.id == writer).count() == 1
}
pub(in crate::service) struct Captured(Vec<Weak<Interest>>, String);
impl Captured {
    pub(in crate::service) fn is_empty(&self) -> bool { self.0.is_empty() }
}

pub(in crate::service) fn changes_winner(
    old: Option<&centeral_core::kv::KvOp>, incoming: &centeral_core::kv::KvOp,
) -> bool {
    old.is_none_or(|old| incoming.revision > old.revision)
        && old.and_then(|old| old.value.as_deref()) != incoming.value.as_deref()
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_core::kv::{KvOp, Revision};
    #[test]
    fn pulse_is_coalesced_and_original_owner_only() {
        let local = "a".repeat(64);
        let peer = [2u8; 32];
        let resource = ResourceRecord {
            key: ResourceKey { app_id: "owned-test".into(), resource_id: "account-only-v1:state".into() },
            display_name: "State".into(), kind: ResourceKind::KeyValue,
            public_key: "c".repeat(64),
            metadata: BTreeMap::from([(centeral_sdk::protocol::ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(), centeral_sdk::protocol::ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into())]),
        };
        let mut state = ServiceState {
            local_public_key: "d".repeat(64), current_device_id: local.clone(),
            resources: vec![resource.clone()],
            devices: vec![
                DeviceRecord { id: local, name: "local".into(), platform: "test".into(), added_at: 1,last_seen_at: 1,current: true,revoked: false },
                DeviceRecord { id: hex::encode(peer), name: "peer".into(), platform: "test".into(), added_at: 1,last_seen_at: 1,current: false,revoked: false },
            ], ..Default::default()
        };
        state.resource_owners.insert(resource_entity_id(&resource.key), state.local_public_key.clone());
        let registry = Registry::new();
        let first = registry.subscribe(&state, resource.clone(), false).unwrap();
        let captured = registry.capture(&state, &resource, peer, "key");
        let successor = registry.subscribe(&state, resource.clone(), false).unwrap();
        registry.publish(&state, &resource, captured);
        assert!(first.take_current(&state));
        assert!(!first.take_current(&state));
        assert!(!successor.take_current(&state));
        let captured = registry.capture(&state, &resource, peer, "key");
        state.devices[1].revoked = true;
        registry.publish(&state, &resource, captured);
        assert!(!first.take_current(&state));
        state.devices[1].revoked = false;
        for _ in 0..2 {
            let captured = registry.capture(&state, &resource, peer, "key");
            registry.publish(&state, &resource, captured);
        }
        assert!(first.take_current(&state));
        assert!(!first.take_current(&state));
        registry.close();
        assert!(!successor.take_current(&state));
        assert!(registry.subscribe(&state, resource, false).is_err());
    }
    #[tokio::test]
    async fn control_heads_only_exact_remote_writer_index_and_coalesce() {
        let local = "a".repeat(64);
        let peer = [2u8; 32];
        let writer = hex::encode(peer);
        let resource = ResourceRecord {
            key: ResourceKey { app_id: "app.smallthingz.control".into(), resource_id: "account-only-v1:control.browser-sync.v1".into() },
            display_name: "Control".into(), kind: ResourceKind::KeyValue, public_key: "c".repeat(64),
            metadata: BTreeMap::from([(centeral_sdk::protocol::ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(), centeral_sdk::protocol::ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into())]),
        };
        let mut state = ServiceState {
            local_public_key: "d".repeat(64), current_device_id: local.clone(), resources: vec![resource.clone()],
            devices: vec![
                DeviceRecord { id: local.clone(), name: "local".into(), platform: "test".into(), added_at: 1,last_seen_at: 1,current: true,revoked: false },
                DeviceRecord { id: writer.clone(), name: "peer".into(), platform: "test".into(), added_at: 1,last_seen_at: 1,current: false,revoked: false },
            ], ..Default::default()
        };
        state.resource_owners.insert(resource_entity_id(&resource.key), state.local_public_key.clone());
        let registry = Registry::new();
        let head = format!("writer/{writer}/index");
        let op = KvOp { key: head.clone(), value: Some(vec![5]), revision: Revision { counter: 1, writer: peer } };
        assert!(control_head_candidate(&resource, &op));
        assert!(!registry.has_interest(&resource.key));
        let sub = registry.subscribe_control_heads(&state, resource.clone()).unwrap();
        let mut generic_rx = registry.change_receiver();
        for bad in [format!("writer/{writer}/blob/test/0"), format!("writer/{local}/index"), format!("{head}/")] {
            assert!(registry.capture(&state, &resource, peer, &bad).is_empty());
        }
        for _ in 0..2 {
            registry.publish(&state, &resource, registry.capture(&state, &resource, peer, &head));
        }
        // A typed-only receipt must not wake the generic Android FGS
        // collector; notify is retained even if the waiter arrives later.
        assert!(!generic_rx.has_changed().unwrap());
        assert!(tokio::time::timeout(std::time::Duration::from_secs(1),sub.wait_control_head()).await.unwrap().is_ok());
        assert!(sub.take_current(&state));
        assert!(!sub.take_current(&state));
        assert!(tokio::time::timeout(std::time::Duration::from_millis(1),sub.wait_control_head()).await.is_err());
        // Existing generic consumers still get their original global pulse.
        let generic=registry.subscribe(&state,resource.clone(),false).unwrap();
        registry.publish(&state,&resource,registry.capture(&state,&resource,peer,&head));
        assert!(generic_rx.has_changed().unwrap());
        generic_rx.borrow_and_update();
        assert!(generic.take_current(&state));
        assert!(sub.wait_control_head().await.is_ok());
        assert!(sub.take_current(&state));
        state.devices[1].revoked = true;
        assert!(registry.capture(&state, &resource, peer, &head).is_empty());
        registry.close();
        assert!(tokio::time::timeout(std::time::Duration::from_secs(1),sub.wait_control_head()).await.unwrap().is_err());
    }
    #[test]
    fn accepted_new_winner_only_opaque_content_change() {
        let op = |counter, value: Option<Vec<u8>>| KvOp { key: "writer".into(), value,
            revision: Revision { counter, writer: [2; 32] } };
        let old = op(5, Some(vec![1]));
        assert!(!changes_winner(Some(&old), &op(4, Some(vec![2]))));
        assert!(!changes_winner(Some(&old), &op(5, Some(vec![2]))));
        assert!(!changes_winner(Some(&old), &op(6, Some(vec![1]))));
        assert!(changes_winner(Some(&old), &op(6, Some(vec![2]))));
        assert!(changes_winner(Some(&old), &op(6, None)));
        assert!(!changes_winner(None, &op(6, None)));
        assert!(changes_winner(None, &op(6, Some(vec![]))));
    }
}
