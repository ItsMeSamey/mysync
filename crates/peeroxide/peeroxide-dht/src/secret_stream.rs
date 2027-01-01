//! Encrypted transport: Noise XX handshake + secretstream over `AsyncRead + AsyncWrite`.
//!
//! Wire protocol (matching `@hyperswarm/secret-stream`):
//!
//! ```text
//! FRAMING: Every message is prefixed with a 3-byte little-endian uint24 length.
//!
//! NOISE XX HANDSHAKE:
//!   [3B len=32 ][32B Noise M1]                    initiator → responder
//!   [3B len=96 ][96B Noise M2]                    responder → initiator
//!   [3B len=64 ][64B Noise M3]                    initiator → responder
//!
//! ID HEADER EXCHANGE (both sides, immediately after handshake):
//!   [3B len=56 ][32B stream_id][24B secretstream_header]
//!
//! APPLICATION MESSAGES:
//!   [3B len=L+17][1B enc_tag][LB ciphertext][16B MAC]
//! ```

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use blake2::Blake2bMac;
use blake2::digest::consts::U32;
use blake2::digest::{KeyInit as BlakeKeyInit, Mac};
use crypto_secretbox::aead::{AeadInPlace, KeyInit as AeadKeyInit};
use crypto_secretbox::{Nonce, Tag, XSalsa20Poly1305};
use rand::Rng;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tracing::debug;

use crate::crypto;
use crate::noise::{self, Keypair, NoiseError};
use crate::secretstream::{self, ABYTES, HEADERBYTES, KEYBYTES};

type Blake2bMac256 = Blake2bMac<U32>;

// ── Constants ────────────────────────────────────────────────────────────────

/// Size of the ID header body: 32-byte stream ID + 24-byte secretstream header.
const IDHEADERBYTES: usize = HEADERBYTES + 32;

/// Maximum message body that fits in a 3-byte LE length prefix.
const MAX_MESSAGE_LEN: usize = 0xFF_FF_FF; // 16,777,215

// Monotonic activity flags exclude the Noise/ID setup exchanges.
const ACTIVITY_READ: u8 = 1;
const ACTIVITY_WRITTEN: u8 = 2;

/// Namespace constants for `hyperswarm/secret-stream`.
/// Index 0 = initiator, 1 = responder, 2 = send (unordered, unused for now).
static NS_SECRET_STREAM: LazyLock<[[u8; 32]; 3]> = LazyLock::new(|| {
    let ns = crypto::namespace("hyperswarm/secret-stream", &[0, 1, 2]);
    [ns[0], ns[1], ns[2]]
});

fn ns_initiator() -> &'static [u8; 32] {
    &NS_SECRET_STREAM[0]
}
fn ns_responder() -> &'static [u8; 32] {
    &NS_SECRET_STREAM[1]
}
fn ns_send() -> &'static [u8; 32] {
    &NS_SECRET_STREAM[2]
}

struct UnorderedState {
    encrypt: [u8; 32],
    decrypt: [u8; 32],
    counter: [u8; 8],
    initial: [u8; 8],
}

impl UnorderedState {
    fn new(handshake_hash: &[u8; 64], is_initiator: bool) -> Self {
        let local = if is_initiator {
            ns_initiator()
        } else {
            ns_responder()
        };
        let remote = if is_initiator {
            ns_responder()
        } else {
            ns_initiator()
        };
        let encrypt = unordered_secret(handshake_hash, local);
        let decrypt = unordered_secret(handshake_hash, remote);
        let mut initial = [0u8; 8];
        rand::rng().fill_bytes(&mut initial);
        Self {
            encrypt,
            decrypt,
            counter: initial,
            initial,
        }
    }

    fn box_message(&mut self, data: &[u8]) -> Result<Vec<u8>, SecretStreamError> {
        increment_le(&mut self.counter);
        if self.counter == self.initial {
            return Err(SecretStreamError::MessageNonceExhausted);
        }
        let mut nonce_bytes = [0u8; 24];
        nonce_bytes[..8].copy_from_slice(&self.counter);
        let nonce = Nonce::from(nonce_bytes);
        let cipher = XSalsa20Poly1305::new(&self.encrypt.into());
        let mut ciphertext = data.to_vec();
        let tag = cipher
            .encrypt_in_place_detached(&nonce, b"", &mut ciphertext)
            .map_err(|_| SecretStreamError::MessageEncryptFailed)?;
        let mut envelope = Vec::with_capacity(8 + 16 + ciphertext.len());
        envelope.extend_from_slice(&self.counter);
        envelope.extend_from_slice(tag.as_slice());
        envelope.extend_from_slice(&ciphertext);
        Ok(envelope)
    }

    fn open_message(&self, envelope: &[u8]) -> Result<Option<Vec<u8>>, SecretStreamError> {
        if envelope.len() < 24 {
            return Ok(None);
        }
        let mut nonce_bytes = [0u8; 24];
        nonce_bytes[..8].copy_from_slice(&envelope[..8]);
        let nonce = Nonce::from(nonce_bytes);
        let tag = Tag::from_slice(&envelope[8..24]);
        let mut plaintext = envelope[24..].to_vec();
        let cipher = XSalsa20Poly1305::new(&self.decrypt.into());
        if cipher
            .decrypt_in_place_detached(&nonce, b"", &mut plaintext, tag)
            .is_err()
        {
            return Ok(None);
        }
        Ok(Some(plaintext))
    }
}

fn unordered_secret(handshake_hash: &[u8; 64], role: &[u8; 32]) -> [u8; 32] {
    let mut mac: Blake2bMac256 = BlakeKeyInit::new(handshake_hash.into());
    mac.update(role);
    mac.update(ns_send());
    let output = mac.finalize().into_bytes();
    let mut result = [0u8; 32];
    result.copy_from_slice(&output);
    result
}

fn increment_le(counter: &mut [u8; 8]) {
    for byte in counter.iter_mut() {
        let (next, carry) = byte.overflowing_add(1);
        *byte = next;
        if !carry {
            break;
        }
    }
}

// ── Errors ───────────────────────────────────────────────────────────────────

#[derive(Debug, Error)]
/// Errors returned by `SecretStream` and its framing helpers.
#[non_exhaustive]
pub enum SecretStreamError {
    /// An underlying I/O operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Noise handshake negotiation failed.
    #[error("noise handshake failed: {0}")]
    Noise(#[from] NoiseError),

    /// Secretstream decryption failed.
    #[error("secretstream decryption failed: {0}")]
    Decrypt(#[from] secretstream::SecretstreamError),

    /// The handshake ended before completion.
    #[error("handshake did not complete")]
    HandshakeIncomplete,

    /// EOF was encountered while the handshake was still in progress.
    #[error("unexpected EOF during handshake")]
    UnexpectedEof,

    /// The ID header length was invalid.
    #[error("invalid ID header: expected {expected} bytes, got {got}")]
    InvalidIdHeader {
        /// The expected header length in bytes.
        expected: usize,
        /// The actual header length received.
        got: usize,
    },

    /// The remote stream ID did not match the expected identity.
    #[error("stream ID mismatch: remote peer sent wrong identity")]
    StreamIdMismatch,

    /// The framed message exceeded the maximum allowed length.
    #[error("message too large: {len} bytes exceeds maximum {MAX_MESSAGE_LEN}")]
    MessageTooLarge {
        /// The length of the oversized message in bytes.
        len: usize,
    },

    /// The unordered-message nonce wrapped back to its random initial value.
    #[error("unordered message nonce exhausted")]
    MessageNonceExhausted,

    /// Unordered-message secretbox encryption failed.
    #[error("unordered message encryption failed")]
    MessageEncryptFailed,

    /// The underlying UDX MESSAGE lane failed.
    #[error("UDX message transport failed: {0}")]
    Udx(#[from] libudx::UdxError),
}

// ── SecretStream ─────────────────────────────────────────────────────────────

/// An encrypted bidirectional stream.
///
/// Wraps any `AsyncRead + AsyncWrite` transport with a Noise XX handshake
/// followed by libsodium-compatible secretstream encryption.
pub struct SecretStream<T> {
    raw: T,
    encrypt: Arc<Mutex<secretstream::Push>>,
    decrypt: secretstream::Pull,
    remote_public_key: [u8; 32],
    handshake_hash: [u8; 64],
    is_initiator: bool,
    keep_alive: Option<Duration>,
    last_write: Arc<Mutex<tokio::time::Instant>>,
    udx_writer: Option<UdxOrderedWriter>,
    keep_alive_task: Option<KeepAliveTask>,
    unordered: UnorderedState,
    activity: Arc<AtomicU8>,
}

#[derive(Clone)]
struct UdxOrderedWriter {
    control: libudx::UdxStreamControl,
    gate: Arc<tokio::sync::Mutex<bool>>,
    activity: Arc<AtomicU8>,
}

/// Cloneable writer for an immediate encrypted SecretStream keepalive.
///
/// HyperDHT/Hyperswarm connection managers use this when the local network
/// changes to promptly test whether an existing reliable route is still live.
/// The handle shares the stream's cipher state and ordered-write gate, so a
/// keepalive cannot race application writes or reuse a secretstream nonce.
#[derive(Clone)]
pub struct SecretStreamKeepAlive {
    writer: UdxOrderedWriter,
    encrypt: Arc<Mutex<secretstream::Push>>,
    last_write: Arc<Mutex<tokio::time::Instant>>,
}

impl SecretStreamKeepAlive {
    /// Whether this stream has completed encrypted ordered frames in both directions.
    ///
    /// Noise, ID setup bytes, and unordered datagrams do not count. Encrypted keepalives
    /// do count, and the shared activity survives splitting the stream. This is
    /// an established-stream heuristic for duplicate arbitration, not proof that
    /// the remote peer is still reachable. Failed or incomplete frames do not
    /// establish activity.
    pub fn has_exchanged_frames(&self) -> bool {
        self.writer.activity.load(Ordering::Relaxed) & (ACTIVITY_READ | ACTIVITY_WRITTEN)
            == (ACTIVITY_READ | ACTIVITY_WRITTEN)
    }

    /// Send one encrypted empty SecretStream frame immediately.
    pub async fn send(&self) -> Result<(), SecretStreamError> {
        self.writer
            .write_plaintext(&self.encrypt, &self.last_write, &[])
            .await
    }
}

// A cancelled partial frame cannot share its cipher state with another write.
// Poison admission synchronously; transport destruction is then owned by UDX.
struct IncompleteUdxFrame<'a> {
    control: &'a libudx::UdxStreamControl,
    open: &'a mut bool,
    complete: bool,
}

impl Drop for IncompleteUdxFrame<'_> {
    fn drop(&mut self) {
        if !self.complete {
            *self.open = false;
            self.control.destroy();
        }
    }
}

impl UdxOrderedWriter {
    fn closed_error() -> SecretStreamError {
        SecretStreamError::Io(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "encrypted stream write was interrupted",
        ))
    }

    async fn write_plaintext(
        &self,
        encrypt: &Arc<Mutex<secretstream::Push>>,
        last_write: &Arc<Mutex<tokio::time::Instant>>,
        data: &[u8],
    ) -> Result<(), SecretStreamError> {
        validate_plaintext_size(data.len())?;
        let mut gate = self.gate.lock().await;
        if !*gate {
            return Err(Self::closed_error());
        }
        let mut pending = IncompleteUdxFrame {
            control: &self.control,
            open: &mut gate,
            complete: false,
        };
        let encrypted = encrypt.lock().unwrap_or_else(|e| e.into_inner()).next(data);
        let frame = encode_frame(&encrypted)?;
        self.control.write_ordered(&frame).await?;
        pending.complete = true;
        self.activity.fetch_or(ACTIVITY_WRITTEN, Ordering::Relaxed);
        *last_write.lock().unwrap_or_else(|e| e.into_inner()) = tokio::time::Instant::now();
        Ok(())
    }

    async fn keep_alive_if_due(
        &self,
        encrypt: &Arc<Mutex<secretstream::Push>>,
        last_write: &Arc<Mutex<tokio::time::Instant>>,
        interval: Duration,
    ) -> Result<(), SecretStreamError> {
        self.keep_alive_if_due_with(encrypt, last_write, interval, |frame| async move {
            self.control.write_ordered(&frame).await
        }).await
    }

    // The same ordered gate and cancellation guard enclose submission.
    // Accepting an entire encrypted frame may wait on UDX send capacity.
    async fn keep_alive_if_due_with<F, Fut>(
        &self,
        encrypt: &Arc<Mutex<secretstream::Push>>,
        last_write: &Arc<Mutex<tokio::time::Instant>>,
        interval: Duration,
        submit: F,
    ) -> Result<(), SecretStreamError>
    where
        F: FnOnce(Vec<u8>) -> Fut,
        Fut: std::future::Future<Output = Result<(), libudx::UdxError>>,
    {
        let mut gate = self.gate.lock().await;
        if !*gate {
            return Err(Self::closed_error());
        }
        let now = tokio::time::Instant::now();
        let due = {
            let last = *last_write.lock().unwrap_or_else(|e| e.into_inner());
            now.saturating_duration_since(last) >= interval
        };
        if !due {
            return Ok(());
        }
        let mut pending = IncompleteUdxFrame {
            control: &self.control,
            open: &mut gate,
            complete: false,
        };
        let encrypted = encrypt.lock().unwrap_or_else(|e| e.into_inner()).next(&[]);
        let frame = encode_frame(&encrypted)?;
        submit(frame).await?;
        pending.complete = true;
        self.activity.fetch_or(ACTIVITY_WRITTEN, Ordering::Relaxed);
        // Anchor the next idle deadline to complete queue acceptance, not
        // the earlier due check. A backpressured keepalive can take longer
        // than the interval and must not immediately schedule a duplicate.
        *last_write.lock().unwrap_or_else(|e| e.into_inner()) = tokio::time::Instant::now();
        Ok(())
    }
}

struct KeepAliveTask(tokio::task::JoinHandle<()>);

impl Drop for KeepAliveTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> SecretStream<T> {
    /// Perform the Noise XX handshake + ID header exchange, returning a ready
    /// encrypted stream.
    ///
    /// - `is_initiator`: true for the connecting side, false for the accepting side.
    /// - `raw`: the underlying transport (e.g. `TcpStream`, UDX stream adapter).
    /// - `keypair`: the local Ed25519 static keypair.
    pub async fn new(
        is_initiator: bool,
        mut raw: T,
        keypair: Keypair,
    ) -> Result<Self, SecretStreamError> {
        // ── Phase 1: Noise XX handshake ──────────────────────────────────
        let mut handshake = noise::Handshake::new(is_initiator, keypair);

        if is_initiator {
            // → M1
            let m1 = handshake.send().map_err(SecretStreamError::Noise)?;
            write_frame(&mut raw, &m1).await?;

            // ← M2
            let m2 = read_frame(&mut raw)
                .await?
                .ok_or(SecretStreamError::UnexpectedEof)?;
            handshake.recv(&m2).map_err(SecretStreamError::Noise)?;

            // → M3
            let m3 = handshake.send().map_err(SecretStreamError::Noise)?;
            write_frame(&mut raw, &m3).await?;
        } else {
            // ← M1
            let m1 = read_frame(&mut raw)
                .await?
                .ok_or(SecretStreamError::UnexpectedEof)?;
            handshake.recv(&m1).map_err(SecretStreamError::Noise)?;

            // → M2
            let m2 = handshake.send().map_err(SecretStreamError::Noise)?;
            write_frame(&mut raw, &m2).await?;

            // ← M3
            let m3 = read_frame(&mut raw)
                .await?
                .ok_or(SecretStreamError::UnexpectedEof)?;
            handshake.recv(&m3).map_err(SecretStreamError::Noise)?;
        }

        let hr = handshake
            .result()
            .ok_or(SecretStreamError::HandshakeIncomplete)?
            .clone();

        debug!(is_initiator, "noise handshake complete");

        // ── Phase 2: ID header exchange ──────────────────────────────────
        // Create encryptor → produces the 24-byte secretstream header.
        let tx_key: [u8; KEYBYTES] = hr.tx;
        let (encrypt, ss_header) = secretstream::Push::try_new(&tx_key)?;

        // Build local ID message: [32B stream_id][24B secretstream_header]
        let local_id = stream_id(&hr.handshake_hash, is_initiator);
        let mut id_msg = Vec::with_capacity(IDHEADERBYTES);
        id_msg.extend_from_slice(&local_id);
        id_msg.extend_from_slice(&ss_header);
        write_frame(&mut raw, &id_msg).await?;

        // Read remote ID message.
        let remote_msg = read_frame(&mut raw)
            .await?
            .ok_or(SecretStreamError::UnexpectedEof)?;
        if remote_msg.len() != IDHEADERBYTES {
            return Err(SecretStreamError::InvalidIdHeader {
                expected: IDHEADERBYTES,
                got: remote_msg.len(),
            });
        }

        // Validate remote stream ID.
        let remote_id = &remote_msg[..32];
        let expected_id = stream_id(&hr.handshake_hash, !is_initiator);
        if remote_id != expected_id {
            return Err(SecretStreamError::StreamIdMismatch);
        }

        // Initialize decryptor with remote's secretstream header.
        let mut remote_header = [0u8; HEADERBYTES];
        remote_header.copy_from_slice(&remote_msg[32..56]);
        let rx_key: [u8; KEYBYTES] = hr.rx;
        let decrypt = secretstream::Pull::new(&rx_key, &remote_header);

        debug!(is_initiator, "secret stream established");

        Ok(Self {
            raw,
            encrypt: Arc::new(Mutex::new(encrypt)),
            decrypt,
            remote_public_key: hr.remote_public_key,
            handshake_hash: hr.handshake_hash,
            is_initiator,
            keep_alive: None,
            last_write: Arc::new(Mutex::new(tokio::time::Instant::now())),
            udx_writer: None,
            keep_alive_task: None,
            unordered: UnorderedState::new(&hr.handshake_hash, is_initiator),
            activity: Arc::new(AtomicU8::new(0)),
        })
    }

    /// Create a SecretStream from pre-negotiated session keys (e.g. from Noise IK).
    ///
    /// Skips the Noise XX handshake but still performs the ID header exchange
    /// (stream identity + secretstream header). Used for relay connections and
    /// direct connections where Noise IK already established the session.
    pub async fn from_session(
        is_initiator: bool,
        mut raw: T,
        tx: [u8; 32],
        rx: [u8; 32],
        handshake_hash: [u8; 64],
        remote_public_key: [u8; 32],
    ) -> Result<Self, SecretStreamError> {
        let (encrypt, ss_header) = secretstream::Push::try_new(&tx)?;

        let local_id = stream_id(&handshake_hash, is_initiator);
        let mut id_msg = Vec::with_capacity(IDHEADERBYTES);
        id_msg.extend_from_slice(&local_id);
        id_msg.extend_from_slice(&ss_header);
        write_frame(&mut raw, &id_msg).await?;

        let remote_msg = read_frame(&mut raw)
            .await?
            .ok_or(SecretStreamError::UnexpectedEof)?;
        if remote_msg.len() != IDHEADERBYTES {
            return Err(SecretStreamError::InvalidIdHeader {
                expected: IDHEADERBYTES,
                got: remote_msg.len(),
            });
        }

        let remote_id = &remote_msg[..32];
        let expected_id = stream_id(&handshake_hash, !is_initiator);
        if remote_id != expected_id {
            return Err(SecretStreamError::StreamIdMismatch);
        }

        let mut remote_header = [0u8; HEADERBYTES];
        remote_header.copy_from_slice(&remote_msg[32..56]);
        let decrypt = secretstream::Pull::new(&rx, &remote_header);

        debug!(is_initiator, "secret stream established (from session)");

        Ok(Self {
            raw,
            encrypt: Arc::new(Mutex::new(encrypt)),
            decrypt,
            remote_public_key,
            handshake_hash,
            is_initiator,
            keep_alive: None,
            last_write: Arc::new(Mutex::new(tokio::time::Instant::now())),
            udx_writer: None,
            keep_alive_task: None,
            unordered: UnorderedState::new(&handshake_hash, is_initiator),
            activity: Arc::new(AtomicU8::new(0)),
        })
    }

    /// Configure encrypted keepalive frames for idle reads.
    ///
    /// When enabled, a pending [`read`](Self::read) emits an encrypted empty
    /// message after `interval` without an outbound frame. Empty plaintexts
    /// are already ignored by the receiving side, matching HyperDHT's
    /// SecretStream keepalive semantics. `None` disables the timer.
    pub fn set_keep_alive(&mut self, interval: Option<Duration>) {
        self.keep_alive_task.take();
        self.keep_alive = interval.filter(|interval| !interval.is_zero());
        *self.last_write.lock().unwrap_or_else(|e| e.into_inner()) = tokio::time::Instant::now();
    }

    /// Return the configured encrypted keepalive interval.
    pub fn keep_alive(&self) -> Option<Duration> {
        self.keep_alive
    }

    /// Encrypt and send `data` as a single framed message.
    pub async fn write(&mut self, data: &[u8]) -> Result<(), SecretStreamError> {
        validate_plaintext_size(data.len())?;
        if let Some(writer) = &self.udx_writer {
            return writer
                .write_plaintext(&self.encrypt, &self.last_write, data)
                .await;
        }
        let encrypted = self
            .encrypt
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next(data);
        // encrypted = [enc_tag(1)][ciphertext][mac(16)] = data.len() + ABYTES bytes
        debug_assert_eq!(encrypted.len(), data.len() + ABYTES);
        write_frame(&mut self.raw, &encrypted).await?;
        self.activity.fetch_or(ACTIVITY_WRITTEN, Ordering::Relaxed);
        *self.last_write.lock().unwrap_or_else(|e| e.into_inner()) = tokio::time::Instant::now();
        Ok(())
    }

    /// Gracefully close the write half, sending a FIN to the remote peer.
    pub async fn shutdown(&mut self) -> Result<(), SecretStreamError> {
        use tokio::io::AsyncWriteExt;
        self.keep_alive_task.take();
        self.raw.shutdown().await.map_err(SecretStreamError::Io)
    }

    /// Read and decrypt the next framed message.
    ///
    /// Returns `Ok(None)` on clean EOF, `Ok(Some(plaintext))` for data messages.
    /// Empty messages (keepalives) are silently consumed and the next message
    /// is read.
    pub async fn read(&mut self) -> Result<Option<Vec<u8>>, SecretStreamError> {
        loop {
            let read_driven_keep_alive = if self.udx_writer.is_none() {
                self.keep_alive
            } else {
                None
            };
            let frame = if let Some(interval) = read_driven_keep_alive {
                let last_write = *self.last_write.lock().unwrap_or_else(|e| e.into_inner());
                let deadline = last_write + interval;
                let outcome = {
                    let read = read_frame(&mut self.raw);
                    tokio::pin!(read);
                    tokio::select! {
                        result = &mut read => Some(result),
                        _ = tokio::time::sleep_until(deadline) => None,
                    }
                };

                match outcome {
                    Some(result) => result?,
                    None => {
                        let encrypted = self
                            .encrypt
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .next(&[]);
                        write_frame(&mut self.raw, &encrypted).await?;
                        self.activity.fetch_or(ACTIVITY_WRITTEN, Ordering::Relaxed);
                        *self.last_write.lock().unwrap_or_else(|e| e.into_inner()) =
                            tokio::time::Instant::now();
                        continue;
                    }
                }
            } else {
                read_frame(&mut self.raw).await?
            };

            let msg = match frame {
                Some(m) => m,
                None => return Ok(None),
            };

            if msg.len() < ABYTES {
                return Err(SecretStreamError::Decrypt(
                    secretstream::SecretstreamError::CiphertextTooShort,
                ));
            }

            let (plaintext, _tag) = self.decrypt.next(&msg)?;
            self.activity.fetch_or(ACTIVITY_READ, Ordering::Relaxed);

            // Drop empty keepalive messages (match Node.js behavior).
            if plaintext.is_empty() {
                continue;
            }

            return Ok(Some(plaintext));
        }
    }

    /// Remote peer's static Ed25519 public key.
    pub fn remote_public_key(&self) -> &[u8; 32] {
        &self.remote_public_key
    }

    /// BLAKE2b-512 hash of the Noise handshake transcript.
    pub fn handshake_hash(&self) -> &[u8; 64] {
        &self.handshake_hash
    }

    /// Whether this side initiated the connection.
    pub fn is_initiator(&self) -> bool {
        self.is_initiator
    }

    /// Consume the wrapper, returning the underlying transport.
    pub fn into_inner(self) -> T {
        self.raw
    }

    /// Split the stream into owned read and write halves.
    ///
    /// The underlying transport is split with [`tokio::io::split`]; the
    /// decryptor (`Pull`) moves into the [`SecretStreamReadHalf`] and the
    /// encryptor (`Push`) moves into the [`SecretStreamWriteHalf`]. Because the
    /// two halves own disjoint cipher state, they can be driven from separate
    /// tasks concurrently without either half cancelling the other's in-flight
    /// framed read/write. Wire framing and cipher behavior are identical to the
    /// unsplit [`SecretStream::read`]/[`SecretStream::write`].
    pub fn into_split(
        self,
    ) -> (
        SecretStreamReadHalf<ReadHalf<T>>,
        SecretStreamWriteHalf<WriteHalf<T>>,
    ) {
        let (read_raw, write_raw) = tokio::io::split(self.raw);
        (
            SecretStreamReadHalf {
                raw: read_raw,
                decrypt: self.decrypt,
                activity: Arc::clone(&self.activity),
            },
            SecretStreamWriteHalf {
                raw: write_raw,
                encrypt: self.encrypt,
                last_write: self.last_write,
                udx_writer: self.udx_writer,
                keep_alive_task: self.keep_alive_task,
                activity: self.activity,
            },
        )
    }
}

impl SecretStream<libudx::UdxAsyncStream> {
    fn ensure_udx_writer(&mut self) -> UdxOrderedWriter {
        self.udx_writer
            .get_or_insert_with(|| UdxOrderedWriter {
                control: self.raw.control(),
                gate: Arc::new(tokio::sync::Mutex::new(true)),
                activity: Arc::clone(&self.activity),
            })
            .clone()
    }

    /// Return a cloneable handle that can send an encrypted keepalive now.
    ///
    /// Unlike the periodic background timer, this is intended for explicit
    /// liveness probes such as Hyperswarm's network-change handling.
    pub fn keep_alive_handle(&mut self) -> SecretStreamKeepAlive {
        SecretStreamKeepAlive {
            writer: self.ensure_udx_writer(),
            encrypt: Arc::clone(&self.encrypt),
            last_write: Arc::clone(&self.last_write),
        }
    }

    /// Configure an independent encrypted keepalive writer for UDX-backed
    /// SecretStreams. Unlike [`Self::set_keep_alive`], this timer does not
    /// depend on a read future being polled and survives [`Self::into_split`].
    pub fn set_background_keep_alive(&mut self, interval: Option<Duration>) {
        self.keep_alive_task.take();
        self.keep_alive = interval.filter(|interval| !interval.is_zero());
        *self.last_write.lock().unwrap_or_else(|e| e.into_inner()) = tokio::time::Instant::now();

        let writer = self.ensure_udx_writer();
        let Some(interval) = self.keep_alive else {
            return;
        };

        let encrypt = Arc::clone(&self.encrypt);
        let last_write = Arc::clone(&self.last_write);
        let task = tokio::spawn(async move {
            loop {
                let deadline = {
                    let last = *last_write.lock().unwrap_or_else(|e| e.into_inner());
                    last + interval
                };
                tokio::time::sleep_until(deadline).await;
                if writer
                    .keep_alive_if_due(&encrypt, &last_write, interval)
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        self.keep_alive_task = Some(KeepAliveTask(task));
    }

    /// Encrypt and send one unordered message over UDX's unreliable MESSAGE lane.
    pub async fn send(&mut self, data: &[u8]) -> Result<(), SecretStreamError> {
        let envelope = self.unordered.box_message(data)?;
        self.raw.control().send_message(&envelope).await?;
        Ok(())
    }

    /// Encrypt and try to send one unordered message without waiting for UDP
    /// socket writability.
    pub fn try_send(&mut self, data: &[u8]) -> Result<(), SecretStreamError> {
        let envelope = self.unordered.box_message(data)?;
        self.raw.control().try_send_message(&envelope)?;
        Ok(())
    }

    /// Receive and authenticate the next unordered UDX message.
    ///
    /// Invalid or unauthenticated datagrams are dropped, matching Node's
    /// `message` handling semantics.
    pub async fn recv_message(&mut self) -> Result<Option<Vec<u8>>, SecretStreamError> {
        loop {
            let Some(envelope) = self.raw.recv_message().await? else {
                return Ok(None);
            };
            if let Some(plaintext) = self.unordered.open_message(&envelope)? {
                return Ok(Some(plaintext));
            }
        }
    }
}

impl SecretStream<libudx::UdxAsyncStream> {
    pub(crate) fn take_transport_close_receiver(
        &mut self,
    ) -> Option<tokio::sync::oneshot::Receiver<()>> {
        self.raw.take_close_receiver()
    }

    pub(crate) fn transport_control(&self) -> libudx::UdxStreamControl {
        self.raw.control()
    }
}

/// Owned read half of a [`SecretStream`], produced by [`SecretStream::into_split`].
///
/// Holds the decryptor and the read side of the underlying transport. Its
/// [`read`](SecretStreamReadHalf::read) mirrors [`SecretStream::read`] exactly
/// (same length-prefixed framing, same empty-keepalive handling, same AEAD
/// decryption).
pub struct SecretStreamReadHalf<R> {
    raw: R,
    decrypt: secretstream::Pull,
    activity: Arc<AtomicU8>,
}

impl<R: AsyncRead + Unpin + Send> SecretStreamReadHalf<R> {
    /// Read and decrypt the next framed message.
    ///
    /// Returns `Ok(None)` on clean EOF, `Ok(Some(plaintext))` for data
    /// messages. Empty messages (keepalives) are silently consumed and the next
    /// message is read. Identical framing/cipher semantics to
    /// [`SecretStream::read`].
    pub async fn read(&mut self) -> Result<Option<Vec<u8>>, SecretStreamError> {
        loop {
            let msg = match read_frame(&mut self.raw).await? {
                Some(m) => m,
                None => return Ok(None),
            };

            if msg.len() < ABYTES {
                return Err(SecretStreamError::Decrypt(
                    secretstream::SecretstreamError::CiphertextTooShort,
                ));
            }

            let (plaintext, _tag) = self.decrypt.next(&msg)?;
            self.activity.fetch_or(ACTIVITY_READ, Ordering::Relaxed);

            // Drop empty keepalive messages (match Node.js behavior).
            if plaintext.is_empty() {
                continue;
            }

            return Ok(Some(plaintext));
        }
    }
}

/// Owned write half of a [`SecretStream`], produced by [`SecretStream::into_split`].
///
/// Holds the encryptor and the write side of the underlying transport. Its
/// [`write`](SecretStreamWriteHalf::write) mirrors [`SecretStream::write`]
/// exactly.
pub struct SecretStreamWriteHalf<W> {
    raw: W,
    encrypt: Arc<Mutex<secretstream::Push>>,
    last_write: Arc<Mutex<tokio::time::Instant>>,
    udx_writer: Option<UdxOrderedWriter>,
    keep_alive_task: Option<KeepAliveTask>,
    activity: Arc<AtomicU8>,
}

impl<W: AsyncWrite + Unpin + Send> SecretStreamWriteHalf<W> {
    /// Encrypt and send `data` as a single framed message.
    ///
    /// Identical framing/cipher semantics to [`SecretStream::write`].
    pub async fn write(&mut self, data: &[u8]) -> Result<(), SecretStreamError> {
        validate_plaintext_size(data.len())?;
        if let Some(writer) = &self.udx_writer {
            return writer
                .write_plaintext(&self.encrypt, &self.last_write, data)
                .await;
        }
        let encrypted = self
            .encrypt
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next(data);
        // encrypted = [enc_tag(1)][ciphertext][mac(16)] = data.len() + ABYTES bytes
        debug_assert_eq!(encrypted.len(), data.len() + ABYTES);
        write_frame(&mut self.raw, &encrypted).await?;
        self.activity.fetch_or(ACTIVITY_WRITTEN, Ordering::Relaxed);
        *self.last_write.lock().unwrap_or_else(|e| e.into_inner()) = tokio::time::Instant::now();
        Ok(())
    }

    /// Gracefully close the write half, sending a FIN to the remote peer.
    ///
    /// Identical to [`SecretStream::shutdown`].
    pub async fn shutdown(&mut self) -> Result<(), SecretStreamError> {
        self.keep_alive_task.take();
        self.raw.shutdown().await.map_err(SecretStreamError::Io)
    }
}

// ── FramedStream adapter ─────────────────────────────────────────────────────

impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> crate::protomux::FramedStream
    for SecretStream<T>
{
    async fn read_frame(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        self.read().await.map_err(|e| match e {
            SecretStreamError::Io(io_err) => io_err,
            other => std::io::Error::other(other.to_string()),
        })
    }

    async fn write_frame(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.write(data).await.map_err(|e| match e {
            SecretStreamError::Io(io_err) => io_err,
            other => std::io::Error::other(other.to_string()),
        })
    }
}

// ── Framing helpers ──────────────────────────────────────────────────────────

fn validate_plaintext_size(len: usize) -> Result<(), SecretStreamError> {
    if len > MAX_MESSAGE_LEN - ABYTES {
        return Err(SecretStreamError::MessageTooLarge {
            len: len.saturating_add(ABYTES),
        });
    }
    Ok(())
}

/// Write a length-prefixed frame: `[3B LE uint24 length][body]`.
async fn write_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    data: &[u8],
) -> Result<(), SecretStreamError> {
    let len = data.len();
    if len > MAX_MESSAGE_LEN {
        return Err(SecretStreamError::MessageTooLarge { len });
    }
    let header = [len as u8, (len >> 8) as u8, (len >> 16) as u8];
    w.write_all(&header).await?;
    w.write_all(data).await?;
    Ok(())
}

fn encode_frame(data: &[u8]) -> Result<Vec<u8>, SecretStreamError> {
    let len = data.len();
    if len > MAX_MESSAGE_LEN {
        return Err(SecretStreamError::MessageTooLarge { len });
    }
    let mut frame = Vec::with_capacity(3 + len);
    frame.extend_from_slice(&[len as u8, (len >> 8) as u8, (len >> 16) as u8]);
    frame.extend_from_slice(data);
    Ok(frame)
}

/// Read a length-prefixed frame.
///
/// Returns `Ok(None)` on clean EOF (zero bytes read for the length header).
/// Returns `Err(UnexpectedEof)` if EOF occurs mid-message.
async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<Vec<u8>>, SecretStreamError> {
    let mut header = [0u8; 3];
    let mut header_read = 0;
    while header_read < header.len() {
        match r.read(&mut header[header_read..]).await {
            Ok(0) if header_read == 0 => return Ok(None),
            Ok(0) => return Err(SecretStreamError::UnexpectedEof),
            Ok(n) => header_read += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(SecretStreamError::Io(e)),
        }
    }

    let len = header[0] as usize | (header[1] as usize) << 8 | (header[2] as usize) << 16;
    let mut buf = vec![0u8; len];
    if let Err(e) = r.read_exact(&mut buf).await {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            return Err(SecretStreamError::UnexpectedEof);
        }
        return Err(SecretStreamError::Io(e));
    }

    Ok(Some(buf))
}

// ── Stream ID derivation ─────────────────────────────────────────────────────

/// Compute the 32-byte stream identity for one side of the connection.
///
/// Equivalent to Node.js:
/// ```js
/// sodium.crypto_generichash(out, isInitiator ? NS_INITIATOR : NS_RESPONDER, handshakeHash)
/// ```
///
/// This is a keyed BLAKE2b-256: data = namespace constant, key = handshake hash.
fn stream_id(handshake_hash: &[u8; 64], is_initiator: bool) -> [u8; 32] {
    let ns = if is_initiator {
        ns_initiator()
    } else {
        ns_responder()
    };
    let mut mac: Blake2bMac256 = BlakeKeyInit::new(handshake_hash.into());
    mac.update(ns);
    let output = mac.finalize().into_bytes();
    let mut result = [0u8; 32];
    result.copy_from_slice(&output);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_constants_are_distinct() {
        let ns = &*NS_SECRET_STREAM;
        assert_ne!(ns[0], ns[1]);
        assert_ne!(ns[1], ns[2]);
        assert_ne!(ns[0], ns[2]);
    }

    #[test]
    fn stream_id_differs_by_role() {
        let hash = [0xABu8; 64];
        let id_i = stream_id(&hash, true);
        let id_r = stream_id(&hash, false);
        assert_ne!(id_i, id_r);
    }

    #[test]
    fn unordered_secretbox_roundtrips_between_roles() {
        let hash = [0x5au8; 64];
        let mut initiator = UnorderedState::new(&hash, true);
        let responder = UnorderedState::new(&hash, false);
        let envelope = initiator.box_message(b"hello unordered").unwrap();
        let plaintext = responder.open_message(&envelope).unwrap().unwrap();
        assert_eq!(plaintext, b"hello unordered");
    }

    #[test]
    fn frame_roundtrip() {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let data = b"hello framing";
            let mut buf = Vec::new();
            write_frame(&mut buf, data).await.unwrap();

            assert_eq!(buf.len(), 3 + data.len());
            assert_eq!(buf[0], data.len() as u8);
            assert_eq!(buf[1], 0);
            assert_eq!(buf[2], 0);

            let mut cursor = std::io::Cursor::new(buf);
            let result = read_frame(&mut cursor).await.unwrap();
            assert_eq!(result.as_deref(), Some(data.as_slice()));
        });
    }

    #[test]
    fn frame_eof_returns_none() {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut cursor = std::io::Cursor::new(Vec::<u8>::new());
            let result = read_frame(&mut cursor).await.unwrap();
            assert!(result.is_none());
        });
    }

    #[test]
    fn frame_partial_header_is_unexpected_eof() {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            for bytes in [vec![1], vec![1, 0]] {
                let mut cursor = std::io::Cursor::new(bytes);
                assert!(matches!(
                    read_frame(&mut cursor).await,
                    Err(SecretStreamError::UnexpectedEof)
                ));
            }
        });
    }

    #[test]
    fn frame_partial_body_is_unexpected_eof() {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut cursor = std::io::Cursor::new(vec![4, 0, 0, 1, 2]);
            assert!(matches!(
                read_frame(&mut cursor).await,
                Err(SecretStreamError::UnexpectedEof)
            ));
        });
    }

    #[tokio::test]
    async fn handshake_and_exchange() {
        // Full in-process test using duplex streams (tokio::io::duplex).
        let (client_stream, server_stream) = tokio::io::duplex(8192);

        let kp_a = noise::generate_keypair();
        let kp_b = noise::generate_keypair();

        let (client_result, server_result) = tokio::join!(
            SecretStream::new(true, client_stream, kp_a),
            SecretStream::new(false, server_stream, kp_b),
        );

        let mut client = client_result.expect("client handshake failed");
        let mut server = server_result.expect("server handshake failed");

        // Send from client → server
        client.write(b"hello from client").await.unwrap();
        let msg = server.read().await.unwrap().expect("expected message");
        assert_eq!(msg, b"hello from client");

        // Send from server → client
        server.write(b"hello from server").await.unwrap();
        let msg = client.read().await.unwrap().expect("expected message");
        assert_eq!(msg, b"hello from server");

        // Multiple messages
        for i in 0..10 {
            let payload = format!("message {i}");
            client.write(payload.as_bytes()).await.unwrap();
            let msg = server.read().await.unwrap().expect("expected message");
            assert_eq!(msg, payload.as_bytes());
        }
    }

    #[tokio::test]
    async fn empty_message_roundtrip() {
        let (client_stream, server_stream) = tokio::io::duplex(8192);

        let (mut client, mut server) = tokio::try_join!(
            SecretStream::new(true, client_stream, noise::generate_keypair()),
            SecretStream::new(false, server_stream, noise::generate_keypair()),
        )
        .unwrap();

        // Empty messages are consumed as keepalives by read().
        // Send a real message after an empty one.
        client.write(b"").await.unwrap();
        client.write(b"after empty").await.unwrap();
        let msg = server.read().await.unwrap().expect("expected message");
        assert_eq!(msg, b"after empty");
    }

    #[tokio::test]
    async fn oversized_write_preserves_cipher_state() {
        let (client_stream, server_stream) = tokio::io::duplex(8192);
        let (mut client, mut server) = tokio::try_join!(
            SecretStream::new(true, client_stream, noise::generate_keypair()),
            SecretStream::new(false, server_stream, noise::generate_keypair()),
        )
        .unwrap();
        let oversized = vec![0; MAX_MESSAGE_LEN - ABYTES + 1];
        assert!(matches!(client.write(&oversized).await,
            Err(SecretStreamError::MessageTooLarge { len }) if len == MAX_MESSAGE_LEN + 1));
        client.write(b"after unsplit rejection").await.unwrap();
        assert_eq!(
            server.read().await.unwrap().unwrap(),
            b"after unsplit rejection"
        );
        let (_read, mut write) = client.into_split();
        assert!(matches!(
            write.write(&oversized).await,
            Err(SecretStreamError::MessageTooLarge { .. })
        ));
        write.write(b"after split rejection").await.unwrap();
        assert_eq!(
            server.read().await.unwrap().unwrap(),
            b"after split rejection"
        );
    }

    #[tokio::test]
    async fn oversized_udx_write_preserves_cipher_state() {
        let runtime = libudx::UdxRuntime::new().unwrap();
        let socket_a = runtime.create_socket().await.unwrap();
        let socket_b = runtime.create_socket().await.unwrap();
        socket_a.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        socket_b.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let stream_a = runtime.create_stream(11).await.unwrap();
        let stream_b = runtime.create_stream(12).await.unwrap();
        stream_a
            .connect(&socket_a, 12, socket_b.local_addr().await.unwrap())
            .await
            .unwrap();
        stream_b
            .connect(&socket_b, 11, socket_a.local_addr().await.unwrap())
            .await
            .unwrap();
        let (mut client, mut server) = tokio::try_join!(
            SecretStream::new(
                true,
                stream_a.into_async_stream(),
                noise::generate_keypair()
            ),
            SecretStream::new(
                false,
                stream_b.into_async_stream(),
                noise::generate_keypair()
            ),
        )
        .unwrap();
        let oversized = vec![0; MAX_MESSAGE_LEN - ABYTES + 1];
        assert!(matches!(
            client.write(&oversized).await,
            Err(SecretStreamError::MessageTooLarge { .. })
        ));
        client.write(b"after UDX rejection").await.unwrap();
        let received = tokio::time::timeout(Duration::from_secs(3), server.read())
            .await
            .unwrap();
        assert_eq!(received.unwrap().unwrap(), b"after UDX rejection");
        let (_read, mut write) = client.into_split();
        assert!(matches!(
            write.write(&oversized).await,
            Err(SecretStreamError::MessageTooLarge { .. })
        ));
        write.write(b"after split UDX rejection").await.unwrap();
        let received = tokio::time::timeout(Duration::from_secs(3), server.read())
            .await
            .unwrap();
        assert_eq!(received.unwrap().unwrap(), b"after split UDX rejection");
    }

    #[tokio::test]
    async fn keep_alive_emits_encrypted_empty_frame_while_reading() {
        let (client_stream, server_stream) = tokio::io::duplex(8192);

        let (mut client, server) = tokio::try_join!(
            SecretStream::new(true, client_stream, noise::generate_keypair()),
            SecretStream::new(false, server_stream, noise::generate_keypair()),
        )
        .unwrap();

        client.set_keep_alive(Some(Duration::from_millis(10)));
        let read_task = tokio::spawn(async move { client.read().await });

        tokio::time::sleep(Duration::from_millis(35)).await;
        read_task.abort();
        let _ = read_task.await;

        // The server has not polled SecretStream::read(), so the first bytes
        // still waiting in its raw transport must be the encrypted keepalive
        // frame emitted by the client's pending read.
        let mut raw = server.into_inner();
        let mut header = [0u8; 3];
        tokio::time::timeout(Duration::from_secs(1), raw.read_exact(&mut header))
            .await
            .expect("keepalive frame timeout")
            .expect("keepalive frame header");
        let len = header[0] as usize | (header[1] as usize) << 8 | (header[2] as usize) << 16;
        assert_eq!(
            len, ABYTES,
            "empty plaintext encrypts to one secretstream tag"
        );
    }

    async fn ordered_udx_test_pair() -> (
        libudx::UdxRuntime,
        libudx::UdxSocket,
        libudx::UdxSocket,
        SecretStream<libudx::UdxAsyncStream>,
        SecretStream<libudx::UdxAsyncStream>,
    ) {
        let runtime = libudx::UdxRuntime::new().unwrap();
        let socket_a = runtime.create_socket().await.unwrap();
        let socket_b = runtime.create_socket().await.unwrap();
        socket_a.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        socket_b.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let stream_a = runtime.create_stream(31).await.unwrap();
        let stream_b = runtime.create_stream(32).await.unwrap();
        stream_a
            .connect(&socket_a, 32, socket_b.local_addr().await.unwrap())
            .await
            .unwrap();
        stream_b
            .connect(&socket_b, 31, socket_a.local_addr().await.unwrap())
            .await
            .unwrap();
        let (client, server) = tokio::try_join!(
            SecretStream::new(
                true,
                stream_a.into_async_stream(),
                noise::generate_keypair()
            ),
            SecretStream::new(
                false,
                stream_b.into_async_stream(),
                noise::generate_keypair()
            ),
        )
        .unwrap();
        (runtime, socket_a, socket_b, client, server)
    }

    #[tokio::test]
    async fn encrypted_activity_excludes_setup_and_survives_split() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let (_runtime, _socket_a, _socket_b, mut client, mut server) =
                ordered_udx_test_pair().await;
            let client_control = client.transport_control();
            let server_control = server.transport_control();
            let client_activity = client.keep_alive_handle();
            let server_activity = server.keep_alive_handle();
            for control in [&client_control, &server_control] {
                assert!(control.raw_bytes_read() > 0);
                assert!(control.raw_bytes_written() > 0);
            }
            assert!(!client_activity.has_exchanged_frames());
            assert!(!server_activity.has_exchanged_frames());

            client.write(b"one direction").await.unwrap();
            assert_eq!(server.read().await.unwrap().unwrap(), b"one direction");
            assert!(!client_activity.has_exchanged_frames());
            assert!(!server_activity.has_exchanged_frames());

            let (mut client_read, mut client_write) = client.into_split();
            let (mut server_read, mut server_write) = server.into_split();
            server_write.write(b"reply after split").await.unwrap();
            assert_eq!(
                client_read.read().await.unwrap().unwrap(),
                b"reply after split"
            );
            assert!(client_activity.has_exchanged_frames());
            assert!(server_activity.has_exchanged_frames());
            client_write.write(b"still encrypted").await.unwrap();
            assert_eq!(
                server_read.read().await.unwrap().unwrap(),
                b"still encrypted"
            );
        })
        .await
        .expect("local encrypted activity exchange must complete");
    }

    #[tokio::test]
    async fn encrypted_keepalives_establish_activity_without_application_messages() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let (_runtime, _socket_a, _socket_b, mut client, mut server) =
                ordered_udx_test_pair().await;
            let client_activity = client.keep_alive_handle();
            let server_activity = server.keep_alive_handle();
            assert!(!client_activity.has_exchanged_frames());
            assert!(!server_activity.has_exchanged_frames());
            client_activity.send().await.unwrap();
            server_activity.send().await.unwrap();
            // Both reads consume and authenticate an empty frame, then remain
            // pending. No application frame is sent to establish these flags.
            tokio::select! {
                result = client.read() => panic!("keepalive became application data: {result:?}"),
                result = server.read() => panic!("keepalive became application data: {result:?}"),
                () = async {
                    while !client_activity.has_exchanged_frames()
                        || !server_activity.has_exchanged_frames()
                    {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                } => {}
            }
            assert!(client_activity.has_exchanged_frames());
            assert!(server_activity.has_exchanged_frames());
        })
        .await
        .expect("local encrypted keepalives must be consumed");
    }

    #[tokio::test]
    async fn ordered_udx_frame_backpressures_and_retains_cipher_order() {
        tokio::time::timeout(Duration::from_secs(40), async {
            let (_runtime, _socket_a, _socket_b, mut client, mut server) =
                ordered_udx_test_pair().await;
            // This activates the exact ordered writer used by Hyperswarm, rather
            // than only exercising the generic AsyncWrite fallback.
            let keep_alive = client.keep_alive_handle();
            let (_reader, mut writer) = client.into_split();
            let payload = vec![0x63; MAX_MESSAGE_LEN - ABYTES];
            {
                let mut write = Box::pin(writer.write(&payload));
                assert!(
                    std::future::poll_fn(|cx| {
                        std::task::Poll::Ready(std::future::Future::poll(write.as_mut(), cx))
                    })
                    .await
                    .is_pending(),
                    "a valid frame larger than queue capacity must wait for its reader"
                );
                let (sent, received, kept_alive) =
                    tokio::join!(write, server.read(), keep_alive.send(),);
                sent.unwrap();
                kept_alive.unwrap();
                assert_eq!(received.unwrap().unwrap(), payload);
            }
            writer.write(b"after pressured frame").await.unwrap();
            assert_eq!(
                server.read().await.unwrap().unwrap(),
                b"after pressured frame"
            );
        })
        .await
        .expect("ordered encrypted backpressure did not drain");
    }

    #[tokio::test]
    async fn cancelled_ordered_udx_frame_closes_cipher_owner() {
        let (_runtime, _socket_a, _socket_b, mut client, _server) = ordered_udx_test_pair().await;
        let _keep_alive = client.keep_alive_handle();
        let control = client.transport_control();
        let (_reader, mut writer) = client.into_split();
        let payload = vec![0x74; MAX_MESSAGE_LEN - ABYTES];
        let mut write = Box::pin(writer.write(&payload));
        assert!(
            std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(write.as_mut(), cx))
            })
            .await
            .is_pending()
        );
        drop(write);
        assert!(
            writer
                .write(b"cannot reuse interrupted cipher")
                .await
                .is_err()
        );
        tokio::time::timeout(Duration::from_secs(3), control.closed())
            .await
            .expect("cancelled frame did not close transport");
    }

    #[tokio::test]
    async fn immediate_keep_alive_shares_cipher_order_with_split_writer() {
        let runtime = libudx::UdxRuntime::new().expect("create UDX runtime");
        let socket_a = runtime.create_socket().await.expect("create socket A");
        let socket_b = runtime.create_socket().await.expect("create socket B");
        socket_a.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        socket_b.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr_a = socket_a.local_addr().await.unwrap();
        let addr_b = socket_b.local_addr().await.unwrap();
        let stream_a = runtime.create_stream(11).await.expect("stream A");
        let stream_b = runtime.create_stream(12).await.expect("stream B");
        stream_a.connect(&socket_a, 12, addr_b).await.unwrap();
        stream_b.connect(&socket_b, 11, addr_a).await.unwrap();

        let (mut client, mut server) = tokio::try_join!(
            SecretStream::new(
                true,
                stream_a.into_async_stream(),
                noise::generate_keypair()
            ),
            SecretStream::new(
                false,
                stream_b.into_async_stream(),
                noise::generate_keypair()
            ),
        )
        .expect("secretstream handshake");

        let keep_alive = client.keep_alive_handle();
        let before = server.transport_control().raw_bytes_read();
        let (_client_read, mut client_write) = client.into_split();
        keep_alive.send().await.expect("immediate keepalive");
        tokio::time::timeout(Duration::from_secs(1), async {
            while server.transport_control().raw_bytes_read() <= before {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("immediate keepalive transport delivery");

        client_write
            .write(b"after immediate keepalive")
            .await
            .unwrap();
        let message = tokio::time::timeout(Duration::from_secs(1), server.read())
            .await
            .expect("server read timeout")
            .expect("server read")
            .expect("expected application message");
        assert_eq!(message, b"after immediate keepalive");
    }

    #[tokio::test]
    async fn delayed_keepalive_acceptance_does_not_schedule_an_immediate_second_frame() {
        let (_runtime, _socket_a, _socket_b, mut client, mut server) =
            ordered_udx_test_pair().await;
        let handle = client.keep_alive_handle();
        let interval = Duration::from_secs(5);
        // Real encrypted stream and queue, deterministic local clock. Delay
        // only the acceptance future while the exact original gate is held.
        tokio::time::pause();
        *handle.last_write.lock().unwrap() = tokio::time::Instant::now() - interval;
        let (release, wait) = tokio::sync::oneshot::channel();
        let control = handle.writer.control.clone();
        let mut pending = Box::pin(handle.writer.keep_alive_if_due_with(
            &handle.encrypt, &handle.last_write, interval, move |frame| async move {
                wait.await.unwrap();
                control.write_ordered(&frame).await
            },
        ));
        assert!(std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(pending.as_mut(), cx))
        }).await.is_pending(), "submission must still be waiting for acceptance");
        tokio::time::advance(interval * 3).await;
        let released = tokio::time::Instant::now();
        release.send(()).unwrap();
        pending.await.unwrap();
        assert!(*handle.last_write.lock().unwrap() >= released,
            "the next deadline starts after complete queue acceptance");
        handle.writer.keep_alive_if_due_with(
            &handle.encrypt, &handle.last_write, interval, |_| async {
                panic!("an immediately repeated keepalive must not be submitted")
            },
        ).await.unwrap();
        tokio::time::resume();
        // The sent encrypted keepalive remains ordered and invisible to the
        // application, and the following real frame decrypts normally.
        client.write(b"after delayed keepalive").await.unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), server.read()).await.unwrap().unwrap().unwrap(),
            b"after delayed keepalive",
        );
    }

    #[tokio::test]
    async fn background_keep_alive_survives_split_without_pending_read() {
        let runtime = libudx::UdxRuntime::new().expect("create UDX runtime");
        let socket_a = runtime.create_socket().await.expect("create socket A");
        let socket_b = runtime.create_socket().await.expect("create socket B");
        socket_a
            .bind("127.0.0.1:0".parse().unwrap())
            .await
            .expect("bind socket A");
        socket_b
            .bind("127.0.0.1:0".parse().unwrap())
            .await
            .expect("bind socket B");
        let addr_a = socket_a.local_addr().await.expect("address A");
        let addr_b = socket_b.local_addr().await.expect("address B");

        let stream_a = runtime.create_stream(1).await.expect("stream A");
        let stream_b = runtime.create_stream(2).await.expect("stream B");
        stream_a
            .connect(&socket_a, 2, addr_b)
            .await
            .expect("connect A");
        stream_b
            .connect(&socket_b, 1, addr_a)
            .await
            .expect("connect B");

        let (client, mut server) = tokio::try_join!(
            SecretStream::new(
                true,
                stream_a.into_async_stream(),
                noise::generate_keypair(),
            ),
            SecretStream::new(
                false,
                stream_b.into_async_stream(),
                noise::generate_keypair(),
            ),
        )
        .expect("secretstream handshake");

        let before = server.transport_control().raw_bytes_read();
        let mut client = client;
        client.set_background_keep_alive(Some(Duration::from_millis(10)));
        let (_client_read, mut client_write) = client.into_split();

        tokio::time::sleep(Duration::from_millis(45)).await;
        let after = server.transport_control().raw_bytes_read();
        assert!(
            after > before,
            "background keepalive must produce UDX traffic without a pending read"
        );

        client_write.write(b"after keepalive").await.unwrap();
        let message = tokio::time::timeout(Duration::from_secs(1), server.read())
            .await
            .expect("server read timeout")
            .expect("server read")
            .expect("expected application message");
        assert_eq!(message, b"after keepalive");
    }

    #[tokio::test]
    async fn remote_public_key_matches() {
        let (client_stream, server_stream) = tokio::io::duplex(8192);

        let kp_a = noise::generate_keypair();
        let kp_b = noise::generate_keypair();
        let pk_a = kp_a.public_key;
        let pk_b = kp_b.public_key;

        let (client, server) = tokio::try_join!(
            SecretStream::new(true, client_stream, kp_a),
            SecretStream::new(false, server_stream, kp_b),
        )
        .unwrap();

        assert_eq!(*client.remote_public_key(), pk_b);
        assert_eq!(*server.remote_public_key(), pk_a);
        assert_eq!(client.handshake_hash(), server.handshake_hash());
    }

    #[tokio::test]
    async fn from_session_roundtrip() {
        let (client_stream, server_stream) = tokio::io::duplex(8192);

        let tx_key = [0x11u8; 32];
        let rx_key = [0x22u8; 32];
        let hash = [0xABu8; 64];
        let remote_pk = [0xCCu8; 32];

        let (client_result, server_result) = tokio::join!(
            SecretStream::from_session(true, client_stream, tx_key, rx_key, hash, remote_pk),
            SecretStream::from_session(false, server_stream, rx_key, tx_key, hash, remote_pk),
        );

        let mut client = client_result.expect("client from_session failed");
        let mut server = server_result.expect("server from_session failed");

        client.write(b"pre-keyed hello").await.unwrap();
        let msg = server.read().await.unwrap().expect("expected message");
        assert_eq!(msg, b"pre-keyed hello");

        server.write(b"pre-keyed reply").await.unwrap();
        let msg = client.read().await.unwrap().expect("expected message");
        assert_eq!(msg, b"pre-keyed reply");

        assert!(client.is_initiator());
        assert!(!server.is_initiator());
    }

    #[tokio::test]
    async fn into_split_roundtrip() {
        // Split both peers into read/write halves and exchange in both
        // directions concurrently. Proves the split preserves wire framing and
        // AEAD cipher behavior identically to the unsplit read()/write().
        let (client_stream, server_stream) = tokio::io::duplex(8192);

        let (client, server) = tokio::try_join!(
            SecretStream::new(true, client_stream, noise::generate_keypair()),
            SecretStream::new(false, server_stream, noise::generate_keypair()),
        )
        .unwrap();

        let (mut client_rd, mut client_wr) = client.into_split();
        let (mut server_rd, mut server_wr) = server.into_split();

        // client → server
        client_wr.write(b"hello from client").await.unwrap();
        let msg = server_rd.read().await.unwrap().expect("expected message");
        assert_eq!(msg, b"hello from client");

        // server → client
        server_wr.write(b"hello from server").await.unwrap();
        let msg = client_rd.read().await.unwrap().expect("expected message");
        assert_eq!(msg, b"hello from server");

        // Concurrent bidirectional bulk: writer and reader in separate tasks,
        // read_exact is never cancelled — the exact property the split provides.
        let writer = tokio::spawn(async move {
            for i in 0..100 {
                let payload = format!("bulk {i}");
                client_wr.write(payload.as_bytes()).await.unwrap();
            }
            client_wr.shutdown().await.unwrap();
        });
        let reader = tokio::spawn(async move {
            let mut count = 0;
            while let Some(msg) = server_rd.read().await.unwrap() {
                assert_eq!(msg, format!("bulk {count}").as_bytes());
                count += 1;
            }
            count
        });
        writer.await.unwrap();
        assert_eq!(reader.await.unwrap(), 100);
    }

    #[tokio::test]
    async fn into_split_empty_keepalive() {
        // Empty messages are consumed as keepalives by the split read half,
        // matching SecretStream::read.
        let (client_stream, server_stream) = tokio::io::duplex(8192);

        let (client, server) = tokio::try_join!(
            SecretStream::new(true, client_stream, noise::generate_keypair()),
            SecretStream::new(false, server_stream, noise::generate_keypair()),
        )
        .unwrap();

        let (_client_rd, mut client_wr) = client.into_split();
        let (mut server_rd, _server_wr) = server.into_split();

        client_wr.write(b"").await.unwrap();
        client_wr.write(b"after empty").await.unwrap();
        let msg = server_rd.read().await.unwrap().expect("expected message");
        assert_eq!(msg, b"after empty");
    }
}
