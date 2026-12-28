//! TEST-ONLY owned descriptor read worker. Real bytes are read only after
//! original one-use admission, outside native state and fixture locks.
//! A distinct guarded response reservation is committed under the exact
//! current service owner/route and fixture worker owner. No raw endpoint
//! authorizes this response; no file mutation, SAF, Android or production.
use super::*;
use std::os::unix::fs::FileExt;
use tokio::{sync::oneshot, task::JoinHandle};

const FIXTURE_VERSION_MAX: u64 = 1024 * 1024;
#[derive(Clone, PartialEq, Eq)]
struct MetadataVersion {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}
impl MetadataVersion {
    fn capture(file: &File) -> Result<Self, String> {
        let m = file
            .metadata()
            .map_err(|_| "owned read metadata unavailable")?;
        if !m.is_file() || m.nlink() != 1 || m.size() > FIXTURE_VERSION_MAX {
            return Err("owned read version outside private fixture bound".into());
        }
        Ok(Self {
            dev: m.dev(),
            ino: m.ino(),
            size: m.size(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        })
    }
}
#[derive(Clone, PartialEq, Eq)]
pub(super) struct FixtureVersion {
    metadata: MetadataVersion,
    digest: [u8; 32],
}
impl FixtureVersion {
    pub(super) fn capture(file: &File) -> Result<Self, String> {
        // Synthetic known-size fixture version only. No product size ceiling.
        let metadata = MetadataVersion::capture(file)?;
        let mut bytes = vec![0; metadata.size as usize];
        file.read_exact_at(&mut bytes, 0)
            .map_err(|_| "owned version read failed")?;
        if MetadataVersion::capture(file)? != metadata {
            return Err("owned read version changed during observation".into());
        }
        Ok(Self {
            metadata,
            digest: sha2::Sha256::digest(&bytes).into(),
        })
    }
}
impl RootFixture {
    fn verify_original_item(&self, expected: &FixtureVersion) -> Result<(), String> {
        use rustix::fs::{Mode, OFlags, openat};
        // Only coordinator-fixed child name resolved against retained root FD;
        // no caller-supplied name or pathname. Detect a replaced visible item
        // even when the old file descriptor remains valid.
        let named = File::from(
            openat(
                &self._root,
                "fixture.bin",
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| "owned named item unavailable")?,
        );
        if identity(&self._root)? != self.root_binding.root_identity
            || identity(&self._item)? != self.item.identity
            || identity(&named)? != self.item.identity
            || FixtureVersion::capture(&named)? != *expected
            || FixtureVersion::capture(&self._item)? != *expected
        {
            return Err("owned item or exact reviewed version changed".into());
        }
        Ok(())
    }
    fn read_bound(&self, range: ReadRange) -> Result<Vec<u8>, String> {
        let expected = self
            .version
            .as_ref()
            .ok_or("read-only reviewed version required")?;
        // This test sends one bounded reply frame, never a product limitation.
        if range.length == 0
            || (range.length as usize) * 2 + 64 > MAX_TUNNEL_STREAM_CHUNK
            || range
                .offset
                .checked_add(range.length as u64)
                .is_none_or(|n| n > expected.metadata.size)
        {
            return Err("owned read range outside exact fixture version".into());
        }
        self.verify_original_item(expected)?;
        let mut result = vec![0; range.length as usize];
        self._item
            .read_exact_at(&mut result, range.offset)
            .map_err(|_| "owned item read failed")?;
        self.verify_original_item(expected)?;
        Ok(result)
    }
}
pub(super) struct Slot {
    id: u64,
    handle: JoinHandle<()>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BarrierStage {
    BeforeEffect,
    BeforeReplyCommit,
}
pub(super) struct Barrier {
    stage: BarrierStage,
    ready: oneshot::Sender<()>,
    go: oneshot::Receiver<()>,
}
async fn pause(barrier: &mut Option<Barrier>, stage: BarrierStage) -> Result<(), String> {
    if barrier.as_ref().is_some_and(|b| b.stage == stage) {
        let barrier = barrier.take().ok_or("owned barrier missing")?;
        barrier
            .ready
            .send(())
            .map_err(|_| "owned barrier observer retired")?;
        barrier
            .go
            .await
            .map_err(|_| "owned barrier release retired")?;
    }
    Ok(())
}
struct Original {
    root: Arc<RootFixture>,
    review: HostReview,
    observation: HostObservation,
    request: EffectRequest,
    peer: [u8; 32],
    range: ReadRange,
}
impl Original {
    // Capture is called only from the original service peer event clone,
    // now holding the current state lock. The original event peer/gen is
    // retained, and current_session_write_context observes the live route.
    fn current(
        &self,
        service: &CenteralService,
        native: &ServiceState,
        fixture: &State,
        id: u64,
    ) -> Option<HostObservation> {
        if !fixture.worker.as_ref().is_some_and(|w| w.id == id) {
            return None;
        }
        let owner = fixture.owner.as_ref()?;
        if owner.mode != Mode::ReadWorker
            || owner.review != self.review
            || !Arc::ptr_eq(&owner.root, &self.root)
        {
            return None;
        }
        let session = native
            .sessions
            .iter()
            .find(|s| s.id == self.observation.route.session.id)?;
        let fresh = HostObservation {
            route: route_observation(service, native, session, self.peer, owner)?,
            retained_root: owner.root.root_binding.clone(),
            applied_export_revision: owner.review.revision,
            backend_allowed: mode_caps(Mode::ReadWorker),
        };
        (fresh == self.observation).then_some(fresh)
    }
}
impl Runtime {
    pub(in crate::service) fn dispatch_read(&self, service: CenteralService, plan: ReadPlan) {
        // Caller already dropped ServiceState. Retain handle before it can
        // enter any native admission, even across coordinator cancellation.
        let Ok(mut fixture) = self.state.lock() else {
            return;
        };
        if fixture.worker.is_some()
            || !fixture.owner.as_ref().is_some_and(|o| {
                o.mode == Mode::ReadWorker
                    && !o.review.revoked
                    && o.review == plan.review
                    && Arc::ptr_eq(&o.root, &plan.root)
            })
        {
            increment(&mut fixture.counts.worker_denied);
            return;
        }
        let Some(id) = fixture.next_worker.checked_add(1) else {
            increment(&mut fixture.counts.worker_denied);
            return;
        };
        fixture.next_worker = id;
        let barrier = fixture.next_barrier.take();
        let (start, start_rx) = oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            if start_rx.await.is_ok() {
                run(service, id, plan, barrier).await;
            }
        });
        fixture.worker = Some(Slot { id, handle });
        let _ = start.send(());
    }
    pub(super) fn arm_read_barrier(
        &self,
        stage: BarrierStage,
    ) -> Result<(oneshot::Receiver<()>, oneshot::Sender<()>), String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "owned worker registry poisoned")?;
        if state.worker.is_some() || state.next_barrier.is_some() {
            return Err("original worker or barrier retained".into());
        }
        let (ready, ready_rx) = oneshot::channel();
        let (go, go_rx) = oneshot::channel();
        state.next_barrier = Some(Barrier {
            stage,
            ready,
            go: go_rx,
        });
        Ok((ready_rx, go))
    }
    pub(super) async fn join_read_worker(&self) -> Result<(), String> {
        // Never take an unfinished handle into a cancellation-sensitive wait.
        // The registry retains original owner across coordinator timeout.
        loop {
            let finished = {
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| "owned worker registry poisoned")?;
                match state.worker.as_ref() {
                    None => return Ok(()),
                    Some(w) if w.handle.is_finished() => state.worker.take(),
                    _ => None,
                }
            };
            if let Some(slot) = finished {
                return slot
                    .handle
                    .await
                    .map_err(|_| "owned worker join failed".to_owned());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    fn counted(&self, id: u64, f: impl FnOnce(&mut Counts)) {
        if let Ok(mut state) = self.state.lock() {
            if state.worker.as_ref().is_some_and(|w| w.id == id) {
                f(&mut state.counts);
            }
        }
    }
}
async fn enter(
    service: &CenteralService,
    id: u64,
    original: &Original,
    permit: EffectPermit,
) -> Result<(), String> {
    let native = service.state.lock().await;
    let mut fixture = service
        .legacy_folder_ingress
        .state
        .lock()
        .map_err(|_| "owned worker registry poisoned")?;
    let current = original
        .current(service, &native, &fixture, id)
        .ok_or("owned read admission changed")?;
    permit
        .before_host_effect(&original.review, &current, &original.request, || {
            increment(&mut fixture.counts.io_entered)
        })
        .map_err(|_| "owned read permit refused".to_owned())
}
async fn reply(
    service: &CenteralService,
    id: u64,
    original: &Original,
    bytes: &[u8],
    barrier: &mut Option<Barrier>,
) -> Result<(), String> {
    // Exact bounded legacy response frame. No generic Client write/fallback;
    // ordinary native peer JSON framing only inside this owned typed reply.
    let raw = serde_json::to_vec(&serde_json::json!({"hex":hex::encode(bytes)}))
        .map_err(|_| "owned reply framing failed")?;
    let mut payload = (raw.len() as u32).to_be_bytes().to_vec();
    payload.extend_from_slice(&raw);
    if payload.len() > MAX_TUNNEL_STREAM_CHUNK {
        return Err("owned fixture reply outside one-frame bound".into());
    }
    let (wire, _serialization) = service
        .serialize_peer_value(
            &SessionPayloadFrameRef {
                frame: "session_payload",
                app_id: APP,
                session_id: &original.observation.route.session.id,
                payload: &payload,
                datagram: false,
            },
            "owned fixture reply exceeds peer frame",
        )
        .await?;
    let network = service
        .network
        .as_ref()
        .ok_or("owned network unavailable")?;
    let reservation = network
        .reserve_shared(
            original.peer,
            Some(original.observation.route.context.peer_transport_generation),
            wire,
        )
        .await?;
    // A deterministic fixture pause AFTER network reservation (before actual
    // queue commit), to test revocation/route replacement on delayed reply.
    pause(barrier, BarrierStage::BeforeReplyCommit).await?;
    let pending = {
        let native = service.state.lock().await;
        let fixture = service
            .legacy_folder_ingress
            .state
            .lock()
            .map_err(|_| "owned worker registry poisoned")?;
        let _current = original
            .current(service, &native, &fixture, id)
            .ok_or("owned reply admission changed")?;
        // Same state→owner lock order as effect admission. The native
        // reservation itself is generation-bound. Commit queues once; any
        // subsequent transport failure is terminal, never retried.
        reservation.commit()?
    };
    pending.wait().await
}
async fn run(service: CenteralService, id: u64, plan: ReadPlan, mut barrier: Option<Barrier>) {
    let ReadPlan {
        root,
        review,
        observation,
        request,
        permit,
        peer,
        range,
    } = plan;
    let original = Original {
        root,
        review,
        observation,
        request,
        peer,
        range,
    };
    let outcome = async {
        pause(&mut barrier, BarrierStage::BeforeEffect).await?;
        enter(&service, id, &original, permit).await
    }
    .await;
    if outcome.is_err() {
        service
            .legacy_folder_ingress
            .counted(id, |n| increment(&mut n.worker_denied));
        return;
    }
    // Effect admission linearizes before I/O. Revocation may let that
    // already-admitted read finish, but closes all new admission and reply.
    // No file writes or path resolution inside native state locks.
    let root = original.root.clone();
    let range = original.range;
    let data = match tokio::task::spawn_blocking(move || root.read_bound(range)).await {
        Ok(Ok(data)) => data,
        _ => {
            service
                .legacy_folder_ingress
                .counted(id, |n| increment(&mut n.read_failed));
            return;
        }
    };
    service
        .legacy_folder_ingress
        .counted(id, |n| increment(&mut n.read_completed));
    if reply(&service, id, &original, &data, &mut barrier)
        .await
        .is_ok()
    {
        service
            .legacy_folder_ingress
            .counted(id, |n| increment(&mut n.replied));
    } else {
        service
            .legacy_folder_ingress
            .counted(id, |n| increment(&mut n.reply_denied));
    }
}
