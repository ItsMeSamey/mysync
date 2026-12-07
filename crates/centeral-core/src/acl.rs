use crate::identity::Identity;
use crate::{Error, Result};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// A protected provider resource.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum Resource {
    Kv(String),
    Database(String),
    Files(String),
    Tunnel(String),
}

/// Independent capabilities. Write implies read; Admin implies all data access.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[repr(u8)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Read = 0,
    Write = 1,
    Admin = 2,
    OpenTunnel = 3,
}

/// A signed, portable capability grant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub issuer: [u8; 32],
    pub subject: [u8; 32],
    pub resource: Resource,
    pub capabilities: BTreeSet<Capability>,
    pub not_before_ms: u64,
    pub expires_at_ms: Option<u64>,
    pub nonce: [u8; 16],
    /// Lowercase hexadecimal Ed25519 detached signature.
    pub signature: String,
}

impl Grant {
    pub fn issue(
        issuer: &Identity,
        subject: [u8; 32],
        resource: Resource,
        capabilities: impl IntoIterator<Item = Capability>,
        not_before_ms: u64,
        expires_at_ms: Option<u64>,
    ) -> Result<Self> {
        if expires_at_ms.is_some_and(|expiry| expiry <= not_before_ms) {
            return Err(Error::InvalidInput(
                "grant expiry must be after its start".into(),
            ));
        }
        let mut grant = Self {
            issuer: issuer.public_key(),
            subject,
            resource,
            capabilities: capabilities.into_iter().collect(),
            not_before_ms,
            expires_at_ms,
            nonce: rand::random(),
            signature: String::new(),
        };
        if grant.capabilities.is_empty() {
            return Err(Error::InvalidInput(
                "a grant needs at least one capability".into(),
            ));
        }
        use ed25519_dalek::{Signer, SigningKey};
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&issuer.secret_key()[..32]);
        grant.signature = hex::encode(
            SigningKey::from_bytes(&seed)
                .sign(&grant.signable()?)
                .to_bytes(),
        );
        Ok(grant)
    }

    pub fn verify(&self) -> Result<()> {
        let signature_bytes =
            hex::decode(&self.signature).map_err(|e| Error::Protocol(e.to_string()))?;
        let signature_array: [u8; 64] = signature_bytes
            .try_into()
            .map_err(|_| Error::Protocol("signature must be 64 bytes".into()))?;
        let key =
            VerifyingKey::from_bytes(&self.issuer).map_err(|e| Error::Protocol(e.to_string()))?;
        if key.is_weak() {
            return Err(Error::PermissionDenied("weak grant issuer key".into()));
        }
        key.verify_strict(&self.signable()?, &Signature::from_bytes(&signature_array))
            .map_err(|_| Error::PermissionDenied("invalid grant signature".into()))
    }

    pub fn active_at(&self, now_ms: u64) -> bool {
        now_ms >= self.not_before_ms
            && self
                .expires_at_ms
                .is_none_or(|expires_at| now_ms < expires_at)
    }

    pub fn allows(&self, capability: Capability, now_ms: u64) -> bool {
        self.active_at(now_ms)
            && (self.capabilities.contains(&capability)
                || self.capabilities.contains(&Capability::Admin)
                || (capability == Capability::Read
                    && self.capabilities.contains(&Capability::Write)))
    }

    fn signable(&self) -> Result<Vec<u8>> {
        // Fixed field order and length-prefixed variable fields make this stable
        // for implementations in other languages.
        let mut out = b"centeral/grant\0".to_vec();
        out.extend_from_slice(&self.issuer);
        out.extend_from_slice(&self.subject);
        let resource = serde_json::to_vec(&self.resource)?;
        out.extend_from_slice(&(resource.len() as u32).to_be_bytes());
        out.extend_from_slice(&resource);
        out.extend_from_slice(&(self.capabilities.len() as u16).to_be_bytes());
        for capability in &self.capabilities {
            out.push(*capability as u8);
        }
        out.extend_from_slice(&self.not_before_ms.to_be_bytes());
        out.extend_from_slice(&self.expires_at_ms.unwrap_or(u64::MAX).to_be_bytes());
        out.extend_from_slice(&self.nonce);
        Ok(out)
    }
}

/// In-memory authorization index. Only the resource owner or an admin may grant.
#[derive(Default)]
pub struct AccessControl {
    owners: BTreeMap<Resource, [u8; 32]>,
    // Only apply inserts here, after verification. Stored grants are immutable.
    grants: Vec<Grant>,
}

impl AccessControl {
    pub fn register(&mut self, resource: Resource, owner: [u8; 32]) -> Result<()> {
        if self.owners.contains_key(&resource) {
            return Err(Error::InvalidInput("resource is already registered".into()));
        }
        self.owners.insert(resource, owner);
        Ok(())
    }

    pub fn apply(&mut self, grant: Grant, now_ms: u64) -> Result<()> {
        grant.verify()?;
        let owner = self
            .owners
            .get(&grant.resource)
            .ok_or_else(|| Error::InvalidInput("unknown resource".into()))?;
        let authorized = &grant.issuer == owner
            || self.grants.iter().any(|existing| {
                existing.subject == grant.issuer
                    && existing.resource == grant.resource
                    && existing.allows(Capability::Admin, now_ms)
            });
        if !authorized {
            return Err(Error::PermissionDenied(
                "issuer is neither owner nor active admin".into(),
            ));
        }
        // None and Some(u64::MAX) have the same signed encoding but differ at expiry.
        if !self.grants.iter().any(|existing| {
            existing.issuer == grant.issuer
                && existing.expires_at_ms == grant.expires_at_ms
                && existing.signature.eq_ignore_ascii_case(&grant.signature)
        }) {
            self.grants.push(grant);
        }
        Ok(())
    }

    pub fn check(
        &self,
        subject: &[u8; 32],
        resource: &Resource,
        capability: Capability,
        now_ms: u64,
    ) -> bool {
        self.owners.get(resource) == Some(subject)
            || self.grants.iter().any(|grant| {
                &grant.subject == subject
                    && &grant.resource == resource
                    && grant.allows(capability, now_ms)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_grants_verify_and_tampering_fails() {
        let owner = Identity::from_seed([1; 32]);
        let mut grant = Grant::issue(
            &owner,
            [2; 32],
            Resource::Kv("calendar".into()),
            [Capability::Read],
            10,
            None,
        )
        .unwrap();
        grant.verify().unwrap();
        grant.subject = [3; 32];
        assert!(grant.verify().is_err());
    }

    #[test]
    fn write_implies_read_but_read_does_not_imply_write() {
        let owner = Identity::from_seed([1; 32]);
        let write = Grant::issue(
            &owner,
            [2; 32],
            Resource::Kv("x".into()),
            [Capability::Write],
            0,
            None,
        )
        .unwrap();
        assert!(write.allows(Capability::Read, 1));
        let read = Grant::issue(
            &owner,
            [2; 32],
            Resource::Kv("x".into()),
            [Capability::Read],
            0,
            None,
        )
        .unwrap();
        assert!(!read.allows(Capability::Write, 1));
    }

    #[test]
    fn expiration_is_exclusive() {
        let owner = Identity::from_seed([1; 32]);
        let grant = Grant::issue(
            &owner,
            [2; 32],
            Resource::Kv("x".into()),
            [Capability::Read],
            10,
            Some(20),
        )
        .unwrap();
        assert!(!grant.active_at(9));
        assert!(grant.active_at(10));
        assert!(!grant.active_at(20));
    }

    #[test]
    fn weak_owner_key_cannot_admit_a_grant() {
        let resource = Resource::Kv("settings".into());
        let mut grant = Grant::issue(
            &Identity::from_seed([1; 32]),
            [2; 32],
            resource.clone(),
            [Capability::Read],
            0,
            None,
        )
        .unwrap();
        // Compressed Edwards identity, a decodable small-order public key.
        let mut weak = [0; 32];
        weak[0] = 1;
        assert!(VerifyingKey::from_bytes(&weak).unwrap().is_weak());
        grant.issuer = weak;
        let mut acl = AccessControl::default();
        acl.register(resource.clone(), weak).unwrap();
        assert!(matches!(
            acl.apply(grant, 1),
            Err(Error::PermissionDenied(reason)) if reason == "weak grant issuer key"
        ));
        assert!(!acl.check(&[2; 32], &resource, Capability::Read, 1));
    }

    #[test]
    fn replaying_a_signed_grant_keeps_one_verified_entry() {
        let owner = Identity::from_seed([1; 32]);
        let subject = [2; 32];
        let resource = Resource::Kv("settings".into());
        let mut acl = AccessControl::default();
        acl.register(resource.clone(), owner.public_key()).unwrap();
        let mut grant = Grant::issue(
            &owner,
            subject,
            resource.clone(),
            [Capability::Read],
            0,
            Some(20),
        )
        .unwrap();
        acl.apply(grant.clone(), 1).unwrap();
        grant.signature.make_ascii_uppercase();
        acl.apply(grant.clone(), 2).unwrap();
        grant.capabilities.insert(Capability::Admin);
        assert!(acl.apply(grant, 3).is_err());
        assert_eq!(acl.grants.len(), 1);
        assert!(acl.check(&subject, &resource, Capability::Read, 19));
        assert!(!acl.check(&subject, &resource, Capability::Admin, 19));
        assert!(!acl.check(&subject, &resource, Capability::Read, 20));
    }

    #[test]
    fn maximum_and_absent_expiry_preserve_access_in_either_insertion_order() {
        let owner = Identity::from_seed([1; 32]);
        let subject = [2; 32];
        let resource = Resource::Kv("settings".into());
        let unlimited = Grant::issue(
            &owner,
            subject,
            resource.clone(),
            [Capability::Read],
            0,
            None,
        )
        .unwrap();
        let mut expiring = unlimited.clone();
        expiring.expires_at_ms = Some(u64::MAX);

        for (first, second) in [(&expiring, &unlimited), (&unlimited, &expiring)] {
            let mut acl = AccessControl::default();
            acl.register(resource.clone(), owner.public_key()).unwrap();
            acl.apply(first.clone(), 0).unwrap();
            assert_eq!(
                acl.check(&subject, &resource, Capability::Read, u64::MAX),
                first.expires_at_ms.is_none()
            );
            acl.apply(second.clone(), 0).unwrap();
            assert_eq!(acl.grants.len(), 2);
            assert!(acl.check(&subject, &resource, Capability::Read, u64::MAX));
        }
    }

    #[test]
    fn duplicate_registration_does_not_replace_owner() {
        let first = Identity::from_seed([1; 32]);
        let second = Identity::from_seed([2; 32]);
        let resource = Resource::Kv("settings".into());
        let mut acl = AccessControl::default();
        acl.register(resource.clone(), first.public_key()).unwrap();
        assert!(acl.register(resource.clone(), second.public_key()).is_err());
        assert!(acl.check(&first.public_key(), &resource, Capability::Admin, 0));
        assert!(!acl.check(&second.public_key(), &resource, Capability::Admin, 0));
    }

    #[test]
    fn owner_and_delegated_admin_can_authorize() {
        let owner = Identity::from_seed([1; 32]);
        let admin = Identity::from_seed([2; 32]);
        let user = Identity::from_seed([3; 32]);
        let resource = Resource::Files("photos".into());
        let mut acl = AccessControl::default();
        acl.register(resource.clone(), owner.public_key()).unwrap();
        acl.apply(
            Grant::issue(
                &owner,
                admin.public_key(),
                resource.clone(),
                [Capability::Admin],
                0,
                None,
            )
            .unwrap(),
            1,
        )
        .unwrap();
        acl.apply(
            Grant::issue(
                &admin,
                user.public_key(),
                resource.clone(),
                [Capability::Read],
                0,
                None,
            )
            .unwrap(),
            1,
        )
        .unwrap();
        assert!(acl.check(&user.public_key(), &resource, Capability::Read, 1));
        assert!(!acl.check(&user.public_key(), &resource, Capability::Write, 1));
    }
}
