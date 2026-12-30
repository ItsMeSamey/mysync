// SPDX-License-Identifier: MIT
//! Native folder event actor, bound to the original Provider account, peer
//! transport and retained OS lease. No Client::connect, subprocess, generic
//! RPC exposure or filesystem implementation.
use super::{
    super::*,
    APP, Backend, Failure, FolderTransport, Incoming, OP_LIMIT, Owner, PROTOCOL, R, live,
    provider::{Accepted, Pinned},
    wire,
};
use serde_json::Value;
use std::{sync::Arc, time::Instant};

const PENDING_MAX: usize = 16;
struct Pending {
    started: Instant,
    accepted: Accepted,
    frame: wire::Frame,
}
#[derive(Default)]
struct HostState {
    cursor: u64,
    pending: BTreeMap<String, Pending>,
}
pub(super) struct ProviderBackend {
    service: CenteralService,
    original: tokio::sync::OnceCell<Pinned>,
    host: tokio::sync::Mutex<HostState>,
    #[cfg(feature="android-native-specialized")]
    mobile_hosts:Option<Arc<super::HostRegistry>>,
}
impl ProviderBackend {
    pub(super) fn new(service: CenteralService) -> Self {
        Self {
            service,
            original: tokio::sync::OnceCell::new(),
            host: tokio::sync::Mutex::new(HostState::default()),
            #[cfg(feature="android-native-specialized")]
            mobile_hosts:None,
        }
    }
    #[cfg(feature="android-native-specialized")]
    pub(super) fn new_mobile_host(service:CenteralService,hosts:Arc<super::HostRegistry>)->Self{
        let mut backend=Self::new(service);backend.mobile_hosts=Some(hosts);backend
    }
    async fn original(&self, owner: &Owner, io: &mut impl FolderTransport) -> R<&Pinned> {
        self.original
            .get_or_try_init(|| Pinned::capture(&self.service, owner.clone(), io))
            .await
    }
    fn pinned(&self) -> R<&Pinned> {
        self.original
            .get()
            .ok_or("Original folder registration unavailable".into())
    }
    async fn checked(
        &self,
        owner: &Pinned,
        accepted: &Accepted,
        io: &mut impl FolderTransport,
    ) -> R<()> {
        let ctx = owner
            .current_context(
                &self.service,
                &accepted.session,
                &accepted.device,
                accepted.ctx.expected_initiated_by_local,
                accepted.peer.generation,
                io,
            )
            .await?;
        if ctx != accepted.ctx {
            return Err("Original folder session generation or grant changed".into());
        }
        Ok(())
    }
    async fn close(&self, accepted: Accepted) {
        if let Ok(owner) = self.pinned() {
            if let Err(error) = owner
                .retire_local(
                    &self.service,
                    &accepted.session,
                    &accepted.device,
                    accepted.ctx.expected_initiated_by_local,
                    &accepted.peer,
                )
                .await
            {
                tracing::debug!(%error,session_id=%accepted.session.id,"Original linked folder local/remote closure unobserved");
            }
        }
    }
    /// Event records are already immutable Arcs in the Provider. Clone only
    /// a bounded reference list, no second payload/JSON IPC serialization.
    async fn next_events(&self, owner: &Pinned, cursor: u64) -> R<Vec<(u64, Arc<Event>)>> {
        let state = self.service.state.lock().await;
        owner.verify(&self.service, &state)?;
        Ok(state
            .events
            .get(APP)
            .into_iter()
            .flatten()
            .filter(|event| event.sequence > cursor)
            .take(64)
            .map(|event| (event.sequence, event.event.clone()))
            .collect())
    }
    async fn wait_open(
        &self,
        owner: &Pinned,
        session: &SessionRecord,
        peer: &PeerReplayRequest,
        device: &str,
        io: &mut impl FolderTransport,
    ) -> R<Accepted> {
        loop {
            let global = self.service.event_notify.notified();
            tokio::pin!(global);
            global.as_mut().enable();
            let status = {
                let state = self.service.state.lock().await;
                live(io)?;
                let current = state
                    .sessions
                    .iter()
                    .find(|s| CenteralService::same_session_identity(s, session))
                    .ok_or("Original folder session disappeared")?;
                owner.route(
                    &self.service,
                    &state,
                    current,
                    device,
                    true,
                    peer.generation,
                )?;
                current.status
            };
            match status {
                SessionStatus::Requested => {
                    let retirement = io
                        .retirement_signal()
                        .map_err(|_| "Original folder retirement monitor unavailable")?;
                    tokio::select! {
                        _=global=>{},
                        _=retirement=>return Err("Original folder application retired".into()),
                    }
                }
                SessionStatus::Open => {
                    let ctx = owner
                        .current_context(&self.service, session, device, true, peer.generation, io)
                        .await?;
                    let mut identity = session.clone();
                    identity.status = SessionStatus::Open;
                    return Ok(Accepted {
                        session: identity,
                        device: device.to_owned(),
                        peer: peer.clone(),
                        ctx,
                    });
                }
                _ => return Err("Original linked-folder session refused or closed".into()),
            }
        }
    }
    async fn receive(
        &self,
        owner: &Pinned,
        accepted: &Accepted,
        mut cursor: u64,
        io: &mut impl FolderTransport,
    ) -> R<Value> {
        let app = self.service.app_event_notifier(APP);
        let mut frame = wire::Frame::default();
        loop {
            let global = self.service.event_notify.notified();
            let notify = app.notified();
            tokio::pin!(global, notify);
            global.as_mut().enable();
            notify.as_mut().enable();
            live(io)?;
            self.checked(owner, accepted, io).await?;
            let events = self.next_events(owner, cursor).await?;
            if !events.is_empty() {
                for (sequence, event) in events {
                    cursor = sequence;
                    match event.as_ref() {
                        Event::SessionData {
                            session_id,
                            payload,
                        } if *session_id == accepted.session.id => {
                            if let Some(value) = frame.push(payload)? {
                                self.checked(owner, accepted, io).await?;
                                return Ok(value);
                            }
                        }
                        Event::SessionChanged(session)
                            if session.id == accepted.session.id
                                && !matches!(
                                    session.status,
                                    SessionStatus::Open | SessionStatus::Requested
                                ) =>
                        {
                            return Err("Original folder response session closed".into());
                        }
                        _ => {}
                    }
                }
                continue;
            }
            let retirement = io
                .retirement_signal()
                .map_err(|_| "Original folder retirement monitor unavailable")?;
            tokio::select! {
                _=global=>{},
                _=notify=>{},
                _=retirement=>return Err("Original folder application retired".into()),
            }
        }
    }
    async fn send(
        &self,
        owner: &Pinned,
        accepted: &Accepted,
        query: &Value,
        io: &mut impl FolderTransport,
    ) -> Result<(), Failure> {
        self.checked(owner, accepted, io)
            .await
            .map_err(Failure::refused)?;
        let bytes = wire::peer_frame(query).map_err(Failure::refused)?;
        // The core's existing compact negotiated/legacy frame implementation
        // takes the original local admission at every actual queue commit.
        // A successful fragment never causes fallback/retry. A postcommit
        // error or uncertain delivery cannot become a definitive refusal.
        self.service
            .send_mysync_folder_payload_admitted(
                &accepted.session,
                &accepted.peer,
                &bytes,
                &accepted.ctx,
                |state| {
                    live(io)?;
                    owner.stored_route(
                        &self.service,
                        state,
                        &accepted.session,
                        &accepted.device,
                        accepted.ctx.expected_initiated_by_local,
                    )
                },
            )
            .await
            .map_err(|(possibly_committed, reason)| {
                if possibly_committed {
                    Failure::unknown(reason)
                } else {
                    Failure::refused(reason)
                }
            })
    }
}
impl Backend for ProviderBackend {
    type Context = Accepted;
    async fn roster(&self, owner: &Owner, io: &mut impl FolderTransport) -> R<Vec<Value>> {
        self.original(owner, io)
            .await?
            .roster(&self.service, io)
            .await
    }
    async fn exchange(
        &self,
        owner: &Owner,
        device: &str,
        query: &Value,
        deadline: Instant,
        io: &mut impl FolderTransport,
    ) -> Result<Value, Failure> {
        let pinned = self.original(owner, io).await.map_err(Failure::refused)?;
        let cursor = {
            let state = self.service.state.lock().await;
            pinned
                .verify(&self.service, &state)
                .map_err(Failure::refused)?;
            state.next_event_sequence
        };
        let (session, peer) = pinned
            .open(&self.service, device, deadline, io)
            .await
            .map_err(Failure::refused)?;
        // Always retire the original local session after this bounded actor
        // turn. If a payload might have been queued, timeout is Unknown,
        // even if close later succeeds. No automatic resubmit.
        let mut submitted = false;
        let result = tokio::time::timeout_at(deadline.into(), async {
            let accepted = self
                .wait_open(pinned, &session, &peer, device, io)
                .await
                .map_err(Failure::refused)?;
            // Conservative boundary: while awaiting the queue commit, a
            // cancelled future might already have admitted one fragment.
            submitted = true;
            self.send(pinned, &accepted, query, io).await?;
            self.receive(pinned, &accepted, cursor, io)
                .await
                .map_err(Failure::unknown)
        })
        .await
        .unwrap_or_else(|_| {
            Err(if submitted {
                Failure::unknown("Original linked-folder operation timed out; outcome unobserved")
            } else {
                Failure::refused("Original linked-folder session acceptance timed out")
            })
        });
        if let Err(error) = pinned
            .retire_local(&self.service, &session, device, true, &peer)
            .await
        {
            tracing::debug!(%error,session_id=%session.id,"Original linked-folder closure unobserved");
        }
        result
    }
    async fn claim_host(&self, owner: &Owner, io: &mut impl FolderTransport) -> R<()> {
        self.original(owner, io).await?;
        live(io)
    }
    async fn await_incoming(
        &self,
        _owner: &Owner,
        io: &mut impl FolderTransport,
    ) -> R<Option<Incoming<Accepted>>> {
        let pinned = self.pinned()?;
        let app = self.service.app_event_notifier(APP);
        let mut host = self.host.lock().await;
        loop {
            let global = self.service.event_notify.notified();
            let notify = app.notified();
            tokio::pin!(global, notify);
            global.as_mut().enable();
            notify.as_mut().enable();
            live(io)?;
            let expired = host
                .pending
                .iter()
                .filter(|(_, pending)| pending.started.elapsed() >= OP_LIMIT)
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            for id in expired {
                if let Some(pending) = host.pending.remove(&id) {
                    self.close(pending.accepted).await;
                }
            }
            #[cfg(feature="android-native-specialized")]
            if let Some(hosts)=self.mobile_hosts.as_ref(){
                // The actual original ingress may predate a bounded event
                // queue eviction. Retain its exact context in native memory,
                // never restart its 15s opportunity on cold app startup.
                while host.pending.len()<PENDING_MAX{
                    let original={
                        let state=self.service.state.lock().await;
                        hosts.mobile_demand.take_next(&self.service,&state,_owner,Instant::now())
                    };
                    let Some((session,deadline,generation))=original else{break;};
                    if let Ok(accepted)=pinned.accept_exact(&self.service,&session,deadline,generation,io).await{
                        host.pending.insert(session.id.clone(),Pending{
                            started:deadline-OP_LIMIT,accepted,frame:wire::Frame::default()
                        });
                    }
                }
            }
            let events = self.next_events(pinned, host.cursor).await?;
            if !events.is_empty() {
                for (sequence, event) in events {
                    host.cursor = sequence;
                    match event.as_ref() {
                        Event::SessionRequested(session)
                            if session.owner_app == APP
                                && session.protocol == PROTOCOL
                                && session.transport == SessionTransport::ReliableStream
                                && !host.pending.contains_key(&session.id) =>
                        {
                            // Existing host grant and opaque file IDs are
                            // checked by original MyFM DeviceHost on the
                            // retained channel. This is not a generic host
                            // filesystem capability or a new grant.
                            // Android requests are consumed exactly once from
                            // the authenticated post-persist demand registry,
                            // never from a replayed/evicted event journal row.
                            #[cfg(feature="android-native-specialized")]
                            if self.mobile_hosts.is_some(){continue;}
                            if host.pending.len() < PENDING_MAX {
                                let started=Instant::now();
                                let deadline=started+OP_LIMIT;
                                if let Ok(accepted) = pinned
                                    .accept(&self.service, session, deadline, io)
                                    .await
                                {
                                    host.pending.insert(
                                        session.id.clone(),
                                        Pending {
                                            started,
                                            accepted,
                                            frame: wire::Frame::default(),
                                        },
                                    );
                                }
                            } else {
                                let _ = pinned
                                    .reject_requested(
                                        &self.service,
                                        session,
                                        Instant::now() + OP_LIMIT,
                                        io,
                                    )
                                    .await;
                            }
                        }
                        Event::SessionChanged(session)
                            if !matches!(
                                session.status,
                                SessionStatus::Requested | SessionStatus::Open
                            ) =>
                        {
                            host.pending.remove(&session.id);
                        }
                        Event::SessionData {
                            session_id,
                            payload,
                        } => {
                            let Some(pending) = host.pending.get_mut(session_id) else {
                                continue;
                            };
                            let decoded = if pending.started.elapsed() < OP_LIMIT {
                                pending.frame.push(payload)
                            } else {
                                Err("Original folder request timed out".into())
                            };
                            if matches!(decoded, Ok(None)) {
                                continue;
                            }
                            let Some(pending) = host.pending.remove(session_id) else {
                                continue;
                            };
                            match decoded {
                                Ok(Some(operation)) if wire::valid(&operation) => {
                                    if self.checked(pinned, &pending.accepted, io).await.is_ok() {
                                        return Ok(Some(Incoming {
                                            context: pending.accepted,
                                            operation,
                                            deadline: pending.started + OP_LIMIT,
                                        }));
                                    }
                                }
                                _ => {}
                            }
                            self.close(pending.accepted).await;
                        }
                        _ => {}
                    }
                }
                continue;
            }
            // Wake for actual event/FD retirement or nearest accepted
            // request timeout. No timer when no pending operations.
            let next = host.pending.values().map(|p| p.started + OP_LIMIT).min();
            let deadline = async {
                if let Some(next) = next {
                    tokio::time::sleep_until(next.into()).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let retirement = io
                .retirement_signal()
                .map_err(|_| "Original folder retirement monitor unavailable")?;
            tokio::select! {
                _=global=>{},_=notify=>{},_=deadline=>{},
                _=retirement=>return Ok(None),
            }
        }
    }
    async fn check_incoming(
        &self,
        _owner: &Owner,
        ctx: &Accepted,
        io: &mut impl FolderTransport,
    ) -> R<()> {
        self.checked(self.pinned()?, ctx, io).await
    }
    async fn settle(
        &self,
        _owner: &Owner,
        ctx: &Accepted,
        reply: Value,
        io: &mut impl FolderTransport,
    ) -> Result<(), Failure> {
        let pinned = self.pinned().map_err(Failure::refused)?;
        self.send(pinned, ctx, &reply, io).await
    }
    async fn retire(&self, _owner: &Owner, ctx: Accepted) {
        self.close(ctx).await;
    }
    async fn release_host(&self, _owner: &Owner) {
        let pending = std::mem::take(&mut self.host.lock().await.pending);
        for (_, pending) in pending {
            self.close(pending.accepted).await;
        }
    }
}
