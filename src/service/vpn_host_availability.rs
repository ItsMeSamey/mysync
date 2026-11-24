//! Ephemeral advisory presence on the existing authenticated peer transport.
//! No registry writes, session grants, listeners, discovery, or route admission.
use super::*;
use centeral_sdk::vpn::{
    HostAvailability as Availability, HostAvailabilityObservation as Observation,
};
use std::{
    sync::Mutex as StdMutex,
    time::{Duration, Instant},
};

const PROTOCOL: &str = "centeral.vpn.host-status.v1";
const FRESH_MS: u64 = 2_000;
const QUERY_INTERVAL: Duration = Duration::from_secs(1);
const CAPACITY: usize = 32;
type Identity = (String, String);
type Key = (String, String, [u8; 32], u64); // app, authenticated account, device, generation
#[derive(Default)]
pub(super) struct Runtime(StdMutex<State>);
#[derive(Default)]
struct State {
    identity: Option<Identity>,
    local: BTreeMap<String, Local>,
    observations: BTreeMap<Key, Pending>,
    subscribers: BTreeMap<Key, (String, Instant)>,
}
#[derive(Default)]
struct Local {
    report: Option<(Availability, Instant)>,
    revision: u64,
    issued: u64,
    last_accepting: bool,
    #[cfg(all(target_os = "android", feature = "android-exit-host"))]
    offer: std::sync::Weak<AndroidOffer>,
}
#[cfg(all(target_os = "android", feature = "android-exit-host"))]
pub(super) struct AndroidOffer {
    live: StdMutex<bool>,
    network: (u64, u64),
    system_dns: Option<centeral_sdk::vpn::SystemDnsOffer>,
}
#[cfg(all(target_os = "android", feature = "android-exit-host"))]
impl AndroidOffer {
    pub(super) fn fence(&self) {
        *self.live.lock().unwrap_or_else(|p| p.into_inner()) = false;
    }
    pub(super) fn matches_network_and_dns(
        &self,
        handle: u64,
        revision: u64,
        endpoint: Option<std::net::Ipv4Addr>,
    ) -> bool {
        self.network == (handle, revision)
            && self.system_dns.map(|offer| offer.endpoint) == endpoint
    }
    fn with_live<T>(&self, action: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        if !*live {
            return Err("Original Android exit offer stopped".into());
        }
        action()
    }
}
#[cfg(all(target_os = "android", feature = "android-exit-host"))]
struct OfferSample {
    token: std::sync::Weak<AndroidOffer>,
    issued: u64,
    revision: u64,
    deadline: Instant,
}
#[cfg(not(all(target_os = "android", feature = "android-exit-host")))]
type OfferSample = ();

#[cfg(all(target_os = "android", feature = "android-exit-host"))]
impl Local {
    fn install_offer(
        &mut self,
        network: (u64, u64),
        system_dns: Option<std::net::Ipv4Addr>,
        now: Instant,
    ) -> Result<Arc<AndroidOffer>, String> {
        if self
            .offer
            .upgrade()
            .is_some_and(|old| old.with_live(|| Ok(())).is_ok())
        {
            return Err("Original Android exit offer is still active".into());
        }
        // Retire accepting evidence before associating the slot with a different token.
        self.sample(false, now);
        let system_dns = if let Some(endpoint) = system_dns {
            let mut bytes = [0u8; 8];
            getrandom::fill(&mut bytes).map_err(|_| "Cannot issue a system DNS offer revision")?;
            let revision = 1 + (u64::from_ne_bytes(bytes) % ((1u64 << 53) - 1));
            let offer = centeral_sdk::vpn::SystemDnsOffer { endpoint, revision };
            offer.validate().map_err(|e| e.to_string())?;
            Some(offer)
        } else {
            None
        };
        let token = Arc::new(AndroidOffer {
            live: StdMutex::new(true),
            network,
            system_dns,
        });
        self.offer = Arc::downgrade(&token);
        Ok(token)
    }
    fn publish_offer(
        &mut self,
        token: &Arc<AndroidOffer>,
        issued: u64,
        wall_now: u64,
        now: Instant,
    ) -> Result<(), String> {
        if !self.offer.ptr_eq(&Arc::downgrade(token)) {
            return Err("Original Android exit offer changed".into());
        }
        token.with_live(|| {
            self.publish(true, issued, wall_now, now)
                .map(|_| ())
                .map_err(str::to_owned)
        })
    }
    fn sampled_offer(&self) -> Option<OfferSample> {
        let (Availability::Accepting, deadline) = self.report? else {
            return None;
        };
        Some(OfferSample {
            token: self.offer.clone(),
            issued: self.issued,
            revision: self.revision,
            deadline,
        })
    }
    fn commit_offer<T>(
        &self,
        sample: OfferSample,
        now: Instant,
        commit: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        if sample.issued != self.issued
            || sample.revision != self.revision
            || now >= sample.deadline
            || self.report != Some((Availability::Accepting, sample.deadline))
            || !sample.token.ptr_eq(&self.offer)
        {
            return Err("Original Android exit offer report was superseded".into());
        }
        let token = sample
            .token
            .upgrade()
            .ok_or("Original Android exit offer owner left")?;
        token.with_live(commit)
    }
}

#[cfg(all(target_os = "android", feature = "android-exit-host"))]
pub(super) async fn begin_android_offer(
    service: &CenteralService,
    account: &str,
    device: &str,
    network: (u64, u64),
    system_dns: Option<std::net::Ipv4Addr>,
) -> Result<Arc<AndroidOffer>, String> {
    let state = service.state.lock().await;
    let identity = current_identity(&state);
    let app = super::android_exit_host::APP;
    if identity.0 != account || identity.1 != device {
        return Err("Original Android exit identity changed".into());
    }
    if !CenteralService::app_accepts_protocol(&state, app, centeral_sdk::vpn::PROTOCOL) {
        return Err("Register the VPN host before announcing availability".into());
    }
    service
        .android_exit_incoming
        .as_ref()
        .ok_or("Original Android exit authority absent")?
        .with_android_active(|| {
            let mut records = service
                .vpn_host_availability
                .0
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            records.bind_identity(identity);
            records.local.entry(app.into()).or_default().install_offer(
                network,
                system_dns,
                Instant::now(),
            )
        })
}

#[cfg(all(target_os = "android", feature = "android-exit-host"))]
pub(super) async fn publish_android_offer(
    service: &CenteralService,
    token: &Arc<AndroidOffer>,
    issued: u64,
) -> Result<(), String> {
    let state = service.state.lock().await;
    let identity = current_identity(&state);
    let app = super::android_exit_host::APP;
    if !CenteralService::app_accepts_protocol(&state, app, centeral_sdk::vpn::PROTOCOL) {
        return Err("Register the VPN host before announcing availability".into());
    }
    service
        .android_exit_incoming
        .as_ref()
        .ok_or("Original Android exit authority absent")?
        .with_android_active(|| {
            let mut records = service
                .vpn_host_availability
                .0
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            records.bind_identity(identity);
            records
                .local
                .get_mut(app)
                .ok_or("Original Android exit offer absent")?
                .publish_offer(token, issued, unix_millis(), Instant::now())
        })
}

/// Bind peer-selected metadata to the original local offer, never treating it as authentication.
#[cfg(all(target_os = "android", feature = "android-exit-host"))]
pub(super) fn with_selected_dns<T>(
    service: &CenteralService,
    state: &ServiceState,
    app: &str,
    approval: &centeral_sdk::vpn_packet_lane::IncomingVpnPacketApproval,
    expected_offer: Option<&Arc<AndroidOffer>>,
    commit: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    if !approval.network.uses_android_system_dns() {
        return commit();
    }
    let session = state
        .sessions
        .iter()
        .find(|s| s.owner_app == app && s.id == approval.session_id)
        .ok_or("Original system DNS session is unavailable")?;
    let records = service
        .vpn_host_availability
        .0
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if records.identity.as_ref() != Some(&current_identity(state)) {
        return Err("Original system DNS identity changed".into());
    }
    let token = records
        .local
        .get(app)
        .and_then(|l| l.offer.upgrade())
        .ok_or("Original system DNS offer closed")?;
    if expected_offer.is_some_and(|original| !Arc::ptr_eq(original, &token)) {
        return Err("Original system DNS offer changed".into());
    }
    token.with_live(|| {
        let offer = token.system_dns.ok_or("Original offer used direct DNS")?;
        if !offer.matches_metadata(&session.metadata)
            || approval.network.dns.as_slice() != [std::net::IpAddr::V4(offer.endpoint)]
        {
            return Err("Selected system DNS endpoint or offer revision changed".into());
        }
        commit()
    })
}

struct Pending {
    nonce: String,
    sent: Instant,
    revision: u64,
    report: Availability,
    system_dns: Option<centeral_sdk::vpn::SystemDnsOffer>,
    until: Instant,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Wire {
    Query {
        nonce: String,
    },
    ReportSystemDns {
        nonce: String,
        revision: u64,
        offer: centeral_sdk::vpn::SystemDnsOffer,
        valid_for_millis: u64,
    },
    Report {
        nonce: String,
        revision: u64,
        availability: Availability,
        valid_for_millis: u64,
    },
}
fn first_party(app: &str) -> bool {
    matches!(
        app,
        "com.smallthingz.centeral.network" | "com.smallthingz.centeral.network.qa"
    )
}
fn current_identity(state: &ServiceState) -> Identity {
    (
        state.local_public_key.clone(),
        state.current_device_id.clone(),
    )
}
fn remaining(until: Instant, now: Instant) -> u64 {
    u64::try_from(until.saturating_duration_since(now).as_millis())
        .unwrap_or(0)
        .min(FRESH_MS)
}
impl Local {
    fn sample(&mut self, registered: bool, now: Instant) -> (u64, Availability, u64) {
        if self.report.as_ref().is_some_and(|(status, until)| {
            *until <= now || (!registered && *status == Availability::Accepting)
        }) {
            self.report = None;
            self.revision = self.revision.saturating_add(1);
        }
        let (status, lifetime) = self
            .report
            .map_or((Availability::Unknown, FRESH_MS), |(status, until)| {
                (status, remaining(until, now))
            });
        (self.revision, status, lifetime)
    }
    fn publish(
        &mut self,
        accepting: bool,
        issued: u64,
        wall_now: u64,
        now: Instant,
    ) -> Result<bool, &'static str> {
        self.sample(true, now);
        // Wall-clock issue age rejects ordinary delayed IPC; clock changes before
        // admission can distort it. Only the admitted lifetime is monotonic.
        // This advisory report is not proof that the host is still listening.
        let age = wall_now
            .checked_sub(issued)
            .ok_or("Host report clock moved backwards")?;
        if issued < self.issued
            || (issued == self.issued && accepting && !self.last_accepting)
            || (accepting && age >= FRESH_MS)
        {
            return Err("Host report expired or was superseded");
        }
        let status = if accepting {
            Availability::Accepting
        } else {
            Availability::NotAccepting
        };
        let changed = self
            .report
            .as_ref()
            .is_none_or(|(previous, _)| *previous != status);
        self.issued = issued;
        self.last_accepting = accepting;
        if changed {
            self.revision = self.revision.saturating_add(1);
        }
        self.report = Some((
            status,
            now + Duration::from_millis(if accepting { FRESH_MS - age } else { FRESH_MS }),
        ));
        Ok(changed)
    }
}
impl State {
    fn bind_identity(&mut self, identity: Identity) {
        if self.identity.as_ref() != Some(&identity) {
            *self = Self {
                identity: Some(identity),
                ..Self::default()
            };
        }
    }
    fn prune(&mut self, now: Instant) {
        self.observations
            .retain(|_, p| now.saturating_duration_since(p.sent) < Duration::from_millis(FRESH_MS));
        self.subscribers.retain(|_, (_, until)| *until > now);
    }
    fn report(
        &mut self,
        key: &Key,
        nonce: &str,
        revision: u64,
        observation: (Availability, Option<centeral_sdk::vpn::SystemDnsOffer>),
        lifetime: u64,
        now: Instant,
    ) {
        let (status, system_dns) = observation;
        if system_dns.is_some_and(|offer| {
            status != Availability::Accepting || revision == 0 || offer.validate().is_err()
        }) {
            return;
        }
        let Some(p) = self.observations.get_mut(key) else {
            return;
        };
        if p.nonce != nonce || revision < p.revision || !(1..=FRESH_MS).contains(&lifetime) {
            return;
        }
        let until = p.sent + Duration::from_millis(lifetime);
        if until <= now {
            return;
        }
        if revision == p.revision
            && p.revision != 0
            && (status != p.report || system_dns != p.system_dns)
        {
            return;
        }
        p.revision = revision;
        p.system_dns = system_dns;
        p.report = status;
        // Neither query transit nor a late answer can renew this original window.
        p.until = until;
    }
}
fn trusted(service: &CenteralService, state: &ServiceState, key: &Key) -> bool {
    service
        .network
        .as_ref()
        .is_some_and(|net| net.is_current_generation(&key.2, key.3))
        && service
            .peer_accounts
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key.2)
            == Some(&key.1)
        && (state
            .devices
            .iter()
            .any(|d| d.id == hex::encode(key.2) && !d.revoked && key.1 == state.local_public_key)
            || state
                .people
                .iter()
                .any(|p| p.public_key == key.1 && p.status == ConnectionStatus::Connected))
}
async fn send(
    service: &CenteralService,
    local: &Identity,
    key: &Key,
    wire: Wire,
) -> Result<(), String> {
    send_sampled(service, local, key, wire, None).await
}
async fn send_sampled(
    service: &CenteralService,
    local: &Identity,
    key: &Key,
    wire: Wire,
    sample: Option<OfferSample>,
) -> Result<(), String> {
    #[cfg(not(all(target_os = "android", feature = "android-exit-host")))]
    let _ = sample;
    #[cfg(all(target_os = "android", feature = "android-exit-host"))]
    if matches!(
        &wire,
        Wire::Report {
            availability: Availability::Accepting,
            ..
        } | Wire::ReportSystemDns { .. }
    ) && sample.is_none()
    {
        return Err("Accepting Android exit report has no original offer".into());
    }
    let network = service
        .network
        .as_ref()
        .ok_or("No current peer transport")?;
    let bytes = encode_peer_frame(&PeerFrame::Message {
        app_id: key.0.clone(),
        target: Target::account_device(key.1.clone(), hex::encode(key.2)),
        protocol: PROTOCOL.into(),
        payload: serde_json::to_vec(&wire).map_err(|e| e.to_string())?,
    })?;
    let reservation = network
        .reserve_shared(key.2, Some(key.3), bytes.into())
        .await?;
    let pending = {
        let state = service.state.lock().await;
        if current_identity(&state) != *local || !trusted(service, &state, key) {
            return Err("Original local identity or authenticated connection changed".into());
        }
        #[cfg(all(target_os = "android", feature = "android-exit-host"))]
        let committed = if let Some(sample) = sample {
            if !CenteralService::app_accepts_protocol(&state, &key.0, centeral_sdk::vpn::PROTOCOL) {
                return Err("Original Android exit registration changed".into());
            }
            service
                .android_exit_incoming
                .as_ref()
                .ok_or("Original Android exit authority absent")?
                .with_android_active(|| {
                    let records = service
                        .vpn_host_availability
                        .0
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if records.identity.as_ref() != Some(local) {
                        return Err("Original Android exit identity changed".into());
                    }
                    let record = records
                        .local
                        .get(&key.0)
                        .ok_or("Original Android exit offer absent")?;
                    record.commit_offer(sample, Instant::now(), || reservation.commit())
                })?
        } else {
            reservation.commit()?
        };
        #[cfg(not(all(target_os = "android", feature = "android-exit-host")))]
        let committed = reservation.commit()?;
        committed
    };
    pending.wait().await
}
pub(super) async fn publish(
    service: &CenteralService,
    app: &str,
    expected: Identity,
    accepting: bool,
    issued: u64,
) -> Response {
    if !first_party(app) {
        return rejected(
            "permission_denied",
            "Host status is a built-in network capability",
        );
    }
    let notifications = {
        let state = service.state.lock().await;
        if current_identity(&state) != expected {
            return rejected(
                "identity_changed",
                "Original local account or device changed",
            );
        }
        #[cfg(all(target_os = "android", feature = "android-exit-host"))]
        if accepting {
            return rejected(
                "permission_denied",
                "Use the original Android exit operation to announce availability",
            );
        }
        if accepting
            && !CenteralService::app_accepts_protocol(&state, app, centeral_sdk::vpn::PROTOCOL)
        {
            return rejected(
                "not_registered",
                "Register the VPN host before announcing availability",
            );
        }
        let now = Instant::now();
        let mut runtime = service
            .vpn_host_availability
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        runtime.bind_identity(expected.clone());
        runtime.prune(now);
        let local = runtime.local.entry(app.into()).or_default();
        let changed = match local.publish(accepting, issued, unix_millis(), now) {
            Ok(changed) => changed,
            Err(error) => return rejected("stale_host_status", error),
        };
        let revision = local.revision;
        if changed && !accepting {
            runtime
                .subscribers
                .iter()
                .filter(|(key, _)| key.0 == app)
                .map(|(key, (nonce, _))| (key.clone(), nonce.clone(), revision))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        }
    };
    // Local withdrawal precedes best-effort delivery. Lost reports expire; the
    // existing transport retains packet workers. No remote acknowledgement claim.
    let _ = tokio::time::timeout(Duration::from_millis(500), async {
        for (key, nonce, revision) in notifications {
            let _ = send(
                service,
                &expected,
                &key,
                Wire::Report {
                    nonce,
                    revision,
                    availability: Availability::NotAccepting,
                    valid_for_millis: FRESH_MS,
                },
            )
            .await;
        }
    })
    .await;
    Response::Applied
}
pub(super) async fn observe(
    service: &CenteralService,
    app: &str,
    expected: Identity,
    account: String,
    device: String,
) -> Response {
    if !first_party(app) {
        return rejected(
            "permission_denied",
            "Host status is a built-in network capability",
        );
    }
    if current_identity(&*service.state.lock().await) != expected {
        return rejected(
            "identity_changed",
            "Original local account or device changed",
        );
    }
    let Ok(bytes) = hex::decode(&device) else {
        return Response::VpnHostAvailability(None);
    };
    let Ok(peer) = <[u8; 32]>::try_from(bytes) else {
        return Response::VpnHostAvailability(None);
    };
    let Some(net) = &service.network else {
        return Response::VpnHostAvailability(None);
    };
    let Some(generation) = net
        .connection_observations()
        .iter()
        .find(|r| r.peer == peer)
        .map(|r| r.generation)
    else {
        return Response::VpnHostAvailability(None);
    };
    let key = (app.into(), account, peer, generation);
    let query = {
        let state = service.state.lock().await;
        if current_identity(&state) != expected {
            return rejected(
                "identity_changed",
                "Original local account or device changed",
            );
        }
        if !trusted(service, &state, &key) {
            return Response::VpnHostAvailability(None);
        }
        let now = Instant::now();
        let mut runtime = service
            .vpn_host_availability
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        runtime.bind_identity(expected.clone());
        runtime.prune(now);
        runtime
            .observations
            .retain(|k, _| !(k.0 == key.0 && k.2 == key.2 && k != &key));
        if !runtime.observations.contains_key(&key) && runtime.observations.len() >= CAPACITY {
            return rejected(
                "busy",
                "Too many recent host status observations; try again shortly",
            );
        }
        let pending = runtime
            .observations
            .entry(key.clone())
            .or_insert_with(|| Pending {
                nonce: String::new(),
                sent: now,
                revision: 0,
                report: Availability::Unknown,
                system_dns: None,
                until: now,
            });
        if pending.nonce.is_empty() || now.saturating_duration_since(pending.sent) >= QUERY_INTERVAL
        {
            pending.nonce = new_id();
            pending.sent = now;
            Some(pending.nonce.clone())
        } else {
            None
        }
    };
    if let Some(nonce) = query {
        let _ = tokio::time::timeout(
            Duration::from_millis(200),
            send(service, &expected, &key, Wire::Query { nonce }),
        )
        .await;
    }
    let state = service.state.lock().await;
    if current_identity(&state) != expected {
        return rejected(
            "identity_changed",
            "Original local account or device changed",
        );
    }
    if !trusted(service, &state, &key) {
        return Response::VpnHostAvailability(None);
    }
    let runtime = service
        .vpn_host_availability
        .0
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    Response::VpnHostAvailability(runtime.observations.get(&key).map(|p| {
        let valid_for_millis = remaining(p.until, Instant::now());
        Observation {
            generation,
            system_dns: if valid_for_millis > 0 {
                p.system_dns
            } else {
                None
            },
            availability: if valid_for_millis > 0 {
                p.report
            } else {
                Availability::Unknown
            },
            valid_for_millis,
        }
    }))
}
pub(super) async fn receive(
    service: &CenteralService,
    peer: [u8; 32],
    app: &str,
    target: &Target,
    protocol: &str,
    payload: &[u8],
) -> bool {
    if protocol != PROTOCOL {
        return false;
    }
    // Reserved status frames must never enter persistent generic Message history.
    if !first_party(app) || payload.len() > 512 {
        return true;
    }
    let Some(generation) = service.tcp_v2_current_event_generation(peer) else {
        return true;
    };
    let key = (app.into(), service.peer_account_id(peer), peer, generation);
    let Ok(wire) = serde_json::from_slice::<Wire>(payload) else {
        return true;
    };
    let (local_identity, reply) = {
        let state = service.state.lock().await;
        if !matches!(target, Target::AccountDevice { public_key, device_id }
            if public_key == &state.local_public_key && device_id == &state.current_device_id)
            || !trusted(service, &state, &key)
        {
            return true;
        }
        let now = Instant::now();
        let identity = current_identity(&state);
        let mut runtime = service
            .vpn_host_availability
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        runtime.bind_identity(identity.clone());
        runtime.prune(now);
        let reply = match wire {
            Wire::Query { nonce } if !nonce.is_empty() && nonce.len() <= 64 => {
                if !runtime.subscribers.contains_key(&key) && runtime.subscribers.len() >= CAPACITY
                {
                    return true;
                }
                runtime.subscribers.insert(
                    key.clone(),
                    (nonce.clone(), now + Duration::from_millis(FRESH_MS)),
                );
                let registered =
                    CenteralService::app_accepts_protocol(&state, app, centeral_sdk::vpn::PROTOCOL);
                let local = runtime.local.entry(app.into()).or_default();
                #[cfg(all(target_os = "android", feature = "android-exit-host"))]
                let registered = registered
                    && local
                        .offer
                        .upgrade()
                        .is_some_and(|token| token.with_live(|| Ok(())).is_ok());
                let (revision, availability, valid_for_millis) = local.sample(registered, now);
                #[cfg(all(target_os = "android", feature = "android-exit-host"))]
                let sample = local.sampled_offer();
                #[cfg(not(all(target_os = "android", feature = "android-exit-host")))]
                let sample = None;
                #[cfg(all(target_os = "android", feature = "android-exit-host"))]
                let system_dns = sample
                    .as_ref()
                    .and_then(|s| s.token.upgrade())
                    .and_then(|t| t.system_dns);
                #[cfg(not(all(target_os = "android", feature = "android-exit-host")))]
                let system_dns: Option<centeral_sdk::vpn::SystemDnsOffer> = None;
                let wire = match system_dns {
                    Some(offer) => Wire::ReportSystemDns {
                        nonce,
                        revision,
                        offer,
                        valid_for_millis,
                    },
                    None => Wire::Report {
                        nonce,
                        revision,
                        availability,
                        valid_for_millis,
                    },
                };
                Some((wire, sample))
            }
            Wire::Report {
                nonce,
                revision,
                availability,
                valid_for_millis,
            } => {
                runtime.report(
                    &key,
                    &nonce,
                    revision,
                    (availability, None),
                    valid_for_millis,
                    now,
                );
                None
            }
            Wire::ReportSystemDns {
                nonce,
                revision,
                offer,
                valid_for_millis,
            } => {
                runtime.report(
                    &key,
                    &nonce,
                    revision,
                    (Availability::Accepting, Some(offer)),
                    valid_for_millis,
                    now,
                );
                None
            }
            _ => None,
        };
        (identity, reply)
    };
    if let Some((reply, sample)) = reply {
        let _ = tokio::time::timeout(
            Duration::from_millis(200),
            send_sampled(service, &local_identity, &key, reply, sample),
        )
        .await;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    const APP: &str = "com.smallthingz.centeral.network";
    fn key(generation: u64) -> Key {
        (APP.into(), "c".repeat(64), [4; 32], generation)
    }
    fn pending(now: Instant) -> Pending {
        Pending {
            nonce: "original-query".into(),
            sent: now,
            revision: 0,
            report: Availability::Unknown,
            system_dns: None,
            until: now,
        }
    }
    #[test]
    fn only_fresh_explicit_reports_are_on_or_off_and_monotonic_expiry_wins() {
        let start = Instant::now();
        let mut local = Local::default();
        assert_eq!(local.sample(false, start).1, Availability::Unknown);
        assert_eq!(
            local.sample(true, start).1,
            Availability::Unknown,
            "registration is not a live report"
        );
        assert!(local.publish(true, 1_000, 1_000, start).unwrap());
        assert_eq!(
            local.sample(true, start + Duration::from_millis(1_999)).1,
            Availability::Accepting
        );
        // Wall time is irrelevant to sampling: even a rollback to inside the
        // original wall-clock window cannot preserve an accepted lease.
        assert_eq!(
            local.sample(true, start + Duration::from_secs(2)).1,
            Availability::Unknown
        );
        assert!(
            local
                .publish(true, 1_000, 3_001, start + Duration::from_secs(3))
                .is_err(),
            "old issuance cannot mint a new lease"
        );
        assert!(
            local
                .publish(false, 4_000, 4_000, start + Duration::from_secs(3))
                .unwrap()
        );
        assert_eq!(
            local.sample(false, start + Duration::from_secs(4)).1,
            Availability::NotAccepting
        );
        assert_eq!(
            local.sample(false, start + Duration::from_secs(5)).1,
            Availability::Unknown
        );
        assert!(
            local
                .publish(true, 6_000, 6_000, start + Duration::from_secs(6))
                .unwrap()
        );
        assert_eq!(
            local.sample(false, start + Duration::from_secs(6)).1,
            Availability::Unknown,
            "unregistered host is not an explicit off report"
        );
    }
    #[test]
    fn pre_arrival_wall_rollback_does_not_prove_issue_age_but_admitted_lifetime_is_bounded() {
        let issued_monotonic = Instant::now();
        let received = issued_monotonic + Duration::from_secs(10);
        let mut local = Local::default();
        // The original issue was wall=1000. After ten elapsed seconds, a wall
        // rollback to1500 masks that delay. IPC supplies no portable issuance
        // Instant, so this is admitted only as a short-lived advisory report.
        assert!(local.publish(true, 1_000, 1_500, received).unwrap());
        assert_eq!(
            local
                .sample(true, received + Duration::from_millis(1_499))
                .1,
            Availability::Accepting
        );
        assert_eq!(
            local
                .sample(true, received + Duration::from_millis(1_500))
                .1,
            Availability::Unknown
        );
    }
    #[test]
    fn withdrawal_dominates_delayed_and_same_millisecond_heartbeats() {
        let start = Instant::now();
        let mut local = Local::default();
        local.publish(true, 1_000, 1_000, start).unwrap();
        local
            .publish(false, 1_100, 1_100, start + Duration::from_millis(100))
            .unwrap();
        let revision = local.revision;
        for issued in [1_000, 1_100] {
            assert!(
                local
                    .publish(true, issued, 1_200, start + Duration::from_millis(200))
                    .is_err()
            );
        }
        assert_eq!(
            local.sample(true, start + Duration::from_millis(300)).1,
            Availability::NotAccepting
        );
        assert_eq!(local.revision, revision);
    }
    #[cfg(all(target_os = "android", feature = "android-exit-host"))]
    #[test]
    fn stopped_offer_cannot_commit_sample_or_publish_on_replacement() {
        let now = Instant::now();
        let mut record = Local::default();
        let old = record.install_offer((100, 1), None, now).unwrap();
        assert!(record.install_offer((101, 2), None, now).is_err());
        record.publish_offer(&old, 1_000, 1_000, now).unwrap();
        let sampled = record.sampled_offer().unwrap();
        old.fence();
        assert!(
            record
                .commit_offer::<()>(sampled, now, || panic!("stopped sample committed"))
                .is_err()
        );
        let replacement = record.install_offer((101, 2), None, now).unwrap();
        assert_eq!(record.sample(true, now).1, Availability::Unknown);
        assert!(record.publish_offer(&old, 1_001, 1_001, now).is_err());
        record
            .publish_offer(&replacement, 1_002, 1_002, now)
            .unwrap();
        assert_eq!(
            record
                .commit_offer(record.sampled_offer().unwrap(), now, || Ok(7))
                .unwrap(),
            7
        );
        let sampled = record.sampled_offer().unwrap();
        record.publish(false, 1_003, 1_003, now).unwrap();
        assert!(
            record
                .commit_offer::<()>(sampled, now, || panic!("withdrawn sample committed"))
                .is_err()
        );
        assert_eq!(record.sample(false, now).1, Availability::NotAccepting);
    }
    #[test]
    fn system_proxy_report_cannot_survive_withdrawal_or_relabel_a_revision() {
        let start = Instant::now();
        let original = key(7);
        let mut state = State::default();
        state.observations.insert(original.clone(), pending(start));
        let offer = centeral_sdk::vpn::SystemDnsOffer {
            endpoint: "100.80.0.3".parse().unwrap(),
            revision: 81,
        };
        let accept = (Availability::Accepting, Some(offer));
        state.report(&original, "original-query", 2, accept, 500, start);
        assert_eq!(state.observations[&original].system_dns, Some(offer));
        state.report(
            &original,
            "original-query",
            2,
            (Availability::Accepting, None),
            500,
            start,
        );
        assert_eq!(state.observations[&original].system_dns, Some(offer));
        state.report(
            &original,
            "original-query",
            3,
            (Availability::NotAccepting, None),
            500,
            start,
        );
        state.report(&original, "original-query", 3, accept, 500, start);
        state.report(&original, "original-query", 2, accept, 500, start);
        assert_eq!(state.observations[&original].system_dns, None);
        assert_eq!(
            state.observations[&original].report,
            Availability::NotAccepting
        );
    }
    #[test]
    fn exact_query_identity_and_monotonic_deadline_reject_replay() {
        let start = Instant::now();
        let mut state = State::default();
        let original = key(7);
        state.observations.insert(original.clone(), pending(start));
        for wrong in [
            key(8),
            (APP.into(), "d".repeat(64), [4; 32], 7),
            (APP.into(), "c".repeat(64), [5; 32], 7),
        ] {
            state.report(
                &wrong,
                "original-query",
                1,
                (Availability::Accepting, None),
                FRESH_MS,
                start,
            );
        }
        state.report(
            &original,
            "other-query",
            1,
            (Availability::Accepting, None),
            FRESH_MS,
            start,
        );
        assert_eq!(state.observations[&original].report, Availability::Unknown);
        state.report(
            &original,
            "original-query",
            2,
            (Availability::Accepting, None),
            500,
            start + Duration::from_millis(100),
        );
        assert_eq!(
            state.observations[&original].until,
            start + Duration::from_millis(500)
        );
        state.report(
            &original,
            "original-query",
            3,
            (Availability::NotAccepting, None),
            FRESH_MS,
            start + Duration::from_millis(200),
        );
        state.report(
            &original,
            "original-query",
            2,
            (Availability::Accepting, None),
            FRESH_MS,
            start + Duration::from_millis(300),
        );
        assert_eq!(
            state.observations[&original].report,
            Availability::NotAccepting
        );
        state.report(
            &original,
            "original-query",
            4,
            (Availability::Accepting, None),
            FRESH_MS,
            start + Duration::from_secs(2),
        );
        assert_eq!(
            remaining(
                state.observations[&original].until,
                start + Duration::from_secs(2)
            ),
            0
        );
        state.prune(start + Duration::from_secs(2));
        assert!(state.observations.is_empty());
    }
    #[tokio::test]
    async fn actual_service_refuses_original_actor_after_account_and_device_turnover() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let original = current_identity(&*service.state.lock().await);
        let report = |identity: &Identity, accepting| Request::SetVpnHostAvailability {
            expected_account: identity.0.clone(),
            expected_device: identity.1.clone(),
            accepting,
            issued_at_unix_millis: unix_millis(),
        };
        let query = |identity: &Identity| Request::ObserveVpnHostAvailability {
            expected_account: identity.0.clone(),
            expected_device: identity.1.clone(),
            account: "c".repeat(64),
            device: "04".repeat(32),
        };
        assert!(matches!(
            service
                .handle("unrelated.app", report(&original, true))
                .await,
            Response::Error { .. }
        ));
        assert!(matches!(
            service.handle(APP, report(&original, true)).await,
            Response::Error { .. }
        ));
        assert!(matches!(
            service
                .handle(
                    APP,
                    Request::RegisterApp(centeral_sdk::protocol::AppRegistration {
                        display_name: "Owned status test".into(),
                        protocols: vec![centeral_sdk::vpn::PROTOCOL.into()],
                    })
                )
                .await,
            Response::App(_)
        ));
        #[cfg(not(all(target_os = "android", feature = "android-exit-host")))]
        assert!(matches!(
            service.handle(APP, report(&original, true)).await,
            Response::Applied
        ));
        #[cfg(all(target_os = "android", feature = "android-exit-host"))]
        assert!(
            matches!(service.handle(APP, report(&original, true)).await, Response::Error { code, .. } if code == "permission_denied")
        );
        assert!(matches!(
            service.handle(APP, query(&original)).await,
            Response::VpnHostAvailability(None)
        ));
        // Use existing real persistence setters, never substitute a fake runtime.
        service.set_local_public_key("a1".repeat(32)).await.unwrap();
        for accepting in [true, false] {
            assert!(
                matches!(service.handle(APP, report(&original, accepting)).await,
                Response::Error { code, .. } if code == "identity_changed")
            );
        }
        assert!(
            matches!(service.handle(APP, query(&original)).await, Response::Error { code, .. } if code == "identity_changed")
        );
        let changed_account = current_identity(&*service.state.lock().await);
        service
            .set_current_device_identity("b2".repeat(32))
            .await
            .unwrap();
        assert!(
            matches!(service.handle(APP, report(&changed_account, true)).await, Response::Error { code, .. } if code == "identity_changed")
        );
        assert!(
            matches!(service.handle(APP, query(&changed_account)).await, Response::Error { code, .. } if code == "identity_changed")
        );
        let current = current_identity(&*service.state.lock().await);
        assert!(matches!(
            service.handle(APP, report(&current, false)).await,
            Response::Applied
        ));
        assert!(
            service
                .vpn_host_availability
                .0
                .lock()
                .unwrap()
                .observations
                .is_empty()
        );
        let events_before = service
            .state
            .lock()
            .await
            .events
            .values()
            .map(VecDeque::len)
            .sum::<usize>();
        assert!(receive(&service, [4;32], APP, &Target::account_device(current.0, current.1), PROTOCOL,
            br#"{"Report":{"nonce":"original-query","revision":1,"availability":"Accepting","valid_for_millis":2000}}"#).await);
        assert_eq!(
            service
                .state
                .lock()
                .await
                .events
                .values()
                .map(VecDeque::len)
                .sum::<usize>(),
            events_before
        );
        assert!(
            Runtime::default().0.lock().unwrap().observations.is_empty(),
            "a replacement Provider inherits no observations"
        );
    }
}
