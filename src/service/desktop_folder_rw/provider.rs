// SPDX-License-Identifier: MIT
//! Provider adapter primitives; separate until the exact local lease queue
//! callback and retained socket wake are integrated. No generic Request RPC.
use super::{super::*, APP, FolderTransport, Owner, PROTOCOL, R, live, wire};
use centeral_sdk::app_unregister::AppRegistrationBinding;
use serde_json::{Value, json};
use std::time::Instant;

/// Prepare the canonical registration before any file/session operation
/// or retained host claim is published. This is not a reusable operation
/// owner; exact final registration is captured only after initial broadcast.
pub(super) struct InitialRegistration {
    original: Owner,
    generation: String,
    pub(super) changed: bool,
}
#[derive(Clone)]
pub(super) struct Pinned {
    original: Owner,
    registration: AppRegistrationBinding,
    generation: String,
}
impl Pinned {
    fn owner_matches(original: &Owner, state: &ServiceState) -> R<()> {
        if state.local_public_key != original.account
            || state.current_device_id != original.local
            || state.devices.len() > MAX_ACCOUNT_DEVICES
        {
            return Err("Original folder account/device changed".into());
        }
        let mut seen = BTreeSet::new();
        if state
            .devices
            .iter()
            .any(|r| !seen.insert(r.id.as_str()) || decode_public_key(&r.id).is_err())
        {
            return Err("Original linked-device roster invalid".into());
        }
        let mut current = state.devices.iter().filter(|d| d.current && !d.revoked);
        if !current.next().is_some_and(|d| d.id == original.local) || current.next().is_some() {
            return Err("Original local device unavailable".into());
        }
        Ok(())
    }
    fn exact_app(state: &ServiceState) -> R<bool> {
        let mut rows = state.apps.iter().filter(|a| a.id == APP);
        match rows.next() {
            None => Ok(false),
            Some(app)
                if rows.next().is_none()
                    && app.display_name == "MySync"
                    && app.protocols.as_slice() == [PROTOCOL] =>
            {
                Ok(true)
            }
            _ => Err("Original folder application registration changed".into()),
        }
    }
    pub(super) async fn prepare_registration(
        service: &CenteralService,
        owner: Owner,
        io: &mut impl FolderTransport,
    ) -> R<InitialRegistration> {
        let gate = service.controlled.registration_gate.lock().await;
        let mut state = service.state.lock().await;
        Self::owner_matches(&owner, &state)?;
        live(io)?;
        if service.controlled.is_stopping() {
            return Err("Original provider stopping".into());
        }
        let changed = !Self::exact_app(&state)?;
        if changed {
            if state.apps.len() >= MAX_ACCOUNT_APPS {
                return Err("Folder registration capacity reached".into());
            }
            let mask = AccountStateSyncChangeMask {
                apps: true,
                ..Default::default()
            };
            let mut revisions = AccountRevisionRollback::snapshot(&state, mask);
            let before = state.apps.len();
            state.apps.push(AppRecord {
                id: APP.into(),
                display_name: "MySync".into(),
                protocols: vec![PROTOCOL.into()],
            });
            let result = prepare_account_state_revision_scoped(&mut state, &mut revisions, mask)
                .and_then(|_| live(io))
                .and_then(|_| service.persist(&state));
            if let Err(error) = result {
                state.apps.truncate(before);
                revisions.restore(&mut state);
                return Err(error);
            }
        }
        let generation = state
            .session_write_generation
            .as_ref()
            .and_then(|g| g.current_for(&service.provider_write_generation))
            .ok_or("Original provider generation unavailable")?
            .to_string();
        service.tcp_v2.allow_app(APP);
        service.persistent_udp.allow_app(APP);
        drop(state);
        drop(gate);
        Ok(InitialRegistration {
            original: owner,
            generation,
            changed,
        })
    }
    pub(super) async fn capture(
        service: &CenteralService,
        owner: Owner,
        io: &mut impl FolderTransport,
    ) -> R<Self> {
        let initial = Self::prepare_registration(service, owner, io).await?;
        if initial.changed {
            // The exact local APP may be converging with another same-account
            // first registrar. No session, operation or host claim exists
            // yet. Do not pin a pre-publication registration revision.
            service.broadcast_current_account_state().await;
        }
        Self::finish_registration(service, initial, io).await
    }
    pub(super) async fn finish_registration(
        service: &CenteralService,
        initial: InitialRegistration,
        io: &mut impl FolderTransport,
    ) -> R<Self> {
        let state = service.state.lock().await;
        Self::owner_matches(&initial.original, &state)?;
        live(io)?;
        if service.controlled.is_stopping() {
            return Err("Original folder provider stopping".into());
        }
        if !Self::exact_app(&state)? {
            return Err("Original folder application registration absent".into());
        }
        if state
            .session_write_generation
            .as_ref()
            .and_then(|g| g.current_for(&service.provider_write_generation))
            != Some(initial.generation.as_str())
        {
            return Err("Original folder provider generation changed".into());
        }
        let registration = service
            .app_registration_binding(&state, APP)
            .map_err(|_| "Original folder application binding invalid")?
            .ok_or("Original folder application registration absent")?;
        Ok(Self {
            original: initial.original,
            registration,
            generation: initial.generation,
        })
    }
    /// Snapshot existing exact registration without any registration or
    /// filesystem effect. Caller holds original Provider state after persist.
    #[cfg(feature="android-native-specialized")]
    pub(super) fn existing(service:&CenteralService,state:&ServiceState,owner:Owner)->R<Self>{
        Self::owner_matches(&owner,state)?;
        if !Self::exact_app(state)?{return Err("Original folder registration unavailable".into());}
        let generation=state.session_write_generation.as_ref()
            .and_then(|g|g.current_for(&service.provider_write_generation))
            .ok_or("Original provider generation unavailable")?.to_owned();
        let registration=service.app_registration_binding(state,APP)
            .map_err(|_|"Original folder application binding invalid")?
            .ok_or("Original folder application registration absent")?;
        let pinned=Self{original:owner,registration,generation};
        pinned.verify(service,state)?;
        Ok(pinned)
    }
    pub(super) fn verify(&self, service: &CenteralService, state: &ServiceState) -> R<()> {
        Self::owner_matches(&self.original, state)?;
        if service.controlled.is_stopping() {
            return Err("Original folder provider stopping".into());
        }
        if !Self::exact_app(state)? {
            return Err("Original folder application registration absent".into());
        }
        let actual = service
            .app_registration_binding(state, APP)
            .map_err(|_| "Original folder application binding invalid")?
            .ok_or("Original folder application registration absent")?;
        if actual != self.registration {
            if actual.app == self.registration.app
                && actual.account_public_key == self.registration.account_public_key
                && actual.provider_instance == self.registration.provider_instance
            {
                return Err("Original folder application registration revision changed".into());
            }
            return Err("Original folder application binding changed".into());
        }
        if state
            .session_write_generation
            .as_ref()
            .and_then(|g| g.current_for(&service.provider_write_generation))
            != Some(self.generation.as_str())
        {
            return Err("Original folder provider generation changed".into());
        }
        Ok(())
    }
    pub(super) async fn roster(
        &self,
        service: &CenteralService,
        io: &mut impl FolderTransport,
    ) -> R<Vec<Value>> {
        let state = service.state.lock().await;
        self.verify(service, &state)?;
        live(io)?;
        Ok(state.devices.iter().filter(|d|!d.current&&!d.revoked)
            .map(|d|json!({"name":d.name,"id":format!("{}_{}",self.original.account,d.id),"mime":wire::DIR,"size":0,"writable":false})).collect())
    }
    fn peer(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        device: &str,
    ) -> R<PeerReplayRequest> {
        self.verify(service, state)?;
        if !state
            .devices
            .iter()
            .any(|d| d.id == device && !d.current && !d.revoked)
        {
            return Err("Original linked device unavailable".into());
        }
        let peer = decode_public_key(device).map_err(|_| "Invalid linked device")?;
        let target = service
            .own_device_route(state, peer)
            .ok_or("Original linked-device transport unavailable")?;
        if target.account != self.original.account {
            return Err("Original linked-device account changed".into());
        }
        Ok(target)
    }
    // Durable route check: no recursive peer_accounts lock. The
    // send_own_device_bytes_with_admission caller already holds that lock
    // and validates the exact captured peer generation at commit.
    pub(super) fn stored_route(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        session: &SessionRecord,
        device: &str,
        outgoing: bool,
    ) -> R<()> {
        self.verify(service, state)?;
        if !state
            .devices
            .iter()
            .any(|d| d.id == device && !d.revoked && !d.current)
        {
            return Err("Original linked device unavailable".into());
        }
        self.durable_route(state, session, device, outgoing)
    }
    // Terminal retirement is not file or grant authority. Once exact
    // original account/local/provider epoch and durable session identity
    // are retained, close that row even if registration or remote trust
    // was revoked after acceptance. Never accept new operation data here.
    fn cleanup_route(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        session: &SessionRecord,
        device: &str,
        outgoing: bool,
    ) -> R<()> {
        Self::owner_matches(&self.original, state)?;
        if state
            .session_write_generation
            .as_ref()
            .and_then(|g| g.current_for(&service.provider_write_generation))
            != Some(self.generation.as_str())
        {
            return Err("Original folder cleanup provider generation changed".into());
        }
        self.durable_route(state, session, device, outgoing)
    }
    fn durable_route(
        &self,
        state: &ServiceState,
        session: &SessionRecord,
        device: &str,
        outgoing: bool,
    ) -> R<()> {
        if session.owner_app != APP
            || session.protocol != PROTOCOL
            || session.transport != SessionTransport::ReliableStream
            || !session.metadata.is_empty()
            || android_upload_reservations::blocks(state, APP, &session.id)
            || legacy_folder_reservations::blocks(state, APP, &session.id)
        {
            return Err("Original folder session route changed".into());
        }
        let [route] = state
            .session_routes
            .get(&session.id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
        else {
            return Err("Original folder session route unavailable".into());
        };
        if route.controlled.is_some()
            || route.account_public_key != self.original.account
            || route.device_id.as_deref() != Some(device)
            || route.initiated_by_local != outgoing
            || route.status != session.status
        {
            return Err("Original folder session route changed".into());
        }
        match &session.target {
            Target::Device { device_id } if outgoing && device_id == device => {}
            Target::Device { device_id } if !outgoing && device_id == &self.original.local => {}
            _ => return Err("Original folder session target changed".into()),
        }
        Ok(())
    }
    pub(super) fn route(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        session: &SessionRecord,
        device: &str,
        outgoing: bool,
        generation: u64,
    ) -> R<()> {
        self.stored_route(service, state, session, device, outgoing)?;
        let target = self.peer(service, state, device)?;
        if target.generation != generation {
            return Err("Original folder transport changed".into());
        }
        Ok(())
    }
    pub(super) async fn open(
        &self,
        service: &CenteralService,
        device: &str,
        deadline: Instant,
        io: &mut impl FolderTransport,
    ) -> R<(SessionRecord, PeerReplayRequest)> {
        let (session, peer) = {
            let mut state = service.state.lock().await;
            let peer = self.peer(service, &state, device)?;
            live(io)?;
            if Instant::now() >= deadline {
                return Err("Folder request deadline expired".into());
            }
            let target = Target::Device {
                device_id: device.into(),
            };
            CenteralService::validate_target(&state, &target)
                .map_err(|_| "Original linked-device target invalid")?;
            let routes = CenteralService::target_session_routes(&state, &target);
            let capacity_rollback = CenteralService::ensure_session_capacity(&mut state)
                .ok_or("Durable folder session limit reached")?;
            let session = SessionRecord {
                id: new_id(),
                owner_app: APP.into(),
                target,
                protocol: PROTOCOL.into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Requested,
                metadata: BTreeMap::new(),
                created_at: unix_millis(),
            };
            let previous_routes = state.session_routes.get(&session.id).cloned();
            state.sessions.push(session.clone());
            state.session_routes.insert(session.id.clone(), routes);
            let event_rollback =
                push_event_with_rollback(&mut state, APP, Event::SessionChanged(session.clone()));
            if let Err(error) = live(io)
                .and_then(|_| local_integration::persist_session(service, &mut state, &session))
            {
                restore_new_session(
                    &mut state,
                    NewSessionRollback {
                        session_id: session.id.clone(),
                        previous_routes,
                        capacity: capacity_rollback,
                        event: event_rollback,
                    },
                );
                return Err(error);
            }
            (session, peer)
        };
        let frame = PeerFrame::SessionRequest {
            app_id: APP.into(),
            session: session.clone(),
        };
        let sent = tokio::time::timeout_at(deadline.into(), async {
            let (bytes, _permit) = service
                .serialize_peer_value(&frame, "Folder session request too large")
                .await?;
            service
                .send_own_device_bytes_with_admission(&peer, bytes, false, |state| {
                    live(io)?;
                    let current = state
                        .sessions
                        .iter()
                        .find(|s| CenteralService::same_session_identity(s, &session))
                        .ok_or("Original folder session disappeared")?;
                    if !matches!(
                        current.status,
                        SessionStatus::Requested | SessionStatus::Open
                    ) {
                        return Err("Original folder session retired".into());
                    }
                    self.stored_route(service, state, current, device, true)
                })
                .await
                .map_err(|(_, reason)| reason)
        })
        .await
        .unwrap_or_else(|_| Err("Original folder session open timed out".into()));
        if let Err(error) = sent {
            // No payload was submitted. Retire the durable exact session
            // rather than leave a queued generic replay to become a new
            // host claim. Retirement never addresses a different account.
            let _ = self
                .retire_local(service, &session, device, true, &peer)
                .await;
            return Err(error);
        }
        Ok((session, peer))
    }
    pub(super) async fn current_context(
        &self,
        service: &CenteralService,
        identity: &SessionRecord,
        device: &str,
        outgoing: bool,
        generation: u64,
        io: &mut impl FolderTransport,
    ) -> R<SessionWriteContext> {
        let state = service.state.lock().await;
        live(io)?;
        let session = state
            .sessions
            .iter()
            .find(|s| CenteralService::same_session_identity(s, identity))
            .ok_or("Original folder session disappeared")?;
        self.route(service, &state, session, device, outgoing, generation)?;
        let ctx = service
            .current_session_write_context(&state, APP, &identity.id)
            .ok_or("Original folder session is not open")?;
        if ctx.expected_account != self.original.account
            || ctx.expected_local_device != self.original.local
            || ctx.expected_peer_device != device
            || ctx.expected_initiated_by_local != outgoing
            || ctx.expected_protocol != PROTOCOL
            || ctx.peer_transport_generation != generation
            || ctx.provider_generation != self.generation
        {
            return Err("Original folder session context changed".into());
        }
        Ok(ctx)
    }
    /// Actual durable transition on the exact original row, never generic
    /// change_session or an unbound Target. Only incoming requester is
    /// accepted by this host. Cleanup may run after local lease retirement.
    async fn transition(
        &self,
        service: &CenteralService,
        identity: &SessionRecord,
        device: &str,
        outgoing: bool,
        status: SessionStatus,
        check_live: Option<&mut dyn FnMut() -> R<()>>,
        original_route:Option<(u64,Instant)>,
    ) -> R<SessionRecord> {
        let mut state = service.state.lock().await;
        let current = state
            .sessions
            .iter()
            .find(|s| CenteralService::same_session_identity(s, identity))
            .ok_or("Original folder session disappeared")?
            .clone();
        if status == SessionStatus::Closed {
            self.cleanup_route(service, &state, &current, device, outgoing)?;
        } else {
            self.stored_route(service, &state, &current, device, outgoing)?;
        }
        if let Some((generation,deadline))=original_route{
            if Instant::now()>=deadline{return Err("Original incoming folder demand expired".into());}
            self.route(service,&state,&current,device,outgoing,generation)?;
        }
        if status == SessionStatus::Open
            && (outgoing || current.status != SessionStatus::Requested || check_live.is_none())
        {
            return Err("Original folder host acceptance is no longer current".into());
        }
        if let Some(check) = check_live {
            check()?;
        }
        if current.status == status
            || (status == SessionStatus::Closed
                && matches!(
                    current.status,
                    SessionStatus::Rejected | SessionStatus::Closed
                ))
        {
            return Ok(current);
        }
        let rollback = snapshot_existing_session_state(&state, APP, &identity.id)
            .ok_or("Original folder session disappeared")?;
        let (changed, event) =
            CenteralService::update_session(&mut state, APP, &identity.id, status)
                .map_err(|_| "Invalid original folder session transition")?;
        if !changed {
            return Err("Original folder session transition changed".into());
        }
        if let Err(error) = service.persist(&state) {
            restore_existing_session_state(&mut state, rollback);
            if let Some(ev) = event {
                restore_app_event_push(&mut state, ev);
            }
            return Err(error);
        }
        let mut next = current;
        next.status = status;
        Ok(next)
    }
    pub(super) async fn reject_requested(
        &self,
        service: &CenteralService,
        identity: &SessionRecord,
        deadline: Instant,
        io: &mut impl FolderTransport,
    ) -> R<()> {
        let (device, peer) = {
            let state = service.state.lock().await;
            live(io)?;
            let [route] = state
                .session_routes
                .get(&identity.id)
                .map(Vec::as_slice)
                .unwrap_or(&[])
            else {
                return Err("Original incoming folder route unavailable".into());
            };
            let device = route
                .device_id
                .clone()
                .ok_or("Original incoming folder device unavailable")?;
            let current = state
                .sessions
                .iter()
                .find(|s| *s == identity && s.status == SessionStatus::Requested)
                .ok_or("Original incoming folder request changed")?;
            let peer = self.peer(service, &state, &device)?;
            self.route(service, &state, current, &device, false, peer.generation)?;
            (device, peer)
        };
        let next = self
            .transition(
                service,
                identity,
                &device,
                false,
                SessionStatus::Rejected,
                Some(&mut || live(io)),
                None,
            )
            .await?;
        tokio::time::timeout_at(deadline.into(), async {
            let (bytes, _permit) = service
                .serialize_peer_value(
                    &PeerFrame::SessionState {
                        app_id: APP.into(),
                        session_id: next.id.clone(),
                        status: SessionStatus::Rejected,
                    },
                    "Folder rejection exceeds bound",
                )
                .await?;
            service
                .send_own_device_bytes_with_admission(&peer, bytes, false, |state| {
                    live(io)?;
                    let current = state
                        .sessions
                        .iter()
                        .find(|row| **row == next)
                        .ok_or("Original folder rejection changed")?;
                    self.stored_route(service, state, current, &device, false)
                })
                .await
                .map_err(|(_, reason)| reason)
        })
        .await
        .unwrap_or_else(|_| Err("Original folder rejection delivery unobserved".into()))
    }
    /// Accept only authenticated same-account pending original session.
    pub(super) async fn accept(
        &self,service:&CenteralService,identity:&SessionRecord,deadline:Instant,io:&mut impl FolderTransport,
    )->R<Accepted>{
        self.accept_with_generation(service,identity,deadline,None,io).await
    }
    #[cfg(feature="android-native-specialized")]
    pub(super) async fn accept_exact(
        &self,service:&CenteralService,identity:&SessionRecord,deadline:Instant,generation:u64,
        io:&mut impl FolderTransport,
    )->R<Accepted>{
        self.accept_with_generation(service,identity,deadline,Some(generation),io).await
    }
    async fn accept_with_generation(
        &self,
        service: &CenteralService,
        identity: &SessionRecord,
        deadline: Instant,
        original_generation:Option<u64>,
        io: &mut impl FolderTransport,
    ) -> R<Accepted> {
        let (device, peer) = {
            let state = service.state.lock().await;
            live(io)?;
            let [route] = state
                .session_routes
                .get(&identity.id)
                .map(Vec::as_slice)
                .unwrap_or(&[])
            else {
                return Err("Original incoming folder route unavailable".into());
            };
            let device = route
                .device_id
                .clone()
                .ok_or("Original incoming folder device unavailable")?;
            let current = state
                .sessions
                .iter()
                .find(|s| *s == identity && s.status == SessionStatus::Requested)
                .ok_or("Original incoming folder request changed")?;
            let peer = self.peer(service, &state, &device)?;
            if let Some(generation)=original_generation{
                if generation!=peer.generation||Instant::now()>=deadline{
                    return Err("Original incoming folder demand route retired".into());
                }
            }
            self.route(service, &state, current, &device, false, peer.generation)?;
            (device, peer)
        };
        let next = self
            .transition(
                service,
                identity,
                &device,
                false,
                SessionStatus::Open,
                Some(&mut || live(io)),
                original_generation.map(|generation|(generation,deadline)),
            )
            .await?;
        let sent = tokio::time::timeout_at(deadline.into(), async {
            let (bytes, _permit) = service
                .serialize_peer_value(
                    &PeerFrame::SessionState {
                        app_id: APP.into(),
                        session_id: next.id.clone(),
                        status: SessionStatus::Open,
                    },
                    "Folder acceptance exceeds bound",
                )
                .await?;
            service
                .send_own_device_bytes_with_admission(&peer, bytes, false, |state| {
                    live(io)?;
                    let current = state
                        .sessions
                        .iter()
                        .find(|s| **s == next)
                        .ok_or("Original folder acceptance changed")?;
                    self.stored_route(service, state, current, &device, false)
                })
                .await
                .map_err(|(_, reason)| reason)
        })
        .await
        .unwrap_or_else(|_| Err("Original folder acceptance timed out".into()));
        if let Err(error) = sent {
            let _ = self
                .retire_local(service, &next, &device, false, &peer)
                .await;
            return Err(error);
        }
        let ctx = match self
            .current_context(service, &next, &device, false, peer.generation, io)
            .await
        {
            Ok(ctx) => ctx,
            Err(error) => {
                let _ = self
                    .retire_local(service, &next, &device, false, &peer)
                    .await;
                return Err(error);
            }
        };
        Ok(Accepted {
            session: next,
            device,
            peer,
            ctx,
        })
    }

    pub(super) async fn retire_local(
        &self,
        service: &CenteralService,
        identity: &SessionRecord,
        device: &str,
        outgoing: bool,
        original_peer: &PeerReplayRequest,
    ) -> R<()> {
        // Cleanup never authorizes new payload or a replacement route. The
        // exact same durable session can be closed after its owner departs.
        let next = self
            .transition(
                service,
                identity,
                device,
                outgoing,
                SessionStatus::Closed,
                None,
                None,
            )
            .await?;
        if next.status != SessionStatus::Closed {
            return Ok(());
        }
        service.cancel_tunnel_session_runtime(&next.id).await;
        // SessionState may be replayed by existing durable terminal-state
        // transport; no application operation is replayed. A failed send
        // means remote release not yet observed, not a successful remote join.
        let peer = {
            let state = service.state.lock().await;
            if state.sessions.iter().any(|row| row == &next)
                && self
                    .cleanup_route(service, &state, &next, device, outgoing)
                    .is_ok()
            {
                // Exact retained generation only, and only terminal state;
                // a new peer route is not adopted even for cleanup.
                service
                    .own_device_route(&state, original_peer.peer)
                    .filter(|target| {
                        target.generation == original_peer.generation
                            && target.account == original_peer.account
                    })
            } else {
                None
            }
        };
        let Some(peer) = peer else {
            return Err("Original folder session closed locally; remote closure unobserved".into());
        };
        let sent = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let (bytes, _permit) = service
                .serialize_peer_value(
                    &PeerFrame::SessionState {
                        app_id: APP.into(),
                        session_id: next.id.clone(),
                        status: SessionStatus::Closed,
                    },
                    "Folder closure exceeds bound",
                )
                .await?;
            service
                .send_own_device_bytes_with_admission(&peer, bytes, false, |state| {
                    let current = state
                        .sessions
                        .iter()
                        .find(|s| **s == next)
                        .ok_or("Original folder closure changed")?;
                    self.cleanup_route(service, state, current, device, outgoing)
                })
                .await
                .map_err(|(_, reason)| reason)
        })
        .await
        .unwrap_or_else(|_| Err("Remote folder closure unobserved".into()));
        sent
    }
}
pub(super) struct Accepted {
    pub(super) session: SessionRecord,
    pub(super) device: String,
    pub(super) peer: PeerReplayRequest,
    pub(super) ctx: SessionWriteContext,
}
