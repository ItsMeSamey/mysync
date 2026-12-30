//! Bounded socket pumps for one already authenticated controlled stream.
//!
//! The service coordinator owns peer/session generations, durable outcomes and
//! aggregate encoded-byte credits. This module owns only its socket directions.
//! A pump result is not remote process cleanup confirmation.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};

pub(super) const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
pub(super) const MAX_TCP_WINDOW: usize = 4;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum WireData {
    Payload { sequence: u64, bytes: Vec<u8> },
    Consumed { sequence: u64 },
    Eof { last_sequence: u64 },
}

#[derive(Debug, Default)]
pub(super) struct PumpOutcome {
    // An early closed stdin must not discard stdout still draining in the other
    // direction. The coordinator interprets this with authoritative host cleanup.
    pub(super) write_error: Option<String>,
}

enum WriteItem {
    Payload { sequence: u64, bytes: Vec<u8> },
    Eof,
}

async fn signalled(signal: &mut watch::Receiver<bool>) {
    loop {
        if *signal.borrow() {
            return;
        }
        if signal.changed().await.is_err() {
            return;
        }
    }
}

pub(super) async fn run(
    socket: TcpStream,
    incoming: mpsc::Receiver<WireData>,
    outgoing: mpsc::Sender<WireData>,
    abort: watch::Receiver<bool>,
    finish_read: watch::Receiver<bool>,
    finish_write: watch::Receiver<bool>,
) -> Result<PumpOutcome, String> {
    let (reader, writer) = socket.into_split();
    run_parts(
        reader,
        writer,
        incoming,
        outgoing,
        abort,
        finish_read,
        finish_write,
    )
    .await
}

// Generic halves let the ordinary backpressure regressions use a fixed-size
// duplex buffer and an observed Pending write, without OS buffer assumptions.
async fn run_parts<R, W>(
    reader: R,
    writer: W,
    incoming: mpsc::Receiver<WireData>,
    outgoing: mpsc::Sender<WireData>,
    abort: watch::Receiver<bool>,
    finish_read: watch::Receiver<bool>,
    finish_write: watch::Receiver<bool>,
) -> Result<PumpOutcome, String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    run_parts_window(
        reader,
        writer,
        incoming,
        outgoing,
        (abort, finish_read, finish_write),
        1,
    )
    .await
}

/// Only the TCP-v2 coordinator may select a larger, negotiated window. Terminal
/// streams and unnegotiated peers continue through `run` with one credit.
pub(super) async fn run_window(
    socket: TcpStream,
    incoming: mpsc::Receiver<WireData>,
    outgoing: mpsc::Sender<WireData>,
    abort: watch::Receiver<bool>,
    window: usize,
) -> Result<PumpOutcome, String> {
    let (reader, writer) = socket.into_split();
    let (_read, read_finished) = watch::channel(false);
    let (_write, write_finished) = watch::channel(false);
    run_parts_window(
        reader,
        writer,
        incoming,
        outgoing,
        (abort, read_finished, write_finished),
        window,
    )
    .await
}

// A private owned duplex shares the same bounded sequenced pump. It can
// be an in-process wake pair or a provider-owned Unix descriptor; neither
// opens a local listener or changes the native TCP fast path. Admission,
// descriptor ownership and retirement stay with the caller.
pub(super) async fn run_duplex_window<S>(
    socket:S,incoming:mpsc::Receiver<WireData>,
    outgoing:mpsc::Sender<WireData>,abort:watch::Receiver<bool>,window:usize,
)->Result<PumpOutcome,String>
where S:AsyncRead+AsyncWrite+Unpin
{
    let (reader,writer)=tokio::io::split(socket);
    let (_read,read_finished)=watch::channel(false);
    let (_write,write_finished)=watch::channel(false);
    run_parts_window(reader,writer,incoming,outgoing,(abort,read_finished,write_finished),window).await
}

async fn run_parts_window<R, W>(
    reader: R,
    writer: W,
    incoming: mpsc::Receiver<WireData>,
    outgoing: mpsc::Sender<WireData>,
    signals: (
        watch::Receiver<bool>,
        watch::Receiver<bool>,
        watch::Receiver<bool>,
    ),
    window: usize,
) -> Result<PumpOutcome, String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (mut abort, mut finish_read, mut finish_write) = signals;
    if !(1..=MAX_TCP_WINDOW).contains(&window) {
        return Err("controlled stream window is outside its bound".into());
    }
    let (write, write_items) = mpsc::channel(window);
    let (acknowledge, acknowledgements) = mpsc::channel(window);
    let (reader_finished, read_done) = oneshot::channel();
    let (writer_finished, write_done) = oneshot::channel();
    let outbound_pending = AtomicU64::new(0);
    let inbound_consumed = AtomicU64::new(0);
    let reader = async {
        let result = tokio::select! {
            biased;
            _ = signalled(&mut finish_read) => Ok(()),
            result = read_socket(reader, outgoing.clone(), acknowledgements, &outbound_pending, window) => result,
        };
        let _ = reader_finished.send(());
        result
    };
    let writer = async {
        let result = tokio::select! {
            biased;
            _ = signalled(&mut finish_write) => Ok(None),
            result = write_socket(writer, write_items, outgoing.clone(), &inbound_consumed) => result,
        };
        let _ = writer_finished.send(());
        result
    };
    let dispatch = dispatch(
        incoming,
        write,
        acknowledge,
        read_done,
        write_done,
        (&outbound_pending, &inbound_consumed),
        window,
    );
    // These are owned futures, not independently spawned tasks. Aborting or
    // failing their parent drops both halves and every retained payload together.
    tokio::select! {
        biased;
        _ = signalled(&mut abort) => Ok(PumpOutcome::default()),
        result = async { tokio::try_join!(dispatch, reader, writer) } => {
            let (_, _, write_error) = result?;
            Ok(PumpOutcome { write_error })
        }
    }
}

async fn read_socket<R: AsyncRead + Unpin>(
    mut reader: R,
    outgoing: mpsc::Sender<WireData>,
    mut acknowledgements: mpsc::Receiver<u64>,
    pending: &AtomicU64,
    window: usize,
) -> Result<(), String> {
    // Keep the fixed buffer out of nested async future frames.
    let mut buffer = vec![0; MAX_PAYLOAD_BYTES].into_boxed_slice();
    let mut last_sequence = 0_u64;
    let mut last_consumed = 0_u64;
    let mut eof = false;
    loop {
        if eof && last_consumed == last_sequence {
            outgoing
                .send(WireData::Eof { last_sequence })
                .await
                .map_err(|_| "controlled stream coordinator closed")?;
            return Ok(());
        }
        tokio::select! {
            biased;
            consumed = acknowledgements.recv(), if last_consumed < last_sequence => {
                match consumed {
                    Some(sequence) if last_consumed.checked_add(1) == Some(sequence) && sequence <= last_sequence => last_consumed = sequence,
                    _ => return Err("controlled output lost its exact consumption acknowledgement".into()),
                }
            }
            count = reader.read(&mut buffer), if !eof && last_sequence - last_consumed < window as u64 => {
                let count = count.map_err(|error| format!("controlled socket read failed: {error}"))?;
                if count == 0 {
                    eof = true;
                    continue;
                }
                let sequence = last_sequence.checked_add(1).ok_or("controlled output sequence exhausted")?;
                pending.store(sequence, Ordering::Release);
                outgoing.send(WireData::Payload { sequence, bytes: buffer[..count].to_vec() })
                    .await.map_err(|_| "controlled stream coordinator closed")?;
                last_sequence = sequence;
            }
        }
    }
}

async fn write_socket<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut incoming: mpsc::Receiver<WriteItem>,
    outgoing: mpsc::Sender<WireData>,
    pending: &AtomicU64,
) -> Result<Option<String>, String> {
    while let Some(item) = incoming.recv().await {
        match item {
            WriteItem::Payload { sequence, bytes } => {
                // This exact write future retains its accepted prefix until it
                // completes, or its own direction is explicitly retired.
                if let Err(error) = writer.write_all(&bytes).await {
                    return Ok(Some(format!("controlled socket write failed: {error}")));
                }
                // Record local consumption before publishing its acknowledgement.
                pending.store(sequence, Ordering::Release);
                outgoing
                    .send(WireData::Consumed { sequence })
                    .await
                    .map_err(|_| "controlled stream coordinator closed")?;
            }
            WriteItem::Eof => {
                return Ok(writer
                    .shutdown()
                    .await
                    .err()
                    .map(|error| format!("controlled socket shutdown failed: {error}")));
            }
        }
    }
    Err("controlled input dispatcher closed before EOF".into())
}

async fn dispatch(
    mut incoming: mpsc::Receiver<WireData>,
    write: mpsc::Sender<WriteItem>,
    acknowledge: mpsc::Sender<u64>,
    mut read_done: oneshot::Receiver<()>,
    mut write_done: oneshot::Receiver<()>,
    counters: (&AtomicU64, &AtomicU64),
    window: usize,
) -> Result<(), String> {
    let (outbound_pending, inbound_consumed) = counters;
    let mut reader_finished = false;
    let mut writer_finished = false;
    let mut last_input = 0_u64;
    let mut last_consumed = 0_u64;
    let mut input_eof = false;
    while !reader_finished || !writer_finished {
        tokio::select! {
            biased;
            _ = &mut read_done, if !reader_finished => reader_finished = true,
            _ = &mut write_done, if !writer_finished => writer_finished = true,
            message = incoming.recv() => match message.ok_or("controlled stream route closed before its pumps settled")? {
                WireData::Consumed { sequence } => {
                    if reader_finished || sequence <= last_consumed { continue; }
                    if sequence > outbound_pending.load(Ordering::Acquire) || last_consumed.checked_add(1) != Some(sequence) {
                        return Err("controlled output acknowledgement does not match the pending chunk".into());
                    }
                    acknowledge.try_send(sequence).map_err(|_| "controlled output acknowledgement exceeded its bound")?;
                    last_consumed = sequence;
                }
                WireData::Payload { sequence, bytes } => {
                    if writer_finished { continue; } // No ACK for bytes belonging to a retired stdin direction.
                    if input_eof || bytes.is_empty() || bytes.len() > MAX_PAYLOAD_BYTES || last_input.checked_add(1) != Some(sequence) {
                        return Err("invalid controlled input payload or sequence".into());
                    }
                    if sequence - inbound_consumed.load(Ordering::Acquire) > window as u64 {
                        return Err("controlled input exceeded its negotiated outstanding chunks".into());
                    }
                    write.try_send(WriteItem::Payload { sequence, bytes }).map_err(|_| "controlled input exceeded its bounded writer")?;
                    last_input = sequence;
                }
                WireData::Eof { last_sequence } => {
                    if writer_finished { continue; }
                    if last_sequence != last_input || inbound_consumed.load(Ordering::Acquire) != last_input {
                        return Err("controlled input EOF preceded consumption of its final chunk".into());
                    }
                    if !input_eof {
                        write.try_send(WriteItem::Eof).map_err(|_| "controlled EOF exceeded its bounded writer")?;
                        input_eof = true;
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::time::Duration;
    use tokio::net::TcpListener;

    async fn bounded<F: Future>(future: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(5), future)
            .await
            .expect("owned controlled pump scenario timed out")
    }

    struct ObservePending<W> {
        inner: W,
        pending: Option<oneshot::Sender<()>>,
    }
    impl<W: AsyncWrite + Unpin> AsyncWrite for ObservePending<W> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            context: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            let result = Pin::new(&mut self.inner).poll_write(context, bytes);
            if result.is_pending()
                && let Some(pending) = self.pending.take()
            {
                let _ = pending.send(());
            }
            result
        }
        fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(context)
        }
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            context: &mut Context<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(context)
        }
    }
    struct ClosedWriter;
    impl AsyncWrite for ClosedWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "closed fixture stdin",
            )))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn blocked_writer_keeps_opposite_acknowledgement_and_abort_independent() {
        for window in [1, 4] {
            let (mut source, reader) = tokio::io::duplex(16);
            source.write_all(b"cmd").await.unwrap();
            source.shutdown().await.unwrap();
            let (writer, mut sink) = tokio::io::duplex(16);
            let (pending, observed_pending) = oneshot::channel();
            let writer = ObservePending {
                inner: writer,
                pending: Some(pending),
            };
            let (input, incoming) = mpsc::channel(2);
            let (outgoing, mut output) = mpsc::channel(2);
            let (abort, aborted) = watch::channel(false);
            let (_finish_read, read_finished) = watch::channel(false);
            let (_finish_write, write_finished) = watch::channel(false);
            let pump = run_parts_window(
                reader,
                writer,
                incoming,
                outgoing,
                (aborted, read_finished, write_finished),
                window,
            );
            let peer = async move {
                input
                    .send(WireData::Payload {
                        sequence: 1,
                        bytes: vec![b'x'; 64],
                    })
                    .await
                    .unwrap();
                match output.recv().await.unwrap() {
                    WireData::Payload { sequence: 1, bytes } => assert_eq!(bytes, b"cmd"),
                    frame => panic!("unexpected outbound frame: {frame:?}"),
                }
                observed_pending.await.unwrap(); // Actual fixed-buffer write reached Pending after a 16-byte prefix.
                input
                    .send(WireData::Consumed { sequence: 1 })
                    .await
                    .unwrap();
                assert!(matches!(
                    output.recv().await.unwrap(),
                    WireData::Eof { last_sequence: 1 }
                ));
                abort.send(true).unwrap();
                let mut accepted = Vec::new();
                sink.read_to_end(&mut accepted).await.unwrap();
                assert_eq!(accepted, vec![b'x'; 16]); // Explicit abort preserves only the already accepted prefix.
                assert!(!matches!(output.try_recv(), Ok(WireData::Consumed { .. })));
                input
            };
            let (result, _input) = bounded(async { tokio::join!(pump, peer) }).await;
            assert!(result.unwrap().write_error.is_none());
        }
    }

    async fn negotiated_window_scenario(cancel: bool) {
        let payload = vec![0x71; 5 * MAX_PAYLOAD_BYTES];
        let (mut source, reader) = tokio::io::duplex(payload.len());
        source.write_all(&payload).await.unwrap();
        source.shutdown().await.unwrap();
        let (writer, mut sink) = tokio::io::duplex(16);
        let (input, incoming) = mpsc::channel(8);
        let (outgoing, mut output) = mpsc::channel(8);
        let (abort, aborted) = watch::channel(false);
        let (_read, read_finished) = watch::channel(false);
        let (_write, write_finished) = watch::channel(false);
        let pump = run_parts_window(
            reader,
            writer,
            incoming,
            outgoing,
            (aborted, read_finished, write_finished),
            4,
        );
        tokio::pin!(pump);
        macro_rules! next {
            () => {
                tokio::select! {
                    result = &mut pump => panic!("pump ended before peer settled: {result:?}"),
                    item = output.recv() => item.unwrap(),
                }
            };
        }
        for expected in 1..=4 {
            assert!(matches!(next!(), WireData::Payload { sequence, bytes }
                if sequence == expected && bytes == vec![0x71; MAX_PAYLOAD_BYTES]));
        }
        // Drive the original future to Pending: the fifth ready chunk must not
        // cross the four-credit boundary, with no timing sleep or OS-buffer guess.
        std::future::poll_fn(|cx| {
            assert!(pump.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert!(matches!(
            output.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        if cancel {
            abort.send_replace(true);
            assert!(pump.await.unwrap().write_error.is_none());
            assert_eq!(sink.read(&mut [0; 1]).await.unwrap(), 0);
            return;
        }
        input
            .send(WireData::Consumed { sequence: 1 })
            .await
            .unwrap();
        assert!(matches!(next!(), WireData::Payload { sequence: 5, bytes }
            if bytes == vec![0x71; MAX_PAYLOAD_BYTES]));
        input
            .send(WireData::Consumed { sequence: 1 })
            .await
            .unwrap(); // duplicate grants zero
        for sequence in 2..=4 {
            input.send(WireData::Consumed { sequence }).await.unwrap();
        }
        std::future::poll_fn(|cx| {
            assert!(pump.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert!(
            matches!(output.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
            "EOF must wait for consumption of the last chunk"
        );
        input
            .send(WireData::Consumed { sequence: 5 })
            .await
            .unwrap();
        assert!(matches!(next!(), WireData::Eof { last_sequence: 5 }));
        input
            .send(WireData::Eof { last_sequence: 0 })
            .await
            .unwrap();
        assert!(pump.await.unwrap().write_error.is_none());
        assert_eq!(sink.read(&mut [0; 1]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn half_close_drains_both_directions_and_duplicate_ack_does_not_advance_credit() {
        bounded(negotiated_window_scenario(false)).await;
        bounded(negotiated_window_scenario(true)).await;
        let payload = vec![0x35; MAX_PAYLOAD_BYTES + 11 * 1024];
        let (mut source, reader) = tokio::io::duplex(2 * MAX_PAYLOAD_BYTES);
        source.write_all(&payload).await.unwrap();
        source.shutdown().await.unwrap();
        let (writer, mut sink) = tokio::io::duplex(MAX_PAYLOAD_BYTES);
        let (input, incoming) = mpsc::channel(2);
        let (outgoing, mut output) = mpsc::channel(2);
        let (_abort, aborted) = watch::channel(false);
        let (_finish_read, read_finished) = watch::channel(false);
        let (_finish_write, write_finished) = watch::channel(false);
        let pump = run_parts(
            reader,
            writer,
            incoming,
            outgoing,
            aborted,
            read_finished,
            write_finished,
        );
        let peer = async move {
            input
                .send(WireData::Payload {
                    sequence: 1,
                    bytes: vec![0x6b; 48 * 1024],
                })
                .await
                .unwrap();
            let mut received = Vec::new();
            let mut last = 0;
            let mut eof = false;
            let mut consumed = false;
            while !eof || !consumed {
                match output.recv().await.unwrap() {
                    WireData::Payload { sequence, bytes } => {
                        assert_eq!(sequence, last + 1);
                        assert!(!bytes.is_empty() && bytes.len() <= MAX_PAYLOAD_BYTES);
                        received.extend_from_slice(&bytes);
                        last = sequence;
                        input.send(WireData::Consumed { sequence }).await.unwrap();
                        if sequence == 1 {
                            input.send(WireData::Consumed { sequence }).await.unwrap();
                        }
                    }
                    WireData::Consumed { sequence: 1 } => {
                        assert!(!consumed);
                        consumed = true;
                        input
                            .send(WireData::Eof { last_sequence: 1 })
                            .await
                            .unwrap();
                    }
                    WireData::Eof { last_sequence } => {
                        assert_eq!(last_sequence, last);
                        eof = true;
                    }
                    frame => panic!("unexpected frame: {frame:?}"),
                }
            }
            assert_eq!(received, payload);
            input
        };
        let receive = async {
            let mut bytes = Vec::new();
            sink.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, vec![0x6b; 48 * 1024]);
        };
        let (result, _input, ()) = bounded(async { tokio::join!(pump, peer, receive) }).await;
        assert!(result.unwrap().write_error.is_none());
    }

    #[tokio::test]
    async fn early_closed_stdin_keeps_accepted_output_until_its_ack_and_eof() {
        let (mut source, reader) = tokio::io::duplex(64);
        source.write_all(b"accepted output tail").await.unwrap();
        source.shutdown().await.unwrap();
        let (input, incoming) = mpsc::channel(2);
        let (outgoing, mut output) = mpsc::channel(2);
        let (_abort, aborted) = watch::channel(false);
        let (_finish_read, read_finished) = watch::channel(false);
        let (_finish_write, write_finished) = watch::channel(false);
        input
            .send(WireData::Payload {
                sequence: 1,
                bytes: b"late stdin".to_vec(),
            })
            .await
            .unwrap();
        let pump = run_parts(
            reader,
            ClosedWriter,
            incoming,
            outgoing,
            aborted,
            read_finished,
            write_finished,
        );
        let peer = async move {
            match output.recv().await.unwrap() {
                WireData::Payload { sequence: 1, bytes } => {
                    assert_eq!(bytes, b"accepted output tail")
                }
                frame => panic!("lost output after stdin close: {frame:?}"),
            }
            input
                .send(WireData::Consumed { sequence: 1 })
                .await
                .unwrap();
            assert!(matches!(
                output.recv().await.unwrap(),
                WireData::Eof { last_sequence: 1 }
            ));
            input
        };
        let (result, _input) = bounded(async { tokio::join!(pump, peer) }).await;
        assert!(
            result
                .unwrap()
                .write_error
                .unwrap()
                .contains("closed fixture stdin")
        );
    }

    #[tokio::test]
    async fn confirmed_direction_finish_does_not_truncate_the_other_direction() {
        for stop_read in [true, false] {
            let (mut source, reader) = tokio::io::duplex(64);
            if !stop_read {
                source.write_all(b"stdout tail").await.unwrap();
                source.shutdown().await.unwrap();
            }
            let (writer, mut sink) = tokio::io::duplex(64);
            let (input, incoming) = mpsc::channel(2);
            let (outgoing, mut output) = mpsc::channel(2);
            let (_abort, aborted) = watch::channel(false);
            let (_finish_read, read_finished) = watch::channel(stop_read);
            let (_finish_write, write_finished) = watch::channel(!stop_read);
            let pump = run_parts(
                reader,
                writer,
                incoming,
                outgoing,
                aborted,
                read_finished,
                write_finished,
            );
            let peer = async move {
                if stop_read {
                    input
                        .send(WireData::Payload {
                            sequence: 1,
                            bytes: b"remaining output".to_vec(),
                        })
                        .await
                        .unwrap();
                    assert!(matches!(
                        output.recv().await.unwrap(),
                        WireData::Consumed { sequence: 1 }
                    ));
                    input
                        .send(WireData::Eof { last_sequence: 1 })
                        .await
                        .unwrap();
                    let mut bytes = Vec::new();
                    sink.read_to_end(&mut bytes).await.unwrap();
                    assert_eq!(bytes, b"remaining output");
                } else {
                    match output.recv().await.unwrap() {
                        WireData::Payload { sequence: 1, bytes } => {
                            assert_eq!(bytes, b"stdout tail")
                        }
                        frame => panic!("stopped the wrong direction: {frame:?}"),
                    }
                    input
                        .send(WireData::Consumed { sequence: 1 })
                        .await
                        .unwrap();
                    assert!(matches!(
                        output.recv().await.unwrap(),
                        WireData::Eof { last_sequence: 1 }
                    ));
                    let mut bytes = Vec::new();
                    sink.read_to_end(&mut bytes).await.unwrap();
                    assert!(bytes.is_empty());
                }
                input
            };
            let (result, _input) = bounded(async { tokio::join!(pump, peer) }).await;
            assert!(result.unwrap().write_error.is_none());
        }
    }

    async fn reject_over_window() {
        let (_source, reader) = tokio::io::duplex(16);
        let (writer, mut sink) = tokio::io::duplex(16);
        let (pending, observed_pending) = oneshot::channel();
        let writer = ObservePending {
            inner: writer,
            pending: Some(pending),
        };
        let (input, incoming) = mpsc::channel(8);
        let (outgoing, mut output) = mpsc::channel(8);
        let (_abort, aborted) = watch::channel(false);
        let (_read, read_finished) = watch::channel(false);
        let (_write, write_finished) = watch::channel(false);
        let pump = run_parts_window(
            reader,
            writer,
            incoming,
            outgoing,
            (aborted, read_finished, write_finished),
            4,
        );
        let peer = async {
            input
                .send(WireData::Payload {
                    sequence: 1,
                    bytes: vec![3; 64],
                })
                .await
                .unwrap();
            observed_pending.await.unwrap();
            for sequence in 2..=5 {
                input
                    .send(WireData::Payload {
                        sequence,
                        bytes: vec![3; 64],
                    })
                    .await
                    .unwrap();
            }
        };
        let (result, ()) = tokio::join!(pump, peer);
        assert!(result.unwrap_err().contains("negotiated outstanding"));
        assert!(!matches!(output.try_recv(), Ok(WireData::Consumed { .. })));
        let mut accepted = Vec::new();
        sink.read_to_end(&mut accepted).await.unwrap();
        assert_eq!(accepted, vec![3; 16]);
    }

    #[tokio::test]
    async fn invalid_sequence_or_early_eof_never_produces_a_consumed_ack() {
        bounded(reject_over_window()).await;
        let invalid = [
            WireData::Payload {
                sequence: 2,
                bytes: vec![1],
            },
            WireData::Eof { last_sequence: 1 },
            WireData::Consumed { sequence: 1 },
        ];
        for frame in invalid {
            let (_source, reader) = tokio::io::duplex(16);
            let (writer, mut sink) = tokio::io::duplex(16);
            let (input, incoming) = mpsc::channel(2);
            let (outgoing, mut output) = mpsc::channel(2);
            let (_abort, aborted) = watch::channel(false);
            let (_finish_read, read_finished) = watch::channel(false);
            let (_finish_write, write_finished) = watch::channel(false);
            input.send(frame).await.unwrap();
            let result = bounded(run_parts(
                reader,
                writer,
                incoming,
                outgoing,
                aborted,
                read_finished,
                write_finished,
            ))
            .await;
            assert!(result.is_err());
            assert!(output.recv().await.is_none());
            let mut bytes = Vec::new();
            sink.read_to_end(&mut bytes).await.unwrap();
            assert!(bytes.is_empty());
        }
    }

    #[tokio::test]
    async fn raw_socket_half_close_keeps_the_output_direction_alive() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let (connected, accepted) = tokio::join!(TcpStream::connect(address), listener.accept());
        let mut application = connected.unwrap();
        let socket = accepted.unwrap().0;
        let (input, incoming) = mpsc::channel(2);
        let (outgoing, mut output) = mpsc::channel(2);
        let (_abort, aborted) = watch::channel(false);
        let (_finish_read, read_finished) = watch::channel(false);
        let (_finish_write, write_finished) = watch::channel(false);
        let pump = run(
            socket,
            incoming,
            outgoing,
            aborted,
            read_finished,
            write_finished,
        );
        let app = async {
            application.write_all(b"command").await.unwrap();
            application.shutdown().await.unwrap();
            let mut bytes = Vec::new();
            application.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, b"completed output");
        };
        let peer = async move {
            let mut input_bytes = Vec::new();
            let mut last = 0;
            loop {
                match output.recv().await.unwrap() {
                    WireData::Payload { sequence, bytes } => {
                        assert_eq!(sequence, last + 1);
                        last = sequence;
                        input_bytes.extend(bytes);
                        input.send(WireData::Consumed { sequence }).await.unwrap();
                    }
                    WireData::Eof { last_sequence } => {
                        assert_eq!(last_sequence, last);
                        break;
                    }
                    frame => panic!("unexpected input frame: {frame:?}"),
                }
            }
            assert_eq!(input_bytes, b"command");
            input
                .send(WireData::Payload {
                    sequence: 1,
                    bytes: b"completed output".to_vec(),
                })
                .await
                .unwrap();
            assert!(matches!(
                output.recv().await.unwrap(),
                WireData::Consumed { sequence: 1 }
            ));
            input
                .send(WireData::Eof { last_sequence: 1 })
                .await
                .unwrap();
            input
        };
        let (result, (), _input) = bounded(async { tokio::join!(pump, app, peer) }).await;
        assert!(result.unwrap().write_error.is_none());
    }
}
