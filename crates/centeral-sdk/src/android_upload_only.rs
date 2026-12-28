//! Distinct Android new-file-only discovery metadata. No read descriptor,
//! filesystem path, generic provider grant, root token or file access here.
//! The dedicated authenticated peer offer exchange is not enabled by this DTO.
use crate::{
    Error, Result, live_folder,
    live_folder_upload::{self, UploadProfile},
    protocol::{validate_app_id, validate_resource_id},
};
use serde::{Deserialize, Serialize};
pub const APP: &str = "centeral.shared-folders";
pub const DISCOVERY_VERSION: u16 = 1;
fn invalid() -> Error {
    Error::Protocol("invalid Android upload-only review metadata".into())
}
fn hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
/// Exact flat request to separately reviewed MyFM local-root UI. This is a
/// draft identity, never approval or broad access. The actual root identity is
/// intentionally absent until MyFM obtains and validates the user-selected root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewRequest {
    pub account: String,
    pub device: String,
    pub peer_account: String,
    pub peer_device: String,
    pub app: String,
    pub resource: String,
    pub public_key: String,
    pub export: String,
    pub revision: u64,
    pub profile: UploadProfile,
}
impl ReviewRequest {
    pub fn validate(&self) -> Result<()> {
        if !hex64(&self.account)
            || !hex64(&self.device)
            || self.peer_account != self.account
            || !hex64(&self.peer_device)
            || self.peer_device == self.device
            || self.app != APP
            || !validate_app_id(&self.app)
            || !validate_resource_id(&self.resource)
            || !hex64(&self.public_key)
            || !live_folder::valid_id(&self.export)
            || self.revision == 0
            || !matches!(self.profile, UploadProfile::StreamV2 { .. })
            || self.profile.validate().is_err()
        {
            return Err(invalid());
        }
        Ok(())
    }
}
/// Typed selected-peer offer. This is deliberately not `FolderCatalogEntry`
/// or `ExportDescriptor` (both describe read authority). Only the post-review
/// opaque root receipt identity is sent to the selected peer; grant stays
/// local. Never infer file read or overwrite.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Offer {
    pub version: u16,
    pub protocol: String,
    pub scope: ReviewRequest,
    pub new_file_only: bool,
    pub root_handle: String,
    /// Opaque reviewed-root receipt identity, only in the selected-peer
    /// post-review offer. Never a filesystem path or local grant token.
    pub root_identity: String,
}
impl Offer {
    pub fn validate(&self) -> Result<()> {
        self.scope.validate()?;
        if self.version != DISCOVERY_VERSION
            || self.protocol != live_folder_upload::PROTOCOL
            || !self.new_file_only
            || self.root_handle != live_folder::ROOT_HANDLE
            || !hex64(&self.root_identity)
        {
            return Err(invalid());
        }
        Ok(())
    }
    /// Caller must obtain these from its own pinned Provider, not the offer.
    /// This is metadata identity checking, never a session or access grant.
    pub fn validate_selected_requester(
        &self,
        local_account: &str,
        local_device: &str,
        selected_host: &str,
    ) -> Result<()> {
        self.validate()?;
        if self.scope.account != local_account
            || self.scope.peer_device != local_device
            || self.scope.device != selected_host
        {
            return Err(invalid());
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn request() -> ReviewRequest {
        ReviewRequest {
            account: "a".repeat(64),
            device: "b".repeat(64),
            peer_account: "a".repeat(64),
            peer_device: "c".repeat(64),
            app: APP.into(),
            resource: "owned-upload".into(),
            public_key: "d".repeat(64),
            export: "owned-export".into(),
            revision: 1,
            profile: UploadProfile::streaming(),
        }
    }
    #[test]
    fn exact_upload_only_offer_never_read_or_other_peer() {
        let scope = request();
        let mut offer = Offer {
            version: DISCOVERY_VERSION,
            protocol: live_folder_upload::PROTOCOL.into(),
            scope: scope.clone(),
            new_file_only: true,
            root_handle: live_folder::ROOT_HANDLE.into(),
            root_identity: "f".repeat(64),
        };
        assert!(
            offer
                .validate_selected_requester(&scope.account, &scope.peer_device, &scope.device)
                .is_ok()
        );
        assert!(
            offer
                .validate_selected_requester(&scope.account, &"e".repeat(64), &scope.device)
                .is_err()
        );
        offer.protocol = live_folder::PROTOCOL.into();
        assert!(offer.validate().is_err());
        offer.protocol = live_folder_upload::PROTOCOL.into();
        offer.new_file_only = false;
        assert!(offer.validate().is_err());
        let mut wrong = scope.clone();
        wrong.peer_account = "e".repeat(64);
        assert!(wrong.validate().is_err());
        let mut raw = serde_json::to_value(scope).unwrap();
        raw["root_identity"] = serde_json::Value::String("f".repeat(64));
        assert!(serde_json::from_value::<ReviewRequest>(raw).is_err());
    }
}

/// Direct encrypted same-account selected-device query. A random nonce
/// correlates only one original request; it is not an authorization token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryQuery {
    pub version: u16,
    pub nonce: String,
}
impl DiscoveryQuery {
    pub fn validate(&self) -> Result<()> {
        if self.version != DISCOVERY_VERSION || !hex64(&self.nonce) {
            return Err(invalid());
        }
        Ok(())
    }
}

/// Exact bounded direct reply; never account-snapshot/catalog data. Caller
/// still checks its original selected host and authenticated generation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryReply {
    pub version: u16,
    pub nonce: String,
    #[serde(deserialize_with = "bounded_offers")]
    pub offers: Vec<Offer>,
}
fn bounded_offers<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Vec<Offer>, D::Error> {
    use serde::de::{Error as _, SeqAccess, Visitor};
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = Vec<Offer>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("bounded new-file-only offers")
        }
        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut a: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut result = Vec::new();
            while let Some(offer) = a.next_element()? {
                if result.len() >= live_folder::MAX_EXPORTS {
                    return Err(A::Error::custom("too many upload-only offers"));
                }
                result.push(offer);
            }
            Ok(result)
        }
    }
    d.deserialize_seq(V)
}
impl DiscoveryReply {
    pub fn validate_for(
        &self,
        query: &DiscoveryQuery,
        account: &str,
        device: &str,
        host: &str,
    ) -> Result<()> {
        query.validate()?;
        if self.version != query.version
            || self.nonce != query.nonce
            || self.offers.len() > live_folder::MAX_EXPORTS
        {
            return Err(invalid());
        }
        let mut exports = std::collections::BTreeSet::new();
        let mut roots = std::collections::BTreeSet::new();
        for offer in &self.offers {
            offer.validate_selected_requester(account, device, host)?;
            if !exports.insert(&offer.scope.export) || !roots.insert(&offer.root_identity) {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

/// Local Provider-issued selected direct offer token, never a persisted grant
/// or peer capability. It is consumed only by the dedicated initial Open.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveredOffer {
    pub selection: String,
    pub offer: Offer,
}
impl DiscoveredOffer {
    pub fn validate(&self) -> Result<()> {
        if !hex64(&self.selection) {
            return Err(invalid());
        }
        self.offer.validate()
    }
}
/// Reserved denial-only marker in generic Open/replay. Native own-account
/// initial Open inserts it itself; caller-supplied marker never grants access.
pub const OUTGOING_MARKER: &str = "centeral.android_upload_only.v1";
pub const OUTGOING_MARKER_VALUE: &str = "1";
pub fn is_dedicated_metadata(metadata: &std::collections::BTreeMap<String, String>) -> bool {
    metadata.contains_key(OUTGOING_MARKER)
}
