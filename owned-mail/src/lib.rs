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
/// Local, non-reused references to the two reviews and a *separate*
/// authenticated data operation. Session replacement advances generation.
/// The actor resolves these references from its authenticated context.
#[derive(Clone, Eq, PartialEq)]
pub struct DataScope {
    pub grant_revision: Revision,
    pub local_review: Revision,
    pub peer_review: Revision,
    pub session: Revision,
    pub generation: Revision,
}
#[derive(Clone, Eq, PartialEq)]
pub struct ReceiveScope<C> {
    pub review: Review<C>,
    pub data: DataScope,
}
/// A stored cursor includes its complete authority and the exact immutable
/// record. Never infer the scope of an existing cursor from an incoming frame.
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
/// compare_and_commit must atomically verify the live grant, policy, deadline
/// and exact stored cursor against expected, even for duplicate ACKs. Publish
/// cache and cursor together only for Commit. Failure or ambiguous durability
/// returns Err and suppresses ACK. No external effects before the CAS.
pub trait ReceiveTransaction<C, T>: LocalPolicy<C> {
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
        policy: &impl LocalPolicy<C>,
    ) -> Result<(), Denied> {
        if self.scope != *scope || scope.review.scope.direction != Direction::Receive {
            return Err(Denied::Changed);
        }
        validate(&scope.review, policy)?;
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
