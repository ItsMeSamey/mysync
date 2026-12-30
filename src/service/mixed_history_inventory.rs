//! Exact bounded volatile metadata index for one local immutable core history.
//! Never stores payloads, remote coverage, or a sender watermark.
use sha2::{Digest, Sha256};
use std::mem::size_of;

pub(super) const MAX_INDEX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Identity {
    storage: [u8; 32],
    public_key: [u8; 32],
    // Caller-owned, non-reused local storage incarnation. It is NOT a peer generation.
    incarnation: u64,
}
impl Identity {
    pub(super) fn new(storage: &str, public_key: &str, incarnation: u64) -> Option<Self> {
        let mut storage_bytes = [0; 32];
        let mut public_key_bytes = [0; 32];
        hex::decode_to_slice(storage, &mut storage_bytes).ok()?;
        hex::decode_to_slice(public_key, &mut public_key_bytes).ok()?;
        if incarnation == 0 { return None; }
        Some(Self { storage: storage_bytes, public_key: public_key_bytes, incarnation })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BuildError {
    Budget,
    InvalidIdentity,
    NonContiguous,
    InvalidRow,
    Conflict,
    Poisoned,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Proof { Need, Have, MissingClock, Conflict }

#[derive(Clone, Copy, Debug)]
struct Row {
    id_offset: u32,
    id_len: u16,
    physical_index: u64,
    body_len: u64,
    digest: [u8; 32],
    mutation_clock: u64,
    kv_clock: u64,
}
fn id_bytes<'a>(arena: &'a [u8], row: &Row) -> &'a [u8] {
    let offset = row.id_offset as usize;
    &arena[offset..offset + usize::from(row.id_len)]
}
fn same_body(left: &Row, right: &Row) -> bool {
    left.body_len == right.body_len && left.digest == right.digest
        && left.mutation_clock == right.mutation_clock && left.kv_clock == right.kv_clock
}

#[derive(Debug)]
pub(super) struct Builder {
    identity: Identity,
    budget: usize,
    rows: Vec<Row>,
    ids: Vec<u8>,
    next_physical: u64,
    minimum_eof: u64,
    poisoned: bool,
}

#[derive(Debug)]
pub(super) struct Index {
    identity: Identity,
    budget: usize,
    // Sorted by exact ASCII ID, as existing logical log reads. Duplicate
    // identical payloads collapse to their first physical occurrence.
    rows: Vec<Row>,
    ids: Vec<u8>,
    physical_length: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Summary { pub(super) count: u64, pub(super) digest: [u8; 32] }

fn allocation_bytes(row_capacity: usize, id_capacity: usize) -> Option<usize> {
    row_capacity.checked_mul(size_of::<Row>())?.checked_add(id_capacity)
}
fn valid_id(id: &str) -> bool {
    // Keep exact ASCII case/ordering; existing mutation IDs may be 64, 96 or
    // 160 hex bytes. Do not silently canonicalize legacy hex. Caller separately
    // applies existing resource-bound valid_resource_mutation_id.
    matches!(id.len(), 64 | 96 | 160) && id.bytes().all(|b| b.is_ascii_hexdigit())
}
impl Builder {
    pub(super) fn new(identity: Identity, budget: usize) -> Self {
        Self { identity, budget: budget.min(MAX_INDEX_BYTES), rows: Vec::new(), ids: Vec::new(), next_physical: 0, minimum_eof: 0, poisoned: false }
    }
    /// Heap metadata capacity, not payload size. Use for shared cache admission.
    pub(super) fn allocated_bytes(&self) -> usize {
        allocation_bytes(self.rows.capacity(), self.ids.capacity()).unwrap_or(usize::MAX)
    }
    fn reserve(&mut self, id_len: usize) -> Result<(), BuildError> {
        let required_rows = self.rows.len().checked_add(1).ok_or(BuildError::Budget)?;
        let required_ids = self.ids.len().checked_add(id_len).ok_or(BuildError::Budget)?;
        let minimum_rows = required_rows.max(self.rows.capacity());
        let minimum_ids = required_ids.max(self.ids.capacity());
        if allocation_bytes(minimum_rows, minimum_ids).is_none_or(|n| n > self.budget) {
            return Err(BuildError::Budget);
        }
        if required_rows <= self.rows.capacity() && required_ids <= self.ids.capacity() { return Ok(()); }
        // Geometric growth, never request capacities beyond the combined
        // budget. At the final growth, divide remaining bytes between the
        // two arenas instead of repeated one-row reallocations.
        let old_rows = self.rows.capacity();
        let old_ids = self.ids.capacity();
        let mut row_target = if required_rows > old_rows { old_rows.saturating_mul(2).max(64).max(required_rows) } else { old_rows };
        let mut id_target = if required_ids > old_ids { old_ids.saturating_mul(2).max(4096).max(required_ids) } else { old_ids };
        if allocation_bytes(row_target, id_target).is_none_or(|n| n > self.budget) {
            let remaining = self.budget - allocation_bytes(minimum_rows, minimum_ids).ok_or(BuildError::Budget)?;
            if required_rows > old_rows && required_ids > old_ids {
                row_target = minimum_rows + (remaining / 2) / size_of::<Row>();
                id_target = minimum_ids + remaining / 2;
            } else if required_rows > old_rows {
                row_target = minimum_rows + remaining / size_of::<Row>();
                id_target = minimum_ids;
            } else {
                row_target = minimum_rows;
                id_target = minimum_ids + remaining;
            }
        }
        if row_target > old_rows {
            self.rows.try_reserve_exact(row_target - self.rows.len()).map_err(|_| BuildError::Budget)?;
        }
        if self.allocated_bytes() > self.budget { return Err(BuildError::Budget); }
        // Allocator over-allocation is not assumed away; clamp against actual
        // row capacity before allocating the second arena.
        let row_bytes = self.rows.capacity().checked_mul(size_of::<Row>()).ok_or(BuildError::Budget)?;
        let available_ids = self.budget.checked_sub(row_bytes).ok_or(BuildError::Budget)?;
        id_target = id_target.min(available_ids);
        if id_target < required_ids { return Err(BuildError::Budget); }
        if id_target > old_ids {
            self.ids.try_reserve_exact(id_target - self.ids.len()).map_err(|_| BuildError::Budget)?;
        }
        if self.allocated_bytes() > self.budget { return Err(BuildError::Budget); }
        Ok(())
    }
    /// One actual physical row, in exact backend scan order. The body is
    /// hashed immediately; only digest, length and required clock metadata kept.
    /// Any error invalidates the attempt: discard this Builder, do not finalize it.
    pub(super) fn push(&mut self, physical_index: u64, id: &str, payload: &[u8],
        mutation_clock: u64, kv_clock: u64) -> Result<(), BuildError>
    {
        if self.poisoned { return Err(BuildError::Poisoned); }
        let result = self.push_inner(physical_index,id,payload,mutation_clock,kv_clock);
        if result.is_err() { self.poisoned = true; }
        result
    }
    fn push_inner(&mut self, physical_index: u64, id: &str, payload: &[u8],
        mutation_clock: u64, kv_clock: u64) -> Result<(), BuildError>
    {
        if physical_index != self.next_physical { return Err(BuildError::NonContiguous); }
        if !valid_id(id) { return Err(BuildError::InvalidRow); }
        let next = physical_index.checked_add(1).ok_or(BuildError::InvalidRow)?;
        let body_len = u64::try_from(payload.len()).map_err(|_| BuildError::InvalidRow)?;
        self.reserve(id.len())?;
        let id_offset = u32::try_from(self.ids.len()).map_err(|_| BuildError::Budget)?;
        let id_len = u16::try_from(id.len()).map_err(|_| BuildError::InvalidRow)?;
        self.ids.extend_from_slice(id.as_bytes());
        self.rows.push(Row { id_offset, id_len, physical_index, body_len,
            digest: Sha256::digest(payload).into(), mutation_clock, kv_clock });
        self.next_physical = next;
        Ok(())
    }
    /// Requires the caller's real authoritative EOF observation under its
    /// lifecycle lock. An incomplete/failed scan is never a positive index.
    pub(super) fn finish(mut self, observed_eof: u64) -> Result<Index, BuildError> {
        if self.poisoned { return Err(BuildError::Poisoned); }
        if observed_eof != self.next_physical || observed_eof < self.minimum_eof { return Err(BuildError::NonContiguous); }
        let ids = &self.ids;
        self.rows.sort_unstable_by(|a, b| id_bytes(ids, a).cmp(id_bytes(ids, b)).then(a.physical_index.cmp(&b.physical_index)));
        for pair in self.rows.windows(2) {
            if id_bytes(ids, &pair[0]) == id_bytes(ids, &pair[1]) && !same_body(&pair[0], &pair[1]) {
                return Err(BuildError::Conflict);
            }
        }
        self.rows.dedup_by(|later, first| id_bytes(ids, later) == id_bytes(ids, first));
        Ok(Index { identity: self.identity, budget: self.budget, rows: self.rows, ids: self.ids,
            physical_length: self.next_physical })
    }
}
impl Index {
    pub(super) fn identity(&self) -> &Identity { &self.identity }
    pub(super) fn physical_length(&self) -> u64 { self.physical_length }
    pub(super) fn allocated_bytes(&self) -> usize {
        allocation_bytes(self.rows.capacity(), self.ids.capacity()).unwrap_or(usize::MAX)
    }
    pub(super) fn logical_count(&self) -> usize { self.rows.len() }
    /// Tail reuse is local-only. Caller must have proven the same immutable
    /// incarnation and appended tail (no replacement/truncate/delete) under
    /// lifecycle ownership. The resulting Builder still requires exact EOF.
    /// On any tail error, discard; never return the old index as full coverage.
    pub(super) fn begin_tail(self, current: &Identity, observed_length: u64) -> Result<Builder, BuildError> {
        if current != &self.identity { return Err(BuildError::InvalidIdentity); }
        if observed_length < self.physical_length { return Err(BuildError::NonContiguous); }
        Ok(Builder { identity: self.identity, budget: self.budget, rows: self.rows, ids: self.ids,
            next_physical: self.physical_length, minimum_eof: observed_length, poisoned: false })
    }
    /// Exact first physical occurrence, useful to reread a matching row
    /// from the authoritative backend without a linear scan. Metadata alone
    /// is not a claim that an externally corrupted backend remains readable.
    pub(super) fn physical_position(&self, id: &str) -> Option<u64> {
        let i = self.rows.binary_search_by(|r| id_bytes(&self.ids, r).cmp(id.as_bytes())).ok()?;
        Some(self.rows[i].physical_index)
    }
    /// Check a fresh actual backend read against the cached immutable
    /// metadata before reporting a positive page proof. A changed row
    /// invalidates the local index; caller must distinguish storage corruption.
    pub(super) fn matches_observed(&self, id: &str, position: u64, payload: &[u8]) -> bool {
        let Ok(i) = self.rows.binary_search_by(|r| id_bytes(&self.ids,r).cmp(id.as_bytes())) else { return false; };
        let row = &self.rows[i];
        let digest: [u8;32] = Sha256::digest(payload).into();
        row.physical_index == position && row.body_len == payload.len() as u64 && row.digest == digest
    }
    pub(super) fn prove(&self, id: &str, expected_digest: &[u8; 32], expected_len: Option<u64>,
        durable_mutation_clock: u64, durable_kv_clock: u64) -> Proof
    {
        if !valid_id(id) { return Proof::Conflict; }
        let Ok(i) = self.rows.binary_search_by(|r| id_bytes(&self.ids, r).cmp(id.as_bytes())) else { return Proof::Need; };
        let row = &self.rows[i];
        if &row.digest != expected_digest || expected_len.is_some_and(|n| n != row.body_len) { return Proof::Conflict; }
        if durable_mutation_clock < row.mutation_clock || durable_kv_clock < row.kv_clock { return Proof::MissingClock; }
        Proof::Have
    }
    /// Canonical logical append-history commitment. Both sides independently
    /// verify current authenticated scope and authoritative local durable
    /// clocks. Different physical insertion order and exact duplicate rows
    /// are equivalent only because actual log reads order/dedup by exact ID.
    /// A new summary wire mode/domain must be negotiated by the integration;
    /// never reinterpret the existing strict *physical* history summary.
    pub(super) fn summary(&self, canonical_scope: &[u8], durable_mutation_clock: u64,
        durable_kv_clock: u64) -> Option<Summary>
    {
        if self.rows.is_empty() || canonical_scope.is_empty() || canonical_scope.len() > 64 * 1024 { return None; }
        let mut hash = Sha256::new();
        hash.update(b"mysync.resource-inventory.logical-history.v1\0");
        hash.update((canonical_scope.len() as u64).to_be_bytes());
        hash.update(canonical_scope);
        let mut mutation_max = 0; let mut kv_max = 0;
        for row in &self.rows {
            if durable_mutation_clock < row.mutation_clock || durable_kv_clock < row.kv_clock { return None; }
            let id = id_bytes(&self.ids, row);
            hash.update(b"row\0"); hash.update((id.len() as u64).to_be_bytes()); hash.update(id);
            hash.update(row.body_len.to_be_bytes()); hash.update(row.digest);
            hash.update(row.mutation_clock.to_be_bytes()); hash.update(row.kv_clock.to_be_bytes());
            mutation_max = mutation_max.max(row.mutation_clock); kv_max = kv_max.max(row.kv_clock);
        }
        let count = u64::try_from(self.rows.len()).ok()?;
        hash.update(b"end\0"); hash.update(count.to_be_bytes());
        hash.update(mutation_max.to_be_bytes()); hash.update(kv_max.to_be_bytes());
        Some(Summary { count, digest: hash.finalize().into() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn identity(epoch: u64) -> Identity { Identity::new(&"11".repeat(32), &"22".repeat(32), epoch).unwrap() }
    fn id(n: u64) -> String { format!("{n:064x}") }
    fn build(rows: &[(u64, &[u8])]) -> Index {
        let mut b = Builder::new(identity(1), MAX_INDEX_BYTES);
        for (i, (n, payload)) in rows.iter().enumerate() { b.push(i as u64, &id(*n), payload, *n, 0).unwrap(); }
        b.finish(rows.len() as u64).unwrap()
    }
    #[test]
    fn mixed_order_and_identical_duplicates_have_exact_logical_summary() {
        let a = build(&[(3, b"three"), (1, b"one"), (2, b"two")]);
        let b = build(&[(2, b"two"), (3, b"three"), (1, b"one"), (2, b"two")]);
        assert_eq!(a.logical_count(), 3); assert_eq!(b.physical_length(), 4);
        assert_eq!(b.physical_position(&id(2)),Some(0));
        assert!(b.matches_observed(&id(2),0,b"two"));
        assert!(!b.matches_observed(&id(2),0,b"changed"));
        assert_eq!(a.summary(b"scope-a", 3, 0), b.summary(b"scope-a", 3, 0));
        assert_ne!(a.summary(b"scope-a", 3, 0), b.summary(b"scope-b", 3, 0));
        assert_ne!(a.summary(b"scope-a", 3, 0), build(&[(1,b"one"), (2,b"changed"), (3,b"three")]).summary(b"scope-a",3,0));
    }
    #[test]
    fn conflicting_duplicate_and_incomplete_eof_are_not_indexes() {
        let mut b = Builder::new(identity(1), MAX_INDEX_BYTES);
        b.push(0,&id(1),b"a",1,0).unwrap();
        b.push(1,&id(1),b"b",1,0).unwrap();
        assert!(matches!(b.finish(2),Err(BuildError::Conflict)));
        let mut b = Builder::new(identity(1), MAX_INDEX_BYTES);
        b.push(0,&id(1),b"a",1,0).unwrap();
        assert!(matches!(b.finish(2),Err(BuildError::NonContiguous)));
    }
    #[test]
    fn exact_hole_and_missing_durable_clock_never_claim_have() {
        let index = build(&[(1,b"one"), (9,b"nine")]);
        let digest: [u8;32] = Sha256::digest(b"nine").into();
        assert_eq!(index.prove(&id(5),&digest,None,999,999),Proof::Need);
        assert_eq!(index.prove(&id(9),&digest,Some(4),8,0),Proof::MissingClock);
        assert_eq!(index.prove(&id(9),&digest,Some(5),9,0),Proof::Conflict);
        assert_eq!(index.prove(&id(9),&digest,None,9,0),Proof::Have);
        assert!(index.summary(b"scope",8,0).is_none());
    }
    #[test]
    fn tail_requires_same_incarnation_and_contiguous_actual_eof() {
        let index = build(&[(3,b"three"), (1,b"one")]);
        assert!(matches!(index.begin_tail(&identity(2),2),Err(BuildError::InvalidIdentity)));
        let index = build(&[(3,b"three"), (1,b"one")]);
        assert!(matches!(index.begin_tail(&identity(1),1),Err(BuildError::NonContiguous)));
        let index = build(&[(3,b"three"), (1,b"one")]);
        let mut b = index.begin_tail(&identity(1),3).unwrap();
        assert!(matches!(b.push(3,&id(2),b"two",2,0),Err(BuildError::NonContiguous)));
        assert!(matches!(b.finish(2),Err(BuildError::Poisoned)));
        let index = build(&[(3,b"three"), (1,b"one")]);
        let b = index.begin_tail(&identity(1),3).unwrap();
        assert!(matches!(b.finish(2),Err(BuildError::NonContiguous)));
        // Caller discards failed attempts, starts again from real current state.
        let index = build(&[(3,b"three"), (1,b"one")]);
        let mut b = index.begin_tail(&identity(1),3).unwrap();
        b.push(2,&id(2),b"two",2,0).unwrap();
        assert_eq!(b.finish(3).unwrap().summary(b"scope",3,0),build(&[(1,b"one"),(2,b"two"),(3,b"three")]).summary(b"scope",3,0));
    }
    #[test]
    fn tail_conflicting_old_identity_is_detected() {
        let index = build(&[(3,b"three"), (1,b"one")]);
        let mut b = index.begin_tail(&identity(1),3).unwrap();
        b.push(2,&id(3),b"changed",3,0).unwrap();
        assert!(matches!(b.finish(3),Err(BuildError::Conflict)));
    }
    #[test]
    fn budget_counts_allocations_not_body_bytes() {
        let mut b = Builder::new(identity(1), 4096);
        let large = vec![0u8; 1_000_000];
        b.push(0,&id(1),&large,1,0).unwrap();
        assert!(b.allocated_bytes() <= 4096);
        let mut n=1u64;
        loop {
            match b.push(n,&id(n+1),b"x",n+1,0) {
                Ok(()) => { assert!(b.allocated_bytes() <= 4096); n+=1; }
                Err(BuildError::Budget) => break,
                Err(other) => panic!("unexpected {other:?}"),
            }
            assert!(n<100);
        }
        assert!(n>0);
    }
    #[test]
    fn exact_ascii_identity_not_numeric_hex_equivalence() {
        let mut b = Builder::new(identity(1),MAX_INDEX_BYTES);
        let upper = "AA".repeat(32); let lower="aa".repeat(32);
        b.push(0,&lower,b"lower",0,0).unwrap();
        b.push(1,&upper,b"upper",0,0).unwrap();
        let index=b.finish(2).unwrap();
        let digest: [u8;32] = Sha256::digest(b"upper").into();
        assert_eq!(index.logical_count(),2);
        assert_eq!(index.prove(&upper,&digest,None,0,0),Proof::Have);
        assert_eq!(index.prove(&lower,&digest,None,0,0),Proof::Conflict);
    }
}
