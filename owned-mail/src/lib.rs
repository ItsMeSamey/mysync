// SPDX-License-Identifier: Apache-2.0
//! Local mailbox review and replay policy. Never use the result as a channel
//! capability. The provider remains responsible for atomic IPC admission.
#![forbid(unsafe_code)]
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

/// A stored cursor includes its complete authority and the exact immutable
/// record. Never infer the scope of an existing cursor from an incoming frame.
/// Binding-less old state is not compatible; keep it inert and do not delete
/// or adopt it by supplying a newly generated binding.
#[derive(Clone, Eq, PartialEq)]
pub struct Position<C, T> {
    pub scope: ReceiveScope<C>,
    pub sequence: Revision,
    pub record: T,
}
/// Obtained afresh from the trusted account actor for this record. The
/// monotonic session deadline is process-local and must not be persisted.
pub struct AuthenticatedGrant<C> {
    pub scope: ReceiveScope<C>,
    pub deadline: Instant,
}
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Apply {
    Commit,
    AlreadyCommitted,
}

/// Implement only on the locked BetterMail receive transaction. Authenticate
/// the complete record and sequence under a current, independently admitted
/// data channel and bilateral grant. Never derive that grant from the frame,
/// a pending proposal, a recovery receipt or an OAuth revision alone.
///
/// compare_and_commit must atomically verify the live grant, policy, current
/// independent app-key registry binding, deadline and exact stored cursor
/// against expected, even for duplicate ACKs. Publish
/// cache and cursor together only for Commit. Failure or ambiguous durability
/// returns Err and suppresses ACK. No external effects before the CAS.
pub trait ReceiveTransaction<C, T>: DataKeyPolicy<C> {
    fn authenticate(&self, incoming: &Position<C, T>) -> Result<AuthenticatedGrant<C>, Denied>;
    fn cursor(&self, scope: &ReceiveScope<C>) -> Result<Option<Position<C, T>>, Denied>;
    fn compare_and_commit(
        &mut self,
        grant: &AuthenticatedGrant<C>,
        expected: Option<&Position<C, T>>,
        incoming: &Position<C, T>,
        action: Apply,
    ) -> Result<(), Denied>;
}

impl<C: Eq> AuthenticatedGrant<C> {
    pub fn check(
        &self,
        scope: &ReceiveScope<C>,
        policy: &impl DataKeyPolicy<C>,
    ) -> Result<(), Denied> {
        if self.scope != *scope || scope.review.scope.direction != Direction::Receive {
            return Err(Denied::Changed);
        }
        scope.revalidate_data_key(policy)?;
        if Instant::now() >= self.deadline {
            return Err(Denied::Expired);
        }
        Ok(())
    }
}

/// Only Ok from this transaction allows acknowledgement.
pub fn receive<C: Eq, T: Eq>(
    tx: &mut impl ReceiveTransaction<C, T>,
    incoming: &Position<C, T>,
) -> Result<Apply, Denied> {
    let grant = tx.authenticate(incoming)?;
    grant.check(&incoming.scope, tx)?;
    let stored = tx.cursor(&grant.scope)?;
    let action = match stored.as_ref() {
        Some(prev) if prev.scope != grant.scope => return Err(Denied::Changed),
        None if incoming.sequence.get() == 1 => Apply::Commit,
        Some(prev) if prev == incoming => Apply::AlreadyCommitted,
        Some(prev) if incoming.sequence <= prev.sequence => return Err(Denied::Conflict),
        Some(prev) if prev.sequence.get().checked_add(1) == Some(incoming.sequence.get()) => {
            Apply::Commit
        }
        _ => return Err(Denied::Gap),
    };
    grant.check(&incoming.scope, tx)?;
    tx.compare_and_commit(&grant, stored.as_ref(), incoming, action)?;
    Ok(action)
}

impl<C: Eq> Review<C> {
    /// Local check only. Does not establish a channel or authorize a write.
    pub fn revalidate(&self, p: &impl LocalPolicy<C>) -> Result<(), Denied> {
        validate(self, p)
    }
}
