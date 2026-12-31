//! Local encrypted-registry recovery obligations, never transport authority.
//! No payload, path, credential, retry clock, or raw operational error is stored.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MAX_SCOPES: usize = 512;
const MAX_SCOPES_PER_PEER: usize = 32;
const MAX_PEER_INVENTORIES: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Direction { Outbound, Inbound }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Reason {
    LivePending,
    CommitUncertain,
    TransportExhausted,
    SemanticDeferred,
    Conflict,
    Incompatible,
    InventoryNeeded,
}

fn valid_hex64(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) struct Peer {
    local_account: String,
    remote_account: String,
    device: String,
    direction: Direction,
}
impl Peer {
    pub(super) fn new(local: &str, remote: &str, device: [u8; 32], direction: Direction) -> Option<Self> {
        let peer = Self { local_account: local.into(), remote_account: remote.into(), device: hex::encode(device), direction };
        peer.valid().then_some(peer)
    }
    fn valid(&self) -> bool {
        valid_hex64(&self.local_account) && valid_hex64(&self.remote_account) && valid_hex64(&self.device)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) struct Scope {
    // The existing resource storage-id digest; permits matching a real resource
    // change/backend-ready event without storing names, paths, or resource bytes.
    resource: String,
    // Exact peer-independent authority fingerprint. Group and owner are distinct.
    authority: String,
}
impl Scope {
    pub(super) fn new(resource: &str, owner: &str, fingerprint: &str, group_id: &str) -> Option<Self> {
        if !valid_hex64(resource) || !valid_hex64(owner) || !valid_hex64(fingerprint) || group_id.len() > 1024 { return None; }
        let mut hash = Sha256::new();
        hash.update(b"mysync-resource-recovery-debt-v1\0");
        for field in [resource, owner, fingerprint, group_id] {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field.as_bytes());
        }
        Some(Self { resource: resource.into(), authority: hex::encode(hash.finalize()) })
    }
    fn valid(&self) -> bool { valid_hex64(&self.resource) && valid_hex64(&self.authority) }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Scoped {
    peer: Peer,
    scope: Scope,
    reason: Reason,
    #[serde(default,skip_serializing_if="Option::is_none")]
    pending_mutation:Option<String>,
    revision: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Broad { peer: Peer, reason: Reason, revision: u64 }
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Global { direction: Direction, revision: u64 }

/// Bounded local debt. Sorted vectors keep JSON representation deterministic.
/// The overflow latch broadens work to exact inventory, never to full payload replay.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Ledger {
    revision: u64,
    scoped: Vec<Scoped>,
    peer_inventory: Vec<Broad>,
    provider_inventory: Vec<Global>,
}

/// Volatile observation of already persisted debt; never a durable wire receipt.
/// Caller MUST separately verify current live generation/account/authority and
/// complete actual post-send receiver inventory before using the matching clear.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Ticket { scope: TicketScope, revision: u64 }
#[derive(Clone, Debug, PartialEq, Eq)]
enum TicketScope { Resource(Peer, Scope), PeerInventory(Peer), ProviderInventory(Direction) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Trigger<'a> {
    NewGeneration,
    CapabilityChanged,
    RelevantResource(&'a str),
    BackendReady(&'a str),
    Explicit,
}
impl<'a> Trigger<'a> {
    fn resource(self) -> Option<&'a str> {
        match self { Self::RelevantResource(s) | Self::BackendReady(s) => Some(s), _ => None }
    }
    fn accepts(self, reason: Reason) -> bool {
        reason != Reason::Incompatible || matches!(self, Self::NewGeneration | Self::CapabilityChanged | Self::Explicit)
    }
}
fn valid_pending_id(scope:&Scope,id:&str)->bool{
    id.len()==160&&id.bytes().all(|b|b.is_ascii_hexdigit())&&id.get(80..144)==Some(scope.resource.as_str())
}
impl Ledger {
    #[cfg(test)]
    pub(super) fn owned_compact_pending_hash(&self)->Option<String>{
        let [row]=self.scoped.as_slice() else{return None};
        if row.reason!=Reason::LivePending{return None}
        row.pending_mutation.as_ref().map(|id|hex::encode(Sha256::digest(id.as_bytes())))
    }
    #[cfg(test)]
    pub(super) fn owned_compact_one_uncertain(&self,device:[u8;32],resource:&str)->bool{
        matches!(self.scoped.as_slice(),[row] if row.peer.device==hex::encode(device)
            &&row.scope.resource==resource&&row.reason==Reason::CommitUncertain&&row.pending_mutation.is_none())
            &&self.peer_inventory.is_empty()&&self.provider_inventory.is_empty()
    }
    #[cfg(test)]
    pub(super) fn owned_compact_revision(&self)->u64{self.revision}
    #[cfg(test)]
    pub(super) fn owned_compact_counts(&self)->(usize,usize,usize,usize){
        (self.scoped.len(),self.peer_inventory.len(),self.provider_inventory.len(),
         self.scoped.iter().filter(|r|r.pending_mutation.is_some()&&r.reason==Reason::LivePending).count())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.scoped.is_empty() && self.peer_inventory.is_empty() && self.provider_inventory.is_empty()
    }
    /// Validate untrusted persisted metadata before admitting it. No truncation.
    pub(super) fn valid(&self) -> bool {
        self.scoped.len() <= MAX_SCOPES && self.peer_inventory.len() <= MAX_PEER_INVENTORIES
            && self.provider_inventory.len() <= 2
            && self.scoped.windows(2).all(|w| (&w[0].peer, &w[0].scope) < (&w[1].peer, &w[1].scope))
            && self.peer_inventory.windows(2).all(|w| w[0].peer < w[1].peer)
            && self.provider_inventory.windows(2).all(|w| w[0].direction < w[1].direction)
            && self.scoped.iter().all(|r| r.peer.valid() && r.scope.valid() && r.reason != Reason::InventoryNeeded
                && (match r.reason{Reason::LivePending=>r.pending_mutation.as_deref().is_some_and(|id|valid_pending_id(&r.scope,id)),_=>r.pending_mutation.is_none()})
                && self.valid_revision(r.revision) && self.broad_index(&r.peer).is_err()
                && self.global_index(r.peer.direction).is_err()
                && self.scoped.iter().filter(|other| other.peer == r.peer).count() <= MAX_SCOPES_PER_PEER)
            && self.peer_inventory.iter().all(|r| r.peer.valid() && r.reason!=Reason::LivePending && self.valid_revision(r.revision)
                && self.global_index(r.peer.direction).is_err())
            && self.provider_inventory.iter().all(|r| self.valid_revision(r.revision))
    }
    fn valid_revision(&self, value: u64) -> bool { value != 0 && value <= self.revision }
    fn next(&mut self) -> Result<u64, &'static str> {
        let next = self.revision.checked_add(1).ok_or("resource recovery revision exhausted")?;
        self.revision = next;
        Ok(next)
    }
    fn scoped_index(&self, peer: &Peer, scope: &Scope) -> Result<usize, usize> {
        self.scoped.binary_search_by(|r| (&r.peer, &r.scope).cmp(&(peer, scope)))
    }
    fn broad_index(&self, peer: &Peer) -> Result<usize, usize> {
        self.peer_inventory.binary_search_by(|r| r.peer.cmp(peer))
    }
    fn global_index(&self, direction: Direction) -> Result<usize, usize> {
        self.provider_inventory.binary_search_by_key(&direction, |r| r.direction)
    }
    /// Record only new or changed semantic debt. Repeating the same failure is
    /// deliberately a no-op. Integrator commits only when true, atomically with
    /// existing state persistence; rollback this ledger on failed persistence.
    pub(super) fn record(&mut self, peer: &Peer, scope: &Scope, reason: Reason) -> Result<bool, &'static str> {
        if !peer.valid() || !scope.valid() || matches!(reason,Reason::InventoryNeeded|Reason::LivePending) { return Err("invalid resource recovery debt"); }
        if self.global_index(peer.direction).is_ok() { return Ok(false); }
        if let Ok(i) = self.broad_index(peer) {
            if self.peer_inventory[i].reason == Reason::Incompatible && reason != Reason::Incompatible {
                return self.record_peer_inventory(peer, Reason::InventoryNeeded);
            }
            return Ok(false);
        }
        match self.scoped_index(peer, scope) {
            Ok(i) => {
                if self.scoped[i].reason == reason { return Ok(false); }
                let revision = self.next()?;
                self.scoped[i].reason = reason;
                self.scoped[i].pending_mutation=None;
                self.scoped[i].revision = revision;
            }
            Err(i) => {
                let count = self.scoped.iter().filter(|r| &r.peer == peer).count();
                if count >= MAX_SCOPES_PER_PEER || self.scoped.len() >= MAX_SCOPES {
                    return self.record_peer_inventory(peer, Reason::InventoryNeeded);
                } else {
                    let revision = self.next()?;
                    self.scoped.insert(i, Scoped { peer: peer.clone(), scope: scope.clone(), reason, pending_mutation:None, revision });
                }
            }
        }
        Ok(true)
    }
    /// Coalesced pending obligation reserved in the existing local mutation
    /// transaction. Only the first no-prior-debt mutation has an exclusive
    /// ticket; a later mutation folds into full resource inventory.
    pub(super) fn record_live_pending(&mut self,peer:&Peer,scope:&Scope,mutation_id:&str)->Result<bool,&'static str>{
        if !peer.valid()||!scope.valid()||!valid_pending_id(scope,mutation_id){return Err("invalid pending live mutation identity")}
        if self.global_index(peer.direction).is_ok()||self.broad_index(peer).is_ok(){return Ok(false)}
        match self.scoped_index(peer,scope){
            Ok(i)=>{
                if self.scoped[i].reason!=Reason::LivePending||self.scoped[i].pending_mutation.as_deref()==Some(mutation_id){return Ok(false)}
                let revision=self.next()?;
                self.scoped[i].reason=Reason::CommitUncertain;self.scoped[i].pending_mutation=None;self.scoped[i].revision=revision;
            }
            Err(i)=>{
                if self.scoped.len()>=MAX_SCOPES||self.scoped.iter().filter(|r|&r.peer==peer).count()>=MAX_SCOPES_PER_PEER{
                    return self.record_peer_inventory(peer,Reason::InventoryNeeded)
                }
                let revision=self.next()?;
                self.scoped.insert(i,Scoped{peer:peer.clone(),scope:scope.clone(),reason:Reason::LivePending,pending_mutation:Some(mutation_id.into()),revision});
            }
        }
        Ok(true)
    }
    pub(super) fn exclusive_live_ticket(&self,peer:&Peer,scope:&Scope,mutation_id:&str)->Option<Ticket>{
        let i=self.scoped_index(peer,scope).ok()?;let row=&self.scoped[i];
        (row.reason==Reason::LivePending&&row.pending_mutation.as_deref()==Some(mutation_id))
            .then(||Ticket{scope:TicketScope::Resource(peer.clone(),scope.clone()),revision:row.revision})
    }
    pub(super) fn clear_verified_live(&mut self,ticket:&Ticket,mutation_id:&str)->bool{
        let TicketScope::Resource(peer,scope)=&ticket.scope else{return false};
        if self.exclusive_live_ticket(peer,scope,mutation_id).as_ref()!=Some(ticket){return false}
        self.clear_resource(ticket)
    }
    /// Real peer-level failure before a concrete resource could be selected.
    /// No fake resource key. Broad debt needs full authenticated peer inventory.
    pub(super) fn record_peer_inventory(&mut self, peer: &Peer, reason: Reason) -> Result<bool, &'static str> {
        if !peer.valid()||reason==Reason::LivePending { return Err("invalid resource recovery peer"); }
        if self.global_index(peer.direction).is_ok() { return Ok(false); }
        if let Ok(i) = self.broad_index(peer) {
            if self.peer_inventory[i].reason == reason { return Ok(false); }
            let revision = self.next()?;
            self.peer_inventory[i].reason = reason;
            self.peer_inventory[i].revision = revision;
            return Ok(true);
        }
        let revision = self.next()?;
        if self.peer_inventory.len() >= MAX_PEER_INVENTORIES {
            self.scoped.retain(|r| r.peer.direction != peer.direction);
            self.peer_inventory.retain(|r| r.peer.direction != peer.direction);
            let j = self.global_index(peer.direction).expect_err("global debt already checked");
            self.provider_inventory.insert(j, Global { direction: peer.direction, revision });
        } else {
            self.scoped.retain(|r| &r.peer != peer);
            let j = self.broad_index(peer).expect_err("peer debt already checked");
            self.peer_inventory.insert(j, Broad { peer: peer.clone(), reason, revision });
        }
        Ok(true)
    }
    /// A real committed local resource mutation invalidates any older observed
    /// proof of the matching debt. Call inside the same registry transaction,
    /// never from timer, duplicate Hello, read-only query, or retry attempt.
    pub(super) fn invalidate_resource(&mut self, local_account: &str, resource: &str) -> Result<bool, &'static str> {
        if !valid_hex64(local_account) || !valid_hex64(resource) { return Err("invalid resource recovery change"); }
        let exact = |r: &Scoped| r.peer.local_account == local_account && r.scope.resource == resource;
        let broad = |r: &Broad| r.peer.local_account == local_account;
        if !self.scoped.iter().any(exact) && !self.peer_inventory.iter().any(broad) && self.provider_inventory.is_empty() {
            return Ok(false);
        }
        let revision = self.next()?;
        for r in self.scoped.iter_mut().filter(|r| exact(r)) { r.revision = revision; }
        for r in self.peer_inventory.iter_mut().filter(|r| broad(r)) { r.revision = revision; }
        // A provider overflow may cover this account; err conservatively.
        for r in &mut self.provider_inventory { r.revision = revision; }
        Ok(true)
    }
    /// Authority/owner changes are a distinct committed event. Invalidate
    /// matching tickets; never use a revoked peer as a route merely due to debt.
    pub(super) fn invalidate_peer(&mut self, peer: &Peer) -> Result<bool, &'static str> {
        if !peer.valid() { return Err("invalid resource recovery peer"); }
        if !self.scoped.iter().any(|r| &r.peer == peer) && self.broad_index(peer).is_err() && self.global_index(peer.direction).is_err() {
            return Ok(false);
        }
        let revision = self.next()?;
        for r in self.scoped.iter_mut().filter(|r| &r.peer == peer) { r.revision = revision; }
        if let Ok(i) = self.broad_index(peer) { self.peer_inventory[i].revision = revision; }
        if let Ok(i) = self.global_index(peer.direction) { self.provider_inventory[i].revision = revision; }
        Ok(true)
    }
    /// Pure event admission, no state write, timer, transport, or authorization.
    /// Caller reauthorizes each peer/direction/scope on the current generation.
    pub(super) fn should_reopen(&self, peer: &Peer, trigger: Trigger<'_>) -> bool {
        if self.global_index(peer.direction).is_ok() { return true; }
        if let Ok(i) = self.broad_index(peer) { return trigger.accepts(self.peer_inventory[i].reason); }
        self.scoped.iter().any(|r| &r.peer == peer && trigger.accepts(r.reason)
            && trigger.resource().is_none_or(|resource| r.scope.resource == resource))
    }
    /// Existing broad/provider debt snapshot before selecting any resource.
    /// Scoped debt alone does not yield a broad ticket.
    pub(super) fn peer_ticket(&self, peer: &Peer) -> Option<Ticket> {
        if let Ok(i) = self.global_index(peer.direction) {
            return Some(Ticket { scope: TicketScope::ProviderInventory(peer.direction), revision: self.provider_inventory[i].revision });
        }
        if let Ok(i) = self.broad_index(peer) {
            return Some(Ticket { scope: TicketScope::PeerInventory(peer.clone()), revision: self.peer_inventory[i].revision });
        }
        None
    }
    pub(super) fn has_peer_debt(&self, peer: &Peer) -> bool {
        self.should_reopen(peer, Trigger::Explicit)
    }
    pub(super) fn ticket(&self, peer: &Peer, scope: &Scope) -> Option<Ticket> {
        if let Some(ticket) = self.peer_ticket(peer) { return Some(ticket); }
        let i = self.scoped_index(peer, scope).ok()?;
        Some(Ticket { scope: TicketScope::Resource(peer.clone(), scope.clone()), revision: self.scoped[i].revision })
    }
    /// Scope-level receipt only. A page receipt cannot clear a whole resource;
    /// caller must prove all rows of the exact resource, including tombstones.
    pub(super) fn clear_resource(&mut self, ticket: &Ticket) -> bool {
        let TicketScope::Resource(peer, scope) = &ticket.scope else { return false; };
        let Ok(i) = self.scoped_index(peer, scope) else { return false; };
        if self.scoped[i].revision != ticket.revision { return false; }
        self.scoped.remove(i);
        true
    }
    /// Complete authorized peer inventory only; never a single-resource proof.
    pub(super) fn clear_peer_inventory(&mut self, ticket: &Ticket) -> bool {
        let TicketScope::PeerInventory(peer) = &ticket.scope else { return false; };
        let Ok(i) = self.broad_index(peer) else { return false; };
        if self.peer_inventory[i].revision != ticket.revision { return false; }
        self.peer_inventory.remove(i);
        true
    }
    /// Complete provider-direction inventory across every currently authorized
    /// account/peer, not one peer reconnect. Until that exists, keep this latch.
    pub(super) fn clear_provider_inventory(&mut self, ticket: &Ticket) -> bool {
        let TicketScope::ProviderInventory(direction) = &ticket.scope else { return false; };
        let Ok(i) = self.global_index(*direction) else { return false; };
        if self.provider_inventory[i].revision != ticket.revision { return false; }
        self.provider_inventory.remove(i);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn peer(n: u8, direction: Direction) -> Peer {
        Peer::new(&"11".repeat(32), &"22".repeat(32), [n; 32], direction).unwrap()
    }
    fn scope(n: usize) -> Scope {
        Scope::new(&format!("{n:064x}"), &"33".repeat(32), &"44".repeat(32), "group").unwrap()
    }
    #[test]
    fn unchanged_failure_and_pure_triggers_do_not_rewrite() {
        let mut ledger = Ledger::default();
        let p = peer(1, Direction::Outbound);
        let s = scope(1);
        assert!(ledger.record(&p, &s, Reason::TransportExhausted).unwrap());
        let before = serde_json::to_vec(&ledger).unwrap();
        assert!(!ledger.record(&p, &s, Reason::TransportExhausted).unwrap());
        assert!(ledger.should_reopen(&p, Trigger::NewGeneration));
        assert!(ledger.should_reopen(&p, Trigger::BackendReady(&s.resource)));
        assert!(!ledger.should_reopen(&p, Trigger::RelevantResource(&scope(2).resource)));
        assert_eq!(serde_json::to_vec(&ledger).unwrap(), before);
        let reopened: Ledger = serde_json::from_slice(&before).unwrap();
        assert!(reopened.valid() && reopened.should_reopen(&p, Trigger::Explicit));
    }
    #[test]
    fn stale_receipt_cannot_clear_changed_debt_or_reverse_direction() {
        let mut ledger = Ledger::default();
        let p = peer(1, Direction::Outbound);
        let other = peer(1, Direction::Inbound);
        let s = scope(1);
        ledger.record(&p, &s, Reason::CommitUncertain).unwrap();
        ledger.record(&other, &s, Reason::Conflict).unwrap();
        let stale = ledger.ticket(&p, &s).unwrap();
        assert!(ledger.invalidate_resource(&p.local_account, &s.resource).unwrap());
        assert!(!ledger.clear_resource(&stale));
        let current = ledger.ticket(&p, &s).unwrap();
        assert!(ledger.clear_resource(&current));
        assert!(!ledger.clear_resource(&current));
        assert!(ledger.ticket(&other, &s).is_some());
        assert!(ledger.valid());
    }
    #[test]
    fn overflow_broadens_inventory_without_dropping_or_faking_receipt() {
        let mut ledger = Ledger::default();
        let p = peer(1, Direction::Outbound);
        let other = peer(1, Direction::Inbound);
        ledger.record(&other, &scope(1), Reason::Conflict).unwrap();
        for n in 0..MAX_SCOPES_PER_PEER { ledger.record(&p, &scope(n), Reason::CommitUncertain).unwrap(); }
        let old = ledger.ticket(&p, &scope(1)).unwrap();
        ledger.record(&p, &scope(MAX_SCOPES_PER_PEER), Reason::CommitUncertain).unwrap();
        assert!(!ledger.clear_resource(&old));
        let broad = ledger.ticket(&p, &scope(999)).unwrap();
        assert!(!ledger.clear_resource(&broad));
        assert!(ledger.invalidate_peer(&p).unwrap());
        assert!(!ledger.clear_peer_inventory(&broad));
        let current = ledger.ticket(&p, &scope(999)).unwrap();
        assert!(ledger.clear_peer_inventory(&current));
        assert!(ledger.ticket(&other, &scope(1)).is_some() && ledger.valid());
    }
    #[test]
    fn incompatible_waits_for_relevant_protocol_or_explicit_event() {
        let mut ledger = Ledger::default();
        let p = peer(1, Direction::Outbound);
        let s = scope(1);
        ledger.record(&p, &s, Reason::Incompatible).unwrap();
        assert!(!ledger.should_reopen(&p, Trigger::BackendReady(&s.resource)));
        assert!(!ledger.should_reopen(&p, Trigger::RelevantResource(&s.resource)));
        assert!(ledger.should_reopen(&p, Trigger::CapabilityChanged));
        assert!(ledger.should_reopen(&p, Trigger::NewGeneration));
        assert!(ledger.should_reopen(&p, Trigger::Explicit));
    }
    #[test]
    fn unscoped_incompatibility_coalesces_without_fake_resource() {
        let mut ledger = Ledger::default();
        let p = peer(42, Direction::Outbound);
        let s = scope(1);
        assert!(ledger.record_peer_inventory(&p, Reason::Incompatible).unwrap());
        assert!(!ledger.record_peer_inventory(&p, Reason::Incompatible).unwrap());
        assert!(!ledger.should_reopen(&p, Trigger::BackendReady(&s.resource)));
        assert!(ledger.should_reopen(&p, Trigger::CapabilityChanged));
        let old = ledger.ticket(&p, &s).unwrap();
        assert!(ledger.record(&p, &s, Reason::CommitUncertain).unwrap());
        assert!(ledger.should_reopen(&p, Trigger::BackendReady(&s.resource)));
        assert!(!ledger.clear_peer_inventory(&old));
    }
    #[test]
    fn provider_overflow_requires_provider_receipt() {
        let mut ledger = Ledger::default();
        let reverse = peer(255, Direction::Inbound);
        ledger.record(&reverse, &scope(0), Reason::Conflict).unwrap();
        for n in 0..=MAX_PEER_INVENTORIES {
            let p = peer(n as u8, Direction::Outbound);
            for s in 0..=MAX_SCOPES_PER_PEER { ledger.record(&p, &scope(s), Reason::CommitUncertain).unwrap(); }
        }
        let p = peer(254, Direction::Outbound);
        let ticket = ledger.ticket(&p, &scope(500)).unwrap();
        assert!(!ledger.clear_resource(&ticket) && !ledger.clear_peer_inventory(&ticket));
        assert!(ledger.should_reopen(&p, Trigger::NewGeneration));
        assert!(ledger.clear_provider_inventory(&ticket));
        assert!(ledger.ticket(&reverse, &scope(0)).is_some() && ledger.valid());
    }
    #[test]
    fn broad_snapshot_and_status_are_independent_of_resource_selection() {
        let mut ledger = Ledger::default();
        let p = peer(1, Direction::Outbound);
        let s = scope(1);
        assert!(!ledger.has_peer_debt(&p));
        ledger.record(&p, &s, Reason::Conflict).unwrap();
        assert!(ledger.has_peer_debt(&p));
        assert!(ledger.peer_ticket(&p).is_none());
        ledger.record_peer_inventory(&p, Reason::CommitUncertain).unwrap();
        let broad = ledger.peer_ticket(&p).unwrap();
        assert_eq!(ledger.ticket(&p, &s), Some(broad.clone()));
        assert!(!ledger.clear_resource(&broad));
        assert!(ledger.invalidate_peer(&p).unwrap());
        assert!(!ledger.clear_peer_inventory(&broad));
        assert!(ledger.has_peer_debt(&p));
    }
    #[test]
    fn invalid_persisted_order_and_revision_fail_closed() {
        let mut ledger = Ledger::default();
        let p = peer(1, Direction::Outbound);
        ledger.record(&p, &scope(1), Reason::Conflict).unwrap();
        ledger.record(&p, &scope(2), Reason::Conflict).unwrap();
        ledger.scoped.reverse();
        assert!(!ledger.valid());
        ledger.scoped.reverse();
        ledger.scoped[0].revision = 0;
        assert!(!ledger.valid());
    }
    #[test]
    fn exclusive_live_ticket_never_clears_folded_newer_or_prior_debt(){
        let mut ledger=Ledger::default();let p=peer(1,Direction::Outbound);let s=scope(1);
        let id=|n:u64|format!("{n:016x}{}{}{}","11".repeat(32),s.resource,"ab".repeat(8));
        let first=id(1);let second=id(2);
        assert!(ledger.record_live_pending(&p,&s,&first).unwrap());
        let old=ledger.exclusive_live_ticket(&p,&s,&first).unwrap();
        assert!(!ledger.record_live_pending(&p,&s,&first).unwrap());
        assert!(ledger.record_live_pending(&p,&s,&second).unwrap());
        assert!(!ledger.clear_verified_live(&old,&first));assert!(ledger.exclusive_live_ticket(&p,&s,&second).is_none());
        let full=ledger.ticket(&p,&s).unwrap();assert!(ledger.clear_resource(&full));
        assert!(ledger.record_live_pending(&p,&s,&second).unwrap());
        let exact=ledger.exclusive_live_ticket(&p,&s,&second).unwrap();assert!(ledger.clear_verified_live(&exact,&second));
        assert!(ledger.is_empty());assert!(ledger.valid());
    }

}
