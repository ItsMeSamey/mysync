//! Admit the pinned Provider's original Windows socket protection only after its own status read.
use super::*;
use centeral_sdk::underlay::{
    LeaseBinding, PrepareUnderlay, UnderlayPhase, UnderlayQuery, UnderlayStatus,
};

fn exact_binding(
    intent: &PrepareUnderlay,
    binding: &LeaseBinding,
    app: &str,
    peer: &SessionPeerRecord,
) -> bool {
    binding.is_valid()
        && binding.owner_app_id == app
        && peer.initiated_by_local
        && binding.provider_instance_id == intent.provider_instance_id
        && binding.provider_generation == intent.provider_generation
        && binding.operation_id == intent.operation_id
        && binding.account_id == intent.account_id
        && binding.session_id == peer.session_id
        && binding.session_id == intent.session_id
        && binding.peer_account_id == peer.account_public_key
        && binding.peer_account_id == intent.peer_account_id
        && binding.peer_id == peer.device_id
        && binding.peer_id == intent.peer_id
        && binding.config_digest == intent.config_digest
        && intent.configuration.digest().as_ref().ok() == Some(&intent.config_digest)
}

/// Retain possible effects from an entered Windows launch across a lost reply. This value cannot admit packets.
/// Its lifetime owns the original launched process, SDK operation and authenticated cleanup monitor.
#[must_use]
pub fn retain_windows_operation(
    provider: Arc<Client>,
    peer: SessionPeerRecord,
    revoked: watch::Receiver<bool>,
    lifetime: Box<dyn ExclusionLifetime>,
) -> TransportExclusionGuard {
    TransportExclusionGuard {
        pinned: provider,
        peer,
        binding: None,
        revoked,
        ready: false,
        lifetime,
    }
}

impl TransportExclusionGuard {
    /// Obtain readiness from the protected Provider operation. On failure the caller retains this guard for cleanup.
    pub async fn verify_windows_socket_protection(
        &mut self,
        intent: &PrepareUnderlay,
        binding: &LeaseBinding,
    ) -> Result<()> {
        if self.ready
            || self.binding.as_ref().is_some_and(|prior| prior != binding)
            || !self.pinned.shares_pinned_provider_generation(&self.pinned)
            || !exact_binding(intent, binding, self.pinned.app_id(), &self.peer)
        {
            return Err(Failure::UnsupportedExclusion);
        }
        self.binding = Some(binding.clone());
        if revoked(&self.revoked) {
            return Err(Failure::OwnerChanged);
        }
        let query = UnderlayQuery {
            provider_instance_id: binding.provider_instance_id.clone(),
            provider_generation: binding.provider_generation,
            operation_id: binding.operation_id.clone(),
        };
        let status = tokio::time::timeout(
            Duration::from_secs(5),
            self.pinned.windows_underlay_status(query),
        )
        .await
        .map_err(|_| Failure::HandshakeTimeout)?
        .map_err(|_| Failure::Provider)?;
        if !matches!(status, Some(UnderlayStatus {binding: actual, phase: UnderlayPhase::Ready,
            coverage_revision, helper_bound: true, cleanup_pending: false, ..}) if actual == *binding && coverage_revision > 0)
            || revoked(&self.revoked)
        {
            return Err(Failure::UnsupportedExclusion);
        }
        self.ready = true;
        Ok(())
    }
}
