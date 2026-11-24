//! Retained mesh framing state on the original private channel. No detached I/O tasks.
use super::protocol::{Frame, MAGIC, MAX_FRAME, Side, invalid};
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

struct ReceiveState {
    header: [u8; 8],
    header_read: usize,
    payload: Vec<u8>,
    payload_read: usize,
    sender: Side,
    ended: bool,
    failed: bool,
}
impl ReceiveState {
    fn new(sender: Side) -> Self {
        Self {
            header: [0; 8],
            header_read: 0,
            payload: Vec::new(),
            payload_read: 0,
            sender,
            ended: false,
            failed: false,
        }
    }
    async fn read(&mut self, stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<Frame>> {
        if self.failed {
            return Err(invalid());
        }
        if self.ended {
            return Ok(None);
        }
        let result = self.progress(stream).await;
        if result.is_err() {
            self.failed = true;
        }
        result
    }
    async fn progress(
        &mut self,
        stream: &mut (impl AsyncRead + Unpin),
    ) -> io::Result<Option<Frame>> {
        while self.header_read < 8 {
            let n = stream.read(&mut self.header[self.header_read..]).await?;
            if n == 0 {
                if self.header_read == 0 {
                    self.ended = true;
                    return Ok(None);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "partial mesh frame header",
                ));
            }
            self.header_read += n;
        }
        if self.payload.is_empty() {
            if self.header[..4] != MAGIC {
                return Err(invalid());
            }
            let length =
                u32::from_be_bytes(self.header[4..].try_into().map_err(|_| invalid())?) as usize;
            if length == 0 || length > MAX_FRAME {
                return Err(invalid());
            }
            self.payload.resize(length, 0);
        }
        while self.payload_read < self.payload.len() {
            let n = stream.read(&mut self.payload[self.payload_read..]).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "partial mesh frame payload",
                ));
            }
            self.payload_read += n;
        }
        let frame = Frame::decode(&self.payload, self.sender)?;
        self.header_read = 0;
        self.payload.clear();
        self.payload_read = 0;
        Ok(Some(frame))
    }
}
struct SendState {
    sender: Side,
    frame: Option<Vec<u8>>,
    written: usize,
    failed: bool,
    closing: bool,
}
impl SendState {
    fn new(sender: Side) -> Self {
        Self {
            sender,
            frame: None,
            written: 0,
            failed: false,
            closing: false,
        }
    }
    fn begin(&mut self, frame: &Frame) -> io::Result<()> {
        if self.failed || self.closing || self.frame.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "original mesh frame remains owned or channel closing",
            ));
        }
        self.frame = Some(frame.encode(self.sender)?);
        self.written = 0;
        Ok(())
    }
    async fn flush(&mut self, stream: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
        if self.failed || self.closing {
            return Err(invalid());
        }
        let Some(bytes) = self.frame.as_ref() else {
            return Ok(());
        };
        while self.written < bytes.len() {
            match stream.write(&bytes[self.written..]).await {
                Ok(0) => {
                    self.failed = true;
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "mesh channel stopped writing",
                    ));
                }
                Ok(n) => self.written += n,
                Err(error) => {
                    self.failed = true;
                    return Err(error);
                }
            }
        }
        if let Err(error) = stream.flush().await {
            self.failed = true;
            return Err(error);
        }
        self.frame.take();
        self.written = 0;
        Ok(())
    }
}

pub(crate) struct Reader {
    stream: OwnedReadHalf,
    state: ReceiveState,
}
pub(crate) struct Writer {
    stream: OwnedWriteHalf,
    state: SendState,
}
/// Caller must supply the original verified inherited channel or retained fixed-launcher channel.
/// `Side` controls frame direction; it does not itself authenticate an arbitrary socket.
pub(crate) fn split_original(stream: tokio::net::UnixStream, local: Side) -> (Reader, Writer) {
    let incoming = match local {
        Side::Provider => Side::Helper,
        Side::Helper => Side::Provider,
    };
    let (read, write) = stream.into_split();
    (
        Reader {
            stream: read,
            state: ReceiveState::new(incoming),
        },
        Writer {
            stream: write,
            state: SendState::new(local),
        },
    )
}
impl Reader {
    /// Partial header/payload remain in this owner if this future is cancelled.
    pub(crate) async fn receive(&mut self) -> io::Result<Option<Frame>> {
        self.state.read(&mut self.stream).await
    }
}
impl Writer {
    pub(crate) fn begin(&mut self, frame: &Frame) -> io::Result<()> {
        self.state.begin(frame)
    }
    /// Local byte flush is not an operation, route, peer-delivery or TUN-write receipt.
    pub(crate) async fn flush(&mut self) -> io::Result<()> {
        self.state.flush(&mut self.stream).await
    }
    /// Explicit teardown after admission closes. A partially sent frame remains unknown;
    /// its bytes/offset remain retained here until original helper/operation reconciliation.
    pub(crate) async fn close_channel(&mut self) -> io::Result<()> {
        self.state.closing = true;
        self.stream.shutdown().await
    }
}

#[cfg(test)]
#[path = "channel_tests.rs"]
mod tests;
