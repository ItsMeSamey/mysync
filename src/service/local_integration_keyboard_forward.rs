//! Pure one-shot admission/retirement state model. No network, listener,
//! generic session, durable storage or Binder method is exposed here.
//! Integration must supply actual original-owner/transport/storage receipts;
//! these transition methods alone do not assert a socket was joined.
use super::{APP, Context, Proof};
use std::num::NonZeroU16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Wake,
    Open,
}
impl Kind {
    fn tunnel(self) -> &'static str {
        match self {
            Self::Wake => "mykb-wake",
            Self::Open => "mykb",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Reserved,
    Committed,
    Ready,
    Disclosed,
    Retiring,
    Settled,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Remote {
    NotAttempted,
    Unconfirmed,
    Joined,
}

// No proof or port in durable identity. Production needs a retained original
// task/owner identity and conservative attempt journal before queue commit.
#[derive(Clone, PartialEq, Eq)]
struct Key {
    context: Context,
    session: String,
    wire_owner: String,
    local_task: u64,
    kind: Kind,
}
impl Key {
    fn valid(&self) -> bool {
        self.local_task != 0
            && self.context.selected_lease != 0
            && self.context.peer_generation != 0
            && !self.session.is_empty()
            && self.session.len() <= 128
            && !self.wire_owner.is_empty()
            && self.wire_owner.len() <= 128
    }
    fn matches_live(&self, event: &PeerEvent<'_>) -> bool {
        self.matches_original(event) && event.transport_generation == self.context.peer_generation
    }
    fn matches_original(&self, event: &PeerEvent<'_>) -> bool {
        event.app == APP
            && event.session == self.session
            && event.wire_owner == self.wire_owner
            && event.account == self.context.account
            && event.peer == self.context.peer
    }
}

// Construct only at actual authenticated transport dispatch, with original
// account proof and current consumed generation independently verified.
// Never from JSON payload claims or caller-supplied identifiers.
struct PeerEvent<'a> {
    app: &'a str,
    session: &'a str,
    wire_owner: &'a str,
    account: &'a str,
    peer: [u8; 32],
    transport_generation: u64,
}

struct OpenDisclosure {
    port: NonZeroU16,
    proof: Proof,
}

struct Attempt {
    key: Key,
    phase: Phase,
    remote: Remote,
    port: Option<NonZeroU16>,
    proof: Option<Proof>,
    local_joined: bool,
    wake_ack: bool,
}
impl Attempt {
    fn wake(key: Key) -> Option<Self> {
        (key.kind == Kind::Wake).then_some(())?;
        Self::new(key, None, None)
    }
    fn open(key: Key, port: NonZeroU16, proof: Proof) -> Option<Self> {
        (key.kind == Kind::Open).then_some(())?;
        Self::new(key, Some(port), Some(proof))
    }
    fn new(key: Key, port: Option<NonZeroU16>, proof: Option<Proof>) -> Option<Self> {
        key.valid().then_some(Self {
            key,
            phase: Phase::Reserved,
            remote: Remote::NotAttempted,
            port,
            proof,
            local_joined: false,
            wake_ack: false,
        })
    }
    fn tunnel(&self) -> &'static str {
        self.key.kind.tunnel()
    }
    fn current(&mut self, current: &Context) -> bool {
        if &self.key.context != current {
            self.retire();
            false
        } else {
            true
        }
    }
    // Called under real selected-owner + original package-grant + service
    // state locks, after awaiting exact peer generation queue reservation.
    // Persist conservative remote-may-own BEFORE attempting queue commit.
    // No retry after either attempt/uncertainty. Closure errors may not log
    // proof or caller content; only transition success/failure is returned.
    fn commit<T>(
        &mut self,
        current: &Context,
        persist_attempt: impl FnOnce(&Key) -> Result<(), ()>,
        commit_queue: impl FnOnce() -> Result<T, ()>,
    ) -> Option<T> {
        if self.phase != Phase::Reserved || !self.current(current) {
            return None;
        }
        if persist_attempt(&self.key).is_err() {
            // Journal write outcome may itself be uncertain; no retry.
            // No wire attempt was made by this function.
            self.retire();
            return None;
        }
        self.remote = Remote::Unconfirmed;
        // Never expose Reserved state again once the journal says attempted.
        self.phase = Phase::Committed;
        match commit_queue() {
            Ok(receipt) => Some(receipt),
            Err(()) => {
                self.retire();
                None
            }
        }
    }
    fn ready(&mut self, current: &Context, event: &PeerEvent<'_>) -> bool {
        if self.phase != Phase::Committed || !self.current(current) || !self.key.matches_live(event)
        {
            return false;
        }
        self.phase = Phase::Ready;
        true
    }
    // Both incoming data and outgoing queue commit must be checked at the
    // actual live generation; an old session cannot follow its replacement.
    fn data_allowed(&mut self, current: &Context, event: &PeerEvent<'_>) -> bool {
        matches!(self.phase, Phase::Ready | Phase::Disclosed)
            && self.current(current)
            && self.key.matches_live(event)
    }
    // Wake's one-byte ACK is interpreted only after readiness on the same
    // original stream. No success until original local and remote join proof.
    fn wake_ack(&mut self, current: &Context, event: &PeerEvent<'_>, ack: &[u8]) -> bool {
        if self.key.kind != Kind::Wake
            || self.phase != Phase::Ready
            || !self.current(current)
            || !self.key.matches_live(event)
        {
            return false;
        }
        self.wake_ack = ack == [1];
        self.retire();
        self.wake_ack
    }
    // Only actual current selected owner gets port and proof once, after
    // authenticated readiness. Subsequent disclosure or retry is impossible.
    fn disclose(&mut self, current: &Context) -> Option<OpenDisclosure> {
        if self.key.kind != Kind::Open || self.phase != Phase::Ready || !self.current(current) {
            return None;
        }
        let port = self.port?;
        let proof = self.proof.take()?;
        self.phase = Phase::Disclosed;
        Some(OpenDisclosure { port, proof })
    }
    // Caller signals the exact original task and closes the FDs; this model
    // merely closes admission and retains settlement debt.
    fn retire(&mut self) {
        if self.phase != Phase::Settled {
            self.phase = Phase::Retiring;
            self.proof = None;
        }
    }
    fn local_join(&mut self, original_task: u64) -> bool {
        if self.phase != Phase::Retiring || original_task != self.key.local_task {
            return false;
        }
        // Must be called only after awaiting the exact task and confirming
        // both listener and socket are gone; abort handle alone is not proof.
        self.local_joined = true;
        true
    }
    fn remote_join(&mut self, event: &PeerEvent<'_>) -> bool {
        if self.phase != Phase::Retiring
            || self.remote != Remote::Unconfirmed
            || !self.key.matches_live(event)
        {
            return false;
        }
        // Must be a real tcp-v2 Joined or equivalent confirmed socket join.
        // Separate cleanup_join handles an authenticated replacement route
        // without granting live readiness/data or reopening.
        self.remote = Remote::Joined;
        true
    }
    // Distinct cleanup-only receipt: the actual current authenticated same
    // device can settle the original wire owner after replacement; it can
    // never Ready, carry data or permit a new attempt. The caller must verify
    // current proof and explicit tcp-v2 SocketJoin confirmation, not infer it
    // from disconnect or a generic Closed state.
    fn cleanup_join(&mut self, event: &PeerEvent<'_>) -> bool {
        if self.phase != Phase::Retiring
            || self.remote != Remote::Unconfirmed
            || event.transport_generation == 0
            || !self.key.matches_original(event)
        {
            return false;
        }
        self.remote = Remote::Joined;
        true
    }
    // A joined socket is not by itself a durable retirement receipt.
    // Reconcile the exact original journal row including uncertain prior
    // writes, and commit terminal state. Failure retains debt, never retries
    // opening or data; only this idempotent terminal settlement can retry.
    fn settle(&mut self, persist_terminal: impl FnOnce(&Key, Remote) -> Result<(), ()>) -> bool {
        if self.phase != Phase::Retiring || !self.local_joined || self.remote == Remote::Unconfirmed
        {
            return false;
        }
        if persist_terminal(&self.key, self.remote).is_err() {
            return false;
        }
        self.phase = Phase::Settled;
        true
    }
    fn wake_succeeded(&self) -> bool {
        self.key.kind == Kind::Wake
            && self.wake_ack
            && self.phase == Phase::Settled
            && self.remote == Remote::Joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::local_integration::LocalPackagePrincipal;
    use std::{cell::Cell, sync::Arc};

    fn key(kind: Kind) -> Key {
        Key {
            context: Context {
                account: "a".repeat(64),
                local_device: "c".repeat(64),
                provider_generation: Arc::from("owned-provider"),
                principal: LocalPackagePrincipal {
                    package_name: super::super::PACKAGE.into(),
                    uid: 12345,
                    signer_sha256: vec![super::super::SIGNER.into()],
                },
                revision: 1,
                selected_lease: 2,
                peer: [0xbb; 32],
                peer_generation: 3,
            },
            session: "owned-session".into(),
            wire_owner: "owned-wire-generation".into(),
            local_task: 4,
            kind,
        }
    }
    fn event(k: &Key) -> PeerEvent<'_> {
        PeerEvent {
            app: APP,
            session: &k.session,
            wire_owner: &k.wire_owner,
            account: &k.context.account,
            peer: k.context.peer,
            transport_generation: k.context.peer_generation,
        }
    }
    fn port() -> NonZeroU16 {
        NonZeroU16::new(4444).unwrap()
    }
    fn attempt(k: &Key) -> Attempt {
        match k.kind {
            Kind::Wake => Attempt::wake(k.clone()).unwrap(),
            Kind::Open => Attempt::open(k.clone(), port(), Proof([b'e'; 128])).unwrap(),
        }
    }

    #[test]
    fn journal_precedes_one_only_mutation_and_no_retry_on_uncertainty() {
        let k = key(Kind::Open);
        let mut a = attempt(&k);
        let sequence = Cell::new(0);
        assert_eq!(
            a.commit(
                &k.context,
                |_| {
                    sequence.set(1);
                    Ok(())
                },
                || {
                    assert_eq!(sequence.get(), 1);
                    sequence.set(2);
                    Err::<(), ()>(())
                }
            ),
            None
        );
        assert_eq!(sequence.get(), 2);
        assert_eq!(a.phase, Phase::Retiring);
        assert_eq!(a.remote, Remote::Unconfirmed);
        assert!(!a.ready(&k.context, &event(&k)));
        assert!(a.disclose(&k.context).is_none());
        assert!(
            a.commit(
                &k.context,
                |_| panic!("journal retried"),
                || -> Result<(), ()> { panic!("queue retried") }
            )
            .is_none()
        );
        assert!(!a.local_join(99));
        assert!(a.local_join(4));
        assert_eq!(a.phase, Phase::Retiring);
        let mut replacement = event(&k);
        replacement.transport_generation += 1;
        assert!(!a.remote_join(&replacement));
        assert_eq!(a.phase, Phase::Retiring);
        assert!(a.remote_join(&event(&k)));
        assert!(!a.settle(|_, _| Err(())));
        assert_eq!(a.phase, Phase::Retiring);
        assert!(a.settle(|_, _| Ok(())));
        assert_eq!(a.phase, Phase::Settled);
    }
    #[test]
    fn failed_journal_or_replaced_context_cannot_commit_queue() {
        let k = key(Kind::Wake);
        let mut a = attempt(&k);
        assert!(
            a.commit(
                &k.context,
                |_| Err(()),
                || -> Result<(), ()> { panic!("queue after journal error") }
            )
            .is_none()
        );
        assert_eq!(a.remote, Remote::NotAttempted);
        assert!(a.local_join(4));
        assert!(!a.settle(|_, _| Err(())));
        assert!(a.settle(|_, _| Ok(())));
        assert_eq!(a.phase, Phase::Settled);
        let mut a = attempt(&k);
        let mut replacement = k.context.clone();
        replacement.selected_lease += 1;
        assert!(
            a.commit(
                &replacement,
                |_| panic!("journal after owner change"),
                || -> Result<(), ()> { panic!("queue after owner change") }
            )
            .is_none()
        );
        assert!(a.local_join(4));
        assert!(!a.settle(|_, _| Err(())));
        assert!(a.settle(|_, _| Ok(())));
        assert_eq!(a.phase, Phase::Settled);
    }
    #[test]
    fn exact_ready_and_disclosure_once_then_revoke_denies_data() {
        let k = key(Kind::Open);
        let mut a = attempt(&k);
        assert_eq!(a.tunnel(), "mykb");
        assert!(a.disclose(&k.context).is_none());
        assert_eq!(a.commit(&k.context, |_| Ok(()), || Ok(7)), Some(7));
        let mut wrong = event(&k);
        wrong.peer = [0xaa; 32];
        assert!(!a.ready(&k.context, &wrong));
        let mut wrong = event(&k);
        wrong.session = "wrong";
        assert!(!a.ready(&k.context, &wrong));
        let mut wrong = event(&k);
        wrong.wire_owner = "wrong";
        assert!(!a.ready(&k.context, &wrong));
        let mut wrong = event(&k);
        wrong.transport_generation += 1;
        assert!(!a.ready(&k.context, &wrong));
        assert!(a.ready(&k.context, &event(&k)));
        let disclosure = a.disclose(&k.context).unwrap();
        assert_eq!(disclosure.port, port());
        assert_eq!(disclosure.proof.as_ascii(), &[b'e'; 128]);
        assert!(a.disclose(&k.context).is_none());
        assert!(a.data_allowed(&k.context, &event(&k)));
        let mut revoked = k.context.clone();
        revoked.revision += 1;
        assert!(!a.data_allowed(&revoked, &event(&k)));
        assert_eq!(a.phase, Phase::Retiring);
        assert!(!a.data_allowed(&k.context, &event(&k)));
    }
    #[test]
    fn wake_ack_is_exact_and_success_requires_both_original_joins() {
        let k = key(Kind::Wake);
        let mut a = attempt(&k);
        assert_eq!(a.tunnel(), "mykb-wake");
        assert!(a.commit(&k.context, |_| Ok(()), || Ok(())).is_some());
        assert!(a.ready(&k.context, &event(&k)));
        assert!(a.wake_ack(&k.context, &event(&k), &[1]));
        assert!(!a.wake_succeeded());
        assert!(a.local_join(4));
        assert!(!a.wake_succeeded());
        assert!(a.remote_join(&event(&k)));
        assert!(!a.wake_succeeded());
        assert!(a.settle(|_, _| Ok(())));
        assert!(a.wake_succeeded());
        let mut a = attempt(&k);
        assert!(a.commit(&k.context, |_| Ok(()), || Ok(())).is_some());
        assert!(a.ready(&k.context, &event(&k)));
        assert!(!a.wake_ack(&k.context, &event(&k), &[1, 1]));
        assert!(a.local_join(4));
        assert!(a.remote_join(&event(&k)));
        assert!(a.settle(|_, _| Ok(())));
        assert!(!a.wake_succeeded());
    }
    #[test]
    fn replacement_only_settles_original_wire_owner_never_readiness_or_data() {
        let k = key(Kind::Open);
        let mut a = attempt(&k);
        assert!(a.commit(&k.context, |_| Ok(()), || Ok(())).is_some());
        let mut replacement = event(&k);
        replacement.transport_generation += 1;
        assert!(!a.ready(&k.context, &replacement));
        assert!(!a.data_allowed(&k.context, &replacement));
        a.retire();
        assert!(a.local_join(4));
        let mut wrong = event(&k);
        wrong.transport_generation += 1;
        wrong.account = "foreign";
        assert!(!a.cleanup_join(&wrong));
        let mut wrong = event(&k);
        wrong.transport_generation += 1;
        wrong.wire_owner = "replacement-owner";
        assert!(!a.cleanup_join(&wrong));
        assert!(!a.remote_join(&replacement));
        assert!(a.cleanup_join(&replacement));
        assert!(a.settle(|_, _| Ok(())));
        assert!(!a.ready(&k.context, &event(&k)));
        assert!(a.disclose(&k.context).is_none());
        assert!(!a.data_allowed(&k.context, &event(&k)));
    }
}
