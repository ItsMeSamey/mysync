use super::{Client, read_endpoint};
use crate::protocol::{Envelope, Request, Response};
use crate::{Endpoint, Error, Handler, Server};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::{net::TcpListener, sync::oneshot};

#[test]
fn validated_pinned_handle_keeps_constructor_validation_without_readiness_claim() {
    let valid = Endpoint {
        port: 3210,
        token: "ab".repeat(32),
    };
    assert!(matches!(
        Client::from_pinned_endpoint("", valid.clone()),
        Err(Error::InvalidAppId(_))
    ));
    for endpoint in [
        Endpoint {
            port: 0,
            ..valid.clone()
        },
        Endpoint {
            token: "ab".repeat(31),
            ..valid.clone()
        },
        Endpoint {
            token: "zz".repeat(32),
            ..valid.clone()
        },
    ] {
        assert!(matches!(
            Client::from_pinned_endpoint("owned.files", endpoint),
            Err(Error::Protocol(_))
        ));
    }
    // Construction succeeds without a runtime or a listener: it is not a liveness proof.
    let first = Client::from_pinned_endpoint("owned.files", valid.clone()).unwrap();
    let second = Client::from_pinned_endpoint("other.app", valid).unwrap();
    assert!(first.shares_pinned_provider_generation(&second));
    assert_eq!(first.app_id(), "owned.files");
    assert_eq!(second.app_id(), "other.app");
}

#[tokio::test]
async fn legacy_pinned_connect_still_sends_ping_and_requires_pong() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let endpoint = Endpoint {
        port: listener.local_addr().unwrap().port(),
        token: "ab".repeat(32),
    };
    let observed = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let envelope: Envelope = crate::framing::read_json(&mut socket).await.unwrap();
        assert_eq!(envelope.app_id, "legacy.files");
        assert_eq!(envelope.token, "ab".repeat(32));
        assert!(matches!(envelope.request, Request::Ping));
        // A non-Pong response must still reject connect_to_endpoint.
        crate::framing::write_json(&mut socket, &Response::Applied)
            .await
            .unwrap();
    };
    let exercise = async {
        assert!(matches!(
            Client::connect_to_endpoint("legacy.files", endpoint).await,
            Err(Error::Protocol(_))
        ));
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(observed, exercise);
    })
    .await
    .expect("joined local handshake fixture timed out");
}

#[tokio::test]
async fn unprobed_handle_authenticates_and_reauthorizes_every_actual_request() {
    struct AuthorizedWrites {
        allowed: Arc<AtomicBool>,
        entered: Arc<AtomicUsize>,
        writes: Arc<AtomicUsize>,
    }
    impl Handler for AuthorizedWrites {
        async fn handle(&self, app: &str, request: Request) -> Response {
            self.entered.fetch_add(1, Ordering::SeqCst);
            if app == "owned.files"
                && self.allowed.load(Ordering::SeqCst)
                && matches!(request, Request::SessionWrite { .. })
            {
                self.writes.fetch_add(1, Ordering::SeqCst);
                Response::Applied
            } else {
                Response::Error {
                    code: "permission_denied".into(),
                    message: "Owned fixture denied this request".into(),
                }
            }
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("endpoint.json");
    let allowed = Arc::new(AtomicBool::new(true));
    let entered = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(AtomicUsize::new(0));
    let server = Server::bind(
        &path,
        AuthorizedWrites {
            allowed: allowed.clone(),
            entered: entered.clone(),
            writes: writes.clone(),
        },
    )
    .await
    .unwrap();
    let endpoint = read_endpoint(&path).await.unwrap();
    let (stop, stopped) = oneshot::channel();
    let mut server = tokio::spawn(server.run_until(async {
        let _ = stopped.await;
    }));
    let mut exercise = tokio::spawn(async move {
        let write = || Request::SessionWrite {
            session_id: "opaque/session".into(),
            payload: vec![0, 128, 255],
        };
        let wrong_token = if endpoint.token == "ab".repeat(32) {
            "cd".repeat(32)
        } else {
            "ab".repeat(32)
        };
        let bad = Client::from_pinned_endpoint(
            "owned.files",
            Endpoint {
                token: wrong_token,
                ..endpoint.clone()
            },
        )
        .unwrap();
        assert!(
            matches!(bad.request(write()).await, Err(Error::Rejected { code, .. }) if code == "authentication")
        );
        assert_eq!(entered.load(Ordering::SeqCst), 0);
        let client = Client::from_pinned_endpoint("owned.files", endpoint.clone()).unwrap();
        assert!(matches!(
            client.request(write()).await,
            Ok(Response::Applied)
        ));
        allowed.store(false, Ordering::SeqCst);
        assert!(
            matches!(client.request(write()).await, Err(Error::Rejected { code, .. }) if code == "permission_denied")
        );
        allowed.store(true, Ordering::SeqCst);
        let other_app = Client::from_pinned_endpoint("other.files", endpoint).unwrap();
        assert!(
            matches!(other_app.request(write()).await, Err(Error::Rejected { code, .. }) if code == "permission_denied")
        );
        assert_eq!(entered.load(Ordering::SeqCst), 3);
        assert_eq!(writes.load(Ordering::SeqCst), 1);
    });
    let outcome = match tokio::time::timeout(Duration::from_secs(3), &mut exercise).await {
        Ok(result) => Some(result),
        Err(_) => {
            exercise.abort();
            let _ = exercise.await;
            None
        }
    };
    let _ = stop.send(());
    let cleanup = match tokio::time::timeout(Duration::from_secs(3), &mut server).await {
        Ok(result) => Some(result),
        Err(_) => {
            server.abort();
            let _ = server.await;
            None
        }
    };
    let success = matches!(&outcome, Some(Ok(()))) && matches!(&cleanup, Some(Ok(Ok(()))));
    if !success {
        eprintln!("retained owned endpoint fixture: {}", temp.keep().display());
    }
    assert!(
        matches!(cleanup, Some(Ok(Ok(())))),
        "actual Server cleanup failed: {cleanup:?}"
    );
    assert!(
        matches!(outcome, Some(Ok(()))),
        "request assertions failed: {outcome:?}"
    );
}
