// SPDX-License-Identifier: GPL-3.0-only
//! Typed control and record operations. No generic fallback or OAuth export.
#![forbid(unsafe_code)]
pub mod records;
use centeral_owned_mail::{Direction, Displayed, LocalPolicy, Review, Scope};
use centeral_sdk::{
    Client,
    protocol::{
        EnrollmentAdmissionV1 as Admission, EnrollmentControlRequestV1 as Request,
        EnrollmentControlResponseV1 as Response, EnrollmentDirectionV1 as Flow,
        EnrollmentDormantRetirementV1 as Dormant, EnrollmentLocalRoleV1 as Role,
        EnrollmentProposalV1 as Proposal, EnrollmentReceiptV1 as Receipt,
        EnrollmentReviewPhaseV1 as Phase, SessionOperationId as Operation,
    },
};

const APP: &str = "app.smallthingz.bettermail";
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum Error {
    Unavailable,
    Invalid,
    Changed,
    LocalDenied,
    Uncertain,
}

#[derive(Clone, Eq, PartialEq)]
pub enum Decision {
    Offer(Admission, Operation, Flow),
    Accept(Admission, Proposal),
}
impl Decision {
    fn admission(&self) -> &Admission {
        match self {
            Self::Offer(a, ..) | Self::Accept(a, _) => a,
        }
    }
    pub fn direction(&self) -> Direction {
        match self {
            Self::Offer(_, _, Flow::InitiatorSends) => Direction::Send,
            Self::Offer(..) => Direction::Receive,
            Self::Accept(_, p) if p.direction == Flow::InitiatorSends => Direction::Receive,
            Self::Accept(..) => Direction::Send,
        }
    }
    fn matches(&self, p: &Proposal) -> bool {
        let a = self.admission();
        p.app_id == APP
            && !p.id.is_empty()
            && p.operation.is_valid()
            && match self {
                Self::Offer(_, op, d) => {
                    p.initiator_device == a.local_device
                        && p.responder_device == a.peer_device
                        && p.direction == *d
                        && p.operation == *op
                }
                Self::Accept(_, original) => {
                    p.responder_device == a.local_device
                        && p.initiator_device == a.peer_device
                        && p == original
                }
            }
    }
}

/// Implement on the BetterMail account actor. reserve must atomically recheck
/// the complete local consent, claim the operation once and persist before
/// returning. finish must CAS the same reservation and current policy.
/// A lost reply leaves the original decision for explicit reconciliation.
pub trait Journal: LocalPolicy<Decision> {
    type Reservation;
    /// Check the monotonic deadline inside the durable claim transaction.
    /// An ambiguous write must return Uncertain, never LocalDenied.
    fn reserve(
        &mut self,
        review: &Review<Decision>,
        deadline: std::time::Instant,
    ) -> Result<Self::Reservation, Error>;
    /// Tombstone this exact local decision and its data route before any IPC.
    fn revoke(&mut self, receipt: &Receipt) -> Result<(), Error>;
    fn revoke_dormant(&mut self, receipt: &Dormant) -> Result<(), Error>;
    fn finish(&mut self, reservation: Self::Reservation, receipt: &Receipt) -> bool;
}

pub struct Pending<'a> {
    owner: &'a Bridge,
    displayed: Displayed<Decision>,
}
impl Pending<'_> {
    pub fn review(&self) -> &Review<Decision> {
        self.displayed.review()
    }
}
pub struct Bridge {
    client: Client,
}
impl Bridge {
    pub async fn attach(client: &Client) -> Result<Self, Error> {
        if client.app_id() != APP {
            return Err(Error::Invalid);
        }
        Ok(Self {
            client: client
                .pin_provider_generation()
                .await
                .map_err(|_| Error::Unavailable)?,
        })
    }
    async fn call(&self, cmd: Request) -> Result<Response, Error> {
        self.client
            .enrollment_control_v1(cmd)
            .await
            .map_err(|_| Error::Unavailable)
    }
    pub async fn capture(&self, peer: &str, role: Role) -> Result<Admission, Error> {
        if peer.is_empty() {
            return Err(Error::Invalid);
        }
        match self
            .call(Request::Capture {
                peer_device: peer.into(),
                role,
            })
            .await?
        {
            Response::Admission(a)
                if a.app_id == APP
                    && a.role == role
                    && a.peer_device == peer
                    && !a.local_device.is_empty()
                    && a.local_device != peer
                    && !a.account.is_empty()
                    && !a.provider_instance.is_empty()
                    && !a.registration_revision.is_empty()
                    && a.peer_transport_generation != 0 =>
            {
                Ok(a)
            }
            _ => Err(Error::Invalid),
        }
    }
    /// A separate explicit setup action for an existing owner. No invite,
    /// credential handling, account creation or implicit enrollment.
    pub async fn prepare_owner(&self, mut expected: Admission) -> Result<Admission, Error> {
        if !expected.owner_epoch.is_empty() || expected.app_id != APP {
            return Err(Error::Invalid);
        }
        match self
            .call(Request::PrepareOwner {
                expected: expected.clone(),
            })
            .await
        {
            Ok(Response::Admission(actual)) if !actual.owner_epoch.is_empty() => {
                expected.owner_epoch = actual.owner_epoch.clone();
                if actual == expected {
                    Ok(actual)
                } else {
                    Err(Error::Changed)
                }
            }
            _ => Err(Error::Uncertain),
        }
    }
    pub async fn status(&self, original: &Receipt) -> Result<Receipt, Error> {
        if original.admission.app_id != APP || original.proposal.app_id != APP {
            return Err(Error::Invalid);
        }
        let Response::Receipt(current) = self
            .call(Request::Status {
                expected: original.admission.clone(),
                id: original.proposal.id.clone(),
            })
            .await?
        else {
            return Err(Error::Invalid);
        };
        if current.admission != original.admission
            || current.proposal != original.proposal
            || current.local_review_revision != original.local_review_revision
            || (original.peer_review_revision.is_some()
                && original.peer_review_revision != current.peer_review_revision)
        {
            return Err(Error::Changed);
        }
        let advance = original.phase == Phase::Offered
            && current.phase == Phase::PeerAccepted
            && current.admission.role == Role::Initiator
            && current
                .peer_review_revision
                .as_ref()
                .is_some_and(|s| !s.is_empty());
        if !Self::valid_phase(
            current.admission.role,
            current.phase,
            current.peer_review_revision.as_deref(),
        ) || (current != *original && !advance && current.phase != Phase::Retired)
        {
            return Err(Error::Changed);
        }
        Ok(current)
    }
    /// The app must persist local revocation first. Provider retirement is
    /// local-only and says nothing about copies already held by the peer.
    pub async fn retire(
        &self,
        store: &mut impl Journal,
        mut expected: Receipt,
    ) -> Result<(), Error> {
        if expected.admission.app_id != APP || expected.proposal.app_id != APP {
            return Err(Error::Invalid);
        }
        store.revoke(&expected)?;
        let reply = self
            .call(Request::Retire {
                receipt: expected.clone(),
            })
            .await;
        expected.phase = Phase::Retired;
        match reply {
            Ok(Response::Receipt(r)) if r == expected => Ok(()),
            _ => Err(Error::Uncertain),
        }
    }
    pub async fn pending(&self, a: &Admission) -> Result<Vec<Proposal>, Error> {
        if a.role != Role::Responder || a.app_id != APP || a.owner_epoch.is_empty() {
            return Err(Error::Invalid);
        }
        match self
            .call(Request::Pending {
                expected: a.clone(),
            })
            .await?
        {
            Response::Pending(rows)
                if rows
                    .iter()
                    .map(|p| &p.id)
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    == rows.len()
                    && rows
                        .iter()
                        .all(|p| Decision::Accept(a.clone(), p.clone()).matches(p)) =>
            {
                Ok(rows)
            }
            _ => Err(Error::Invalid),
        }
    }
    pub async fn display(
        &self,
        policy: &impl LocalPolicy<Decision>,
        scope: Scope,
        control: Decision,
    ) -> Result<Pending<'_>, Error> {
        let a = control.admission();
        if a.owner_epoch.is_empty()
            || self.capture(&a.peer_device, a.role).await? != *a
            || scope.direction != control.direction()
        {
            return Err(Error::Changed);
        }
        match &control {
            Decision::Offer(_, op, _) if a.role == Role::Initiator && op.is_valid() => (),
            Decision::Accept(_, p)
                if a.role == Role::Responder && self.pending(a).await?.contains(p) =>
            {
                ()
            }
            _ => return Err(Error::Invalid),
        }
        let displayed = Displayed::present(Review { scope, control }, policy)
            .map_err(|_| Error::LocalDenied)?;
        Ok(Pending {
            owner: self,
            displayed,
        })
    }
    pub async fn confirm(
        &self,
        store: &mut impl Journal,
        pending: Pending<'_>,
    ) -> Result<Receipt, Error> {
        if !std::ptr::eq(pending.owner, self) {
            return Err(Error::Changed);
        }
        let deadline = pending.displayed.deadline();
        let review = pending
            .displayed
            .confirm(store)
            .map_err(|_| Error::LocalDenied)?;
        let d = &review.control;
        let a = d.admission();
        if review.scope.direction != d.direction() || a.app_id != APP || a.owner_epoch.is_empty() {
            return Err(Error::Invalid);
        }
        let cmd = match d {
            Decision::Offer(_, op, flow) if a.role == Role::Initiator && op.is_valid() => {
                Request::Offer {
                    expected: a.clone(),
                    operation: op.clone(),
                    direction: *flow,
                }
            }
            Decision::Accept(_, p) if a.role == Role::Responder && d.matches(p) => {
                Request::Accept {
                    expected: a.clone(),
                    proposal: p.clone(),
                }
            }
            _ => return Err(Error::Invalid),
        };
        let reservation = store.reserve(&review, deadline)?;
        if std::time::Instant::now() >= deadline {
            return Err(Error::Uncertain);
        }
        let Ok(Response::Receipt(r)) = self.call(cmd).await else {
            return Err(Error::Uncertain);
        };
        if r.admission != *a
            || !d.matches(&r.proposal)
            || r.local_review_revision.is_empty()
            || !matches!(
                (a.role, r.phase, r.peer_review_revision.as_deref()),
                (Role::Initiator, Phase::Offered, None)
                    | (Role::Responder, Phase::LocalAccepted, None)
            )
            || !store.finish(reservation, &r)
        {
            return Err(Error::Uncertain);
        }
        Ok(r)
    }
    /// Metadata reconciliation only. Never turn a recovered decision into an
    /// active receipt, retry an offer, or permit a mail write.
    fn validate_decision(&self, d: &Decision) -> Result<(), Error> {
        let a = d.admission();
        if a.app_id != APP
            || a.peer_device.is_empty()
            || a.local_device.is_empty()
            || a.peer_device == a.local_device
            || a.peer_transport_generation == 0
            || a.owner_epoch.is_empty()
            || a.provider_instance.is_empty()
            || a.registration_revision.is_empty()
            || a.account.is_empty()
        {
            return Err(Error::Invalid);
        }
        match d {
            Decision::Offer(_, op, _) if a.role == Role::Initiator && op.is_valid() => Ok(()),
            Decision::Accept(_, p) if a.role == Role::Responder && d.matches(p) => Ok(()),
            _ => Err(Error::Invalid),
        }
    }
    fn valid_phase(role: Role, phase: Phase, peer: Option<&str>) -> bool {
        match (role, phase, peer) {
            (Role::Responder, Phase::LocalAccepted | Phase::Retired, None)
            | (Role::Initiator, Phase::Offered | Phase::Retired, None) => true,
            (Role::Initiator, Phase::PeerAccepted | Phase::Retired, Some(v)) => !v.is_empty(),
            _ => false,
        }
    }
    /// Read the live original after a lost reply. No offer or acceptance is retried.
    pub async fn lookup(&self, d: &Decision) -> Result<Receipt, Error> {
        self.validate_decision(d)?;
        let a = d.admission();
        let cmd = match d {
            Decision::Offer(_, op, flow) => Request::LookupOperation {
                original: a.clone(),
                operation: op.clone(),
                direction: *flow,
            },
            Decision::Accept(_, p) => Request::LookupReview {
                original: a.clone(),
                proposal: p.clone(),
            },
        };
        let Response::Receipt(r) = self.call(cmd).await? else {
            return Err(Error::Invalid);
        };
        if r.admission != *a
            || r.local_review_revision.is_empty()
            || !d.matches(&r.proposal)
            || r.phase == Phase::Retired
            || !Self::valid_phase(a.role, r.phase, r.peer_review_revision.as_deref())
        {
            return Err(Error::Changed);
        }
        Ok(r)
    }
    pub async fn reconcile(&self, d: &Decision) -> Result<Dormant, Error> {
        let a = d.admission();
        self.validate_decision(d)?;
        let command = match d {
            Decision::Offer(_, operation, _) => Request::RecoverOperation {
                original: a.clone(),
                operation: operation.clone(),
            },
            Decision::Accept(_, proposal) => Request::RecoverReview {
                original: a.clone(),
                proposal: proposal.clone(),
            },
        };
        let Response::DormantRetirement(r) = self.call(command).await? else {
            return Err(Error::Invalid);
        };
        if r.account != a.account
            || r.owner_epoch != a.owner_epoch
            || r.original_provider_instance != a.provider_instance
            || r.registration_revision != a.registration_revision
            || r.original_local_policy_revision != a.local_policy_revision
            || r.local_review_revision.is_empty()
            || !d.matches(&r.proposal)
            || !Self::valid_phase(a.role, r.observed_phase, r.peer_review_revision.as_deref())
        {
            return Err(Error::Changed);
        }
        Ok(r)
    }
    pub async fn retire_dormant(
        &self,
        store: &mut impl Journal,
        original: &Dormant,
    ) -> Result<(), Error> {
        if original.proposal.app_id != APP
            || original.local_review_revision.is_empty()
            || original.proposal.id.is_empty()
            || !original.proposal.operation.is_valid()
        {
            return Err(Error::Invalid);
        }
        store.revoke_dormant(original)?;
        let mut expected = original.clone();
        expected.observed_phase = Phase::Retired;
        match self
            .call(Request::RetireRecovered {
                receipt: original.clone(),
            })
            .await
        {
            Ok(Response::DormantRetirement(r)) if r == expected => Ok(()),
            _ => Err(Error::Uncertain),
        }
    }
}
