//! Test-only stage aggregates for the explicit owned Engine measurement.
use serde::Serialize;
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Mutex},
    time::Instant,
};

#[derive(Default, Serialize)]
pub(super) struct Aggregate {
    pub(super) calls: u64,
    duration_ns: u64,
    pub(super) bytes: u64,
    pub(super) source_derived_successful_sync_calls: u64,
}

pub(super) type Stages = BTreeMap<&'static str, Aggregate>;

#[derive(Clone, Default)]
pub(super) struct Probe(Arc<Mutex<Option<Stages>>>);

tokio::task_local! {
    static PROBE: Probe;
    static PAYLOAD: Arc<Mutex<Option<PayloadClock>>>;
}

struct PayloadClock {
    id: String,
    origin: Instant,
    first: Option<Checkpoint>,
    last: Option<Checkpoint>,
    count: u64,
}

#[derive(Clone, Copy, Serialize)]
struct Checkpoint {
    offset: u64,
    elapsed_ns: u64,
}

#[derive(Serialize)]
#[allow(
    dead_code,
    reason = "only the library test wrapper contains the owned fixture"
)]
pub(super) struct PayloadPhase {
    first: Checkpoint,
    last: Checkpoint,
    checkpoints: u64,
    goodput_mib_s: f64,
}

#[allow(
    dead_code,
    reason = "only the library test wrapper contains the owned fixture"
)]
pub(super) fn arm_payload(id: &str, origin: Instant) {
    let _ = PAYLOAD.try_with(|state| {
        assert!(
            state
                .lock()
                .unwrap()
                .replace(PayloadClock {
                    id: id.into(),
                    origin,
                    first: None,
                    last: None,
                    count: 0,
                })
                .is_none()
        );
    });
}

pub(super) fn durable_checkpoint(id: &str, offset: u64) {
    let _ = PAYLOAD.try_with(|state| {
        let mut state = state.lock().unwrap();
        if let Some(clock) = state.as_mut().filter(|clock| clock.id == id) {
            let next = Checkpoint {
                offset,
                elapsed_ns: clock.origin.elapsed().as_nanos().min(u64::MAX as u128) as u64,
            };
            clock.first.get_or_insert(next);
            clock.last = Some(next);
            clock.count += 1;
        }
    });
}

#[allow(
    dead_code,
    reason = "only the library test wrapper contains the owned fixture"
)]
pub(super) fn finish_payload(size: u64, complete_ns: u64) -> Result<Option<PayloadPhase>, String> {
    let Ok(clock) = PAYLOAD.try_with(|state| state.lock().unwrap().take()) else {
        return Ok(None);
    };
    let clock = clock.ok_or("Missing payload clock")?;
    let (Some(first), Some(last)) = (clock.first, clock.last) else {
        return Err("No validated payload checkpoint observed".into());
    };
    if clock.count < 2
        || first.offset == 0
        || first.offset >= last.offset
        || last.offset != size
        || first.elapsed_ns >= last.elapsed_ns
        || last.elapsed_ns >= complete_ns
    {
        return Err("Invalid measured payload checkpoint interval".into());
    }
    Ok(Some(PayloadPhase {
        first,
        last,
        checkpoints: clock.count,
        goodput_mib_s: (last.offset - first.offset) as f64 * 1e9
            / ((last.elapsed_ns - first.elapsed_ns) as f64 * 1024.0 * 1024.0),
    }))
}

#[allow(
    dead_code,
    reason = "only the library test wrapper contains the owned fixture"
)]
pub(super) async fn observe_payload<F: Future>(operation: F) -> F::Output {
    PAYLOAD.scope(Arc::new(Mutex::new(None)), operation).await
}

impl Probe {
    #[allow(
        dead_code,
        reason = "only the library test wrapper contains the owned fixture"
    )]
    pub(super) fn begin(&self) {
        assert!(self.0.lock().unwrap().replace(Stages::new()).is_none());
    }

    #[allow(
        dead_code,
        reason = "only the library test wrapper contains the owned fixture"
    )]
    pub(super) fn finish(&self) -> Stages {
        self.0.lock().unwrap().take().expect("active sample")
    }

    pub(super) fn start(self, name: &'static str, bytes: u64) -> Span {
        Span {
            probe: self,
            name,
            bytes,
            start: Instant::now(),
            sync_calls: 0,
        }
    }
}

pub(super) struct Span {
    probe: Probe,
    name: &'static str,
    bytes: u64,
    start: Instant,
    sync_calls: u64,
}

impl Span {
    pub(super) fn successful_durable_write(&mut self) {
        // The successful SDK write syncs the partial, journal file and staging directory.
        self.sync_calls = 3;
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        let elapsed = self.start.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        if let Some(stages) = self.probe.0.lock().unwrap().as_mut() {
            let row = stages.entry(self.name).or_default();
            row.calls += 1;
            row.duration_ns = row.duration_ns.saturating_add(elapsed);
            row.bytes = row.bytes.saturating_add(self.bytes);
            row.source_derived_successful_sync_calls += self.sync_calls;
        }
    }
}

pub(super) fn current() -> Option<Probe> {
    PROBE.try_with(Clone::clone).ok()
}

pub(super) fn start(name: &'static str, bytes: u64) -> Option<Span> {
    current().map(|probe| probe.start(name, bytes))
}

#[allow(
    dead_code,
    reason = "only the library test wrapper contains the owned fixture"
)]
pub(super) async fn observed<F: Future>(operation: F) -> F::Output {
    PROBE.scope(Probe::default(), operation).await
}

pub(super) fn carry<F: Future>(operation: F) -> impl Future<Output = F::Output> {
    let probe = current();
    let payload = PAYLOAD.try_with(Clone::clone).ok();
    async move {
        let operation = async move {
            if let Some(probe) = probe {
                PROBE.scope(probe, operation).await
            } else {
                operation.await
            }
        };
        if let Some(payload) = payload {
            PAYLOAD.scope(payload, operation).await
        } else {
            operation.await
        }
    }
}
