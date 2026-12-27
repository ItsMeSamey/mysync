// SPDX-License-Identifier: Apache-2.0
//! Local mailbox review and replay policy. Never use the result as a channel
//! capability. The provider remains responsible for atomic IPC admission.
#![forbid(unsafe_code)]

pub mod app_key_proof;
use std::{
    num::NonZeroU64 as Revision,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Provider {
    Google,
    Microsoft,
}
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Direction {
    Send,
    Receive,
}

/// App-private row references. Never put mailbox identity or OAuth material
/// in the wire proposal. Every local approval transition advances a revision.
#[derive(Clone, Eq, PartialEq)]
pub struct Scope {
    pub provider: Provider,
    pub account: Revision,
    pub mailbox: Revision,
    pub uid_validity: Revision,
    pub oauth_revision: Revision,
    pub approval_revision: Revision,
    pub direction: Direction,
}
/// C must be the complete typed local admission and exact proposal. An app ID,
/// display string or device key alone does not capture provider replacement.
#[derive(Clone, Eq, PartialEq)]
pub struct Review<C> {
    pub scope: Scope,
    pub control: C,
}

/// These reads belong to one locked local account transaction. Never source
/// them from a peer, a persisted display snapshot or a cached UI boolean.
pub trait LocalPolicy<C> {
    fn google_consent(&self, account: Revision) -> Option<Revision>;
    fn microsoft_consent(&self, account: Revision) -> Option<Revision>;
    fn mailbox(&self, account: Revision, mailbox: Revision) -> Option<Scope>;
    fn current_control(&self) -> Option<&C>;
    fn direction(&self, control: &C) -> Direction;
}
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum Denied {
    Changed,
    Expired,
    LocalApproval,
    Conflict,
    Gap,
    Retired,
}

fn validate<C: Eq>(review: &Review<C>, policy: &impl LocalPolicy<C>) -> Result<(), Denied> {
    let scope = &review.scope;
    if policy.current_control().ok_or(Denied::Retired)? != &review.control
        || policy.direction(&review.control) != scope.direction
    {
        return Err(Denied::Changed);
    }
    let observed = match scope.provider {
        Provider::Google => policy.google_consent(scope.account),
        Provider::Microsoft => policy.microsoft_consent(scope.account),
    };
    if observed != Some(scope.oauth_revision)
        || policy.mailbox(scope.account, scope.mailbox).as_ref() != Some(scope)
    {
        return Err(Denied::LocalApproval);
    }
    Ok(())
}

/// One explicit review for an original proposal. No serialization, refresh or
/// automatic approval after owner rotation, revocation or process restart.
pub struct Displayed<C> {
    expected: Review<C>,
    until: Instant,
}
impl<C: Eq> Displayed<C> {
    pub fn present(review: Review<C>, policy: &impl LocalPolicy<C>) -> Result<Self, Denied> {
        validate(&review, policy)?;
        Ok(Self {
            expected: review,
            until: Instant::now() + Duration::from_secs(120),
        })
    }
    pub fn review(&self) -> &Review<C> {
        &self.expected
    }
    pub fn deadline(&self) -> Instant {
        self.until
    }
    /// Consume on explicit confirmation. Pass the exact control to the typed
    /// provider transaction. Never follow this with a generic session open.
    pub fn confirm(self, policy: &impl LocalPolicy<C>) -> Result<Review<C>, Denied> {
        validate(&self.expected, policy)?;
        if Instant::now() >= self.until {
            return Err(Denied::Expired);
        }
        Ok(self.expected)
    }
}
/// Versioned local *metadata* identity for an independently verified app-key
/// admission. These are fingerprints, not key material, and constructing this
/// value does NOT verify a proof or authorize a record. Never derive a live
/// admission from a wire proposal, remote device trust, or a stored digest.
/// The app's trusted key registry must resolve its independently authenticated
/// transcript and current local incarnation under the serialized actor lock.
pub const APP_KEY_BINDING_VERSION: u64 = 1;
pub const APP_KEY_BINDING_DOMAIN: &str = "centeral.owned-app-key-binding.v1";
#[derive(Clone, Eq, PartialEq)]
pub struct AppKeyBinding {
    // Non-reused local registry revision; rotate/revoke before new admission.
    registry_revision: Revision,
    local_fingerprint: [u8; 32],
    peer_fingerprint: [u8; 32],
    transcript_digest: [u8; 32],
}
impl AppKeyBinding {
    /// Shape checking only. An actual proof verifier/consent transaction must
    /// supply and retain the authenticated fingerprint/transcript identities.
    pub fn from_metadata(
        registry_revision: Revision,
        local_fingerprint: [u8; 32],
        peer_fingerprint: [u8; 32],
        transcript_digest: [u8; 32],
    ) -> Result<Self, Denied> {
        if local_fingerprint == [0; 32]
            || peer_fingerprint == [0; 32]
            || transcript_digest == [0; 32]
            || local_fingerprint == peer_fingerprint
        {
            return Err(Denied::Changed);
        }
        Ok(Self { registry_revision, local_fingerprint, peer_fingerprint, transcript_digest })
    }
    pub fn registry_revision(&self) -> Revision { self.registry_revision }
    pub fn local_fingerprint(&self) -> &[u8; 32] { &self.local_fingerprint }
    pub fn peer_fingerprint(&self) -> &[u8; 32] { &self.peer_fingerprint }
    pub fn transcript_digest(&self) -> &[u8; 32] { &self.transcript_digest }
}

/// Local, non-reused references to the two reviews and a *separate*
/// authenticated data operation. Session replacement advances generation.
/// The actor resolves these references from its authenticated context. The
/// independently verified app-key binding is part of every durable cursor.
#[derive(Clone, Eq, PartialEq)]
pub struct DataScope {
    pub grant_revision: Revision,
    pub local_review: Revision,
    pub peer_review: Revision,
    pub session: Revision,
    pub generation: Revision,
    pub app_key: AppKeyBinding,
}
#[derive(Clone, Eq, PartialEq)]
pub struct ReceiveScope<C> {
    pub review: Review<C>,
    pub data: DataScope,
}
/// A current proof-bearing app-key registry view, separate from LocalPolicy's
/// account/consent view and from the opaque proposed metadata. Resolve only
/// the actual current local row for this exact review, data operation and
/// mailbox; never return `scope.data.app_key` merely because it was supplied.
/// Missing/legacy, uncertain, expired, retired or replaced binding => None.
/// Proof must independently authenticate both app keys and the domain-separated
/// app/device/role/purpose/control+data-operation/review transcript. Neither
/// Provider enrollment nor OAuth consent alone is that proof. No default.
pub trait DataKeyPolicy<C>: LocalPolicy<C> {
    fn current_app_key(&self, scope: &ReceiveScope<C>) -> Option<AppKeyBinding>;
}
impl<C: Eq> ReceiveScope<C> {
    pub fn revalidate_data_key(&self, policy: &impl DataKeyPolicy<C>) -> Result<(), Denied> {
        validate(&self.review, policy)?;
        if policy.current_app_key(self).ok_or(Denied::Retired)? != self.data.app_key {
            return Err(Denied::Changed);
        }
        Ok(())
    }
}

/// A stored cursor includes complete authority and a verified immutable
/// wire identity; no second persisted ciphertext copy is required. Never
/// infer the old scope or wire identity from an incoming frame. Old cursor
/// formats without binding or verified wire identity remain inert.
#[derive(Clone, Eq, PartialEq)]
pub struct Position<C, T> {
    pub scope: ReceiveScope<C>,
    pub sequence: Revision,
    pub record: T,
}

/// App-owned identity of the exact authenticated envelope, not a peer
/// claimed hash, plaintext hash, provider receipt or key proof. The trusted
/// record codec computes SHA-256 over the same bytes it authenticates.
/// Constructing the metadata only checks shape, not authentication.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct WireIdentity {
    sha256: [u8; 32],
    length: u32,
}
impl WireIdentity {
    pub fn from_verified_digest(sha256: [u8; 32], length: usize) -> Result<Self, Denied> {
        if sha256 == [0; 32] || !(1..=65536).contains(&length) {
            return Err(Denied::Changed);
        }
        Ok(Self { sha256, length: length as u32 })
    }
    pub fn sha256(&self) -> &[u8; 32] { &self.sha256 }
    pub fn length(&self) -> usize { self.length as usize }
}

/// Obtained afresh from the trusted account actor for these exact received
/// bytes and sequence. The monotonic deadline is never persisted.
pub struct AuthenticatedGrant<C> {
    pub scope: ReceiveScope<C>,
    pub sequence: Revision,
    pub wire: WireIdentity,
    pub deadline: Instant,
}
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Apply {
    Commit,
    AlreadyCommitted,
}

/// Rejected asserts that no new durable cursor/cache commit took place in
/// this attempt; Uncertain may have committed and must be inspected by the
/// original actor. Neither authorizes ACK or automatic resubmission.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ReceiveFailure {
    Rejected(Denied),
    Uncertain,
}
impl From<Denied> for ReceiveFailure {
    fn from(denial: Denied) -> Self { Self::Rejected(denial) }
}

/// Implement only on the locked app receive transaction. Authenticate the
/// exact sealed bytes and sequence under the current independently admitted
/// app key/bilateral grant, and compute their SHA-256 and byte length there.
/// Never take the wire identity from a caller-supplied receipt. The recovered
/// cursor must independently requalify the immutable durable app record.
///
/// compare_and_commit atomically revalidates current grant, policy, key,
/// deadline, authenticated wire identity and exact stored cursor against
/// expected, even for duplicate ACKs. Publish application cache and cursor
/// together only for Commit. Return Uncertain whenever a publication or
/// durability barrier could have succeeded but cannot be proven. Do not
/// send ACK, reset the cursor, or repeat side effects on Uncertain.
pub trait ReceiveTransaction<C>: DataKeyPolicy<C> {
    fn authenticate(&self, incoming: &Position<C, Vec<u8>>) -> Result<AuthenticatedGrant<C>, Denied>;
    fn cursor(&self, scope: &ReceiveScope<C>) -> Result<Option<Position<C, WireIdentity>>, Denied>;
    fn compare_and_commit(
        &mut self,
        grant: &AuthenticatedGrant<C>,
        expected: Option<&Position<C, WireIdentity>>,
        incoming: &Position<C, Vec<u8>>,
        action: Apply,
    ) -> Result<(), ReceiveFailure>;
}

impl<C: Eq> AuthenticatedGrant<C> {
    pub fn check(
        &self,
        incoming: &Position<C, Vec<u8>>,
        policy: &impl DataKeyPolicy<C>,
    ) -> Result<(), Denied> {
        if self.scope != incoming.scope
            || self.sequence != incoming.sequence
            || self.wire.length() != incoming.record.len()
            || incoming.scope.review.scope.direction != Direction::Receive
        {
            return Err(Denied::Changed);
        }
        incoming.scope.revalidate_data_key(policy)?;
        if Instant::now() >= self.deadline {
            return Err(Denied::Expired);
        }
        Ok(())
    }
}

/// Only an exact successful durable transaction permits acknowledgement.
pub fn receive<C: Eq + Clone>(
    tx: &mut impl ReceiveTransaction<C>,
    incoming: &Position<C, Vec<u8>>,
) -> Result<Apply, ReceiveFailure> {
    if !(1..=65536).contains(&incoming.record.len()) {
        return Err(Denied::Changed.into());
    }
    let grant = tx.authenticate(incoming)?;
    grant.check(incoming, tx)?;
    let durable = Position {
        scope: grant.scope.clone(),
        sequence: grant.sequence,
        record: grant.wire,
    };
    let stored = tx.cursor(&grant.scope)?;
    let action = match stored.as_ref() {
        Some(prev) if prev.scope != grant.scope => return Err(Denied::Changed.into()),
        None if incoming.sequence.get() == 1 => Apply::Commit,
        Some(prev) if prev == &durable => Apply::AlreadyCommitted,
        Some(prev) if incoming.sequence <= prev.sequence => return Err(Denied::Conflict.into()),
        Some(prev) if prev.sequence.get().checked_add(1) == Some(incoming.sequence.get()) => {
            Apply::Commit
        }
        _ => return Err(Denied::Gap.into()),
    };
    grant.check(incoming, tx)?;
    tx.compare_and_commit(&grant, stored.as_ref(), incoming, action)?;
    Ok(action)
}

impl<C: Eq> Review<C> {
    /// Local check only. Does not establish a channel or authorize a write.
    pub fn revalidate(&self, p: &impl LocalPolicy<C>) -> Result<(), Denied> {
        validate(self, p)
    }
}
