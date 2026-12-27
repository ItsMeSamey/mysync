// SPDX-License-Identifier: GPL-3.0-only
//! BetterMail local actor boundary. Enrollment is not a record grant.
use super::*;
use centeral_owned_mail::{Apply, Position, ReceiveScope, ReceiveFailure, ReceiveTransaction, receive};
use centeral_sdk::protocol::{
    OwnedRecordActionV1 as Action, OwnedRecordChannelV1 as Channel, OwnedRecordPhaseV1 as State,
    OwnedRecordStatusV1 as Status,
};
use std::num::NonZeroU64;

/// Durable sender cursor keyed by the entire grant, channel and generation.
/// Initialize only in the initial channel claim. Never recreate missing state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendCursor {
    Confirmed(u64),
    Claimed(NonZeroU64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendOutcome {
    Pending,
    Confirmed,
}

fn outcome(
    seq: NonZeroU64,
    committed: u64,
    outstanding: Option<u64>,
) -> Result<SendOutcome, Error> {
    match (committed, outstanding) {
        (n, None) if n == seq.get() => Ok(SendOutcome::Confirmed),
        (n, Some(p)) if p == seq.get() && n.checked_add(1) == Some(p) => Ok(SendOutcome::Pending),
        _ => Err(Error::Uncertain),
    }
}

/// The app owns the mailbox revision, independently authenticated app-key
/// registry, AEAD and durable cursor. DataScope includes its exact current
/// proof binding; bind does not create or verify key material. DataKeyPolicy
/// must resolve that live registry independently of the supplied scope.
/// Return only an exact live binding to the separate channel and both approvals. Never
/// return an approval for a pending review or a recovered control receipt.
/// Each operation must run on the serialized mailbox actor with revocation
/// fencing at the point of admission. Uncertain outcomes require inspection.
pub trait MailActor: Journal + ReceiveTransaction<Decision> {
    fn bind(&self, receipt: &Receipt, channel: &Channel) -> Result<ReceiveScope<Decision>, Error>;
    /// Durable, one-shot claim. No automatic acceptance from a peer event.
    fn claim(&mut self, scope: &ReceiveScope<Decision>, channel: &Channel) -> Result<(), Error>;
    /// Atomically revalidate the live binding including the independent app
    /// key registry, compare the complete current cursor and durably replace
    /// it in the same transaction. A missing or
    /// mismatched row must fail. Uncertain persistence must never return Ok.
    /// A Claimed cursor survives cancellation, restart and lost IPC replies.
    fn compare_send(
        &mut self,
        scope: &ReceiveScope<Decision>,
        channel: &Channel,
        expected: SendCursor,
        next: SendCursor,
    ) -> Result<(), Error>;
    /// Read exactly this committed cache item using BetterMail's existing
    /// authenticated record codec. No caller-supplied plaintext or keys.
    fn sealed(
        &mut self,
        scope: &ReceiveScope<Decision>,
        sequence: NonZeroU64,
    ) -> Result<Vec<u8>, Error>;
}

fn check_scope(
    actor: &impl MailActor,
    r: &Receipt,
    c: &Channel,
) -> Result<ReceiveScope<Decision>, Error> {
    let a = &r.admission;
    if a.app_id != APP
        || c.proposal != r.proposal
        || c.proposal.app_id != APP
        || !c.operation.is_valid()
        || c.operation.namespace == c.proposal.operation.namespace
        || c.initiator_review.is_empty()
        || c.responder_review.is_empty()
    {
        return Err(Error::Invalid);
    }
    match a.role {
        Role::Initiator
            if r.phase == Phase::PeerAccepted
                && c.initiator_review == r.local_review_revision
                && r.peer_review_revision.as_ref() == Some(&c.responder_review) =>
        {
            ()
        }
        Role::Responder
            if r.phase == Phase::LocalAccepted
                && c.responder_review == r.local_review_revision
                && r.peer_review_revision.is_none() =>
        {
            ()
        }
        _ => return Err(Error::Changed),
    }
    let scope = actor.bind(r, c)?;
    let d = &scope.review.control;
    if d.admission() != a
        || !d.matches(&r.proposal)
        || d.direction() != scope.review.scope.direction
    {
        return Err(Error::Changed);
    }
    scope.revalidate_data_key(actor).map_err(|_| Error::LocalDenied)?;
    Ok(scope)
}

// After a one-shot local claim/remote action or durable cache receive,
// neither lost authority nor a changed key can prove failure to commit.
// Preserve the original claim/receipt; report uncertainty, never a retryable
// pre-admission denial. The caller's actor reconciles the exact old state.
fn post_admission_scope<T: Eq>(observed: Result<T, Error>, expected: &T) -> Result<(), Error> {
    if observed.as_ref() != Ok(expected) {
        return Err(Error::Uncertain);
    }
    Ok(())
}

impl Bridge {
    async fn record(&self, r: &Receipt, action: Action) -> Result<Status, Error> {
        if r.admission.app_id != APP || r.proposal.app_id != APP {
            return Err(Error::Invalid);
        }
        self.client
            .owned_record_v1(r.clone(), action)
            .await
            .map_err(|_| Error::Uncertain)
    }
    /// Read the exact pending channel for display. No accept or write.
    pub async fn incoming(&self, r: &Receipt) -> Result<Channel, Error> {
        if r.admission.role != Role::Responder || r.phase != Phase::LocalAccepted {
            return Err(Error::Invalid);
        }
        let status = self.record(r, Action::Inspect).await?;
        if status.phase != State::Pending
            || status.channel.proposal != r.proposal
            || status.channel.responder_review != r.local_review_revision
            || status.outstanding.is_some()
            || status.pending.is_some()
            || status.committed != 0
        {
            return Err(Error::Changed);
        }
        Ok(status.channel)
    }
    /// Called only by the explicit action for the displayed data operation.
    pub async fn establish(
        &self,
        actor: &mut impl MailActor,
        r: &Receipt,
        c: &Channel,
    ) -> Result<State, Error> {
        let scope = check_scope(actor, r, c)?;
        let (action, expected) = match r.admission.role {
            Role::Initiator => (
                Action::Open {
                    operation: c.operation.clone(),
                },
                State::Opening,
            ),
            Role::Responder => (Action::Accept { channel: c.clone() }, State::Ready),
        };
        actor.claim(&scope, c)?;
        let s = self.record(r, action).await?;
        if s.channel != *c
            || s.phase != expected
            || s.committed != 0
            || s.outstanding.is_some()
            || s.pending.is_some()
        {
            return Err(Error::Uncertain);
        }
        post_admission_scope(check_scope(actor, r, c), &scope)?;
        Ok(s.phase)
    }
    async fn live(
        &self,
        actor: &impl MailActor,
        r: &Receipt,
        c: &Channel,
    ) -> Result<(Status, ReceiveScope<Decision>), Error> {
        let scope = check_scope(actor, r, c)?;
        let s = self.record(r, Action::Inspect).await?;
        if s.channel != *c || s.phase != State::Ready || check_scope(actor, r, c)? != scope {
            return Err(Error::Changed);
        }
        Ok((s, scope))
    }
    pub async fn committed(
        &self,
        actor: &impl MailActor,
        r: &Receipt,
        c: &Channel,
    ) -> Result<u64, Error> {
        Ok(self.live(actor, r, c).await?.0.committed)
    }
    /// Resolve the original durable claim against the pinned provider.
    /// Pending and unknown outcomes retain the fence. No resubmission or
    /// cursor reset, even when Inspect shows no queued write.
    pub async fn reconcile_send(
        &self,
        actor: &mut impl MailActor,
        r: &Receipt,
        c: &Channel,
        seq: NonZeroU64,
    ) -> Result<SendOutcome, Error> {
        let (s, scope) = self.live(actor, r, c).await?;
        if scope.review.scope.direction != Direction::Send || s.pending.is_some() {
            return Err(Error::Changed);
        }
        let result = outcome(seq, s.committed, s.outstanding)?;
        let expected = SendCursor::Claimed(seq);
        let next = match result {
            SendOutcome::Pending => expected,
            SendOutcome::Confirmed => SendCursor::Confirmed(seq.get()),
        };
        actor.compare_send(&scope, c, expected, next)?;
        Ok(result)
    }

    /// Returns local enqueue only. Reconcile before sending the next record.
    pub async fn send(
        &self,
        actor: &mut impl MailActor,
        r: &Receipt,
        c: &Channel,
        seq: NonZeroU64,
    ) -> Result<(), Error> {
        let (s, scope) = self.live(actor, r, c).await?;
        if scope.review.scope.direction != Direction::Send
            || s.outstanding.is_some()
            || s.pending.is_some()
            || s.committed.checked_add(1) != Some(seq.get())
        {
            return Err(Error::Changed);
        }
        // Consume before the first possible write. Never undo a claim on
        // cancellation, an ambiguous reply, or an empty later inspection.
        actor.compare_send(
            &scope,
            c,
            SendCursor::Confirmed(s.committed),
            SendCursor::Claimed(seq),
        )?;
        // A retry must fail before the codec can be invoked again.
        let sealed = actor.sealed(&scope, seq).map_err(|_| Error::Uncertain)?;
        if sealed.is_empty()
            || sealed.len() > 65536
            || check_scope(actor, r, c).as_ref() != Ok(&scope)
        {
            return Err(Error::Uncertain);
        }
        let result = self
            .record(
                r,
                Action::Write {
                    channel: c.clone(),
                    sequence: seq.get(),
                    sealed,
                },
            )
            .await?;
        if result.channel != *c
            || result.phase != State::Ready
            || result.committed != s.committed
            || result.outstanding != Some(seq.get())
            || result.pending.is_some()
            || check_scope(actor, r, c).as_ref() != Ok(&scope)
        {
            // The admitted write may already have happened. A rotated key
            // cannot turn this into current success or permit resubmission.
            return Err(Error::Uncertain);
        }
        Ok(())
    }
    pub async fn receive_next(
        &self,
        actor: &mut impl MailActor,
        r: &Receipt,
        c: &Channel,
    ) -> Result<Option<Apply>, Error> {
        let (s, scope) = self.live(actor, r, c).await?;
        if scope.review.scope.direction != Direction::Receive || s.outstanding.is_some() {
            return Err(Error::LocalDenied);
        }
        let Some(record) = s.pending else {
            return Ok(None);
        };
        if record.is_empty() || record.len() > 65536 {
            return Err(Error::Invalid);
        }
        let sequence = s
            .committed
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or(Error::Invalid)?;
        let incoming = Position {
            scope,
            sequence,
            record,
        };
        let applied = receive(actor, &incoming).map_err(|failure| match failure {
            ReceiveFailure::Rejected(_) => Error::LocalDenied,
            ReceiveFailure::Uncertain => Error::Uncertain,
        })?;
        post_admission_scope(check_scope(actor, r, c), &incoming.scope)?;
        let reply = self
            .record(
                r,
                Action::Acknowledge {
                    channel: c.clone(),
                    sequence: sequence.get(),
                },
            )
            .await?;
        if reply.channel != *c || reply.committed != sequence.get() || reply.phase != State::Ready
            || check_scope(actor, r, c).as_ref() != Ok(&incoming.scope) {
            // An ACK already admitted is not retractable. Preserve the
            // app's durable receipt; stale key state is never a live success.
            return Err(Error::Uncertain);
        }
        Ok(Some(applied))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admitted_key_loss_or_rotation_is_uncertain() {
        use centeral_owned_mail::AppKeyBinding;
        // Synthetic public fingerprint/digest metadata only, not real keys
        // or a proof. Exercise the exact mapper used after Open/Accept and
        // durable receive, independently of the transport implementation.
        let original = AppKeyBinding::from_metadata(NonZeroU64::new(1).unwrap(), [1; 32], [2; 32], [3; 32]).unwrap();
        let rotated = AppKeyBinding::from_metadata(NonZeroU64::new(2).unwrap(), [1; 32], [2; 32], [4; 32]).unwrap();
        assert_eq!(post_admission_scope(Ok(original.clone()), &original), Ok(()));
        assert_eq!(post_admission_scope(Err(Error::LocalDenied), &original), Err(Error::Uncertain));
        assert_eq!(post_admission_scope(Err(Error::Changed), &original), Err(Error::Uncertain));
        assert_eq!(post_admission_scope(Ok(rotated), &original), Err(Error::Uncertain));
    }

    #[test]
    fn only_the_exact_sender_receipt_resolves_a_claim() {
        let seq = NonZeroU64::new(3).unwrap();
        assert_eq!(outcome(seq, 2, Some(3)), Ok(SendOutcome::Pending));
        assert_eq!(outcome(seq, 3, None), Ok(SendOutcome::Confirmed));
        for (ack, pending) in [
            (2, None),
            (1, Some(3)),
            (2, Some(4)),
            (3, Some(3)),
            (4, None),
            (u64::MAX, Some(3)),
        ] {
            assert_eq!(outcome(seq, ack, pending), Err(Error::Uncertain));
        }
    }
}
