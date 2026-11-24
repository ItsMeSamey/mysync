//! Owned sockets/tasks and cancellation regressions; no public bootstrap.
use super::*;
use std::future::{Future, poll_fn};
use std::task::Poll;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::timeout;

async fn echo_fixture() -> (EchoTasks, std::net::SocketAddr, std::net::SocketAddr) {
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let tcp_address = tcp.local_addr().unwrap();
    let udp_address = udp.local_addr().unwrap();
    (
        EchoTasks::start(tcp, udp, String::new()),
        tcp_address,
        udp_address,
    )
}

#[tokio::test]
async fn cancelled_payload_join_retains_real_job_and_echo_sockets() {
    let (mut echoes, tcp_address, udp_address) = echo_fixture().await;
    let (release, released) = oneshot::channel();
    let mut jobs = PayloadJobs::default();
    jobs.active.insert(
        "owned".into(),
        OwnedTask::new(tokio::spawn(async move {
            released.await.map_err(|error| error.to_string())?;
            tcp_roundtrip(&json!({"port":tcp_address.port(),"size":65536,"tag":17})).await
        })),
    );
    let original = jobs.active["owned"].handle.id();
    let mut waiting = Box::pin(jobs.join_all());
    poll_fn(|cx| {
        assert!(
            waiting.as_mut().poll(cx).is_pending(),
            "unreleased real job completed"
        );
        Poll::Ready(())
    })
    .await;
    drop(waiting);
    assert_eq!(jobs.active["owned"].handle.id(), original);

    // The original echo owners still serve real bytes after the waiter is gone.
    let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    udp.send_to(b"retained UDP fixture", udp_address)
        .await
        .unwrap();
    let mut response = [0; 64];
    let (size, source) = timeout(Duration::from_secs(2), udp.recv_from(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source, udp_address);
    assert_eq!(&response[..size], b"retained UDP fixture");
    release.send(()).unwrap();
    let result = timeout(Duration::from_secs(3), jobs.finish("owned"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result["bytes"], 65536);
    assert!(jobs.active.is_empty());
    // Rejoining cached handles must not poll an already-completed JoinHandle.
    jobs.join_all().await.unwrap();
    jobs.join_all().await.unwrap();
    timeout(Duration::from_secs(3), echoes.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert!(tokio::net::TcpStream::connect(tcp_address).await.is_err());
    let rebound = tokio::net::UdpSocket::bind(udp_address).await.unwrap();
    drop(rebound);
}

#[tokio::test]
async fn bounded_echo_children_reap_while_active_and_idle_socket_closes_on_stop() {
    let (mut echoes, tcp_address, _) = echo_fixture().await;
    // More real streams than the admission bound must finish in one live
    // fixture. Reaping only at shutdown would strand later connections.
    timeout(Duration::from_secs(10), async {
        for tag in 0..MAX_ECHO_CONNECTIONS * 2 + 1 {
            let result = tcp_roundtrip(&json!({"port":tcp_address.port(),"size":4096,"tag":tag}))
                .await
                .unwrap();
            assert_eq!(result["bytes"], 4096);
        }
    })
    .await
    .unwrap();
    let mut idle = tokio::net::TcpStream::connect(tcp_address).await.unwrap();
    idle.write_all(b"owned idle echo").await.unwrap();
    let mut reply = [0; 15];
    timeout(Duration::from_secs(2), idle.read_exact(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&reply, b"owned idle echo");
    timeout(Duration::from_secs(3), echoes.shutdown())
        .await
        .unwrap()
        .unwrap();
    // Actual accepted socket closure, not a listener/task counter snapshot.
    assert_eq!(
        timeout(Duration::from_secs(2), idle.read(&mut reply))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert!(tokio::net::TcpStream::connect(tcp_address).await.is_err());
}

#[tokio::test]
async fn cancelled_join_caches_prior_success_and_keeps_original_panic_failure() {
    let (release, released) = oneshot::channel::<()>();
    let mut jobs = PayloadJobs::default();
    jobs.active.insert(
        "first".into(),
        OwnedTask::new(tokio::spawn(async { Ok(json!("first real result")) })),
    );
    async fn panic_after_release(released: oneshot::Receiver<()>) -> Result<Value, String> {
        released.await.unwrap();
        panic!("owned fixture panic must remain a failure");
    }
    jobs.active.insert(
        "panic".into(),
        OwnedTask::new(tokio::spawn(panic_after_release(released))),
    );
    jobs.active.get_mut("first").unwrap().join().await.unwrap();
    let mut waiting = Box::pin(jobs.join_all());
    poll_fn(|cx| {
        assert!(waiting.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    drop(waiting);
    release.send(()).unwrap();
    let error = jobs.join_all().await.unwrap_err();
    assert!(error.contains("owned fixture panic"), "{error}");
    assert_eq!(jobs.join_all().await.unwrap_err(), error);
    assert_eq!(
        jobs.active["first"]
            .result
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap(),
        &json!("first real result")
    );
    // Observed completion releases handles, but neither removal nor successful
    // reuse of the same logical id may erase the original actual failure.
    assert_eq!(jobs.finish("panic").await.unwrap_err(), error);
    jobs.active.insert(
        "panic".into(),
        OwnedTask::new(tokio::spawn(async { Ok(json!("replacement result")) })),
    );
    assert_eq!(
        jobs.finish("panic").await.unwrap(),
        json!("replacement result")
    );
    assert_eq!(
        jobs.finish("first").await.unwrap(),
        json!("first real result")
    );
    assert!(jobs.active.is_empty());
    assert_eq!(jobs.join_all().await.unwrap_err(), error);
}

#[tokio::test]
async fn cancelled_provider_retirement_retains_original_owner_until_real_cleanup() {
    let (entered, entering) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let runtime = crate::service::ServiceRuntime::with_test_ipc_and_cleanup(async {}, async move {
        entered.send(()).unwrap();
        released.await.unwrap();
    })
    .unwrap();
    let id = runtime.retirement_id();
    let mut provider = Some(runtime);
    let mut retiring = Box::pin(retire_provider(&mut provider));
    tokio::select! {
        biased;
        () = &mut retiring => panic!("retirement passed its unreleased cleanup barrier"),
        result = entering => result.unwrap(),
    }
    drop(retiring);
    assert_eq!(provider.as_ref().unwrap().retirement_id(), id);
    assert!(
        crate::service::runtime_retirements()
            .iter()
            .any(|record| record.id == id)
    );
    release.send(()).unwrap();
    timeout(Duration::from_secs(3), retire_provider(&mut provider))
        .await
        .unwrap();
    assert!(provider.is_none());
    assert!(
        !crate::service::runtime_retirements()
            .iter()
            .any(|record| record.id == id)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_provider_and_swarm_retire_before_completion_and_extra_owner_is_retained() {
    let directory = tempfile::tempdir().unwrap();
    let seed = [101; 32];
    let keypair = peeroxide::KeyPair::from_seed(seed);
    let public = keypair.public_key;
    let mut config = SwarmConfig::default();
    config.key_pair = Some(keypair);
    config.local_connection = false;
    config.dht.dht.bootstrap.clear();
    config.dht.dht.host = "127.0.0.1".into();
    config.dht.dht.port = 0;
    config.dht.dht.ephemeral = Some(false);
    config.dht.dht.firewalled = false;
    config.dht.dht.filter_node = None;
    config.dht.network_watch_interval = None;
    let swarm = timeout(Duration::from_secs(10), start_with_config(config, public))
        .await
        .unwrap()
        .unwrap();
    let endpoint = directory.path().join("endpoint.json");
    let provider = crate::service::start_with_pairing_identity_at(
        directory.path().join("state"),
        Some(swarm.clone()),
        Some(hex::encode(public)),
        Some(seed),
        &endpoint,
    )
    .await
    .unwrap();
    let port = provider.port();
    let retirement = provider.retirement_id();
    let client = Client::connect_to("com.centeral.qa", &endpoint)
        .await
        .unwrap();
    drop(client);
    let (echoes, _, _) = echo_fixture().await;
    let unexpected_owner = swarm.clone();
    let mut cleanup = WorkerCleanup {
        swarm,
        provider: Some(provider),
        jobs: PayloadJobs::default(),
        echoes,
    };
    let failure = timeout(Duration::from_secs(10), cleanup.shutdown())
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        failure.contains("retains another strong or weak owner"),
        "{failure}"
    );
    assert!(
        Arc::ptr_eq(&cleanup.swarm, &unexpected_owner),
        "failure replaced the real Swarm"
    );
    assert!(cleanup.provider.is_none());
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err()
    );
    assert!(
        !crate::service::runtime_retirements()
            .iter()
            .any(|record| record.id == retirement)
    );
    let unexpected_weak = Arc::downgrade(&cleanup.swarm);
    drop(unexpected_owner);
    let failure = timeout(Duration::from_secs(5), cleanup.shutdown())
        .await
        .unwrap()
        .unwrap_err();
    assert!(failure.contains("retains another strong or weak owner"));
    assert!(unexpected_weak.upgrade().is_some());
    drop(unexpected_weak);
    let complete = timeout(Duration::from_secs(5), cleanup.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        complete,
        json!({"complete":true,"payload_jobs_joined":true,"echo_tasks_joined":true,
        "provider_retired":true,"network_tasks_joined":true})
    );
    // Cached joins remain callable without replacing or re-awaiting completed tasks.
    assert_eq!(cleanup.shutdown().await.unwrap(), complete);
}
