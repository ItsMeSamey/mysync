use super::*;
use std::future::{Future, poll_fn};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWrite};

async fn owner_with_task(task: tokio::task::JoinHandle<()>) -> UdxSetupCleanup {
    let runtime = crate::UdxRuntime::new().expect("owned runtime");
    let raw = runtime
        .create_stream(71)
        .await
        .expect("owned unbound stream");
    let stream = raw.into_async_stream();
    UdxSetupCleanup {
        control: stream.control(),
        processor: Some(task),
        result: None,
    }
}

#[tokio::test]
async fn setup_join_retains_exact_task_across_cancelled_waiter() {
    let (release, wait) = oneshot::channel();
    let task = tokio::spawn(async move {
        let _ = wait.await;
    });
    let task_id = task.id();
    let mut owner = owner_with_task(task).await;
    let pending = {
        let mut join = Box::pin(owner.destroy_and_join());
        poll_fn(|cx| Poll::Ready(join.as_mut().poll(cx).is_pending())).await
    };
    let retained_same_task = owner.processor.as_ref().map(|task| task.id()) == Some(task_id);
    let _ = release.send(());
    let joined = tokio::time::timeout(Duration::from_secs(5), owner.destroy_and_join()).await;
    if !matches!(joined, Ok(Ok(()))) {
        let detail = format!("bounded join remains unqualified: {joined:?}");
        std::mem::forget(owner);
        panic!("{detail}");
    }
    let replay = owner.destroy_and_join().await;
    assert!(pending, "blocked processor must not produce a join receipt");
    assert!(
        retained_same_task,
        "cancelled waiter must retain the exact task"
    );
    assert!(matches!(joined, Ok(Ok(()))), "join outcome: {joined:?}");
    assert!(replay.is_ok(), "cached normal join: {replay:?}");
}

#[tokio::test]
async fn setup_join_never_promotes_panicked_processor_to_success() {
    let task = tokio::spawn(async { panic!("owned processor panic fixture") });
    let mut owner = owner_with_task(task).await;
    let first = owner
        .destroy_and_join()
        .await
        .expect_err("panic is debt")
        .to_string();
    let second = owner
        .destroy_and_join()
        .await
        .expect_err("sticky debt")
        .to_string();
    assert_eq!(first, second);
    assert!(
        owner.processor.is_none(),
        "terminal task was actually joined"
    );
}

#[tokio::test]
async fn setup_join_never_promotes_aborted_processor_to_success() {
    let task = tokio::spawn(std::future::pending::<()>());
    task.abort();
    let mut owner = owner_with_task(task).await;
    let first = owner
        .destroy_and_join()
        .await
        .expect_err("abort is debt")
        .to_string();
    let second = owner
        .destroy_and_join()
        .await
        .expect_err("sticky debt")
        .to_string();
    assert_eq!(first, second);
    assert!(
        owner.processor.is_none(),
        "aborted task was actually joined"
    );
}

struct OwnedPair {
    _runtime: crate::UdxRuntime,
    sockets: Vec<crate::UdxSocket>,
    a: Option<UdxAsyncStream>,
    b: Option<UdxAsyncStream>,
    a_cleanup: UdxSetupCleanup,
    b_cleanup: Option<UdxSetupCleanup>,
}

impl OwnedPair {
    async fn start() -> Self {
        let runtime = crate::UdxRuntime::new().expect("owned runtime");
        let sa = runtime.create_socket().await.expect("socket A");
        let sb = runtime.create_socket().await.expect("socket B");
        sa.bind("127.0.0.1:0".parse().unwrap())
            .await
            .expect("bind A");
        sb.bind("127.0.0.1:0".parse().unwrap())
            .await
            .expect("bind B");
        let a = runtime.create_stream(51).await.expect("stream A");
        let b = runtime.create_stream(52).await.expect("stream B");
        let addr_a = sa.local_addr().await.expect("address A");
        let addr_b = sb.local_addr().await.expect("address B");
        a.connect(&sa, 52, addr_b).await.expect("connect A");
        let mut a = a.into_async_stream();
        let Some(a_cleanup) = a.take_setup_cleanup() else {
            a.control().destroy();
            std::mem::forget((runtime, sa, sb, a, b));
            panic!("actual A processor ownership unavailable; fixture retained");
        };
        let mut pair = Self {
            _runtime: runtime,
            sockets: vec![sa, sb],
            a: Some(a),
            b: None,
            a_cleanup,
            b_cleanup: None,
        };
        // A is retained before the next await; a failed B connect cannot detach it.
        if let Err(error) = b.connect(&pair.sockets[1], 51, addr_a).await {
            let cleanup = pair.close().await;
            panic!("B setup failed: {error}; A cleanup: {cleanup:?}");
        }
        let mut b = b.into_async_stream();
        let Some(b_cleanup) = b.take_setup_cleanup() else {
            pair.a_cleanup.request_destroy();
            b.control().destroy();
            std::mem::forget((pair, b));
            panic!("actual B processor ownership unavailable; fixture retained");
        };
        pair.b = Some(b);
        pair.b_cleanup = Some(b_cleanup);
        pair
    }

    async fn close(mut self) -> Result<(), String> {
        self.a_cleanup.request_destroy();
        if let Some(b) = &self.b_cleanup {
            b.request_destroy();
        }
        self.a.take();
        self.b.take();
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            let a = self.a_cleanup.destroy_and_join().await;
            let b = match &mut self.b_cleanup {
                Some(b) => b.destroy_and_join().await,
                None => Ok(()),
            };
            a.and(b)
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            let error = format!("owned processor cleanup remains unqualified: {result:?}");
            // Do not discard retained task/registration owners on timeout or panic debt.
            std::mem::forget(self);
            return Err(error);
        }
        for socket in self.sockets.drain(..) {
            socket.close().await.map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

#[tokio::test(flavor = "current_thread")]
async fn setup_join_waits_for_real_processor_and_demux_removal() {
    let mut pair = OwnedPair::start().await;
    let duplicate_absent = pair.a.as_mut().unwrap().take_setup_cleanup().is_none();
    let registered_before = pair.a_cleanup.control.current_socket().is_some();
    pair.a.take();
    let outcome =
        tokio::time::timeout(Duration::from_secs(5), pair.a_cleanup.destroy_and_join()).await;
    let closed = pair.a_cleanup.control.is_closed();
    let unregistered = pair.a_cleanup.control.current_socket().is_none();
    let cleanup = pair.close().await;
    assert!(cleanup.is_ok(), "{cleanup:?}");
    assert!(duplicate_absent, "one task cannot have two join owners");
    assert!(
        registered_before,
        "fixture must exercise actual registered stream"
    );
    assert!(matches!(outcome, Ok(Ok(()))), "{outcome:?}");
    assert!(
        closed && unregistered,
        "normal wrapper must finish unregistering before success"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn retained_setup_join_preserves_normal_drop_accepted_write_drain() {
    let mut pair = OwnedPair::start().await;
    let payload = b"accepted before ordinary stream Drop";
    let exercise = tokio::time::timeout(Duration::from_secs(5), async {
        let a = pair.a.as_mut().unwrap();
        let count = poll_fn(|cx| Pin::new(&mut *a).poll_write(cx, payload)).await?;
        // On this current-thread executor no processor can run between the
        // Ready write, this observation, and Drop. The accepted bytes still await ACK.
        let ack_pending = a
            .pending_acks
            .front_mut()
            .is_some_and(|ack| matches!(ack.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        pair.a.take();
        let mut received = vec![0; payload.len()];
        pair.b.as_mut().unwrap().read_exact(&mut received).await?;
        // Observe the original DropAfterDrain path, without requesting Destroy.
        pair.a_cleanup.join_processor().await?;
        Ok::<_, io::Error>((count, ack_pending, received))
    })
    .await;
    let cleanup = pair.close().await;
    assert!(cleanup.is_ok(), "{cleanup:?}");
    let (count, ack_pending, received) =
        exercise.expect("bounded drain").expect("drained transport");
    assert_eq!(count, payload.len());
    assert!(
        ack_pending,
        "fixture must drop while accepted data is still unacknowledged"
    );
    assert_eq!(received, payload);
}

#[tokio::test(flavor = "current_thread")]
async fn route_socket_observation_rejects_split_commit_and_replacement() {
    let mut pair = OwnedPair::start().await;
    let exercise = async {
        let replacement = pair._runtime.create_socket().await?;
        replacement.bind("0.0.0.0:0".parse().unwrap()).await?;
        pair.sockets.push(replacement.clone());
        let control = pair.a_cleanup.control.clone();
        let before = control
            .route_snapshot()
            .ok_or_else(|| io::Error::other("missing initial route"))?;
        let original = control
            .socket_for_route(&before)
            .ok_or_else(|| io::Error::other("missing initial socket"))?;
        let mut change = control.begin_remote_change(&replacement, 52, before.remote_addr())?;
        // Deliberately split the two installations to exercise observation of inconsistent state.
        change
            .inner
            .lock()
            .unwrap()
            .commit_route_candidate(change.generation)?;
        let during = control
            .route_snapshot()
            .ok_or_else(|| io::Error::other("missing new route"))?;
        let old_registration = control
            .current_socket()
            .is_some_and(|socket| socket.is_same_socket(&original));
        let unresolved_is_none = control.socket_for_route(&during).is_none();
        let old_revision_is_none = control.socket_for_route(&before).is_none();
        change
            .registration
            .commit_candidate(change.generation, || Ok(()))?;
        change.finished = true;
        let after = control
            .route_snapshot()
            .ok_or_else(|| io::Error::other("missing committed route"))?;
        let current = control
            .socket_for_route(&after)
            .ok_or_else(|| io::Error::other("missing committed socket"))?;
        let replacement_matches =
            current.is_same_socket(&replacement) && !current.is_same_socket(&original);
        let wildcard = current
            .address()?
            .is_some_and(|address| address.ip().is_unspecified());
        let foreign = pair
            .b_cleanup
            .as_ref()
            .unwrap()
            .control
            .route_snapshot()
            .ok_or_else(|| io::Error::other("missing peer route"))?;
        let foreign_is_none = control.socket_for_route(&foreign).is_none();
        tokio::time::timeout(Duration::from_secs(5), pair.a_cleanup.destroy_and_join()).await??;
        let closed_is_none = control.socket_for_route(&after).is_none();
        Ok::<_, Box<dyn std::error::Error>>((
            old_registration,
            unresolved_is_none,
            old_revision_is_none,
            replacement_matches,
            wildcard,
            foreign_is_none,
            closed_is_none,
            before.remote_addr() == after.remote_addr(),
            !before.same_route(&after),
        ))
    }
    .await;
    let cleanup = pair.close().await;
    assert!(cleanup.is_ok(), "{cleanup:?}");
    let observed = exercise.expect("owned route observation fixture");
    assert_eq!(
        observed,
        (true, true, true, true, true, true, true, true, true)
    );
}
