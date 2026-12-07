//! Review an explicit Windows connect against the original Provider before entering the helper.
use super::{DisconnectIntent, ExclusionAuthority, Failure, NoExactExclusion, Protection};
use centeral_sdk::{
    Client,
    protocol::{SessionOperationId, SessionPeerRecord},
    underlay::{
        PrepareUnderlay, WindowsActivationReview, WindowsActivationUnavailableReason,
        WindowsUnderlayProviderIdentity,
    },
    vpn::{ClientConfiguration, ClientDnsPolicy, ExitDestinationPolicy, ExitNetwork},
};
use std::{
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

/// An approved preflight is bound to the original pinned process and the exact configuration reviewed by the Provider.
/// Transport and routing acquisition require separate native results.
pub trait WindowsReviewedActivation: Send + Sync {
    /// An ordinary connect reports the outstanding effect; only an explicitly selected recovery may act on it.
    fn cleanup_needed(
        &mut self,
        _: Arc<Client>,
        _: &SessionPeerRecord,
        _: WindowsUnderlayProviderIdentity,
        _: PrepareUnderlay,
    ) -> impl std::future::Future<Output = Protection> + Send {
        async {
            Protection::Failed {
                failure: Failure::WindowsDnsCleanupNeeded,
                retained: None,
            }
        }
    }

    fn activate(
        &mut self,
        provider: Arc<Client>,
        peer: &SessionPeerRecord,
        identity: WindowsUnderlayProviderIdentity,
        intent: PrepareUnderlay,
    ) -> impl std::future::Future<Output = Protection> + Send;
}
#[cfg(test)]
impl WindowsReviewedActivation for NoExactExclusion {
    async fn activate(
        &mut self,
        _: Arc<Client>,
        _: &SessionPeerRecord,
        _: WindowsUnderlayProviderIdentity,
        _: PrepareUnderlay,
    ) -> Protection {
        Protection::Failed {
            failure: Failure::UnsupportedExclusion,
            retained: None,
        }
    }
}
pub(super) struct WindowsConnectReview<A = NoExactExclusion> {
    activation: A,
    original: Option<super::WindowsProviderBinding>,
    signals: Option<(
        tokio::sync::watch::Receiver<bool>,
        tokio::sync::watch::Receiver<Option<DisconnectIntent>>,
    )>,
    access: ExitDestinationPolicy,
    policy: ClientDnsPolicy,
    expires_at: u64,
}

#[cfg(test)]
impl WindowsConnectReview<NoExactExclusion> {
    pub(super) fn new(
        access: ExitDestinationPolicy,
        policy: ClientDnsPolicy,
        expires_at: u64,
    ) -> Self {
        Self::with_activation(access, policy, expires_at, NoExactExclusion)
    }
}

impl<A> WindowsConnectReview<A> {
    pub(super) fn with_activation(
        access: ExitDestinationPolicy,
        policy: ClientDnsPolicy,
        expires_at: u64,
        activation: A,
    ) -> Self {
        Self {
            access,
            policy,
            expires_at,
            activation,
            signals: None,
            original: None,
        }
    }

    pub(super) fn bind_original(mut self, original: &super::WindowsProviderBinding) -> Self {
        self.original = Some(original.clone());
        self
    }

    pub(super) fn with_signals(mut self, signals: &super::LifecycleSignals) -> Self {
        self.signals = Some((signals.user_stop.clone(), signals.owner_revoked.clone()));
        self
    }

    async fn review(
        &self,
        provider: &Client,
        peer: &SessionPeerRecord,
        network: &ExitNetwork,
        operation: &SessionOperationId,
    ) -> super::Result<(
        WindowsActivationReview,
        WindowsUnderlayProviderIdentity,
        PrepareUnderlay,
    )> {
        if !peer.initiated_by_local
            || !operation.is_valid()
            || !provider.shares_pinned_provider_generation(provider)
        {
            return Err(Failure::Protocol);
        }
        if UNIX_EPOCH
            .elapsed()
            .map_err(|_| Failure::Protocol)?
            .as_secs()
            >= self.expires_at
        {
            return Err(Failure::Protocol);
        }
        let configuration = ClientConfiguration {
            network: network.clone(),
            access: self.access,
            expires_at_unix_seconds: self.expires_at,
            dns_policy: self.policy,
        };
        let config_digest = configuration.digest().map_err(|_| Failure::Protocol)?;
        let identity = provider
            .windows_underlay_provider_identity()
            .await
            .map_err(|_| Failure::Provider)?;
        if self
            .original
            .as_ref()
            .is_some_and(|original| !original.matches_observation(provider.app_id(), &identity))
        {
            return Err(Failure::OwnerChanged);
        }
        let intent = PrepareUnderlay {
            operation_id: operation.clone(),
            provider_instance_id: identity.provider_instance_id.clone(),
            provider_generation: identity.provider_generation,
            account_id: identity.account_id.clone(),
            session_id: peer.session_id.clone(),
            peer_account_id: peer.account_public_key.clone(),
            peer_id: peer.device_id.clone(),
            configuration,
            config_digest,
            attach_timeout_secs: 30,
        };
        let review = provider
            .review_windows_activation(intent.clone())
            .await
            .map_err(|error| match error {
                centeral_sdk::Error::Protocol(_) => Failure::Protocol,
                _ => Failure::Provider,
            })?;
        Ok((review, identity, intent))
    }
}

impl<A: WindowsReviewedActivation> ExclusionAuthority for WindowsConnectReview<A> {
    async fn protect(
        &mut self,
        provider: Arc<Client>,
        peer: &SessionPeerRecord,
        network: &ExitNetwork,
        operation: &SessionOperationId,
    ) -> Protection {
        let mut signals = self.signals.clone();
        let review = tokio::time::timeout(
            Duration::from_secs(5),
            self.review(&provider, peer, network, operation),
        );
        let response = if let Some((user, owner)) = signals.as_mut() {
            let interrupted = async {
                while !super::revoked(user) && !super::owner_stopped(owner) {
                    tokio::select! { _=user.changed()=>{}, _=owner.changed()=>{} }
                }
                super::before_route_stop(user, owner)
            };
            tokio::select! { biased; failure=interrupted=>return Protection::Failed{failure,retained:None}, response=review=>response }
        } else {
            review.await
        };
        let failure = match response {
            Ok(Ok((
                WindowsActivationReview::Unavailable(
                    WindowsActivationUnavailableReason::DnsPolicyUnavailable,
                ),
                _,
                _,
            ))) => Failure::DnsPolicyUnavailable {
                policy: self.policy,
            },
            Ok(Ok((
                WindowsActivationReview::Unavailable(
                    WindowsActivationUnavailableReason::CleanupNeeded,
                ),
                identity,
                intent,
            ))) => {
                return self
                    .activation
                    .cleanup_needed(provider, peer, identity, intent)
                    .await;
            }
            Ok(Ok((WindowsActivationReview::CanAttempt, identity, intent))) => {
                return self
                    .activation
                    .activate(provider, peer, identity, intent)
                    .await;
            }
            Ok(Err(failure)) => failure,
            Err(_) => Failure::HandshakeTimeout,
        };
        Protection::Failed {
            failure,
            retained: None,
        }
    }
}
