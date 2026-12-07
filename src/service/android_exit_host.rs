//! Trusted in-process approval of an incoming Android exit session. External IPC
//! can carry an already approved binary lane, but cannot create an approval.
use super::{CenteralService, RetirementStatus, ServiceRuntime};
use centeral_sdk::{
    vpn::ExitDestinationPolicy,
    vpn_packet_lane::{IncomingVpnPacketAdmission, IncomingVpnPacketApproval},
};

#[cfg(feature = "qa-app-id")]
pub(super) const APP: &str = "com.smallthingz.centeral.network.qa";
#[cfg(not(feature = "qa-app-id"))]
pub(super) const APP: &str = "com.smallthingz.centeral.network";

pub use super::vpn_incoming_authority::IncomingLaneRetirement;

/// The original runtime stays available until the JNI owner settles this grant.
pub struct AndroidExitHostController {
    runtime: ServiceRuntime,
    service: CenteralService,
}

/// A first-party offer for one live original operation and platform network.
pub struct AndroidExitOffer(std::sync::Arc<super::vpn_host_availability::AndroidOffer>);

impl AndroidExitOffer {
    /// Synchronously prevent new accepting reports or commits for this operation.
    pub fn fence(&self) {
        self.0.fence();
    }
    pub fn matches_network_and_dns(
        &self,
        handle: u64,
        revision: u64,
        endpoint: Option<std::net::Ipv4Addr>,
    ) -> bool {
        self.0.matches_network_and_dns(handle, revision, endpoint)
    }
}

impl Drop for AndroidExitOffer {
    fn drop(&mut self) {
        self.fence();
    }
}

/// An exact, current incoming Hello reviewed locally. Never reconstructed from public IPC.
#[derive(Clone)]
pub struct AndroidExitReview {
    provider: String,
    approval: IncomingVpnPacketApproval,
    lane_lifetime: super::vpn_incoming_authority::IncomingLaneLifetime,
    confirmed: std::sync::Arc<std::sync::OnceLock<String>>,
    marker: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// Authentic incoming control evidence. Retain this object through local selection.
#[derive(Clone)]
pub struct AndroidExitCandidate {
    provider: String,
    account: String,
    system_dns: bool,
    peer: centeral_sdk::protocol::SessionPeerRecord,
    marker: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
impl AndroidExitCandidate {
    pub fn uses_android_system_dns(&self) -> bool {
        self.system_dns
    }
    pub fn local_account(&self) -> &str {
        &self.account
    }
    pub fn peer(&self) -> &centeral_sdk::protocol::SessionPeerRecord {
        &self.peer
    }
}

impl AndroidExitReview {
    pub fn approval(&self) -> &IncomingVpnPacketApproval {
        &self.approval
    }
}

impl ServiceRuntime {
    pub fn android_exit_host_controller(&self) -> Result<AndroidExitHostController, String> {
        if self.retirement_status() != RetirementStatus::Active {
            return Err("Original Android exit Provider is retiring".into());
        }
        let service = self
            .tasks
            .managed_service
            .as_ref()
            .ok_or("Original Android exit Provider is unavailable")?;
        if service.android_exit_incoming.is_none() {
            return Err("Original Android exit transport is unavailable".into());
        }
        Ok(AndroidExitHostController {
            runtime: self.clone(),
            service: service.clone(),
        })
    }
}

impl AndroidExitHostController {
    pub fn provider_instance(&self) -> &str {
        &self.service.persistent_forward_instance
    }

    pub async fn begin_offer(
        &self,
        expected_account: &str,
        expected_device: &str,
        network_handle: u64,
        network_revision: u64,
        system_dns: Option<std::net::Ipv4Addr>,
    ) -> Result<AndroidExitOffer, String> {
        if network_handle == 0 || network_revision == 0 {
            return Err("Original Android exit network unavailable".into());
        }
        super::vpn_host_availability::begin_android_offer(
            &self.service,
            expected_account,
            expected_device,
            (network_handle, network_revision),
            system_dns,
        )
        .await
        .map(AndroidExitOffer)
    }

    pub async fn publish_offer(&self, offer: &AndroidExitOffer, issued: u64) -> Result<(), String> {
        super::vpn_host_availability::publish_android_offer(&self.service, &offer.0, issued).await
    }

    pub fn protected_ipv4(&self) -> Result<std::collections::BTreeSet<std::net::Ipv4Addr>, String> {
        let authority = self
            .service
            .android_exit_incoming
            .as_ref()
            .ok_or("Original Android exit authority absent")?;
        authority.with_android_active(|| {
            let network = self
                .service
                .network
                .as_ref()
                .ok_or("Original Android exit Swarm absent")?;
            Ok(network
                .native_underlay_destinations()?
                .into_iter()
                .filter_map(|ip| match ip {
                    std::net::IpAddr::V4(addr) => Some(addr),
                    std::net::IpAddr::V6(addr) => addr.to_ipv4_mapped(),
                })
                .collect())
        })
    }

    pub async fn candidates(&self) -> Result<Vec<AndroidExitCandidate>, String> {
        let state = self.service.state.lock().await;
        if self.runtime.retirement_status() != RetirementStatus::Active {
            return Err("Original Android exit Provider is retiring".into());
        }
        let authority = self
            .service
            .android_exit_incoming
            .as_ref()
            .ok_or("Original Android exit transport is unavailable")?;
        Ok(authority
            .eligible_hellos(&state, APP)?
            .into_iter()
            .map(|(account, peer, marker, system_dns)| AndroidExitCandidate {
                provider: self.provider_instance().to_owned(),
                account,
                peer,
                marker,
                system_dns,
            })
            .collect())
    }

    pub async fn candidate_current(
        &self,
        candidate: &AndroidExitCandidate,
    ) -> Result<bool, String> {
        if self.provider_instance() != candidate.provider {
            return Ok(false);
        }
        Ok(self.candidates().await?.iter().any(|current| {
            current.account == candidate.account
                && current.peer == candidate.peer
                && current.system_dns == candidate.system_dns
                && std::sync::Arc::ptr_eq(&current.marker, &candidate.marker)
        }))
    }

    pub async fn review_candidate(
        &self,
        candidate: &AndroidExitCandidate,
        network: centeral_sdk::vpn::ExitNetwork,
        expires_at_unix_seconds: u64,
    ) -> Result<AndroidExitReview, String> {
        if candidate.system_dns != network.uses_android_system_dns() {
            return Err("Original peer requested a different DNS mode".into());
        }
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).map_err(|_| "Cannot allocate an original exit grant identity")?;
        let approval = IncomingVpnPacketApproval {
            account_public_key: candidate.account.clone(),
            session_id: candidate.peer.session_id.clone(),
            peer: candidate.peer.clone(),
            grant: centeral_sdk::vpn::ExitNodeGrant {
                grant_id: hex::encode(id),
                account_public_key: candidate.peer.account_public_key.clone(),
                device_id: candidate.peer.device_id.clone(),
                expires_at_unix_seconds,
                destination_policy: ExitDestinationPolicy::InternetOnly,
                dns_service: network.dns_service.clone(),
            },
            network,
        };
        let review = self.review(&candidate.provider, approval).await?;
        if !std::sync::Arc::ptr_eq(&review.marker, &candidate.marker) {
            return Err("Original Android exit candidate was replaced".into());
        }
        Ok(review)
    }

    /// Freeze the authenticated incoming Hello and proposed local grant before showing Review.
    pub async fn review(
        &self,
        expected_provider: &str,
        approval: IncomingVpnPacketApproval,
    ) -> Result<AndroidExitReview, String> {
        if self.service.persistent_forward_instance != expected_provider
            || self.runtime.retirement_status() != RetirementStatus::Active
        {
            return Err("Original Android exit Provider changed".into());
        }
        approval.validate().map_err(|error| error.to_string())?;
        if approval.network.ipv6.is_some()
            || approval
                .network
                .dns
                .iter()
                .any(|address| !address.is_ipv4())
            || approval.grant.destination_policy != ExitDestinationPolicy::InternetOnly
        {
            return Err(
                "Android exit host requires IPv4 Internet access with explicitly approved IPv4 DNS"
                    .into(),
            );
        }
        let state = self.service.state.lock().await;
        let authority = self
            .service
            .android_exit_incoming
            .as_ref()
            .ok_or("Original Android exit transport is unavailable")?;
        if self.runtime.retirement_status() != RetirementStatus::Active {
            return Err("Original Android exit Provider is retiring".into());
        }
        let (marker, lane_lifetime) = authority.with_android_active(|| {
            super::vpn_host_availability::with_selected_dns(
                &self.service,
                &state,
                APP,
                &approval,
                None,
                || {
                    authority
                        .review_marker(&state, APP, &approval, false)
                        .map_err(str::to_owned)
                },
            )
        })?;
        Ok(AndroidExitReview {
            provider: expected_provider.to_owned(),
            approval,
            marker,
            lane_lifetime,
            confirmed: Default::default(),
        })
    }

    /// Called by the original local owner after it retains this exact Review.
    pub async fn retain_system_dns_review(
        &self,
        review: &AndroidExitReview,
        offer: &AndroidExitOffer,
        owner_current: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let state = self.service.state.lock().await;
        if self.provider_instance() != review.provider
            || review.confirmed.get().is_some()
            || !review.approval.network.uses_android_system_dns()
        {
            return Err("Original Android system DNS review changed".into());
        }
        let authority = self
            .service
            .android_exit_incoming
            .as_ref()
            .ok_or("Original Android exit transport is unavailable")?;
        authority.with_android_active(|| {
            super::vpn_host_availability::with_selected_dns(
                &self.service,
                &state,
                APP,
                &review.approval,
                Some(&offer.0),
                || {
                    owner_current()?;
                    authority
                        .retain_system_dns_review(&state, APP, &review.approval, &review.marker)
                        .map_err(str::to_owned)
                },
            )
        })
    }

    /// Confirm only the previously reviewed original. An identical retry returns the same admission.
    pub async fn confirm_review(
        &self,
        review: &AndroidExitReview,
    ) -> Result<IncomingVpnPacketAdmission, String> {
        let state = self.service.state.lock().await;
        if self.provider_instance() != review.provider
            || self.runtime.retirement_status() != RetirementStatus::Active
        {
            return Err("Original Android exit Provider changed".into());
        }
        let authority = self
            .service
            .android_exit_incoming
            .as_ref()
            .ok_or("Original Android exit transport is unavailable")?;
        let admission = authority.with_android_active(|| {
            super::vpn_host_availability::with_selected_dns(
                &self.service,
                &state,
                APP,
                &review.approval,
                None,
                || {
                    authority
                        .register_checked(
                            &state,
                            APP,
                            review.approval.clone(),
                            Some(&review.marker),
                        )
                        .map_err(str::to_owned)
                },
            )
        })?;
        if review
            .confirmed
            .get_or_init(|| admission.admission_id.clone())
            != &admission.admission_id
        {
            return Err("Original Android exit admission changed".into());
        }
        Ok(admission)
    }

    /// Confirm is offered only while the exact unconfirmed review remains current.
    pub async fn review_current(&self, review: &AndroidExitReview) -> Result<bool, String> {
        let state = self.service.state.lock().await;
        if self.provider_instance() != review.provider
            || review.confirmed.get().is_some()
            || self.runtime.retirement_status() != RetirementStatus::Active
        {
            return Ok(false);
        }
        let authority = self
            .service
            .android_exit_incoming
            .as_ref()
            .ok_or("Original Android exit transport is unavailable")?;
        Ok(super::vpn_host_availability::with_selected_dns(
            &self.service,
            &state,
            APP,
            &review.approval,
            None,
            || {
                authority
                    .review_marker(&state, APP, &review.approval, true)
                    .map_err(str::to_owned)
            },
        )
        .is_ok_and(|(marker, _)| std::sync::Arc::ptr_eq(&marker, &review.marker)))
    }

    pub async fn configured(
        &self,
        review: &AndroidExitReview,
        admission: &IncomingVpnPacketAdmission,
    ) -> Result<(Vec<u8>, u64), String> {
        let ((configured, _, _), before_configured) =
            self.original_reply(review, admission, None).await?;
        Ok((configured, before_configured))
    }
    pub async fn established(
        &self,
        review: &AndroidExitReview,
        admission: &IncomingVpnPacketAdmission,
        ready: &[u8],
    ) -> Result<(Vec<u8>, String, ExitDestinationPolicy), String> {
        Ok(self.original_reply(review, admission, Some(ready)).await?.0)
    }
    async fn original_reply(
        &self,
        review: &AndroidExitReview,
        admission: &IncomingVpnPacketAdmission,
        ready: Option<&[u8]>,
    ) -> Result<((Vec<u8>, String, ExitDestinationPolicy), u64), String> {
        let state = self.service.state.lock().await;
        if self.runtime.retirement_status() != RetirementStatus::Active
            || self.provider_instance() != review.provider
            || review.approval != admission.approval
            || review.confirmed.get() != Some(&admission.admission_id)
        {
            return Err("Original Android exit admission changed".into());
        }
        let reply = self
            .service
            .android_exit_incoming
            .as_ref()
            .ok_or("Original Android exit transport is unavailable")?
            .original_reply(&state, APP, &review.marker, admission, ready)
            .map_err(str::to_owned)?;
        // In this allocator next_event_sequence is the last assigned journal ID.
        // Discard older records before waiting for the first Ready after Configured.
        Ok((reply, state.next_event_sequence))
    }

    /// Send only controls from the retained, originally approved negotiation.
    pub async fn send_reviewed_control(
        &self,
        review: &AndroidExitReview,
        admission: &IncomingVpnPacketAdmission,
        bytes: &[u8],
    ) -> Result<(), String> {
        if self.provider_instance() != review.provider || review.approval != admission.approval {
            return Err("Original Android exit review changed".into());
        }
        use centeral_vpn::negotiation::Control;
        if !matches!(
            Control::decode(bytes),
            Ok(Control::Configured { .. } | Control::Established { .. })
        ) {
            return Err("Expected an original Android exit negotiation reply".into());
        }
        let epoch = {
            let state = self.service.state.lock().await;
            let authority = self
                .service
                .android_exit_incoming
                .as_ref()
                .ok_or("Original Android exit authority absent")?;
            authority.with_android_active(|| {
                authority
                    .android_reviewed_control_epoch(&state, APP, &review.marker, admission)
                    .map_err(str::to_owned)
            })?
        };
        match self
            .service
            .android_exit_send(
                APP,
                &admission.approval.session_id,
                bytes,
                false,
                None,
                epoch,
            )
            .await
        {
            centeral_sdk::protocol::Response::Applied => Ok(()),
            _ => Err("Original Android exit negotiation delivery failed".into()),
        }
    }

    /// Exact reviewed admission was invalidated and all its admitted readers have returned.
    /// This local retirement proof is independent of a CLOSED wire response.
    pub fn original_lane_retired(
        &self,
        review: &AndroidExitReview,
        admission: &IncomingVpnPacketAdmission,
    ) -> Result<IncomingLaneRetirement, String> {
        if self.provider_instance() != review.provider
            || review.approval != admission.approval
            || review.confirmed.get() != Some(&admission.admission_id)
        {
            return Err("Original Android exit admission changed".into());
        }
        if !review.marker.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(IncomingLaneRetirement::Waiting);
        }
        review
            .lane_lifetime
            .after_withdrawal()
            .map_err(str::to_owned)
    }
    /// Cleanup remains bound to the original service, even after retirement starts.
    pub async fn withdraw(
        &self,
        review: &AndroidExitReview,
        admission: &IncomingVpnPacketAdmission,
    ) -> Result<(), String> {
        if self.provider_instance() != review.provider
            || review.approval != admission.approval
            || review.confirmed.get() != Some(&admission.admission_id)
        {
            return Err("Original Android exit Provider changed".into());
        }
        let state = self.service.state.lock().await;
        let authority = self
            .service
            .android_exit_incoming
            .as_ref()
            .ok_or("Original Android exit transport is unavailable")?;
        // This exact confirmed marker is invalidated before terminal deletion, account changes,
        // or a disconnected original route. It proves only revocation, never socket closure.
        if review.marker.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        authority
            .revoke_incoming(
                &state,
                APP,
                &admission.approval.session_id,
                &admission.approval.grant.grant_id,
                &admission.admission_id,
            )
            .map_err(str::to_owned)
    }
}

impl CenteralService {
    /// Enqueue on the reviewed original route. Capacity waits hold neither
    /// ServiceState nor the Runtime retirement guard.
    pub(super) async fn android_exit_send(
        &self,
        app: &str,
        session: &str,
        payload: &[u8],
        binary_required: bool,
        binding: Option<&centeral_sdk::vpn_packet_lane::IncomingVpnPacketBinding>,
        epoch: super::vpn_incoming_authority::AndroidSendEpoch,
    ) -> centeral_sdk::protocol::Response {
        use super::{SessionPayloadFrameRef, rejected};
        use centeral_sdk::protocol::Response;
        let result = async {
            let authority = self
                .android_exit_incoming
                .as_ref()
                .filter(|_| app == APP)
                .ok_or("Original Android exit authority absent")?;
            let network = self
                .network
                .as_ref()
                .ok_or("Original Android exit transport absent")?;
            let packet = payload.starts_with(b"CVPN\x01\x00");
            let binary = packet
                && self
                    .vpn_packet_capabilities
                    .supports(&epoch.peer, epoch.generation);
            if binary_required && !binary {
                return Err("Original Android exit binary capability unavailable".to_owned());
            }
            let (bytes, _serialization_permit) = if binary {
                let bytes = super::vpn_packet_wire::encode(app, session, payload)?;
                let permit = self
                    .peer_frame_serialization_bytes
                    .clone()
                    .acquire_many_owned(bytes.len() as u32)
                    .await
                    .map_err(|_| "peer byte budget is closed")?;
                (std::sync::Arc::<[u8]>::from(bytes), permit)
            } else {
                self.serialize_peer_value(
                    &SessionPayloadFrameRef {
                        frame: "session_payload",
                        app_id: app,
                        session_id: session,
                        payload,
                        datagram: true,
                    },
                    "Android exit control exceeds peer frame limit",
                )
                .await?
            };
            let reserved = network
                .reserve_shared(epoch.peer, Some(epoch.generation), bytes)
                .await?;
            let pending = {
                let state = self.state.lock().await;
                authority.with_android_active(|| {
                    authority.validate_android_send_epoch(&state, app, session, &epoch)?;
                    if let Some(binding) = binding {
                        authority.validate_incoming_binding(&state, app, binding)?;
                    }
                    if binary
                        && !self
                            .vpn_packet_capabilities
                            .supports(&epoch.peer, epoch.generation)
                    {
                        return Err("Original Android exit binary capability changed".into());
                    }
                    authority.observe_host_outgoing(&state, app, session, payload)?;
                    reserved.commit()
                })?
            };
            pending.wait().await
        }
        .await;
        match result {
            Ok(()) => Response::Applied,
            Err(error) => rejected("vpn_incoming_negotiation", &error),
        }
    }
}
