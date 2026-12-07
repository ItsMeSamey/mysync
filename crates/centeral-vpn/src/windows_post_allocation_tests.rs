use super::*;
use centeral_sdk::{
    Endpoint,
    protocol::{ConnectionPolicy, Request as SdkRequest, Response},
    underlay::{
        WindowsProcessStamp, WindowsUnderlayProviderIdentity, WindowsUnderlayRequest,
        WindowsUnderlayResponse,
    },
};
use std::sync::Mutex;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

const APP: &str = "com.smallthingz.centeral.network.qa";

#[derive(serde::Deserialize)]
struct Envelope {
    token: String,
    app_id: String,
    request: SdkRequest,
}

struct Journal {
    stop: watch::Sender<bool>,
    pending: Mutex<Option<WindowsAdmissionRecord>>,
}

fn operation() -> SessionOperationId {
    SessionOperationId {
        namespace: "34".repeat(16),
        sequence: 1,
    }
}

impl AdmissionJournal for Journal {
    async fn allocate(&self, _: &Request) -> Result<Intent> {
        panic!("Windows client must allocate its original bound record")
    }

    async fn allocate_windows_bound(
        &self,
        request: &Request,
        provider: &WindowsProviderBinding,
    ) -> Result<WindowsAdmissionRecord> {
        assert_eq!(provider.app_id(), APP);
        assert_eq!(provider.identity(), &identity(request));
        let record = WindowsAdmissionRecord::new(operation(), request, provider)?;
        assert!(
            self.pending
                .lock()
                .unwrap()
                .replace(record.clone())
                .is_none()
        );
        self.stop.send_replace(true);
        Ok(record)
    }

    async fn session_returned(&self, _: &SessionOperationId, _: &str) -> Result<()> {
        panic!("Stop after allocation must precede Open")
    }

    async fn retired(&self, expected: &SessionOperationId) -> Result<()> {
        assert_eq!(expected, &operation());
        let record = self.pending.lock().unwrap().take().unwrap();
        assert_eq!(&record.intent()?.operation, expected);
        Ok(())
    }
}

struct NoRoute;

impl ClientRouteBackend for NoRoute {
    type Lease = Self;

    async fn acquire(
        &mut self,
        _: &ExitNetwork,
        _: &TransportExclusionGuard,
        _: StopContext,
        _: Instant,
    ) -> Acquisition<Self::Lease> {
        panic!("Stop before Register reached route acquisition")
    }
}

impl ClientNetworkLease for NoRoute {
    fn stop_packets(&self) {
        unreachable!()
    }
    async fn recv(&self, _: &mut [u8]) -> io::Result<usize> {
        unreachable!()
    }
    async fn send(&self, _: &[u8]) -> io::Result<usize> {
        unreachable!()
    }
    async fn suspend_forwarding(&mut self) -> Suspension {
        unreachable!()
    }
    async fn shutdown(&mut self) -> RouteClosure {
        unreachable!()
    }
    async fn finish_after_exclusion(&mut self, _: &ReleasedUnderlayProof) -> Option<RouteClosure> {
        unreachable!()
    }
    fn lifecycle_failed(&self) -> bool {
        unreachable!()
    }
}

fn identity(request: &Request) -> WindowsUnderlayProviderIdentity {
    WindowsUnderlayProviderIdentity {
        provider_instance_id: "ab".repeat(32),
        provider_generation: 4,
        account_id: request.own_account.clone(),
        process: WindowsProcessStamp {
            pid: 812,
            creation_filetime: 150,
            user_sid: vec![1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0],
        },
    }
}

async fn serve(listener: TcpListener, request: &Request) {
    let mut lookups = 0;
    loop {
        let (mut socket, _) = listener.accept().await.unwrap();
        let length = socket.read_u32().await.unwrap() as usize;
        assert!(length <= 64 * 1024);
        let mut frame = vec![0; length];
        socket.read_exact(&mut frame).await.unwrap();
        let envelope: Envelope = serde_json::from_slice(&frame).unwrap();
        assert_eq!(envelope.app_id, APP);
        assert_eq!(envelope.token, "de".repeat(32));
        let mut retired = false;
        let reply = match envelope.request {
            SdkRequest::Ping => Response::Pong,
            SdkRequest::GetIdentity => Response::Identity {
                public_key: request.own_account.clone(),
                connection_policy: ConnectionPolicy::Open,
            },
            SdkRequest::WindowsUnderlay {
                request: WindowsUnderlayRequest::Identity,
            } => Response::WindowsUnderlay(WindowsUnderlayResponse::Identity(identity(request))),
            SdkRequest::GetSessionOperation {
                operation: observed,
            } => {
                assert_eq!(observed, operation());
                lookups += 1;
                if lookups == 1 {
                    // A completed request without a reply must preserve the exact
                    // local cleanup owner and must not retire on inference.
                    continue;
                }
                assert_eq!(lookups, 2);
                Response::SessionOperation(None)
            }
            SdkRequest::RetireSessionOperationsThrough { namespace, through } => {
                assert_eq!(lookups, 2);
                assert_eq!(namespace, operation().namespace);
                assert_eq!(through, operation().sequence);
                retired = true;
                Response::Applied
            }
            other => panic!("unexpected command after Stop before Register: {other:?}"),
        };
        let reply = serde_json::to_vec(&reply).unwrap();
        socket
            .write_u32(reply.len().try_into().unwrap())
            .await
            .unwrap();
        socket.write_all(&reply).await.unwrap();
        if retired {
            return;
        }
    }
}

#[tokio::test]
async fn stop_after_windows_allocation_retains_original_cleanup_before_register() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let sdk = Client::from_pinned_endpoint(
        APP,
        Endpoint {
            port: listener.local_addr().unwrap().port(),
            token: "de".repeat(32),
        },
    )
    .unwrap();
    let request = Request {
        own_account: "11".repeat(32),
        owner_epoch: 7,
        exit_account: "22".repeat(32),
        exit_device: "fixture-exit".into(),
        access: ExitDestinationPolicy::InternetOnly,
        system_dns: None,
    };
    let (stop, user_stop) = watch::channel(false);
    let journal = Arc::new(Journal {
        stop,
        pending: Mutex::new(None),
    });
    let (_owner, owner_revoked) = watch::channel(None);
    let (status, observed) = watch::channel(Status::Connecting);
    let signals = LifecycleSignals {
        user_stop,
        owner_revoked,
        status,
    };
    let client = async {
        let mut completion = run(
            &sdk,
            request.clone(),
            journal.clone(),
            NoExactExclusion,
            NoRoute,
            signals,
        )
        .await
        .expect("durable allocation must return the original cleanup owner");
        assert!(!completion.complete);
        assert_eq!(
            completion.cleanup.outcome.terminal,
            Some(Failure::Cancelled)
        );
        assert!(matches!(*observed.borrow(), Status::CleanupPending));
        assert!(journal.pending.lock().unwrap().is_some());
        assert!(completion.cleanup.retry().await);
        assert!(completion.cleanup.outcome.operation_retired);
        assert!(completion.cleanup.outcome.journal_finalized);
        assert!(journal.pending.lock().unwrap().is_none());
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(client, serve(listener, &request));
    })
    .await
    .expect("only the original admission should settle");
}
