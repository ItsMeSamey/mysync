//! Real retained Tokio task cancellation/closure; no TUN or OS networking is created.
use super::*;
use std::time::Duration;
use tokio::sync::oneshot;

fn owned_tasks(
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
    stop: watch::Sender<bool>,
) -> TunWorkers {
    let (commands, _commands) = mpsc::channel(1);
    let (_packets, packets) = mpsc::channel(1);
    let (_acks, acks) = mpsc::channel(1);
    TunWorkers {
        allocation: [7; 16],
        link: OwnedLinkName {
            index: 19,
            name: "testtun19".into(),
        },
        stop,
        commands: Some(commands),
        packets,
        acks,
        reader: Some(reader),
        writer: Some(writer),
        read_state: Arc::new(Mutex::new(ReaderState {
            device: None,
            failed: false,
        })),
        write_state: Arc::new(Mutex::new(WriterState {
            device: None,
            current: None,
            completed: None,
            abandoned: None,
            failed: false,
        })),
        joined: None,
        join_error: None,
    }
}

#[tokio::test]
async fn cancelled_join_retains_first_panic_and_still_joins_second_original_task() {
    let (stop, _) = watch::channel(false);
    let reader = tokio::spawn(async { panic!("owned synthetic reader panic") });
    let (release, held) = oneshot::channel::<()>();
    let writer = tokio::spawn(async {
        let _ = held.await;
    });
    let mut owned = owned_tasks(reader, writer, stop);
    // The first failure must become retained state before the second join suspends.
    let cancelled = tokio::time::timeout(Duration::from_millis(100), owned.join())
        .await
        .is_err();
    let retained_failure =
        owned.reader.is_none() && owned.join_error.is_some() && owned.writer.is_some();
    let released = release.send(()).is_ok();
    let failed_join = matches!(
        tokio::time::timeout(Duration::from_secs(2), owned.join()).await,
        Ok(Err(_))
    );
    assert!(cancelled && retained_failure && released && failed_join);
    assert!(owned.reader.is_none() && owned.writer.is_none());
    assert!(
        owned.joined.is_none(),
        "panic cannot mint ordinary I/O quiescence"
    );
    assert!(
        owned.join().await.is_err(),
        "repeated observation retains the original failure"
    );
}

#[tokio::test]
async fn stop_before_first_worker_poll_is_persistent_and_both_tasks_join() {
    let (stop, receiver) = watch::channel(false);
    let mut read_stop = receiver.clone();
    let mut write_stop = receiver;
    let reader = tokio::spawn(async move {
        stopping(&mut read_stop).await;
    });
    let writer = tokio::spawn(async move {
        stopping(&mut write_stop).await;
    });
    let mut owned = owned_tasks(reader, writer, stop);
    owned.request_stop();
    let joined = tokio::time::timeout(Duration::from_secs(2), owned.join())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(joined.allocation(), [7; 16]);
    assert_eq!(joined.link().index, 19);
    assert_eq!(joined.unknown(), None);
    assert!(owned.reader.is_none() && owned.writer.is_none());
    assert!(owned.join().await.is_ok());
}
