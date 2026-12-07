//! Authored, unrun publication-boundary regressions. Loopback sockets are owned
//! fixtures; helper/resolver mocks certify no real OS protection or DNS backend.
use super::{
    runtime::UdxRuntime,
    underlay::{
        UnderlayCoverageAttempt, UnderlayPolicy, UnderlayProtection, UnderlayProtectionResult,
        UnderlayProtector, UnderlayResolver,
    },
};
use std::{
    future::Future,
    io,
    net::SocketAddr,
    os::fd::OwnedFd,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::sync::{Notify, Semaphore, watch};

type Work<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

struct MockProtection {
    revoked: watch::Sender<bool>,
    released: Arc<AtomicUsize>,
    _socket: Option<OwnedFd>,
}
impl UnderlayProtection for MockProtection {
    fn revoked(&self) -> watch::Receiver<bool> {
        self.revoked.subscribe()
    }
    fn release(&mut self) -> Work<'_, io::Result<bool>> {
        Box::pin(async move {
            self.revoked.send_replace(true);
            self._socket.take();
            self.released.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        })
    }
}
fn mock_owner(socket: Option<OwnedFd>, released: Arc<AtomicUsize>) -> UnderlayProtectionResult {
    let (revoked, _) = watch::channel(false);
    UnderlayProtectionResult::Ready(Box::new(MockProtection {
        revoked,
        released,
        _socket: socket,
    }))
}
struct WithheldProtector {
    started: Arc<Notify>,
    allow: Arc<Semaphore>,
    released: Arc<AtomicUsize>,
}
impl UnderlayProtector for WithheldProtector {
    fn protect(&self, socket: OwnedFd, _epoch: u64) -> Work<'static, UnderlayProtectionResult> {
        let started = self.started.clone();
        let allow = self.allow.clone();
        let released = self.released.clone();
        Box::pin(async move {
            started.notify_one();
            let permit = allow
                .acquire_owned()
                .await
                .expect("test semaphore remains open");
            permit.forget();
            mock_owner(Some(socket), released)
        })
    }
}
struct MockResolver;
impl UnderlayResolver for MockResolver {
    fn prepare(&self, _epoch: u64) -> Work<'static, UnderlayProtectionResult> {
        Box::pin(async { mock_owner(None, Arc::new(AtomicUsize::new(0))) })
    }
    fn resolve(
        &self,
        _host: String,
        _port: u16,
        _epoch: u64,
    ) -> Work<'static, io::Result<Vec<SocketAddr>>> {
        Box::pin(async { Err(io::Error::other("this publication test performs no DNS")) })
    }
}

async fn bounded<T>(future: impl Future<Output = T>) -> Result<T, tokio::time::error::Elapsed> {
    tokio::time::timeout(std::time::Duration::from_secs(3), future).await
}

async fn setup() -> (
    UdxRuntime,
    super::underlay::UnderlayCoverageLease,
    Arc<Notify>,
    Arc<Semaphore>,
    Arc<AtomicUsize>,
) {
    let runtime = UdxRuntime::new().unwrap();
    let started = Arc::new(Notify::new());
    let allow = Arc::new(Semaphore::new(0));
    let released = Arc::new(AtomicUsize::new(0));
    let policy = Arc::new(UnderlayPolicy::new(
        7,
        Arc::new(WithheldProtector {
            started: started.clone(),
            allow: allow.clone(),
            released: released.clone(),
        }),
        Some(Arc::new(MockResolver)),
    ));
    let lease = match bounded(runtime.prepare_underlay(policy)).await {
        Ok(Ok(UnderlayCoverageAttempt::Ready(lease))) => lease,
        Ok(Ok(UnderlayCoverageAttempt::Incomplete { mut lease, error })) => {
            let cleanup = bounded(lease.release()).await;
            panic!("mock preparation failed: {error}; cleanup: {cleanup:?}");
        }
        other => {
            let mut retained = runtime.recover_underlay();
            let cleanup = if let Some(lease) = retained.as_mut() {
                Some(bounded(lease.release()).await)
            } else {
                None
            };
            let description = match other {
                Ok(Err(error)) => error.to_string(),
                Err(error) => error.to_string(),
                _ => unreachable!(),
            };
            panic!("mock preparation did not finish: {description}; retained cleanup: {cleanup:?}");
        }
    };
    (runtime, lease, started, allow, released)
}

#[tokio::test]
async fn withheld_socket_protection_is_unpublished_and_cancel_retains_cleanup() {
    // Even a broken publication guard must target only our owned receiver.
    let sink = bounded(tokio::net::UdpSocket::bind("127.0.0.1:0"))
        .await
        .unwrap()
        .unwrap();
    let target = sink.local_addr().unwrap();
    let (runtime, mut lease, started, allow, released) = setup().await;
    let socket = bounded(runtime.create_socket()).await.unwrap().unwrap();
    let binder = socket.clone();
    let mut bind = tokio::spawn(async move { binder.bind("127.0.0.1:0".parse().unwrap()).await });
    let observed = tokio::time::timeout(std::time::Duration::from_secs(3), started.notified())
        .await
        .is_ok();
    let unpublished = !socket.bound() && matches!(socket.address(), Ok(None));
    let receiving_rejected = socket.recv_start_bounded().is_err();
    let sending_rejected = socket.send_to(b"never transmitted", target).is_err();
    bind.abort();
    let joined = bounded(&mut bind).await;
    let cancelled = matches!(&joined, Ok(Err(error)) if error.is_cancelled());
    let revoked = !lease.is_ready() && *lease.revoked().borrow();
    // The retained helper operation must complete and release its exact owned
    // duplicate even though no published UdxSocket ever owned this descriptor.
    allow.add_permits(1);
    let cleanup = bounded(lease.release()).await;
    let closed = bounded(socket.close()).await;
    drop(sink);
    assert!(
        observed && unpublished && receiving_rejected && sending_rejected && cancelled && revoked,
        "publication/cancel failed; bind: {joined:?}; cleanup: {cleanup:?}; close: {closed:?}"
    );
    assert!(
        matches!(cleanup, Ok(Ok(true))),
        "retained cleanup: {cleanup:?}"
    );
    assert!(matches!(closed, Ok(Ok(()))), "socket close: {closed:?}");
    assert_eq!(released.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.stats().packets_transmitted, 0);
}

#[tokio::test]
async fn close_during_socket_protection_never_resurrects_bound_socket() {
    let (runtime, mut lease, started, allow, released) = setup().await;
    let socket = bounded(runtime.create_socket()).await.unwrap().unwrap();
    let binder = socket.clone();
    let mut bind = tokio::spawn(async move { binder.bind("127.0.0.1:0".parse().unwrap()).await });
    let observed = tokio::time::timeout(std::time::Duration::from_secs(3), started.notified())
        .await
        .is_ok();
    let closed = bounded(socket.clone().close()).await;
    allow.add_permits(1);
    let bind_result = bounded(&mut bind).await;
    let cancelled_cleanup = if bind_result.is_err() {
        bind.abort();
        Some(bounded(&mut bind).await)
    } else {
        None
    };
    let stayed_closed =
        socket.is_closed() && !socket.bound() && matches!(socket.address(), Ok(None));
    let cleanup = bounded(lease.release()).await;
    assert!(
        observed && matches!(closed, Ok(Ok(()))) && stayed_closed,
        "close guard failed; bind: {bind_result:?}; cleanup: {cleanup:?}; close: {closed:?}"
    );
    assert!(
        matches!(bind_result, Ok(Ok(Err(_)))),
        "closed socket bind outcome: {bind_result:?}; cancellation join: {cancelled_cleanup:?}"
    );
    assert!(
        matches!(cleanup, Ok(Ok(true))),
        "retained cleanup: {cleanup:?}"
    );
    assert_eq!(released.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.stats().packets_transmitted, 0);
}
