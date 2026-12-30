//! Actual retained retirement components with isolated storage and owned workers.
//! No peer network or new IPC listener is started. Socket closure uses the parent
//! module's existing owned-loopback helper; remote settlement is never fabricated.
use super::*;
use crate::service::{
    OwnedServiceTasks, ServiceRuntime, ServiceRuntimeTasks, retained_bind, wait_runtime_stop,
};
use tokio::sync::oneshot;

fn incoming_record(fixture: &Fixture) -> Stored {
    let mut record = fixture.record();
    record.initiated_here = false;
    record.forward_id = None;
    record.remote_may_own_socket = true;
    record
}

fn retained_tasks(service: &CenteralService) -> Arc<ServiceRuntimeTasks> {
    let (stop_producers, stopped) = watch::channel(false);
    let tasks = Arc::new(ServiceRuntimeTasks {
        endpoint_retention: Mutex::new(None),
        #[cfg(all(windows, feature = "linux-vpn"))]
        windows_adapter_launch: Arc::default(),
        #[cfg(all(windows, feature = "linux-vpn"))]
        windows_local_dns_recovery: Arc::default(),
        managed_service: Some(service.clone()),
        binding: retained_bind::OwnedBind::default(),
        main: OwnedServiceTasks::default(),
        #[cfg(all(feature = "lan-discovery", any(target_os = "linux", target_os = "android")))]
        lan_discovery: Arc::new(crate::service::lan_runtime::Runtime::new()),
        ipc: OwnedServiceTasks::default(),
        stop_producers,
        tcp_v2_shutdown: Mutex::new(None),
        tcp_v2_settlement_service: Some(service.clone()),
        local_integration_service: Some(service.clone()),
        backends: service.backends.clone(),
        pairing_invites: service.pairing_invite_tasks.clone(),
        relays: service.relay_tasks.clone(),
        controlled: service.controlled.clone(),
        tcp_v2: service.tcp_v2.clone(),
        persistent_udp: service.persistent_udp.clone(),
        folder_reads: service.folder_reads.clone(),
        #[cfg(all(target_os = "linux", feature = "desktop"))]
        folder_linux: service.folder_linux.clone(),
        udp_forward_inputs: service.udp_forward_inputs.clone(),
        incoming_tunnel_tasks: service.incoming_tunnel_tasks.clone(),
        tunnel_inputs: service.tunnel_inputs.clone(),
        tunnel_status: service.tunnel_status.clone(),
        local_forwards: service.local_forwards.clone(),
    });
    assert!(tasks.main.spawn(wait_runtime_stop(stopped.clone())));
    assert!(tasks.ipc.spawn(wait_runtime_stop(stopped)));
    tasks
}

#[tokio::test]
async fn inbound_persistence_failure_keeps_runtime_owners_until_exact_retry() {
    bounded(async {
        let fixture = Fixture::new().await;
        let owner = fixture.seed(incoming_record(&fixture), true).await;
        let joined = actual_local_join().await;
        let mut blocked = PersistenceBlock::new(fixture.temporary.path());
        fixture.service.tcp_v2_finish(&owner, joined.clone()).await;
        let tasks = retained_tasks(&fixture.service);
        // Exercise the actual retirement body while persistence is unavailable.
        // Restore the fixture before assertions so even a failed expectation
        // cannot leave its deliberate obstruction behind.
        let failed = tasks.shutdown().await;
        blocked.restore();
        assert!(failed.is_err());
        assert!(!owner.local_persisted.load(Ordering::Acquire));
        assert!(fixture.disk().tcp_v2_sessions[SESSION].local.is_none());
        {
            let report = tasks.tcp_v2_shutdown.lock().await;
            let report = report.as_ref().unwrap();
            assert!(report.has_local_debt());
            assert!(
                report
                    .local_unsettled_sessions
                    .iter()
                    .any(|id| id == SESSION)
            );
        }
        assert!(!*tasks.stop_producers.borrow());
        assert!(!tasks.main.is_finished());
        assert!(!tasks.ipc.is_finished());
        assert!(Arc::ptr_eq(&tasks.tcp_v2, &fixture.service.tcp_v2));
        assert!(Arc::ptr_eq(&tasks.tcp_v2.owner(SESSION).unwrap(), &owner));

        // The real runtime controller now retries these SAME retained components;
        // there is no listener runner for this inbound owner to hide the retry.
        let runtime = ServiceRuntime::from_tasks(0, tasks.clone(), None).unwrap();
        runtime.shutdown().await;
        assert!(owner.local_persisted.load(Ordering::Acquire));
        assert!(tasks.main.is_finished() && tasks.ipc.is_finished());
        assert!(*tasks.stop_producers.borrow());
        let stored = fixture.disk().tcp_v2_sessions[SESSION].clone();
        assert_eq!(stored.local, Some(joined));
        assert!(stored.remote.is_none());
        assert!(!stored.confirmed());
        let report = tasks.tcp_v2_shutdown.lock().await;
        assert!(!report.as_ref().unwrap().has_local_debt());
        assert!(report.as_ref().unwrap().has_pending());
        drop(report);
        fixture.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_only_durable_debt_allows_retirement_without_erasing_uncertainty() {
    bounded(async {
        let fixture = Fixture::new().await;
        let joined = actual_local_join().await;
        let mut record = incoming_record(&fixture);
        record.local = Some(joined.clone());
        let owner = fixture.seed(record, true).await;
        let tasks = retained_tasks(&fixture.service);
        let runtime = ServiceRuntime::from_tasks(0, tasks.clone(), None).unwrap();
        runtime.shutdown().await;
        assert!(tasks.main.is_finished() && tasks.ipc.is_finished());
        assert!(owner.local_persisted.load(Ordering::Acquire));
        assert!(!owner.confirmed());
        let report = tasks.tcp_v2_shutdown.lock().await;
        let report = report.as_ref().unwrap();
        assert!(!report.has_local_debt());
        assert!(report.pending_sessions.iter().any(|id| id == SESSION));
        assert!(report.has_pending());
        let stored = fixture.disk().tcp_v2_sessions[SESSION].clone();
        assert_eq!(stored.local, Some(joined));
        assert!(stored.remote.is_none());
        assert!(stored.remote_may_own_socket);
        assert!(!stored.confirmed());
        fixture.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn cancelled_shutdown_waiter_retains_bridge_worker_and_runtime_producers() {
    bounded(async {
        let fixture = Fixture::new().await;
        let joined = actual_local_join().await;
        let mut record = incoming_record(&fixture);
        record.local = Some(joined);
        let owner = fixture.seed(record, true).await;
        let (entered, entered_wait) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let stopped = owner.stop.subscribe();
        assert!(fixture.service.tcp_v2.tasks.spawn(async move {
            wait_runtime_stop(stopped).await;
            let _ = entered.send(());
            // Dropping release on an assertion failure also permits this actual
            // retained worker to close; no detached blocked fixture is introduced.
            let _ = released.await;
        }));
        let tasks = retained_tasks(&fixture.service);
        let runtime = ServiceRuntime::from_tasks(0, tasks.clone(), None).unwrap();
        let mut waiting = Box::pin(runtime.clone().shutdown());
        assert!(
            std::future::poll_fn(|context| std::task::Poll::Ready(waiting.as_mut().poll(context)))
                .await
                .is_pending()
        );
        entered_wait.await.unwrap();
        drop(waiting);
        assert!(!fixture.service.tcp_v2.tasks.is_finished());
        assert!(!*tasks.stop_producers.borrow());
        assert!(!tasks.main.is_finished() && !tasks.ipc.is_finished());
        assert!(Arc::ptr_eq(&tasks.tcp_v2.owner(SESSION).unwrap(), &owner));
        release.send(()).unwrap();
        runtime.shutdown().await;
        assert!(fixture.service.tcp_v2.tasks.is_finished());
        assert!(tasks.main.is_finished() && tasks.ipc.is_finished());
        assert!(
            !tasks
                .tcp_v2_shutdown
                .lock()
                .await
                .as_ref()
                .unwrap()
                .has_local_debt()
        );
        assert!(fixture.disk().tcp_v2_sessions[SESSION].remote.is_none());
        fixture.shutdown().await;
    })
    .await;
}
