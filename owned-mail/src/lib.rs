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
#[derive(Clone, Eq, PartialEq)]
pub struct Position<T> {
    pub sequence: Revision,
    pub record: T,
}
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Apply {
    Commit,
    AlreadyCommitted,
}
/// Called only inside BetterMail's authenticated receive transaction. Load
/// the cursor scoped to this exact review, commit it with the cache mutation,
/// then acknowledge. Conflicting duplicates and sequence wrap fail closed.
pub fn classify<C: Eq, T: Eq>(
    review: &Review<C>,
    policy: &impl LocalPolicy<C>,
    stored: Option<&Position<T>>,
    incoming: &Position<T>,
) -> Result<Apply, Denied> {
    validate(review, policy)?;
    if review.scope.direction != Direction::Receive {
        return Err(Denied::Changed);
    }
    match stored {
        None if incoming.sequence.get() == 1 => Ok(Apply::Commit),
        Some(prev) if prev == incoming => Ok(Apply::AlreadyCommitted),
        Some(prev) if incoming.sequence <= prev.sequence => Err(Denied::Conflict),
        Some(prev) if prev.sequence.get().checked_add(1) == Some(incoming.sequence.get()) => {
            Ok(Apply::Commit)
        }
        _ => Err(Denied::Gap),
    }
}
