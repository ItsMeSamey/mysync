//! Test-only process boundary to actual independent MIT MyFM Store fixture.
//! No GPL linkage, shell command, generic production provider, user path or
//! Android/Binder claim. Native encrypted peer test owner retains child and
//! original pending result until joined; a cancelled await cannot repeat work.
#![cfg(all(test, target_os = "linux"))]
use super::*;
use centeral_sdk::live_folder_upload as upload;
use std::{
    io::{Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, SyncSender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
const MAX_HEADER: usize = 96 * 1024;
const RAW_LIMIT: usize = 32 * 1024;
type Result<T> = std::result::Result<T, String>;
fn hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::service) enum Outgoing<'a> {
    Open {
        grant: &'a str,
        attempt: &'a str,
        binding: &'a str,
    },
    Request {
        lease: &'a str,
        sequence: u64,
        request_id: u64,
        fingerprint: &'a str,
        command: &'a str,
    },
    Close {
        lease: &'a str,
    },
    Ack {
        lease: &'a str,
        receipt: &'a str,
    },
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(in crate::service) enum Incoming {
    Hello {
        grant: String,
        root_identity: String,
        profile: upload::UploadProfile,
    },
    Opened {
        lease: String,
    },
    Reply {
        lease: String,
        sequence: u64,
        request_id: u64,
        fingerprint: String,
        reply: String,
    },
    Retirement {
        receipt: String,
    },
    Acknowledged,
}
fn write_frame(writer: &mut impl Write, metadata: &[u8], raw: &[u8]) -> Result<()> {
    if metadata.is_empty() || metadata.len() > MAX_HEADER || raw.len() > RAW_LIMIT {
        return Err("Owned broker frame exceeds approved bound".into());
    }
    writer
        .write_all(&(metadata.len() as u32).to_be_bytes())
        .and_then(|_| writer.write_all(metadata))
        .and_then(|_| writer.write_all(&(raw.len() as u32).to_be_bytes()))
        .and_then(|_| writer.write_all(raw))
        .and_then(|_| writer.flush())
        .map_err(|_| "Owned broker frame write failed".into())
}
fn read_frame(reader: &mut impl Read) -> Result<Incoming> {
    let mut len = [0; 4];
    reader
        .read_exact(&mut len)
        .map_err(|_| "Owned broker frame header absent")?;
    let n = u32::from_be_bytes(len) as usize;
    if n == 0 || n > MAX_HEADER {
        return Err("Owned broker reply exceeds header bound".into());
    }
    let mut data = vec![0; n];
    reader
        .read_exact(&mut data)
        .map_err(|_| "Owned broker reply header incomplete")?;
    reader
        .read_exact(&mut len)
        .map_err(|_| "Owned broker raw length absent")?;
    if u32::from_be_bytes(len) != 0 {
        return Err("Unexpected raw broker reply".into());
    }
    serde_json::from_slice(&data).map_err(|_| "Owned broker reply shape changed".into())
}
struct Exchange {
    metadata: Vec<u8>,
    raw: Vec<u8>,
    reply: tokio::sync::oneshot::Sender<Result<Incoming>>,
}
/// Only one original pending exchange. Dropping an async wait does not drop
/// this receiver; a second send is denied until the exact original result.
pub(in crate::service) struct ChildOwner {
    child: Child,
    worker: Option<JoinHandle<()>>,
    send: Option<SyncSender<Exchange>>,
    pending: Option<tokio::sync::oneshot::Receiver<Result<Incoming>>>,
}
impl ChildOwner {
    pub(in crate::service) fn spawn(
        binary: &Path,
        expected_sha: &str,
        root: &Path,
    ) -> Result<Self> {
        if !hex64(expected_sha)
            || !binary.is_absolute()
            || !root.is_absolute()
            || !root.is_dir()
            || std::fs::read_dir(root)
                .map_err(|_| "Owned fixture root unavailable")?
                .next()
                .is_some()
        {
            return Err("Owned broker fixture inputs not private".into());
        }
        let meta =
            std::fs::symlink_metadata(binary).map_err(|_| "Owned broker binary unavailable")?;
        if !meta.is_file() || meta.file_type().is_symlink() {
            return Err("Owned broker binary is not an original regular file".into());
        }
        let bytes = std::fs::read(binary).map_err(|_| "Owned broker binary unavailable")?;
        if hex::encode(Sha256::digest(&bytes)) != expected_sha {
            return Err("Owned broker executable digest changed".into());
        }
        drop(bytes);
        let mut child = Command::new(binary)
            .arg("--root")
            .arg(root)
            .env_clear()
            .env("MYFM_OWNED_TYPED_UPLOAD_FIXTURE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "Owned broker spawn failed")?;
        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Owned broker input unavailable".into());
        };
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Owned broker output unavailable".into());
        };
        let (send, receive) = mpsc::sync_channel::<Exchange>(1);
        let (hello, first) = tokio::sync::oneshot::channel();
        let worker = thread::Builder::new()
            .name("owned-mit-broker".into())
            .spawn(move || {
                let first_result = read_frame(&mut stdout);
                let failed = first_result.is_err();
                let _ = hello.send(first_result);
                if failed {
                    return;
                }
                while let Ok(command) = receive.recv() {
                    let result = write_frame(&mut stdin, &command.metadata, &command.raw)
                        .and_then(|_| read_frame(&mut stdout));
                    let failed = result.is_err();
                    let _ = command.reply.send(result);
                    if failed {
                        break;
                    }
                }
            })
            .map_err(|_| {
                let _ = child.kill();
                let _ = child.wait();
                "Owned broker worker spawn failed"
            })?;
        Ok(Self {
            child,
            worker: Some(worker),
            send: Some(send),
            pending: Some(first),
        })
    }
    pub(in crate::service) fn submit(&mut self, header: Outgoing<'_>, raw: &[u8]) -> Result<()> {
        if self.pending.is_some() {
            return Err("Original broker result still pending".into());
        }
        let metadata =
            serde_json::to_vec(&header).map_err(|_| "Owned broker header encoding failed")?;
        if metadata.len() > MAX_HEADER || raw.len() > RAW_LIMIT {
            return Err("Owned broker exchange exceeds bound".into());
        }
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.send
            .as_ref()
            .ok_or("Owned broker already stopped")?
            .try_send(Exchange {
                metadata,
                raw: raw.to_vec(),
                reply: sender,
            })
            .map_err(|_| "Owned broker exchange not admitted")?;
        self.pending = Some(receiver);
        Ok(())
    }
    pub(in crate::service) async fn settle(&mut self) -> Result<Incoming> {
        let result = self
            .pending
            .as_mut()
            .ok_or("No original broker exchange")?
            .await
            .map_err(|_| "Owned broker worker lost response");
        self.pending.take();
        result?
    }
    /// Only after exact retirement receipt acknowledgement or an explicit failed
    /// fixture teardown. Kill/wait is original Child handle only; no PID search.
    /// Blocking join executed by test coordinator after native owners stopped.
    pub(in crate::service) fn finish(mut self, require_clean: bool) -> Result<()> {
        self.send.take();
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = self
                .child
                .try_wait()
                .map_err(|_| "Owned broker wait failed")?
            {
                break status;
            }
            if Instant::now() >= deadline {
                self.child
                    .kill()
                    .map_err(|_| "Owned broker termination failed")?;
                break self
                    .child
                    .wait()
                    .map_err(|_| "Owned broker termination wait failed")?;
            }
            thread::sleep(Duration::from_millis(10));
        };
        self.worker
            .take()
            .ok_or("Owned broker worker absent")?
            .join()
            .map_err(|_| "Owned broker worker panicked")?;
        if require_clean && (!status.success() || self.pending.is_some()) {
            return Err("Owned broker closure remains uncertain".into());
        }
        Ok(())
    }
}
impl Drop for ChildOwner {
    fn drop(&mut self) {
        self.send.take();
        if self.worker.is_some() {
            let _ = self.child.kill();
            let _ = self.child.wait();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }
}
/// Actual original SDK request framing to broker. Hash exact same bytes as
/// Central FGS journal and MyFM Registry, never hex-expand raw chunks.
pub(in crate::service) fn metadata(command: &upload::Command) -> Result<(String, Option<&[u8]>)> {
    match command{upload::Command::Chunk{operation,offset,bytes}=>Ok((serde_json::to_string(&serde_json::json!({"kind":"chunk","operation":operation,"offset":offset,"length":bytes.len()})).map_err(|_|"Owned command metadata unavailable")?,Some(bytes))),command=>Ok((serde_json::to_string(command).map_err(|_|"Owned command metadata unavailable")?,None))}
}
pub(in crate::service) fn command_fingerprint(id: u64, metadata: &str, raw: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(b"centeral-myfm-original-upload-command-v1");
    h.update(id.to_be_bytes());
    h.update((metadata.len() as u64).to_be_bytes());
    h.update(metadata.as_bytes());
    h.update((raw.len() as u64).to_be_bytes());
    h.update(raw);
    hex::encode(h.finalize())
}

/// Opposite direction test-only PC source engine. The actual native SDK
/// requester owns the encrypted session and all tokens; this process receives
/// only the exact original local binding and framed SDK commands/responses.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(in crate::service) enum PcIncoming {
    Next,
    Request {
        request_id: u64,
        command: String,
    },
    Close,
    Result {
        outcome: serde_json::Value,
        cleanup_complete: bool,
        durable_result: serde_json::Value,
    },
}
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::service) enum PcOutgoing<'a> {
    Hello {
        binding: &'a str,
        parent: &'a str,
    },
    Next {
        request_id: u64,
    },
    Reply {
        request_id: u64,
        binding: &'a str,
        parent: &'a str,
        reply: &'a str,
    },
    Closed {
        binding: &'a str,
        parent: &'a str,
        local_closed: bool,
        recovery_required: bool,
    },
}
pub(in crate::service) struct PcExchange {
    pub message: PcIncoming,
    pub raw: Vec<u8>,
    reply: Option<SyncSender<Vec<u8>>>,
}
impl PcExchange {
    pub(in crate::service) fn respond(mut self, value: PcOutgoing<'_>) -> Result<()> {
        let bytes = serde_json::to_vec(&value).map_err(|_| "Owned PC reply encoding failed")?;
        self.reply
            .take()
            .ok_or("Owned PC result has no response")?
            .try_send(bytes)
            .map_err(|_| "Owned PC reply owner gone".into())
    }
}
fn read_pc(reader: &mut impl Read) -> Result<(PcIncoming, Vec<u8>)> {
    let mut len = [0; 4];
    reader
        .read_exact(&mut len)
        .map_err(|_| "Owned PC frame header absent")?;
    let n = u32::from_be_bytes(len) as usize;
    if n == 0 || n > MAX_HEADER {
        return Err("Owned PC frame metadata exceeds bound".into());
    }
    let mut data = vec![0; n];
    reader
        .read_exact(&mut data)
        .map_err(|_| "Owned PC frame metadata incomplete")?;
    reader
        .read_exact(&mut len)
        .map_err(|_| "Owned PC frame raw length absent")?;
    let n = u32::from_be_bytes(len) as usize;
    if n > RAW_LIMIT {
        return Err("Owned PC frame raw exceeds approved bound".into());
    }
    let mut raw = vec![0; n];
    reader
        .read_exact(&mut raw)
        .map_err(|_| "Owned PC frame raw incomplete")?;
    Ok((
        serde_json::from_slice(&data).map_err(|_| "Owned PC frame shape invalid")?,
        raw,
    ))
}
pub(in crate::service) struct PcOwner {
    child: Child,
    worker: Option<JoinHandle<()>>,
    pub receive: tokio::sync::mpsc::Receiver<Result<PcExchange>>,
}
impl PcOwner {
    pub(in crate::service) fn spawn(
        binary: &Path,
        expected_sha: &str,
        root: &Path,
        binding_file: &Path,
        binding: &str,
        parent: &str,
    ) -> Result<Self> {
        if !hex64(expected_sha)
            || !binary.is_absolute()
            || !root.is_absolute()
            || !binding_file.is_absolute()
            || !root.is_dir()
        {
            return Err("Owned PC fixture inputs unavailable".into());
        }
        let bytes = std::fs::read(binary).map_err(|_| "Owned PC executable unavailable")?;
        if hex::encode(Sha256::digest(&bytes)) != expected_sha {
            return Err("Owned PC binary digest changed".into());
        }
        drop(bytes);
        let hello = serde_json::to_vec(&PcOutgoing::Hello { binding, parent })
            .map_err(|_| "Owned PC hello encoding failed")?;
        let mut child = Command::new(binary)
            .arg(root)
            .arg(binding_file)
            .arg(parent)
            .env_clear()
            .env("MYFM_OWNED_TYPED_UPLOAD_FIXTURE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "Owned PC process unavailable")?;
        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Owned PC input unavailable".into());
        };
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Owned PC output unavailable".into());
        };
        let (send, receive) = tokio::sync::mpsc::channel(1);
        let worker = thread::Builder::new()
            .name("owned-pc-upload".into())
            .spawn(move || {
                if let Err(error) = write_frame(&mut stdin, &hello, &[]) {
                    let _ = send.blocking_send(Err(error));
                    return;
                }
                loop {
                    match read_pc(&mut stdout) {
                        Ok((message, raw)) => {
                            if matches!(message, PcIncoming::Result { .. }) {
                                let _ = send.blocking_send(Ok(PcExchange {
                                    message,
                                    raw,
                                    reply: None,
                                }));
                                return;
                            }
                            let (reply, wait) = mpsc::sync_channel(1);
                            if send
                                .blocking_send(Ok(PcExchange {
                                    message,
                                    raw,
                                    reply: Some(reply),
                                }))
                                .is_err()
                            {
                                return;
                            }
                            let Ok(reply) = wait.recv() else {
                                return;
                            };
                            if let Err(error) = write_frame(&mut stdin, &reply, &[]) {
                                let _ = send.blocking_send(Err(error));
                                return;
                            }
                        }
                        Err(error) => {
                            let _ = send.blocking_send(Err(error));
                            return;
                        }
                    }
                }
            })
            .map_err(|_| {
                let _ = child.kill();
                let _ = child.wait();
                "Owned PC worker spawn failed"
            })?;
        Ok(Self {
            child,
            worker: Some(worker),
            receive,
        })
    }
    pub(in crate::service) fn finish(mut self) -> Result<()> {
        self.receive.close();
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = self.child.try_wait().map_err(|_| "Owned PC wait failed")? {
                break status;
            }
            if Instant::now() >= deadline {
                self.child
                    .kill()
                    .map_err(|_| "Owned PC termination failed")?;
                break self
                    .child
                    .wait()
                    .map_err(|_| "Owned PC termination wait failed")?;
            }
            thread::sleep(Duration::from_millis(10));
        };
        self.worker
            .take()
            .ok_or("Owned PC worker absent")?
            .join()
            .map_err(|_| "Owned PC worker panicked")?;
        if !status.success() {
            return Err("Owned PC source worker failed".into());
        }
        Ok(())
    }
}
impl Drop for PcOwner {
    fn drop(&mut self) {
        self.receive.close();
        if self.worker.is_some() {
            let _ = self.child.kill();
            let _ = self.child.wait();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }
}
pub(in crate::service) fn pc_command(metadata: &str, raw: Vec<u8>) -> Result<upload::Command> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Chunk {
        kind: String,
        operation: u64,
        offset: u64,
        length: usize,
    }
    let value: serde_json::Value =
        serde_json::from_str(metadata).map_err(|_| "Owned PC command metadata invalid")?;
    if value.get("kind").and_then(|v| v.as_str()) == Some("chunk") {
        let chunk: Chunk =
            serde_json::from_value(value).map_err(|_| "Owned PC chunk metadata invalid")?;
        if chunk.kind != "chunk"
            || chunk.length != raw.len()
            || raw.is_empty()
            || raw.len() > RAW_LIMIT
        {
            return Err("Owned PC chunk bounds changed".into());
        }
        return Ok(upload::Command::Chunk {
            operation: chunk.operation,
            offset: chunk.offset,
            bytes: raw,
        });
    }
    if !raw.is_empty() {
        return Err("Unexpected raw PC command".into());
    }
    serde_json::from_value(value).map_err(|_| "Owned PC SDK command invalid".into())
}
