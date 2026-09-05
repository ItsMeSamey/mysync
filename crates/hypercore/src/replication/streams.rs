//! Rust-native streaming and range-download primitives matching Hypercore 11 semantics.

use std::sync::{
    Arc, Mutex as StdMutex,
    atomic::{AtomicBool, Ordering},
};

#[cfg(test)]
use futures::TryStreamExt;
use futures::{
    FutureExt, StreamExt,
    stream::{self, BoxStream},
};

use crate::{AppendOutcome, HypercoreError};

use super::replicator::RangeRef;
use super::{ReadOptions, RequestContext, SharedCore, UpdateOptions};

/// Options for [`SharedCore::create_read_stream`].
#[derive(Debug, Clone)]
pub struct ReadStreamOptions {
    /// First block index to emit.
    pub start: u64,
    /// Exclusive block end. When set, `live` is ignored.
    pub end: Option<u64>,
    /// Keep waiting for future blocks when no explicit end is set.
    pub live: bool,
    /// Capture the current length when the stream opens. Enabled by default for non-live streams.
    pub snapshot: bool,
    /// Per-read wait override.
    pub wait: Option<bool>,
    /// Per-read timeout override in milliseconds.
    pub timeout_ms: Option<u64>,
}

impl Default for ReadStreamOptions {
    fn default() -> Self {
        Self {
            start: 0,
            end: None,
            live: false,
            snapshot: true,
            wait: None,
            timeout_ms: None,
        }
    }
}

/// Options for [`SharedCore::create_byte_stream`].
#[derive(Debug, Clone)]
pub struct ByteStreamOptions {
    /// Logical byte offset to begin at.
    pub byte_offset: u64,
    /// Number of logical bytes to emit. `None` means from `byte_offset` to the current head.
    pub byte_length: Option<u64>,
    /// Hypercore JS-compatible prefetch hint. Block delivery never waits on lookahead.
    pub prefetch: usize,
}

impl Default for ByteStreamOptions {
    fn default() -> Self {
        Self {
            byte_offset: 0,
            byte_length: None,
            prefetch: 32,
        }
    }
}

/// Options for a cancellable range download.
#[derive(Debug, Clone, Default)]
pub struct DownloadOptions {
    /// First block in a contiguous range.
    pub start: u64,
    /// Exclusive end of a contiguous range.
    pub end: Option<u64>,
    /// Range length. When present, this takes precedence over `end`, matching Hypercore JS.
    pub length: Option<u64>,
    /// Explicit block list. When present, contiguous range fields are ignored.
    pub blocks: Option<Vec<u64>>,
    /// Fetch strictly in ascending request order rather than with bounded concurrency.
    pub linear: bool,
    /// Optional active-request context. `None` attaches the range to this
    /// session's default request group, matching Hypercore JS.
    pub context: Option<RequestContext>,
}

/// Writable Hypercore stream facade.
#[derive(Debug, Clone)]
pub struct WriteStream {
    core: SharedCore,
    closed: Arc<AtomicBool>,
}

impl WriteStream {
    /// Append one block.
    pub async fn write(&self, block: impl AsRef<[u8]>) -> Result<AppendOutcome, HypercoreError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(HypercoreError::SessionClosed {
                context: "Hypercore write stream is closed".into(),
            });
        }
        self.core.append(block.as_ref()).await
    }

    /// Append one batch with a single tree/signature update.
    pub async fn write_batch<A: AsRef<[u8]>, B: AsRef<[A]>>(
        &self,
        batch: B,
    ) -> Result<AppendOutcome, HypercoreError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(HypercoreError::SessionClosed {
                context: "Hypercore write stream is closed".into(),
            });
        }
        self.core.append_batch(batch).await
    }

    /// Flush pending state and close only this stream, not the Hypercore session.
    pub async fn close(&self) -> Result<(), HypercoreError> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.core.flush().await
    }
}

/// Cancellable Hypercore range download.
#[derive(Debug, Clone)]
pub struct Download {
    core: SharedCore,
    options: DownloadOptions,
    cancelled: Arc<AtomicBool>,
    settled: Arc<StdMutex<Option<bool>>>,
    cancel_tx: async_broadcast::Sender<()>,
    cancel_rx: async_broadcast::InactiveReceiver<()>,
    range: Arc<StdMutex<Option<RangeRef>>>,
}

impl Download {
    /// Wait until the Download has passed its opening barrier and owns a range.
    ///
    /// Pinned Hypercore's `Download._open()` calls `Replicator.addRange()` but
    /// does not await the queued scheduler update. `ready()` therefore exposes
    /// attachment, not completion/reconciliation of an already-local range.
    pub async fn ready(&self) -> Result<(), HypercoreError> {
        if self.cancelled.load(Ordering::Acquire) {
            return Ok(());
        }
        self.ensure_range_registered().await
    }

    /// Wait until all requested blocks are locally available.
    pub async fn done(&self) -> Result<bool, HypercoreError> {
        if let Some(settled) = *self
            .settled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            return Ok(settled);
        }
        if let Err(error) = self.ready().await {
            if matches!(error, HypercoreError::RequestCancelled) {
                *self
                    .settled
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(false);
                return Ok(false);
            }
            return Err(error);
        }
        if self.cancelled.load(Ordering::Acquire) {
            *self
                .settled
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(false);
            return Ok(false);
        }
        let result = self.done_inner().await;
        self.range
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        match result {
            Ok(()) => {
                *self
                    .settled
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(true);
                Ok(true)
            }
            Err(HypercoreError::RequestCancelled) => {
                *self
                    .settled
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(false);
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    async fn done_inner(&self) -> Result<(), HypercoreError> {
        if let Some(blocks) = self.options.blocks.as_ref() {
            return self.wait_for_blocks(blocks).await;
        }
        // JS represents an open-ended download as a live range, not as a
        // finite range ending at Number.MAX_SAFE_INTEGER. Keep only the
        // authenticated head in flight and wait for later head growth or
        // cancellation. This bounds memory/work independently of u64::MAX.
        if self.options.length.is_none() && self.options.end.is_none() {
            let mut cursor = self.options.start;
            loop {
                self.check_cancelled()?;
                let head = self.core.length().await?;
                if cursor < head && self.core.has_range(cursor, head).await? {
                    cursor = head;
                    continue;
                }

                let mut cancel = self.cancel_rx.activate_cloned();
                self.check_cancelled()?;
                let cancelled = cancel.recv().fuse();
                let tick = futures_timer::Delay::new(std::time::Duration::from_millis(25)).fuse();
                futures::pin_mut!(cancelled, tick);
                futures::select! {
                    _ = cancelled => return Err(HypercoreError::RequestCancelled),
                    _ = tick => self.core.reschedule_replication().await?,
                }
            }
        }
        let end = self.range_end()?;
        self.wait_for_range(self.options.start, end).await
    }

    async fn ensure_range_registered(&self) -> Result<(), HypercoreError> {
        if self
            .range
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
        {
            return Ok(());
        }
        let (start, end) = self.registration_frame()?;
        let range = self
            .core
            .register_download_range(
                start,
                end,
                self.options.linear,
                self.options.blocks.clone(),
                self.options.context.as_ref(),
            )
            .await?;
        let mut slot = self
            .range
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_none() {
            *slot = Some(range);
        }
        Ok(())
    }

    fn registration_frame(&self) -> Result<(u64, Option<u64>), HypercoreError> {
        match self.options.blocks.as_ref() {
            // JS addRange resets the frame to block-array indexes when a blocks
            // list is supplied, ignoring start/end/length entirely.
            Some(blocks) => Ok((0, Some(blocks.len() as u64))),
            None => Ok((
                self.options.start,
                match (self.options.length, self.options.end) {
                    (Some(length), _) => {
                        Some(self.options.start.checked_add(length).ok_or_else(|| {
                            HypercoreError::BadArgument {
                                context: "Download range overflows u64".into(),
                            }
                        })?)
                    }
                    (None, end) => end,
                },
            )),
        }
    }

    fn try_register_now(&self) {
        if self.cancelled.load(Ordering::Acquire)
            || self
                .range
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_some()
        {
            return;
        }
        let Ok((start, end)) = self.registration_frame() else {
            return;
        };
        let Ok(range) = self.core.register_download_range_now(
            start,
            end,
            self.options.linear,
            self.options.blocks.clone(),
            self.options.context.as_ref(),
        ) else {
            return;
        };
        let mut slot = self
            .range
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_none() {
            *slot = Some(range);
        }
    }

    async fn wait_for_range(&self, start: u64, end: u64) -> Result<(), HypercoreError> {
        if start >= end {
            return Ok(());
        }
        loop {
            self.check_cancelled()?;
            if self.core.has_range(start, end).await? {
                return Ok(());
            }
            let mut cancel = self.cancel_rx.activate_cloned();
            self.check_cancelled()?;
            let cancelled = cancel.recv().fuse();
            let tick = futures_timer::Delay::new(std::time::Duration::from_millis(25)).fuse();
            futures::pin_mut!(cancelled, tick);
            futures::select! {
                _ = cancelled => return Err(HypercoreError::RequestCancelled),
                _ = tick => self.core.reschedule_replication().await?,
            }
        }
    }

    async fn wait_for_blocks(&self, blocks: &[u64]) -> Result<(), HypercoreError> {
        loop {
            self.check_cancelled()?;
            let mut complete = true;
            for &index in blocks {
                if !self.core.has(index).await? {
                    complete = false;
                    break;
                }
            }
            if complete {
                return Ok(());
            }

            let mut cancel = self.cancel_rx.activate_cloned();
            self.check_cancelled()?;
            let cancelled = cancel.recv().fuse();
            let tick = futures_timer::Delay::new(std::time::Duration::from_millis(25)).fuse();
            futures::pin_mut!(cancelled, tick);
            futures::select! {
                _ = cancelled => return Err(HypercoreError::RequestCancelled),
                _ = tick => self.core.reschedule_replication().await?,
            }
        }
    }

    /// Deprecated JS `downloaded()` equivalent.
    pub async fn downloaded(&self) -> Result<bool, HypercoreError> {
        self.done().await
    }

    /// Cancel this range and wake any in-flight reads.
    pub fn destroy(&self) {
        if self
            .settled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
        {
            return;
        }
        self.cancelled.store(true, Ordering::Release);
        self.range
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let _ = self.cancel_tx.try_broadcast(());
    }

    /// Alias for [`Download::destroy`].
    pub fn cancel(&self) {
        self.destroy();
    }

    fn range_end(&self) -> Result<u64, HypercoreError> {
        let end = match (self.options.length, self.options.end) {
            (Some(length), _) => self.options.start.checked_add(length).ok_or_else(|| {
                HypercoreError::BadArgument {
                    context: "Download range overflows u64".into(),
                }
            })?,
            (None, Some(end)) => end,
            // Open-ended ranges are handled by `done()` as live ranges.
            (None, None) => self.options.start,
        };
        Ok(end.max(self.options.start))
    }

    fn check_cancelled(&self) -> Result<(), HypercoreError> {
        if self.cancelled.load(Ordering::Acquire) {
            Err(HypercoreError::RequestCancelled)
        } else {
            Ok(())
        }
    }
}

#[derive(Debug)]
struct ByteState {
    core: SharedCore,
    next_index: u64,
    first_offset: u64,
    remaining: u64,
    prefetch: usize,
    range: Option<RangeRef>,
}

impl SharedCore {
    /// Create a block stream with Hypercore's snapshot/live/end behavior.
    pub async fn create_read_stream(
        &self,
        options: ReadStreamOptions,
    ) -> Result<BoxStream<'static, Result<Vec<u8>, HypercoreError>>, HypercoreError> {
        if options.end.is_none() {
            self.update(UpdateOptions::default()).await?;
        } else {
            self.ready().await?;
        }
        let live = options.end.is_none() && options.live;
        let fixed_end = if let Some(end) = options.end {
            Some(end)
        } else if !live && options.snapshot {
            Some(self.length().await?)
        } else {
            None
        };
        let read = ReadOptions {
            wait: options.wait,
            // Hypercore JS uses `opts.timeout || core.timeout` here rather
            // than the general per-call timeout semantics. An explicit zero
            // therefore falls back to the session timeout instead of disabling it.
            timeout_ms: options.timeout_ms.filter(|timeout| *timeout != 0),
            ..ReadOptions::default()
        };
        let state = (self.clone(), options.start, fixed_end, live, read);
        Ok(
            stream::try_unfold(state, |(core, index, fixed_end, live, read)| async move {
                let end = match fixed_end {
                    Some(end) => end,
                    None if live => u64::MAX,
                    None => core.length().await?,
                };
                if index >= end {
                    return Ok(None);
                }
                let Some(block) = core.get_with_options(index, read.clone()).await? else {
                    return Ok(None);
                };
                Ok(Some((block, (core, index + 1, fixed_end, live, read))))
            })
            .boxed(),
        )
    }

    /// Create a writable stream facade over this session.
    pub fn create_write_stream(&self) -> WriteStream {
        WriteStream {
            core: self.clone(),
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Create a logical byte stream. Encryption padding is excluded by `seek`/`get`.
    pub async fn create_byte_stream(
        &self,
        options: ByteStreamOptions,
    ) -> Result<BoxStream<'static, Result<Vec<u8>, HypercoreError>>, HypercoreError> {
        if options.byte_length.is_none() {
            self.update(UpdateOptions::default()).await?;
        }
        let remaining = match options.byte_length {
            Some(length) => length,
            None => {
                let logical = self.byte_length().await?;
                if logical <= 0 {
                    0
                } else {
                    (logical as u64).saturating_sub(options.byte_offset)
                }
            }
        };
        if remaining == 0 {
            return Ok(stream::empty().boxed());
        }
        let (next_index, first_offset) = if options.byte_offset == 0 {
            // Hypercore JS starts ByteStream at block zero directly. It only
            // calls seek() when `_byteOffset > 0`, which preserves leading
            // zero-length blocks in the stream.
            (0, 0)
        } else {
            let Some(position) = self.seek(options.byte_offset).await? else {
                return Err(HypercoreError::InvalidOperation {
                    context: format!(
                        "Byte-stream offset {} is outside the available byte range",
                        options.byte_offset
                    ),
                });
            };
            position
        };
        let state = ByteState {
            core: self.clone(),
            next_index,
            first_offset,
            remaining,
            prefetch: options.prefetch,
            range: None,
        };
        Ok(stream::try_unfold(state, |mut state| async move {
            if state.remaining == 0 {
                return Ok(None);
            }

            // Match ByteStream._readp/_predownload in Hypercore JS. The previous
            // lookahead is destroyed before a new linear range for the next N blocks
            // is attached. The range is scheduler-owned and background-only: the
            // current block read below never waits for lookahead completion.
            state.range.take();
            if state.prefetch != 0 {
                let start =
                    state
                        .next_index
                        .checked_add(1)
                        .ok_or_else(|| HypercoreError::BadArgument {
                            context: "Byte-stream prefetch start overflows u64".into(),
                        })?;
                let count =
                    u64::try_from(state.prefetch).map_err(|_| HypercoreError::BadArgument {
                        context: "Byte-stream prefetch does not fit u64".into(),
                    })?;
                let end = start
                    .checked_add(count)
                    .ok_or_else(|| HypercoreError::BadArgument {
                        context: "Byte-stream prefetch end overflows u64".into(),
                    })?;
                state.range = Some(
                    state
                        .core
                        .register_download_range(start, Some(end), true, None, None)
                        .await?,
                );
            }
            let Some(mut block) = state.core.get(state.next_index).await? else {
                return Err(HypercoreError::InvalidOperation {
                    context: format!("Byte-stream block {} is unavailable", state.next_index),
                });
            };
            state.next_index =
                state
                    .next_index
                    .checked_add(1)
                    .ok_or_else(|| HypercoreError::BadArgument {
                        context: "Byte-stream block index overflow".into(),
                    })?;
            if state.first_offset != 0 {
                let offset = usize::try_from(state.first_offset).map_err(|_| {
                    HypercoreError::InvalidOperation {
                        context: "Byte-stream offset does not fit usize".into(),
                    }
                })?;
                if offset >= block.len() {
                    block.clear();
                } else {
                    block.drain(..offset);
                }
                state.first_offset = 0;
            }
            if block.len() as u64 > state.remaining {
                block.truncate(state.remaining as usize);
            }
            state.remaining = state.remaining.saturating_sub(block.len() as u64);
            Ok(Some((block, state)))
        })
        .boxed())
    }

    /// Create a cancellable range download.
    pub fn download(&self, options: DownloadOptions) -> Download {
        let (cancel_tx, cancel_rx) = async_broadcast::broadcast(1);
        let download = Download {
            core: self.clone(),
            options,
            cancelled: Arc::new(AtomicBool::new(false)),
            settled: Arc::new(StdMutex::new(None)),
            cancel_tx,
            cancel_rx: cancel_rx.deactivate(),
            range: Arc::new(StdMutex::new(None)),
        };
        // JS Download._open() calls addRange synchronously when the session is
        // already open. Register ownership now; `ready()` performs the async
        // scheduler reconciliation without assuming a Tokio/async-std runtime.
        download.try_register_now();
        download
    }

    /// Deprecated Hypercore JS `undownload(range)` compatibility helper.
    pub fn undownload(&self, download: &Download) {
        download.destroy();
    }

    /// Deprecated Hypercore JS `cancel(request)` compatibility helper.
    ///
    /// Pinned 11.35.4 intentionally does nothing here. Keep the argument generic
    /// so callers can preserve old control flow without granting this shim any
    /// ownership or cancellation semantics.
    pub fn cancel<T: ?Sized>(&self, _request: &T) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HypercoreBuilder, Storage, replication::SessionOptions};

    async fn core() -> SharedCore {
        let mut core = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .build()
            .await
            .unwrap();
        core.append_batch([b"abc".as_slice(), b"", b"defg", b"hi"])
            .await
            .unwrap();
        SharedCore::from(core)
    }

    #[async_std::test]
    async fn read_stream_snapshots_length() {
        let core = core().await;
        let stream = core
            .create_read_stream(ReadStreamOptions::default())
            .await
            .unwrap();
        core.append(b"later").await.unwrap();
        let blocks: Vec<Vec<u8>> = stream.try_collect().await.unwrap();
        assert_eq!(
            blocks,
            [
                b"abc".to_vec(),
                Vec::new(),
                b"defg".to_vec(),
                b"hi".to_vec()
            ]
        );
    }

    #[async_std::test]
    async fn read_stream_zero_timeout_falls_back_to_session_timeout_like_javascript() {
        let inner = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .timeout(10)
            .build()
            .await
            .unwrap();
        let core = SharedCore::from(inner);
        let stream = core
            .create_read_stream(ReadStreamOptions {
                start: 0,
                end: Some(1),
                live: false,
                snapshot: true,
                wait: Some(true),
                timeout_ms: Some(0),
            })
            .await
            .unwrap();

        let error = async_std::future::timeout(
            std::time::Duration::from_millis(250),
            stream.try_collect::<Vec<Vec<u8>>>(),
        )
        .await
        .expect("stream timeout 0 must fall back to the session timeout")
        .unwrap_err();
        assert!(matches!(error, HypercoreError::RequestTimeout));
    }

    #[async_std::test]
    async fn byte_stream_zero_offset_preserves_leading_empty_block() {
        let mut inner = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .build()
            .await
            .unwrap();
        inner
            .append_batch([b"".as_slice(), b"abc".as_slice()])
            .await
            .unwrap();
        let core = SharedCore::from(inner);
        let stream = core
            .create_byte_stream(ByteStreamOptions {
                byte_offset: 0,
                byte_length: Some(3),
                prefetch: 0,
            })
            .await
            .unwrap();

        let chunks: Vec<Vec<u8>> = stream.try_collect().await.unwrap();
        assert_eq!(chunks, vec![Vec::new(), b"abc".to_vec()]);
    }

    #[async_std::test]
    async fn byte_stream_applies_offset_and_length_across_empty_blocks() {
        let core = core().await;
        let stream = core
            .create_byte_stream(ByteStreamOptions {
                byte_offset: 2,
                byte_length: Some(6),
                prefetch: 3,
            })
            .await
            .unwrap();
        let chunks: Vec<Vec<u8>> = stream.try_collect().await.unwrap();
        assert_eq!(chunks.concat(), b"cdefgh");
    }

    #[async_std::test]
    async fn byte_stream_does_not_wait_for_missing_lookahead() {
        let core = core().await;
        core.clear(1, 4).await.unwrap();
        let stream = core
            .create_byte_stream(ByteStreamOptions {
                byte_offset: 0,
                byte_length: Some(3),
                prefetch: 32,
            })
            .await
            .unwrap();

        let chunks = async_std::future::timeout(
            std::time::Duration::from_millis(250),
            stream.try_collect::<Vec<Vec<u8>>>(),
        )
        .await
        .expect("missing lookahead blocks must not stall the current block")
        .unwrap();
        assert_eq!(chunks.concat(), b"abc");
    }

    #[async_std::test]
    async fn explicit_byte_stream_errors_past_current_end_like_js() {
        let mut inner = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .wait(false)
            .build()
            .await
            .unwrap();
        inner
            .append_batch([b"abc".as_slice(), b"de"])
            .await
            .unwrap();
        let core = SharedCore::from(inner);

        let beyond = core
            .create_byte_stream(ByteStreamOptions {
                byte_offset: 10,
                byte_length: Some(1),
                prefetch: 32,
            })
            .await;
        assert!(matches!(
            beyond,
            Err(HypercoreError::InvalidOperation { .. })
        ));

        let at_end = core
            .create_byte_stream(ByteStreamOptions {
                byte_offset: 5,
                byte_length: Some(1),
                prefetch: 32,
            })
            .await;
        match at_end {
            Err(HypercoreError::InvalidOperation { .. }) => {}
            Ok(stream) => {
                let error = stream
                    .try_collect::<Vec<Vec<u8>>>()
                    .await
                    .expect_err("explicit positive byte length at EOF must fail like Hypercore JS");
                assert!(matches!(error, HypercoreError::InvalidOperation { .. }));
            }
            Err(error) => panic!("unexpected byte stream error: {error:?}"),
        }

        let empty = core
            .create_byte_stream(ByteStreamOptions {
                byte_offset: 10,
                byte_length: Some(0),
                prefetch: 32,
            })
            .await
            .unwrap();
        assert!(
            empty
                .try_collect::<Vec<Vec<u8>>>()
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[async_std::test]
    async fn explicit_byte_stream_waits_for_future_blocks() {
        let core = core().await;
        let stream = core
            .create_byte_stream(ByteStreamOptions {
                byte_offset: 9,
                byte_length: Some(2),
                prefetch: 2,
            })
            .await
            .unwrap();

        let reader = async move { stream.try_collect::<Vec<Vec<u8>>>().await.unwrap() };
        let writer = async {
            async_std::task::yield_now().await;
            core.append(b"jk").await.unwrap();
        };
        let (chunks, ()) = futures::join!(reader, writer);
        assert_eq!(chunks.concat(), b"jk");
    }

    #[async_std::test]
    async fn write_stream_batches_into_core() {
        let core = core().await;
        let writer = core.create_write_stream();
        writer.write_batch([b"x".as_slice(), b"y"]).await.unwrap();
        writer.close().await.unwrap();
        assert_eq!(core.get(4).await.unwrap(), Some(b"x".to_vec()));
        assert_eq!(core.get(5).await.unwrap(), Some(b"y".to_vec()));
    }

    #[async_std::test]
    async fn deprecated_cancel_is_a_noop_like_javascript() {
        let core = core().await;
        let download = core.download(DownloadOptions {
            start: 0,
            end: Some(1),
            ..DownloadOptions::default()
        });
        core.cancel(&download);
        assert!(download.done().await.unwrap());
    }

    #[async_std::test]
    async fn download_registers_immediately_and_destroy_detaches_like_js() {
        let core = core().await;
        assert_eq!(core.registered_download_ranges(), 0);

        let download = core.download(DownloadOptions {
            start: 1,
            end: Some(4),
            linear: true,
            ..DownloadOptions::default()
        });

        assert!(download.range.lock().unwrap().is_some());
        assert_eq!(core.registered_download_ranges(), 1);
        download.destroy();
        assert!(download.range.lock().unwrap().is_none());
        assert_eq!(core.registered_download_ranges(), 0);
        assert!(!download.done().await.unwrap());
    }

    #[async_std::test]
    async fn closed_session_download_uses_retained_live_core_like_javascript() {
        let core = core().await;
        let child = core.session(SessionOptions::default()).await.unwrap();
        child.close().await.unwrap();

        let download = child.download(DownloadOptions {
            start: 1,
            end: Some(4),
            linear: true,
            ..DownloadOptions::default()
        });

        assert!(download.range.lock().unwrap().is_some());
        download.ready().await.unwrap();
        assert!(download.done().await.unwrap());

        core.close().await.unwrap();
        let after_family_close = child.download(DownloadOptions {
            start: 0,
            end: Some(1),
            ..DownloadOptions::default()
        });
        assert!(matches!(
            after_family_close.ready().await,
            Err(HypercoreError::SessionClosed { .. })
        ));
    }

    #[async_std::test]
    async fn download_ready_exposes_js_opening_barrier() {
        let core = core().await;
        let download = core.download(DownloadOptions {
            start: 0,
            end: Some(2),
            ..DownloadOptions::default()
        });

        download.ready().await.unwrap();
        assert_eq!(core.registered_download_ranges(), 1);
        download.destroy();
        assert_eq!(core.registered_download_ranges(), 0);
    }

    #[async_std::test]
    async fn download_of_local_range_completes_and_can_cancel() {
        let core = core().await;
        let completed = core.download(DownloadOptions {
            start: 1,
            end: Some(4),
            linear: true,
            ..DownloadOptions::default()
        });
        assert!(completed.done().await.unwrap());
        assert!(completed.range.lock().unwrap().is_none());
        assert!(completed.done().await.unwrap());
        assert!(completed.range.lock().unwrap().is_none());
        completed.destroy();
        assert!(completed.done().await.unwrap());
        let cancelled = core.download(DownloadOptions {
            start: 0,
            end: Some(1),
            ..DownloadOptions::default()
        });
        cancelled.destroy();
        assert!(!cancelled.done().await.unwrap());
    }

    #[async_std::test]
    async fn download_length_takes_precedence_over_end_like_js() {
        let core = core().await;
        let download = core.download(DownloadOptions {
            start: 1,
            end: Some(2),
            length: Some(3),
            ..DownloadOptions::default()
        });
        assert_eq!(download.range_end().unwrap(), 4);
    }

    #[async_std::test]
    async fn cancelled_huge_download_range_is_lazy() {
        let core = core().await;
        let cancelled = core.download(DownloadOptions {
            start: 0,
            end: Some(u64::MAX),
            linear: true,
            ..DownloadOptions::default()
        });
        cancelled.destroy();
        assert!(!cancelled.done().await.unwrap());
    }

    #[async_std::test]
    async fn open_ended_download_stays_live_and_destroy_wakes_done() {
        let core = core().await;
        let download = core.download(DownloadOptions::default());

        let waiter = async { download.done().await };
        let destroyer = async {
            async_std::task::sleep(std::time::Duration::from_millis(25)).await;
            download.destroy();
        };
        let (result, ()) = futures::join!(waiter, destroyer);

        assert!(!result.unwrap());
    }
}
