// SPDX-License-Identifier: Apache-2.0
//! Explicitly pinned, bilateral BetterMail application-key proof.
//! No transport, key creation, account credentials, or enrollment authority.
//! The owning application must independently approve/pin both application
//! public keys under its current mailbox actor; a Provider/device key or a
//! key offered by a peer is not a trusted pin. No production actor is
//! supplied by this module. Missing approval or uncertainty fails closed.
use crate::{AppKeyBinding, Denied, Direction, LocalPolicy, ReceiveFailure, Review};
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};
use std::{num::NonZeroU64, time::{Duration, Instant}};

const DOMAIN: &[u8] = b"centeral.owned-app-key-proof.v1\0app.smallthingz.bettermail\0";

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Role { Initiator, Responder }
impl Role {
    fn tag(self) -> u8 { match self { Self::Initiator => 1, Self::Responder => 2 } }
}
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Flow { InitiatorSends, InitiatorReceives }

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Operation {
    pub namespace: [u8; 16],
    pub sequence: NonZeroU64,
}

/// All identities here are the canonical decoded fixed-width public
/// metadata of the exact currently reviewed control proposal and distinct
/// data operation. Both independently generated challenges are part of that
/// review, not a replacement supplied at signature verification. Local
/// mailbox, OAuth and policy revisions remain local and are never signed
/// onto a peer-visible transcript.
#[derive(Clone, Eq, PartialEq)]
pub struct Context {
    pub provider_account: [u8; 32],
    pub initiator_device: [u8; 32],
    pub responder_device: [u8; 32],
    pub proposal: [u8; 16],
    pub flow: Flow,
    pub control_operation: Operation,
    pub data_operation: Operation,
    pub initiator_review: [u8; 16],
    pub responder_review: [u8; 16],
    pub initiator_challenge: [u8; 32],
    pub responder_challenge: [u8; 32],
}
impl Context {
    fn valid(&self) -> bool {
        self.provider_account != [0; 32]
            && self.initiator_device != [0; 32]
            && self.responder_device != [0; 32]
            && self.initiator_device != self.responder_device
            && self.proposal != [0; 16]
            && self.control_operation.namespace != [0; 16]
            && self.data_operation.namespace != [0; 16]
            && self.control_operation.namespace != self.data_operation.namespace
            && self.initiator_review != [0; 16]
            && self.responder_review != [0; 16]
            && self.initiator_challenge != [0; 32]
            && self.responder_challenge != [0; 32]
            && self.initiator_challenge != self.responder_challenge
    }
    fn direction(&self, role: Role) -> Direction {
        if (role == Role::Initiator) == (self.flow == Flow::InitiatorSends) {
            Direction::Send
        } else {
            Direction::Receive
        }
    }
}

/// Public application verifying keys independently approved on this local
/// device. Both are role-ordered so the peers sign exactly the same context.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Pins {
    pub initiator: [u8; 32],
    pub responder: [u8; 32],
}
impl Pins {
    fn valid(&self, c: &Context) -> bool {
        let provider = [c.provider_account, c.initiator_device, c.responder_device];
        self.initiator != [0; 32] && self.responder != [0; 32]
            && self.initiator != self.responder
            && !provider.contains(&self.initiator)
            && !provider.contains(&self.responder)
    }
    fn at(self, role: Role) -> [u8; 32] {
        match role { Role::Initiator => self.initiator, Role::Responder => self.responder }
    }
}

/// Local actor-owned pending approval, not an incoming packet or durable
/// recovery token. Deadline belongs to the original explicit consent; it is
/// process-local and must not be extended by reopening or re-display.
#[derive(Clone, Eq, PartialEq)]
pub struct ApprovedPair<C> {
    pub review: Review<C>,
    pub context: Context,
    pub role: Role,
    pub pins: Pins,
    pub registry_revision: NonZeroU64,
    pub deadline: Instant,
}

/// Implement ONLY on the serialized existing app-owned actor and key
/// registry. It must have independently verified local key custody and
/// explicit peer pin consent. Read exact pending owner/device/control/data
/// context and original local approval from trusted current state, never
/// reconstruct an approval from the presented context. No default/signer.
/// Commit consumes the original challenge/revision durably exactly once and
/// atomically rechecks current local policy, exact pins, owner incarnation,
/// current authenticated Provider context and original monotonic deadline.
/// Persist the exact verified binding/receipt in that same transaction.
/// A lost/ambiguous commit is Uncertain, not a new approval or retry.
pub trait ProofPolicy<C>: LocalPolicy<C> {
    fn pending_approval(&self, review: &Review<C>, context: &Context) -> Option<ApprovedPair<C>>;
    fn commit_verified(
        &mut self,
        expected: &ApprovedPair<C>,
        binding: &AppKeyBinding,
    ) -> Result<(), ReceiveFailure>;
}

/// No Clone or serialization. This is a process-local displayed/approved
/// operation; a recreated PendingProof still requires the actor to provide
/// the same original unconsumed approval and deadline.
pub struct PendingProof<C> { expected: ApprovedPair<C> }

fn valid_deadline(deadline: Instant) -> bool {
    let now = Instant::now();
    deadline > now && deadline.duration_since(now) <= Duration::from_secs(120)
}

fn transcript(c: &Context, pins: Pins) -> Vec<u8> {
    let mut out = Vec::with_capacity(DOMAIN.len() + 321);
    out.extend(DOMAIN);
    out.extend(c.provider_account);
    out.extend(c.initiator_device);
    out.extend(c.responder_device);
    out.extend(c.proposal);
    out.push(match c.flow { Flow::InitiatorSends => 1, Flow::InitiatorReceives => 2 });
    for op in [c.control_operation, c.data_operation] {
        out.extend(op.namespace);
        out.extend(op.sequence.get().to_be_bytes());
    }
    out.extend(c.initiator_review);
    out.extend(c.responder_review);
    out.extend(c.initiator_challenge);
    out.extend(c.responder_challenge);
    out.extend(pins.initiator);
    out.extend(pins.responder);
    out
}

fn digest(bytes: &[u8]) -> [u8; 32] { Sha256::digest(bytes).into() }
fn check_signature(keys: Pins, role: Role, mut transcript: Vec<u8>, sig: &[u8; 64]) -> Result<(), Denied> {
    transcript.push(role.tag());
    let key = VerifyingKey::from_bytes(&keys.at(role)).map_err(|_| Denied::LocalApproval)?;
    key.verify_strict(&transcript, &Signature::from_bytes(sig)).map_err(|_| Denied::LocalApproval)
}

impl<C: Eq + Clone> PendingProof<C> {
    pub fn present(
        review: Review<C>,
        context: Context,
        policy: &impl ProofPolicy<C>,
    ) -> Result<Self, Denied> {
        review.revalidate(policy)?;
        let expected = policy.pending_approval(&review, &context).ok_or(Denied::LocalApproval)?;
        if expected.review != review || expected.context != context
            || !context.valid() || !expected.pins.valid(&context)
            || context.direction(expected.role) != review.scope.direction
        {
            return Err(Denied::Changed);
        }
        if !valid_deadline(expected.deadline) { return Err(Denied::Expired); }
        Ok(Self { expected })
    }

    fn revalidate(&self, policy: &impl ProofPolicy<C>) -> Result<(), Denied> {
        self.expected.review.revalidate(policy)?;
        if policy.pending_approval(&self.expected.review, &self.expected.context).as_ref() != Some(&self.expected) {
            return Err(Denied::Changed);
        }
        if !valid_deadline(self.expected.deadline) { return Err(Denied::Expired); }
        Ok(())
    }

    /// Exact role-domain bytes for independently approved local application
    /// key signing. Never use a Provider key or perform automatic signing.
    /// The app must recheck current consent/key custody before signing.
    pub fn local_message(&self, policy: &impl ProofPolicy<C>) -> Result<Vec<u8>, Denied> {
        self.revalidate(policy)?;
        let mut bytes = transcript(&self.expected.context, self.expected.pins);
        bytes.push(self.expected.role.tag());
        Ok(bytes)
    }

    /// Verify both role-specific signatures from the separately trusted pins.
    /// Both signatures must attest the same fixed-width proposal, direction,
    /// devices, reviews, operations and original bilateral challenges. Return
    /// only after the true app actor atomically commits/consumes the approval;
    /// a returned binding is metadata, not a record grant or app-channel key.
    pub fn verify(
        self,
        initiator_signature: &[u8; 64],
        responder_signature: &[u8; 64],
        policy: &mut impl ProofPolicy<C>,
    ) -> Result<AppKeyBinding, ReceiveFailure> {
        self.revalidate(policy)?;
        let common = transcript(&self.expected.context, self.expected.pins);
        check_signature(self.expected.pins, Role::Initiator, common.clone(), initiator_signature)?;
        check_signature(self.expected.pins, Role::Responder, common.clone(), responder_signature)?;
        let local = self.expected.role;
        let peer = match local { Role::Initiator => Role::Responder, Role::Responder => Role::Initiator };
        let binding = AppKeyBinding::from_metadata(
            self.expected.registry_revision,
            digest(&self.expected.pins.at(local)),
            digest(&self.expected.pins.at(peer)),
            digest(&common),
        )?;
        self.revalidate(policy)?;
        policy.commit_verified(&self.expected, &binding)?;
        Ok(binding)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Provider, Scope};
    use ed25519_dalek::{Signer, SigningKey};
    fn rev(n: u64) -> NonZeroU64 { NonZeroU64::new(n).unwrap() }

    // Fixed synthetic test keys only. No actual device/app identity or
    // account material, and no production signing/key generation path.
    fn keys() -> (SigningKey, SigningKey) {
        (SigningKey::from_bytes(&[11; 32]), SigningKey::from_bytes(&[22; 32]))
    }
    fn fixture_context() -> Context {
        Context {
            provider_account: [1; 32], initiator_device: [2; 32], responder_device: [3; 32],
            proposal: [4; 16], flow: Flow::InitiatorSends,
            control_operation: Operation { namespace: [5; 16], sequence: rev(6) },
            data_operation: Operation { namespace: [7; 16], sequence: rev(8) },
            initiator_review: [9; 16], responder_review: [10; 16],
            initiator_challenge: [12; 32], responder_challenge: [13; 32],
        }
    }
    struct Actor {
        control: u64,
        scope: Scope,
        consent: bool,
        pending: Option<ApprovedPair<u64>>,
        committed: Option<AppKeyBinding>,
        ambiguous: bool,
    }
    impl LocalPolicy<u64> for Actor {
        fn google_consent(&self, account: NonZeroU64) -> Option<NonZeroU64> {
            (self.consent && account == self.scope.account).then_some(self.scope.oauth_revision)
        }
        fn microsoft_consent(&self, _: NonZeroU64) -> Option<NonZeroU64> { None }
        fn mailbox(&self, a: NonZeroU64, m: NonZeroU64) -> Option<Scope> {
            (a == self.scope.account && m == self.scope.mailbox).then(|| self.scope.clone())
        }
        fn current_control(&self) -> Option<&u64> { Some(&self.control) }
        fn direction(&self, _: &u64) -> Direction { self.scope.direction }
    }
    impl ProofPolicy<u64> for Actor {
        fn pending_approval(&self, r: &Review<u64>, c: &Context) -> Option<ApprovedPair<u64>> {
            self.pending.as_ref().filter(|p| &p.review == r && &p.context == c).cloned()
        }
        fn commit_verified(&mut self, p: &ApprovedPair<u64>, b: &AppKeyBinding) -> Result<(), ReceiveFailure> {
            p.review.revalidate(self)?;
            if self.pending.as_ref() != Some(p) || !valid_deadline(p.deadline) {
                return Err(Denied::Changed.into());
            }
            self.pending = None;
            self.committed = Some(b.clone());
            if self.ambiguous { Err(ReceiveFailure::Uncertain) } else { Ok(()) }
        }
    }
    fn actor(role: Role, ctx: Context, pins: Pins) -> (Actor, Review<u64>) {
        let scope = Scope {
            provider: Provider::Google, account: rev(30), mailbox: rev(31),
            uid_validity: rev(32), oauth_revision: rev(33), approval_revision: rev(34),
            direction: ctx.direction(role),
        };
        let review = Review { scope: scope.clone(), control: 99 };
        let pending = ApprovedPair {
            review: review.clone(), context: ctx, role, pins, registry_revision: rev(35),
            deadline: Instant::now() + Duration::from_secs(60),
        };
        (Actor { control: 99, scope, consent: true, pending: Some(pending), committed: None, ambiguous: false }, review)
    }
    fn fixture() -> (Context, Pins, SigningKey, SigningKey) {
        let (i, r) = keys();
        let pins = Pins { initiator: i.verifying_key().to_bytes(), responder: r.verifying_key().to_bytes() };
        (fixture_context(), pins, i, r)
    }
    fn signatures(c: &Context, pins: Pins, i: &SigningKey, r: &SigningKey) -> ([u8; 64], [u8; 64]) {
        let mut a = transcript(c, pins);
        let mut b = a.clone();
        a.push(Role::Initiator.tag());
        b.push(Role::Responder.tag());
        (i.sign(&a).to_bytes(), r.sign(&b).to_bytes())
    }

    #[test]
    fn independent_dual_roles_consume_only_original_approval() {
        let (c, pins, ki, kr) = fixture();
        let (mut ai, ri) = actor(Role::Initiator, c.clone(), pins);
        let (mut ar, rr) = actor(Role::Responder, c.clone(), pins);
        let pi = PendingProof::present(ri.clone(), c.clone(), &ai).unwrap();
        let pr = PendingProof::present(rr.clone(), c.clone(), &ar).unwrap();
        // Actual role-specific signing messages from each separate actor.
        let si = ki.sign(&pi.local_message(&ai).unwrap()).to_bytes();
        let sr = kr.sign(&pr.local_message(&ar).unwrap()).to_bytes();
        let bi = pi.verify(&si, &sr, &mut ai).unwrap();
        let br = pr.verify(&si, &sr, &mut ar).unwrap();
        assert_eq!(bi.transcript_digest(), br.transcript_digest());
        assert_eq!(bi.local_fingerprint(), br.peer_fingerprint());
        assert_eq!(br.local_fingerprint(), bi.peer_fingerprint());
        assert!(ai.committed.as_ref() == Some(&bi) && ar.committed.as_ref() == Some(&br));
        assert!(matches!(PendingProof::present(ri, c.clone(), &ai), Err(Denied::LocalApproval)));
        assert!(matches!(PendingProof::present(rr, c, &ar), Err(Denied::LocalApproval)));
    }

    #[test]
    fn wrong_pin_role_or_altered_signature_does_not_claim() {
        let (c, pins, ki, kr) = fixture();
        let (si, sr) = signatures(&c, pins, &ki, &kr);
        for n in 0..4 {
            let mut approved = pins;
            if n == 0 { approved.responder = SigningKey::from_bytes(&[44; 32]).verifying_key().to_bytes(); }
            let (mut a, r) = actor(Role::Initiator, c.clone(), approved);
            let p = PendingProof::present(r, c.clone(), &a).unwrap();
            let (mut xs, mut ys) = (si, sr);
            if n == 1 { std::mem::swap(&mut xs, &mut ys); }
            if n == 2 { xs[7] ^= 1; }
            if n == 3 { ys = kr.sign(&transcript(&c, pins)).to_bytes(); }
            assert!(matches!(p.verify(&xs, &ys, &mut a), Err(ReceiveFailure::Rejected(Denied::LocalApproval))));
            assert!(a.committed.is_none() && a.pending.is_some());
        }
    }

    #[test]
    fn canonical_signature_binds_every_channel_identity() {
        let (original, pins, ki, kr) = fixture();
        let (si, sr) = signatures(&original, pins, &ki, &kr);
        for n in 0..13 {
            let mut c = original.clone();
            match n {
                0 => c.provider_account[0] ^= 0x80,
                1 => c.initiator_device[0] ^= 0x80,
                2 => c.responder_device[0] ^= 0x80,
                3 => c.proposal[0] ^= 0x80,
                4 => c.flow = Flow::InitiatorReceives,
                5 => c.control_operation.namespace[0] ^= 0x80,
                6 => c.control_operation.sequence = rev(80),
                7 => c.data_operation.namespace[0] ^= 0x80,
                8 => c.data_operation.sequence = rev(80),
                9 => c.initiator_review[0] ^= 0x80,
                10 => c.responder_review[0] ^= 0x80,
                11 => c.initiator_challenge[0] ^= 0x80,
                _ => c.responder_challenge[0] ^= 0x80,
            }
            let (mut a, r) = actor(Role::Initiator, c.clone(), pins);
            let p = PendingProof::present(r, c, &a).unwrap();
            assert!(matches!(p.verify(&si, &sr, &mut a), Err(ReceiveFailure::Rejected(Denied::LocalApproval))));
            assert!(a.committed.is_none());
        }
    }

    #[test]
    fn consent_revocation_expiry_and_provider_substitution_fail_closed() {
        let (c, pins, ki, kr) = fixture();
        let (si, sr) = signatures(&c, pins, &ki, &kr);
        let (mut a, r) = actor(Role::Initiator, c.clone(), pins);
        a.consent = false;
        assert!(matches!(PendingProof::present(r.clone(), c.clone(), &a), Err(Denied::LocalApproval)));
        a.consent = true;
        let p = PendingProof::present(r.clone(), c.clone(), &a).unwrap();
        a.consent = false;
        assert!(matches!(p.verify(&si, &sr, &mut a), Err(ReceiveFailure::Rejected(Denied::LocalApproval))));
        a.consent = true;
        a.pending.as_mut().unwrap().deadline = Instant::now();
        assert!(matches!(PendingProof::present(r, c.clone(), &a), Err(Denied::Expired)));
        for key in [c.provider_account, c.initiator_device, c.responder_device] {
            let (bad, r) = actor(Role::Initiator, c.clone(), Pins { initiator: key, responder: pins.responder });
            assert!(matches!(PendingProof::present(r, c.clone(), &bad), Err(Denied::Changed)));
        }
        let (mut a, r) = actor(Role::Initiator, c.clone(), pins);
        let p = PendingProof::present(r, c, &a).unwrap();
        a.pending.as_mut().unwrap().registry_revision = rev(100);
        assert!(matches!(p.verify(&si, &sr, &mut a), Err(ReceiveFailure::Rejected(Denied::Changed))));
        assert!(a.committed.is_none());
    }

    #[test]
    fn uncertain_original_claim_is_not_a_returned_binding_or_replay() {
        let (c, pins, ki, kr) = fixture();
        let (si, sr) = signatures(&c, pins, &ki, &kr);
        let (mut a, r) = actor(Role::Initiator, c.clone(), pins);
        let p = PendingProof::present(r.clone(), c.clone(), &a).unwrap();
        a.ambiguous = true;
        // Synthetic actor commits then loses durability acknowledgement.
        assert!(matches!(p.verify(&si, &sr, &mut a), Err(ReceiveFailure::Uncertain)));
        assert!(a.committed.is_some());
        assert!(matches!(PendingProof::present(r, c, &a), Err(Denied::LocalApproval)));
    }
}
