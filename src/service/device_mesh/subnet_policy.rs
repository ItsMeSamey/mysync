//! Desired-policy model only. This module admits no packets and installs no routes.
//! Intended as a child of `caller`, so reviews use its original Provider binding.
use super::Binding;
use centeral_sdk::subnet::Ipv4Prefix;
use serde::{Deserialize, Serialize};

const VERSION: u8 = 1;
const MAX_GRANTS: usize = 4096;
const MAX_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::service::device_mesh) enum Error {
    Invalid,
    WrongAccount,
    Stale,
    Expired,
    Conflict,
    Exhausted,
}
type Result<T> = std::result::Result<T, Error>;

/// An advertisement is comparison data only; no deserialized value is a review.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::service::device_mesh) struct Proposal {
    router: [u8; 32],
    consumer: [u8; 32],
    prefix: Ipv4Prefix,
    advertisement_revision: u64,
    expires_at_ms: u64,
}
impl Proposal {
    /// Comparison data only. Construction never grants or selects access.
    pub(super) fn new(
        router: [u8; 32],
        consumer: [u8; 32],
        prefix: Ipv4Prefix,
        advertisement_revision: u64,
        expires_at_ms: u64,
    ) -> Result<Self> {
        let proposal = Self {
            router,
            consumer,
            prefix,
            advertisement_revision,
            expires_at_ms,
        };
        valid_proposal(&proposal)?;
        Ok(proposal)
    }
    pub(super) fn router(&self) -> [u8; 32] {
        self.router
    }
    pub(in crate::service::device_mesh) fn consumer(&self) -> [u8; 32] {
        self.consumer
    }
    pub(super) fn prefix(&self) -> Ipv4Prefix {
        self.prefix
    }
    pub(super) fn advertisement_revision(&self) -> u64 {
        self.advertisement_revision
    }
    pub(super) fn expires_at_ms(&self) -> u64 {
        self.expires_at_ms
    }
}
/// Read-only projection of the existing u64 policy/grant revision. No new
/// parallel identity type, serialized approval token, or activation handle.
pub(in crate::service::device_mesh) struct GrantView<'a> {
    pub proposal: &'a Proposal,
    pub revision: u64,
    pub revoked: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    proposal: Proposal,
    revision: u64,
    revoked: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    version: u8,
    account: [u8; 32],
    revision: u64,
    grants: Vec<Grant>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::service::device_mesh) struct Policy(Wire);

/// Nonserializable and consumed once. The caller must supply a fresh binding
/// under its existing caller-control lock before approval or selection.
pub(super) struct Review {
    binding: Binding,
    policy: Policy,
    proposal: Proposal,
    protected: Vec<Ipv4Prefix>,
}
/// Ephemeral intent for one bound router. Reopen always starts unselected.
/// Multi-router orchestration and durable checkpoint ownership are follow-ons.
pub(super) struct Selection {
    binding: Binding,
    policy: Policy,
    revisions: Vec<u64>,
}
#[derive(Debug, PartialEq, Eq)]
pub(super) struct UnsupportedTransitPlan {
    pub prefixes: Vec<Ipv4Prefix>,
}

fn protected_set(prefixes: &[Ipv4Prefix]) -> Vec<Ipv4Prefix> {
    let mut result = prefixes.to_vec();
    result.sort_unstable();
    result.dedup();
    result
}
fn valid_binding(binding: &Binding, account: [u8; 32]) -> Result<()> {
    if binding.account != account {
        return Err(Error::WrongAccount);
    }
    if binding.local == binding.remote
        || binding.provider.is_empty()
        || binding.generation.is_none()
    {
        return Err(Error::Stale);
    }
    Ok(())
}
fn valid_proposal(proposal: &Proposal) -> Result<()> {
    if proposal.router == proposal.consumer
        || proposal.advertisement_revision == 0
        || proposal.expires_at_ms == 0
        || proposal.prefix.validate_subnet(&[]).is_err()
    {
        return Err(Error::Invalid);
    }
    Ok(())
}
fn bound_proposal(
    proposal: &Proposal,
    binding: &Binding,
    protected: &[Ipv4Prefix],
    now_ms: u64,
) -> Result<()> {
    valid_proposal(proposal)?;
    if proposal.router != binding.remote || proposal.consumer != binding.local {
        return Err(Error::Stale);
    }
    if proposal.expires_at_ms <= now_ms {
        return Err(Error::Expired);
    }
    if proposal.prefix.validate_subnet(protected).is_err() {
        return Err(Error::Conflict);
    }
    Ok(())
}
impl Policy {
    pub(in crate::service::device_mesh) fn account(&self) -> [u8; 32] {
        self.0.account
    }
    pub(in crate::service::device_mesh) fn revision(&self) -> u64 {
        self.0.revision
    }
    pub(in crate::service::device_mesh) fn follows(&self, old: &Self) -> bool {
        if self.validate().is_err()
            || old.validate().is_err()
            || self.0.account != old.0.account
            || old.0.revision.checked_add(1) != Some(self.0.revision)
        {
            return false;
        }
        if self.0.grants.len() == old.0.grants.len() {
            let mut revoked = 0;
            for (next, previous) in self.0.grants.iter().zip(&old.0.grants) {
                if next.proposal != previous.proposal
                    || next.revision != previous.revision
                    || (previous.revoked && !next.revoked)
                {
                    return false;
                }
                revoked += usize::from(!previous.revoked && next.revoked);
            }
            return revoked == 1;
        }
        if old.0.grants.len().checked_add(1) != Some(self.0.grants.len()) {
            return false;
        }
        let Some(added) = self.0.grants.last() else {
            return false;
        };
        if added.revoked || added.revision != self.0.revision {
            return false;
        }
        for (next, previous) in self.0.grants.iter().zip(&old.0.grants) {
            let mut expected = previous.clone();
            if previous.proposal.router == added.proposal.router
                && previous.proposal.consumer == added.proposal.consumer
                && previous.proposal.prefix == added.proposal.prefix
            {
                if previous.proposal.advertisement_revision >= added.proposal.advertisement_revision
                {
                    return false;
                }
                expected.revoked = true;
            }
            if next != &expected {
                return false;
            }
        }
        true
    }
    pub(in crate::service::device_mesh) fn grants(&self) -> impl Iterator<Item = GrantView<'_>> {
        self.0.grants.iter().map(|grant| GrantView {
            proposal: &grant.proposal,
            revision: grant.revision,
            revoked: grant.revoked,
        })
    }
    /// Only an explicit owner initialization may create a new empty policy.
    pub(in crate::service::device_mesh) fn create(account: [u8; 32]) -> Self {
        Self(Wire {
            version: VERSION,
            account,
            revision: 1,
            grants: Vec::new(),
        })
    }
    fn validate(&self) -> Result<()> {
        if self.0.version != VERSION || self.0.revision == 0 || self.0.grants.len() > MAX_GRANTS {
            return Err(Error::Invalid);
        }
        let mut previous_revision = 1;
        let mut latest = std::collections::BTreeMap::new();
        for grant in &self.0.grants {
            valid_proposal(&grant.proposal)?;
            if grant.revision <= previous_revision || grant.revision > self.0.revision {
                return Err(Error::Invalid);
            }
            previous_revision = grant.revision;
            let key = (
                grant.proposal.router,
                grant.proposal.consumer,
                grant.proposal.prefix,
            );
            if let Some((old_advertisement, old_revoked)) =
                latest.insert(key, (grant.proposal.advertisement_revision, grant.revoked))
                && (!old_revoked || old_advertisement >= grant.proposal.advertisement_revision)
            {
                return Err(Error::Invalid);
            }
        }
        Ok(())
    }
    pub(in crate::service::device_mesh) fn decode(bytes: &[u8], account: [u8; 32]) -> Result<Self> {
        if bytes.len() > MAX_BYTES {
            return Err(Error::Invalid);
        }
        let policy = Self(serde_json::from_slice(bytes).map_err(|_| Error::Invalid)?);
        policy.validate()?;
        if policy.0.account != account {
            return Err(Error::WrongAccount);
        }
        Ok(policy)
    }
    pub(in crate::service::device_mesh) fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let bytes = serde_json::to_vec(&self.0).map_err(|_| Error::Invalid)?;
        if bytes.len() > MAX_BYTES {
            return Err(Error::Exhausted);
        }
        Ok(bytes)
    }
    pub(super) fn review(
        &self,
        binding: &Binding,
        proposal: Proposal,
        protected: &[Ipv4Prefix],
        now_ms: u64,
    ) -> Result<Review> {
        valid_binding(binding, self.0.account)?;
        bound_proposal(&proposal, binding, protected, now_ms)?;
        Ok(Review {
            binding: binding.clone(),
            policy: self.clone(),
            proposal,
            protected: protected_set(protected),
        })
    }
    pub(super) fn approve(
        &self,
        review: Review,
        current: &Binding,
        current_proposal: &Proposal,
        protected: &[Ipv4Prefix],
        now_ms: u64,
    ) -> Result<Self> {
        if review.binding != *current
            || review.policy != *self
            || review.proposal != *current_proposal
            || review.protected != protected_set(protected)
        {
            return Err(Error::Stale);
        }
        valid_binding(current, self.0.account)?;
        bound_proposal(&review.proposal, current, protected, now_ms)?;
        // Retained revocations also forbid replay of the same or older advertisement.
        if self.0.grants.iter().any(|grant| {
            let old = &grant.proposal;
            old.router == review.proposal.router
                && old.consumer == review.proposal.consumer
                && old.prefix == review.proposal.prefix
                && old.advertisement_revision >= review.proposal.advertisement_revision
        }) {
            return Err(Error::Stale);
        }
        if self.0.grants.len() == MAX_GRANTS {
            return Err(Error::Exhausted);
        }
        let mut next = self.clone();
        next.0.revision = next.0.revision.checked_add(1).ok_or(Error::Exhausted)?;
        // A renewal replaces prior intent for this exact tuple. Keep the old
        // records as tombstones so revoking the renewal cannot expose fallback.
        for grant in &mut next.0.grants {
            if grant.proposal.router == review.proposal.router
                && grant.proposal.consumer == review.proposal.consumer
                && grant.proposal.prefix == review.proposal.prefix
            {
                grant.revoked = true;
            }
        }
        next.0.grants.push(Grant {
            proposal: review.proposal,
            revision: next.0.revision,
            revoked: false,
        });
        next.encode()?;
        Ok(next)
    }
    pub(super) fn revoke(&self, revision: u64) -> Result<Self> {
        let mut next = self.clone();
        let grant = next
            .0
            .grants
            .iter_mut()
            .find(|grant| grant.revision == revision)
            .ok_or(Error::Stale)?;
        if grant.revoked {
            return Err(Error::Stale);
        }
        grant.revoked = true;
        next.0.revision = next.0.revision.checked_add(1).ok_or(Error::Exhausted)?;
        Ok(next)
    }
    pub(super) fn unselected(&self, binding: &Binding) -> Result<Selection> {
        valid_binding(binding, self.0.account)?;
        Ok(Selection {
            binding: binding.clone(),
            policy: self.clone(),
            revisions: Vec::new(),
        })
    }
}
impl Selection {
    pub(super) fn contains_revision(&self, revision: u64) -> bool {
        self.revisions.contains(&revision)
    }
    fn check(
        &self,
        policy: &Policy,
        binding: &Binding,
        protected: &[Ipv4Prefix],
        now_ms: u64,
    ) -> Result<Vec<Ipv4Prefix>> {
        if self.binding != *binding || self.policy != *policy {
            return Err(Error::Stale);
        }
        valid_binding(binding, policy.0.account)?;
        let mut prefixes = Vec::new();
        for revision in &self.revisions {
            let grant = policy
                .0
                .grants
                .iter()
                .find(|grant| grant.revision == *revision && !grant.revoked)
                .ok_or(Error::Stale)?;
            bound_proposal(&grant.proposal, binding, protected, now_ms)?;
            if prefixes
                .iter()
                .any(|prefix: &Ipv4Prefix| prefix.overlaps(grant.proposal.prefix))
            {
                return Err(Error::Conflict);
            }
            prefixes.push(grant.proposal.prefix);
        }
        prefixes.sort_unstable();
        Ok(prefixes)
    }
    pub(super) fn select(
        &mut self,
        revision: u64,
        policy: &Policy,
        binding: &Binding,
        protected: &[Ipv4Prefix],
        now_ms: u64,
    ) -> Result<()> {
        self.check(policy, binding, protected, now_ms)?;
        if self.revisions.contains(&revision) {
            return Err(Error::Conflict);
        }
        self.revisions.push(revision);
        if let Err(error) = self.check(policy, binding, protected, now_ms) {
            self.revisions.pop();
            return Err(error);
        }
        Ok(())
    }
    /// This is deliberately not an activation API or a native route plan.
    pub(super) fn unsupported_plan(
        &self,
        policy: &Policy,
        binding: &Binding,
        protected: &[Ipv4Prefix],
        now_ms: u64,
    ) -> Result<UnsupportedTransitPlan> {
        Ok(UnsupportedTransitPlan {
            prefixes: self.check(policy, binding, protected, now_ms)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn binding() -> Binding {
        Binding {
            account: [1; 32],
            local: [2; 32],
            remote: [3; 32],
            provider: "original-provider".into(),
            epoch: 4,
            book: None,
            app: None,
            generation: Some(5),
            owned: Vec::new(),
        }
    }
    fn proposal(prefix: &str, revision: u64) -> Proposal {
        Proposal::new([3; 32], [2; 32], prefix.parse().unwrap(), revision, 100).unwrap()
    }
    fn approve(policy: &Policy, binding: &Binding, proposal: Proposal) -> Policy {
        policy
            .approve(
                policy.review(binding, proposal.clone(), &[], 1).unwrap(),
                binding,
                &proposal,
                &[],
                1,
            )
            .unwrap()
    }
    #[test]
    fn review_binds_original_provider_session_account_and_policy_snapshot() {
        let b = binding();
        let policy = Policy::create(b.account);
        let mut replacements = Vec::new();
        let mut changed = b.clone();
        changed.account = [9; 32];
        replacements.push(changed);
        let mut changed = b.clone();
        changed.local = [9; 32];
        replacements.push(changed);
        let mut changed = b.clone();
        changed.remote = [9; 32];
        replacements.push(changed);
        let mut changed = b.clone();
        changed.provider.push('2');
        replacements.push(changed);
        let mut changed = b.clone();
        changed.epoch += 1;
        replacements.push(changed);
        let mut changed = b.clone();
        changed.generation = Some(6);
        replacements.push(changed);
        let mut changed = b.clone();
        changed.owned.push([9; 32]);
        replacements.push(changed);
        for changed in replacements {
            let review = policy
                .review(&b, proposal("192.168.1.0/24", 1), &[], 1)
                .unwrap();
            assert_eq!(
                policy.approve(review, &changed, &proposal("192.168.1.0/24", 1), &[], 1),
                Err(Error::Stale)
            );
        }
        let review = policy
            .review(&b, proposal("192.168.1.0/24", 1), &[], 1)
            .unwrap();
        let next = approve(&policy, &b, proposal("192.168.2.0/24", 1));
        assert_eq!(
            next.approve(review, &b, &proposal("192.168.1.0/24", 1), &[], 1),
            Err(Error::Stale)
        );
        let review = policy
            .review(&b, proposal("192.168.1.0/24", 1), &[], 1)
            .unwrap();
        assert_eq!(
            policy.approve(review, &b, &proposal("192.168.1.0/24", 1), &[], 100),
            Err(Error::Expired)
        );
        let review = policy
            .review(&b, proposal("192.168.1.0/24", 1), &[], 1)
            .unwrap();
        assert_eq!(
            policy.approve(review, &b, &proposal("192.168.1.0/24", 2), &[], 1),
            Err(Error::Stale)
        );
    }
    #[test]
    fn protected_underlay_change_invalidates_review_and_selected_intent() {
        let b = binding();
        let policy = Policy::create(b.account);
        let protected = ["192.168.1.10/32".parse().unwrap()];
        let review = policy
            .review(&b, proposal("192.168.1.0/24", 1), &[], 1)
            .unwrap();
        assert_eq!(
            policy.approve(review, &b, &proposal("192.168.1.0/24", 1), &protected, 1),
            Err(Error::Stale)
        );
        let policy = approve(&policy, &b, proposal("192.168.1.0/24", 1));
        let mut selection = policy.unselected(&b).unwrap();
        selection.select(2, &policy, &b, &[], 1).unwrap();
        assert_eq!(
            selection.unsupported_plan(&policy, &b, &protected, 1),
            Err(Error::Conflict)
        );
        assert_eq!(
            selection.unsupported_plan(&policy, &b, &[], 100),
            Err(Error::Expired)
        );
    }
    #[test]
    fn desired_checkpoint_reopens_unselected_and_retains_revocation() {
        let b = binding();
        let policy = approve(
            &Policy::create(b.account),
            &b,
            proposal("192.168.1.0/24", 1),
        );
        let mut selection = policy.unselected(&b).unwrap();
        selection.select(2, &policy, &b, &[], 1).unwrap();
        let revoked = policy.revoke(2).unwrap();
        assert_eq!(
            selection.unsupported_plan(&revoked, &b, &[], 1),
            Err(Error::Stale)
        );
        let bytes = revoked.encode().unwrap();
        let reopened = Policy::decode(&bytes, b.account).unwrap();
        assert_eq!(reopened, revoked);
        assert!(
            reopened
                .unselected(&b)
                .unwrap()
                .unsupported_plan(&reopened, &b, &[], 1)
                .unwrap()
                .prefixes
                .is_empty()
        );
        let review = reopened
            .review(&b, proposal("192.168.1.0/24", 1), &[], 1)
            .unwrap();
        assert_eq!(
            reopened.approve(review, &b, &proposal("192.168.1.0/24", 1), &[], 1),
            Err(Error::Stale)
        );
        assert!(
            reopened
                .unselected(&b)
                .unwrap()
                .select(2, &reopened, &b, &[], 1)
                .is_err()
        );
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(value.get("enabled").is_none() && value.get("selected").is_none());
        assert_eq!(Policy::decode(&bytes, [9; 32]), Err(Error::WrongAccount));
        for field in ["version", "enabled"] {
            let mut malformed = value.clone();
            malformed[field] = serde_json::json!(99);
            assert_eq!(
                Policy::decode(&serde_json::to_vec(&malformed).unwrap(), b.account),
                Err(Error::Invalid)
            );
        }
        assert!(Policy::decode(b"{", b.account).is_err());
        let expired = Policy::decode(&policy.encode().unwrap(), b.account).unwrap();
        assert_eq!(
            expired
                .unselected(&b)
                .unwrap()
                .select(2, &expired, &b, &[], 100),
            Err(Error::Expired)
        );
        let mut malformed = value.clone();
        malformed["grants"][0]["proposal"]["prefix"]["network"] = serde_json::json!("192.168.1.1");
        assert_eq!(
            Policy::decode(&serde_json::to_vec(&malformed).unwrap(), b.account),
            Err(Error::Invalid)
        );
    }
    #[test]
    fn overlapping_or_foreign_router_selection_cannot_take_over() {
        let b = binding();
        let policy = approve(
            &Policy::create(b.account),
            &b,
            proposal("192.168.1.0/24", 1),
        );
        let policy = approve(&policy, &b, proposal("192.168.1.128/25", 1));
        let policy = approve(&policy, &b, proposal("192.168.2.0/24", 1));
        let mut selection = policy.unselected(&b).unwrap();
        selection.select(4, &policy, &b, &[], 1).unwrap();
        selection.select(2, &policy, &b, &[], 1).unwrap();
        assert_eq!(
            selection.select(3, &policy, &b, &[], 1),
            Err(Error::Conflict)
        );
        let expected = vec![
            "192.168.1.0/24".parse().unwrap(),
            "192.168.2.0/24".parse().unwrap(),
        ];
        assert_eq!(
            selection
                .unsupported_plan(&policy, &b, &[], 1)
                .unwrap()
                .prefixes,
            expected
        );
        let mut other = b.clone();
        other.remote = [8; 32];
        assert_eq!(
            selection.unsupported_plan(&policy, &other, &[], 1),
            Err(Error::Stale)
        );
        let mut empty = policy.unselected(&other).unwrap();
        assert_eq!(empty.select(2, &policy, &other, &[], 1), Err(Error::Stale));
    }
    #[test]
    fn renewed_then_revoked_grant_cannot_fall_back_after_reopen() {
        let b = binding();
        let first = approve(
            &Policy::create(b.account),
            &b,
            proposal("192.168.1.0/24", 1),
        );
        let first_id = first.grants().next().unwrap().revision;
        let mut old_selection = first.unselected(&b).unwrap();
        old_selection.select(first_id, &first, &b, &[], 1).unwrap();
        let renewal = approve(&first, &b, proposal("192.168.1.0/24", 2));
        let records: Vec<_> = renewal.grants().collect();
        assert_eq!(records.len(), 2);
        assert!(records[0].revoked && !records[1].revoked);
        assert_eq!(records[1].proposal.advertisement_revision(), 2);
        assert_eq!(records[1].proposal.router(), b.remote);
        assert_eq!(records[1].proposal.consumer(), b.local);
        assert_eq!(
            records[1].proposal.prefix(),
            "192.168.1.0/24".parse().unwrap()
        );
        assert_eq!(records[1].proposal.expires_at_ms(), 100);
        let renewal_id = records[1].revision;
        assert_eq!(
            old_selection.unsupported_plan(&renewal, &b, &[], 1),
            Err(Error::Stale)
        );
        assert_eq!(
            renewal
                .unselected(&b)
                .unwrap()
                .select(first_id, &renewal, &b, &[], 1),
            Err(Error::Stale)
        );
        let revoked = renewal.revoke(renewal_id).unwrap();
        let reopened = Policy::decode(&revoked.encode().unwrap(), b.account).unwrap();
        for id in [first_id, renewal_id] {
            assert_eq!(
                reopened
                    .unselected(&b)
                    .unwrap()
                    .select(id, &reopened, &b, &[], 1),
                Err(Error::Stale)
            );
        }
        let review = reopened
            .review(&b, proposal("192.168.1.0/24", 1), &[], 1)
            .unwrap();
        assert_eq!(
            reopened.approve(review, &b, &proposal("192.168.1.0/24", 1), &[], 1),
            Err(Error::Stale)
        );
        // The decoder must enforce the same tombstone rule, not merely trust
        // a serialized record produced by an older or malformed writer.
        let mut malformed: serde_json::Value =
            serde_json::from_slice(&revoked.encode().unwrap()).unwrap();
        malformed["grants"][0]["revoked"] = serde_json::json!(false);
        assert_eq!(
            Policy::decode(&serde_json::to_vec(&malformed).unwrap(), b.account),
            Err(Error::Invalid)
        );
    }
}
