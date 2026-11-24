//! Owned in-memory transport observations only; no authenticated peer or kernel-route proof.
use super::*;
use std::sync::atomic::AtomicUsize;

struct Observed {
    registry: ConnectionRegistry,
    revision: Arc<AtomicU64>,
    unknown: Arc<AtomicBool>,
    _receiver: mpsc::Receiver<OutgoingFrame>,
    _stop: oneshot::Receiver<()>,
    _lifetime: oneshot::Receiver<()>,
}
fn observed() -> Observed {
    let revision = Arc::new(AtomicU64::new(1));
    let unknown = Arc::new(AtomicBool::new(false));
    let captured_revision = revision.clone();
    let captured_unknown = unknown.clone();
    let observer = ConnectionObserver::new_with_provenance(move || {
        Some(project_route_observation(
            false,
            false,
            !captured_unknown.load(Ordering::Acquire),
            Some((
                "192.0.2.4:4400".parse().unwrap(),
                captured_revision.load(Ordering::Acquire),
            )),
            None,
        ))
    });
    let (sender, receiver) = mpsc::channel(1);
    let (stop, stopped) = oneshot::channel();
    let (lifetime, ended) = oneshot::channel();
    let registry = Arc::new(Mutex::new(ConnectionTable::default()));
    registry.lock().unwrap().insert(
        [4; 32],
        ConnectionEntry {
            generation: 9,
            last_connected_generation: Some(9),
            observation: Some(observer),
            sender,
            stop: Some(stop),
            liveness: Arc::new(GenerationClosure::default()),
            _generation_lifetime: lifetime,
        },
    );
    Observed {
        registry,
        revision,
        unknown,
        _receiver: receiver,
        _stop: stopped,
        _lifetime: ended,
    }
}
fn guard(observed: &Observed, closed: Arc<AtomicUsize>) -> NativeRouteGuard {
    NativeRouteGuard {
        registry: observed.registry.clone(),
        peer: [4; 32],
        generation: 9,
        route: (NetworkRoute::Direct, "192.0.2.4:4400".parse().unwrap(), 1),
        invalid: AtomicBool::new(false),
        close: Box::new(move || {
            closed.fetch_add(1, Ordering::AcqRel);
        }),
    }
}
#[test]
fn same_generation_route_revision_change_closes_native_admission_stickily() {
    let observed = observed();
    let closed = Arc::new(AtomicUsize::new(0));
    let guard = guard(&observed, closed.clone());
    guard.validate().unwrap();
    assert_eq!(closed.load(Ordering::Acquire), 0);
    observed.revision.store(2, Ordering::Release);
    assert!(guard.validate().is_err());
    assert!(closed.load(Ordering::Acquire) > 0);
    // No silent rebind even if a synthetic producer later supplies the old tuple again.
    observed.revision.store(1, Ordering::Release);
    assert!(guard.validate().is_err());
}
#[test]
fn unstable_and_unannounced_transport_cannot_supply_native_underlay_inputs() {
    let observed = observed();
    assert_eq!(
        known_underlays(&observed.registry.lock().unwrap()).unwrap(),
        vec!["192.0.2.4".parse::<std::net::IpAddr>().unwrap()]
    );
    observed.unknown.store(true, Ordering::Release);
    assert!(known_underlays(&observed.registry.lock().unwrap()).is_err());
    let guard = guard(&observed, Arc::new(AtomicUsize::new(0)));
    assert!(guard.validate().is_err());
    observed.unknown.store(false, Ordering::Release);
    observed
        .registry
        .lock()
        .unwrap()
        .get_mut(&[4; 32])
        .unwrap()
        .last_connected_generation = None;
    assert!(known_underlays(&observed.registry.lock().unwrap()).is_err());
}
#[test]
fn original_native_route_guard_rejects_replacement_generation_with_same_endpoint() {
    let observed = observed();
    let guard = guard(&observed, Arc::new(AtomicUsize::new(0)));
    guard.validate().unwrap();
    let mut rows = observed.registry.lock().unwrap();
    let entry = rows.get_mut(&[4; 32]).unwrap();
    entry.generation = 10;
    entry.last_connected_generation = Some(10);
    drop(rows);
    assert!(guard.validate().is_err());
}
