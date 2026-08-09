//! Rust-native streaming and range-download primitives matching Hypercore 11 semantics.

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use futures::{
    StreamExt, TryStreamExt,
    stream::{self, BoxStream},
};

use crate::{AppendOutcome, HypercoreError};

use super::{ReadOptions, SharedCore};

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
        Self { start: 0, end: None, live: false, snapshot: true, wait: None, timeout_ms: None }
    }
}

/// Options for [`SharedCore::create_byte_stream`].
#[derive(Debug, Clone)]
pub struct ByteStreamOptions {
    /// Logical byte offset to begin at.
    pub byte_offset: u64,
    /// Number of logical bytes to emit. `None` means from `byte_offset` to the current head.
    pub byte_length: Option<u64>,
    /// Maximum number of blocks fetched ahead as one bounded parallel batch.
    pub prefetch: usize,
}

impl Default for ByteStreamOptions {
    fn default() -> Self { Self { byte_offset: 0, byte_length: None, prefetch: 32 } }
}

/// Options for a cancellable range download.
#[derive(Debug, Clone, Default)]
pub struct DownloadOptions {
    /// First block in a contiguous range.
    pub start: u64,
    /// Exclusive end of a contiguous range.
    pub end: Option<u64>,
    /// Range length. Used only when `end` is absent.
    pub length: Option<u64>,
    /// Explicit block list. When present, contiguous range fields are ignored.
    pub blocks: Option<Vec<u64>>,
    /// Fetch strictly in ascending request order rather than with bounded concurrency.
    pub linear: bool,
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
            return Err(HypercoreError::SessionClosed { context: "Hypercore write stream is closed".into() });
        }
        self.core.append(block.as_ref()).await
    }

    /// Append one batch with a single tree/signature update.
    pub async fn write_batch<A: AsRef<[u8]>, B: AsRef<[A]>>(&self, batch: B) -> Result<AppendOutcome, HypercoreError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(HypercoreError::SessionClosed { context: "Hypercore write stream is closed".into() });
        }
        self.core.append_batch(batch).await
    }

    /// Flush pending state and close only this stream, not the Hypercore session.
    pub async fn close(&self) -> Result<(), HypercoreError> {
        if self.closed.swap(true, Ordering::AcqRel) { return Ok(()); }
        self.core.flush().await
    }
}

/// Cancellable Hypercore range download.
#[derive(Debug, Clone)]
pub struct Download {
    core: SharedCore,
    options: DownloadOptions,
    cancelled: Arc<AtomicBool>,
}

impl Download {
    /// Wait until all requested blocks are locally available.
    pub async fn done(&self) -> Result<(), HypercoreError> {
        let indexes = self.indexes().await?;
        if self.options.linear {
            for index in indexes {
                self.check_cancelled()?;
                self.fetch(index).await?;
            }
            return Ok(());
        }

        let core = self.core.clone();
        let cancelled = self.cancelled.clone();
        stream::iter(indexes)
            .map(move |index| {
                let core = core.clone();
                let cancelled = cancelled.clone();
                async move {
                    if cancelled.load(Ordering::Acquire) { return Err(HypercoreError::RequestCancelled); }
                    match core.get_with_options(index, ReadOptions { wait: Some(true), timeout_ms: None }).await? {
                        Some(_) => Ok(()),
                        None => Err(HypercoreError::InvalidOperation { context: format!("Downloaded block {index} is unavailable") }),
                    }
                }
            })
            .buffer_unordered(32)
            .try_for_each(|()| async { Ok(()) })
            .await
    }

    /// Deprecated JS `downloaded()` equivalent.
    pub async fn downloaded(&self) -> Result<(), HypercoreError> { self.done().await }

    /// Cancel this range. In-flight read futures observe cancellation as they complete; no new
    /// range requests are started after cancellation.
    pub fn destroy(&self) { self.cancelled.store(true, Ordering::Release); }

    /// Alias for [`Download::destroy`].
    pub fn cancel(&self) { self.destroy(); }

    async fn indexes(&self) -> Result<Vec<u64>, HypercoreError> {
        if let Some(blocks) = self.options.blocks.as_ref() { return Ok(blocks.clone()); }
        let end = match (self.options.end, self.options.length) {
            (Some(end), _) => end,
            (None, Some(length)) => self.options.start.checked_add(length).ok_or_else(|| HypercoreError::BadArgument {
                context: "Download range overflows u64".into(),
            })?,
            (None, None) => self.core.length().await?,
        };
        if end <= self.options.start { return Ok(Vec::new()); }
        Ok((self.options.start..end).collect())
    }

    fn check_cancelled(&self) -> Result<(), HypercoreError> {
        if self.cancelled.load(Ordering::Acquire) { Err(HypercoreError::RequestCancelled) } else { Ok(()) }
    }

    async fn fetch(&self, index: u64) -> Result<(), HypercoreError> {
        self.check_cancelled()?;
        match self.core.get_with_options(index, ReadOptions { wait: Some(true), timeout_ms: None }).await? {
            Some(_) => Ok(()),
            None => Err(HypercoreError::InvalidOperation { context: format!("Downloaded block {index} is unavailable") }),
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
    queue: VecDeque<Vec<u8>>,
}

impl SharedCore {
    /// Create a block stream with Hypercore's snapshot/live/end behavior.
    pub async fn create_read_stream(
        &self,
        options: ReadStreamOptions,
    ) -> Result<BoxStream<'static, Result<Vec<u8>, HypercoreError>>, HypercoreError> {
        self.info().await?;
        let live = options.end.is_none() && options.live;
        let fixed_end = if let Some(end) = options.end {
            Some(end)
        } else if !live && options.snapshot {
            Some(self.length().await?)
        } else {
            None
        };
        let read = ReadOptions { wait: options.wait, timeout_ms: options.timeout_ms };
        let state = (self.clone(), options.start, fixed_end, live, read);
        Ok(stream::try_unfold(state, |(core, index, fixed_end, live, read)| async move {
            let end = match fixed_end {
                Some(end) => end,
                None if live => u64::MAX,
                None => core.length().await?,
            };
            if index >= end { return Ok(None); }
            let Some(block) = core.get_with_options(index, read).await? else { return Ok(None) };
            Ok(Some((block, (core, index + 1, fixed_end, live, read))))
        }).boxed())
    }

    /// Create a writable stream facade over this session.
    pub fn create_write_stream(&self) -> WriteStream {
        WriteStream { core: self.clone(), closed: Arc::new(AtomicBool::new(false)) }
    }

    /// Create a logical byte stream. Encryption padding is excluded by `seek`/`get`.
    pub async fn create_byte_stream(
        &self,
        options: ByteStreamOptions,
    ) -> Result<BoxStream<'static, Result<Vec<u8>, HypercoreError>>, HypercoreError> {
        let remaining = match options.byte_length {
            Some(length) => length,
            None => self.byte_length().await?.saturating_sub(options.byte_offset),
        };
        if remaining == 0 { return Ok(stream::empty().boxed()); }
        let Some((next_index, first_offset)) = self.seek(options.byte_offset).await? else {
            return Ok(stream::empty().boxed());
        };
        let state = ByteState {
            core: self.clone(),
            next_index,
            first_offset,
            remaining,
            prefetch: options.prefetch.max(1),
            queue: VecDeque::new(),
        };
        Ok(stream::try_unfold(state, |mut state| async move {
            if state.remaining == 0 { return Ok(None); }
            if state.queue.is_empty() {
                let length = state.core.length().await?;
                if state.next_index >= length { return Ok(None); }
                let count = state.prefetch.min((length - state.next_index) as usize);
                let core = state.core.clone();
                let start = state.next_index;
                let fetched = stream::iter(0..count)
                    .map(move |offset| {
                        let core = core.clone();
                        async move { core.get(start + offset as u64).await }
                    })
                    .buffered(count)
                    .try_collect::<Vec<_>>()
                    .await?;
                for block in fetched {
                    let Some(block) = block else { break };
                    state.queue.push_back(block);
                }
            }
            let Some(mut block) = state.queue.pop_front() else { return Ok(None) };
            state.next_index += 1;
            if state.first_offset != 0 {
                let offset = usize::try_from(state.first_offset).map_err(|_| HypercoreError::InvalidOperation {
                    context: "Byte-stream offset does not fit usize".into(),
                })?;
                if offset >= block.len() { block.clear(); } else { block.drain(..offset); }
                state.first_offset = 0;
            }
            if block.len() as u64 > state.remaining { block.truncate(state.remaining as usize); }
            state.remaining = state.remaining.saturating_sub(block.len() as u64);
            Ok(Some((block, state)))
        }).boxed())
    }

    /// Create a cancellable range download.
    pub fn download(&self, options: DownloadOptions) -> Download {
        Download { core: self.clone(), options, cancelled: Arc::new(AtomicBool::new(false)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HypercoreBuilder, Storage};

    async fn core() -> SharedCore {
        let mut core = HypercoreBuilder::new(Storage::new_memory().await.unwrap()).build().await.unwrap();
        core.append_batch([b"abc".as_slice(), b"", b"defg", b"hi"]).await.unwrap();
        SharedCore::from(core)
    }

    #[async_std::test]
    async fn read_stream_snapshots_length() {
        let core = core().await;
        let mut stream = core.create_read_stream(ReadStreamOptions::default()).await.unwrap();
        core.append(b"later").await.unwrap();
        let blocks: Vec<Vec<u8>> = stream.try_collect().await.unwrap();
        assert_eq!(blocks, [b"abc".to_vec(), Vec::new(), b"defg".to_vec(), b"hi".to_vec()]);
    }

    #[async_std::test]
    async fn byte_stream_applies_offset_and_length_across_empty_blocks() {
        let core = core().await;
        let stream = core.create_byte_stream(ByteStreamOptions { byte_offset: 2, byte_length: Some(6), prefetch: 3 }).await.unwrap();
        let chunks: Vec<Vec<u8>> = stream.try_collect().await.unwrap();
        assert_eq!(chunks.concat(), b"cdefgh");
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
    async fn download_of_local_range_completes_and_can_cancel() {
        let core = core().await;
        core.download(DownloadOptions { start: 1, end: Some(4), linear: true, ..DownloadOptions::default() }).done().await.unwrap();
        let cancelled = core.download(DownloadOptions { start: 0, end: Some(1), ..DownloadOptions::default() });
        cancelled.destroy();
        assert!(matches!(cancelled.done().await, Err(HypercoreError::RequestCancelled)));
    }
}
