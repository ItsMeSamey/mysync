#![cfg(feature = "js_interop_tests")]

mod common;

use common::{node_runtime, oracle_dir};
use compact_encoding::CompactEncoding;
use hypercore::messages::WireHandshake;
use hypercore::replication::replicator::PeerId;
use hypercore::replication::wire::WireMessage;
use hypercore::replication::{DownloadOptions, SharedCore};
use hypercore::{HypercoreBuilder, Storage};
use hyperdrive_rs::{Hyperdrive, PutOptions, content_manifest};
use peeroxide_dht::noise::generate_keypair;
use peeroxide_dht::protomux::{Channel, ChannelEvent, Mux};
use peeroxide_dht::secret_stream::SecretStream;
use serde_json::json;
use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::Duration;
use tokio::net::TcpStream;

struct JsPeer {
    child: Child,
    stdout: BufReader<ChildStdout>,
    port: u16,
    key: [u8; 32],
    content_key: Option<[u8; 32]>,
}

impl JsPeer {
    fn spawn(reference: &str, mode: &str, key: Option<[u8; 32]>, expected: Option<&str>) -> Self {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/js/wire-peer.js");
        let mut command = Command::new(node_runtime());
        command
            .arg(script)
            .arg(mode)
            .current_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/js"))
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if std::path::Path::new(reference).join("index.js").is_file() {
            command.env("HYPERDRIVE_JS_DIR", reference);
        }
        if let Some(key) = key {
            command.arg(hex::encode(key));
        }
        if let Some(expected) = expected {
            command.arg(expected);
        }
        let mut child = command.spawn().expect("spawn JavaScript Hyperdrive peer");
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        stdout
            .read_line(&mut line)
            .expect("read JavaScript peer address");
        let mut fields = line.split_whitespace();
        let port = fields.next().unwrap().parse().unwrap();
        let key: [u8; 32] = hex::decode(fields.next().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let content_key = fields
            .next()
            .filter(|value| *value != "-")
            .map(|value| hex::decode(value).unwrap().try_into().unwrap());
        Self {
            child,
            stdout,
            port,
            key,
            content_key,
        }
    }

    fn read_result(&mut self) -> serde_json::Value {
        let mut line = String::new();
        self.stdout
            .read_line(&mut line)
            .expect("read JavaScript result");
        let json = line
            .trim()
            .strip_prefix("RESULT ")
            .expect("JavaScript result marker");
        serde_json::from_str(json).unwrap()
    }
}

impl Drop for JsPeer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct CoreWire {
    core: SharedCore,
    peer: PeerId,
    channel: Channel,
}

fn encode_handshake(handshake: &WireHandshake) -> Vec<u8> {
    let mut encoded = vec![0; handshake.encoded_size().unwrap()];
    assert!(handshake.encode(&mut encoded).unwrap().is_empty());
    encoded
}

async fn attach_core(
    name: &str,
    mux: &Mux,
    core: SharedCore,
    is_initiator: bool,
    handshake_hash: [u8; 64],
) -> CoreWire {
    let discovery_key = core.discovery_key().await.unwrap();
    let (peer, handshake) = core
        .add_replication_peer(is_initiator, handshake_hash)
        .await
        .unwrap();
    let mut channel = mux
        .create_channel(
            "hypercore/alpha",
            Some(discovery_key.to_vec()),
            Some(encode_handshake(&handshake)),
        )
        .await
        .unwrap();
    let remote = tokio::time::timeout(Duration::from_secs(10), channel.wait_opened())
        .await
        .unwrap_or_else(|_| panic!("JavaScript {name} channel-open timeout"))
        .unwrap_or_else(|error| panic!("JavaScript closed {name} channel during open: {error}"))
        .expect("JavaScript omitted Hypercore handshake");
    let (remote, rest) = WireHandshake::decode(&remote).unwrap();
    assert!(rest.is_empty());
    core.accept_replication_handshake(peer, &remote)
        .await
        .unwrap();
    CoreWire {
        core,
        peer,
        channel,
    }
}

fn send_outgoing(wire: &CoreWire) {
    for message in wire.core.replication_outgoing_for(wire.peer) {
        let mut payload = vec![0; message.encoded_payload_size().unwrap()];
        assert!(message.encode_payload(&mut payload).unwrap().is_empty());
        wire.channel
            .send(message.message_id() as u32, &payload)
            .unwrap();
    }
}

async fn receive(wire: &CoreWire, event: Option<ChannelEvent>) -> bool {
    match event {
        Some(ChannelEvent::Message { message_type, data }) if message_type <= 9 => {
            let message = WireMessage::decode(message_type as u64, &data).unwrap();
            wire.core
                .replication_message(wire.peer, message)
                .await
                .unwrap();
            true
        }
        Some(ChannelEvent::Closed { .. }) | None => false,
        Some(_) => true,
    }
}

async fn serve_until_close(metadata: &mut CoreWire, content: &mut CoreWire) {
    let transfer = async {
        loop {
            send_outgoing(metadata);
            send_outgoing(content);
            tokio::select! {
                event = metadata.channel.recv() => {
                    if !receive(metadata, event).await { break; }
                }
                event = content.channel.recv() => {
                    if !receive(content, event).await { break; }
                }
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), transfer)
        .await
        .expect("live Hyperdrive replication timed out");
}

async fn serve_for(wire: &mut CoreWire, duration: Duration) {
    let deadline = tokio::time::Instant::now() + duration;
    while tokio::time::Instant::now() < deadline {
        send_outgoing(wire);
        if let Ok(event) =
            tokio::time::timeout(Duration::from_millis(20), wire.channel.recv()).await
            && !receive(wire, event).await
        {
            break;
        }
    }
}

fn large_fixture() -> Vec<u8> {
    (0..3 * 65_536 + 137)
        .map(|index| (index % 251) as u8)
        .collect()
}

const BOUNDARY_SIZES: &[usize] = &[
    1, 2, 15, 16, 17, 1_023, 1_024, 65_535, 65_536, 65_537, 131_071, 131_072, 131_073,
];

fn boundary_fixture(size: usize) -> Vec<u8> {
    (0..size)
        .map(|index| ((index * 31 + size) % 251) as u8)
        .collect()
}

async fn populate_rust_fixture(drive: &Hyperdrive) {
    drive
        .put(
            "/wire.txt",
            b"wire data from Rust",
            PutOptions {
                executable: true,
                metadata: Some(json!({ "direction": "rust-to-js" })),
            },
        )
        .await
        .unwrap();
    drive
        .put("/empty", b"", PutOptions::default())
        .await
        .unwrap();
    drive
        .put(
            "/large.bin",
            &large_fixture(),
            PutOptions {
                metadata: Some(json!({ "blocks": 4 })),
                ..PutOptions::default()
            },
        )
        .await
        .unwrap();
    for &size in BOUNDARY_SIZES {
        drive
            .put(
                &format!("/sizes/{size}.bin"),
                &boundary_fixture(size),
                PutOptions {
                    metadata: Some(json!({ "size": size, "boundary": true })),
                    ..PutOptions::default()
                },
            )
            .await
            .unwrap();
    }
    drive
        .put(
            "/nested/deep/file with spaces.txt",
            b"nested Rust",
            PutOptions::default(),
        )
        .await
        .unwrap();
    drive
        .put("/unicode-π-雪.txt", b"unicode Rust", PutOptions::default())
        .await
        .unwrap();
    drive
        .put("/overwritten", b"old", PutOptions::default())
        .await
        .unwrap();
    drive
        .put(
            "/overwritten",
            b"new Rust",
            PutOptions {
                metadata: Some(json!({ "revision": 2 })),
                ..PutOptions::default()
            },
        )
        .await
        .unwrap();
    drive
        .put("/deleted", b"gone", PutOptions::default())
        .await
        .unwrap();
    drive.delete("/deleted").await.unwrap();
    drive
        .symlink(
            "/wire-link",
            "/wire.txt",
            Some(json!({ "kind": "symlink" })),
        )
        .await
        .unwrap();
    drive
        .symlink(
            "/relative-link",
            "../nested/deep/file with spaces.txt",
            None,
        )
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_drive_replicates_live_to_javascript_corestore() {
    let reference = oracle_dir().to_string_lossy().into_owned();
    let drive = Hyperdrive::memory().await.unwrap();
    let expected = "wire data from Rust";
    populate_rust_fixture(&drive).await;

    let mut js = JsPeer::spawn(&reference, "reader", Some(drive.key()), Some(expected));
    assert_eq!(js.key, drive.key());
    let socket = TcpStream::connect(("127.0.0.1", js.port)).await.unwrap();
    let secret = SecretStream::new(true, socket, generate_keypair())
        .await
        .unwrap();
    let handshake_hash = *secret.handshake_hash();
    let (mux, run_mux) = Mux::new(secret);
    let mux_task = tokio::spawn(run_mux);
    let mut metadata = attach_core(
        "metadata",
        &mux,
        drive.metadata_core().clone(),
        true,
        handshake_hash,
    )
    .await;
    // A key-only JavaScript drive cannot derive/open its blobs core until the
    // metadata manifest and Hyperbee header have crossed the first channel.
    serve_for(&mut metadata, Duration::from_millis(500)).await;
    let mut content = attach_core(
        "content",
        &mux,
        drive.content_core().clone(),
        true,
        handshake_hash,
    )
    .await;
    serve_until_close(&mut metadata, &mut content).await;

    let result = js.read_result();
    assert_eq!(result["data"], expected);
    assert_eq!(result["metadata"], json!({ "direction": "rust-to-js" }));
    assert_eq!(result["executable"], true);
    assert_eq!(result["linkname"], "/wire.txt");
    assert_eq!(result["contentKey"], hex::encode(drive.content_key()));
    assert_eq!(result["boundaryCases"], BOUNDARY_SIZES.len());
    mux_task.abort();
}

// Kept here so the next tests can bootstrap a remote content core after the
// metadata manifest arrives without reaching into Hyperdrive internals.
async fn derived_content_reader(metadata: &SharedCore) -> SharedCore {
    let key = metadata.key().await.unwrap();
    let manifest = metadata.manifest().await.unwrap().unwrap();
    let manifest = content_manifest(&manifest, &key).unwrap();
    let content_key = hypercore::hypercore_key(&manifest, false).unwrap();
    SharedCore::from(
        HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(content_key)
            .manifest(manifest)
            .build()
            .await
            .unwrap(),
    )
}

async fn request_all(
    core: &SharedCore,
) -> tokio::task::JoinHandle<Result<bool, hypercore::HypercoreError>> {
    let download = core.download(DownloadOptions::default());
    tokio::spawn(async move { download.done().await })
}

async fn core_has_range(core: &SharedCore, end: u64) -> bool {
    for index in 0..end {
        if !core.has(index).await.unwrap() {
            return false;
        }
    }
    true
}

async fn download_remote_head(wire: &mut CoreWire) {
    let download = request_all(&wire.core).await;
    let transfer = async {
        loop {
            send_outgoing(wire);
            let length = wire.core.length().await.unwrap();
            if length > 0 && core_has_range(&wire.core, length).await {
                break;
            }
            if let Ok(event) =
                tokio::time::timeout(Duration::from_millis(20), wire.channel.recv()).await
            {
                assert!(
                    receive(wire, event).await,
                    "JavaScript closed channel early"
                );
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(15), transfer)
        .await
        .expect("remote Hypercore download timed out");
    download.abort();
}

async fn download_content_range(metadata: &mut CoreWire, content: &mut CoreWire, end: u64) {
    let download = content.core.download(DownloadOptions {
        start: 0,
        end: Some(end),
        ..DownloadOptions::default()
    });
    let download_task = tokio::spawn(async move { download.done().await });
    let transfer = async {
        loop {
            send_outgoing(metadata);
            send_outgoing(content);
            if core_has_range(&content.core, end).await {
                break;
            }
            tokio::select! {
                event = metadata.channel.recv() => {
                    assert!(receive(metadata, event).await, "JavaScript closed metadata channel early");
                }
                event = content.channel.recv() => {
                    assert!(receive(content, event).await, "JavaScript closed content channel early");
                }
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(15), transfer)
        .await
        .expect("remote Hyperdrive content download timed out");
    download_task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_drive_bootstraps_and_downloads_live_javascript_corestore() {
    let reference = oracle_dir().to_string_lossy().into_owned();
    let js = JsPeer::spawn(&reference, "writer", None, None);
    let socket = TcpStream::connect(("127.0.0.1", js.port)).await.unwrap();
    let secret = SecretStream::new(true, socket, generate_keypair())
        .await
        .unwrap();
    let handshake_hash = *secret.handshake_hash();
    let (mux, run_mux) = Mux::new(secret);
    let mux_task = tokio::spawn(run_mux);

    let metadata_core = SharedCore::from(
        HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(js.key)
            .build()
            .await
            .unwrap(),
    );
    let mut metadata = attach_core(
        "metadata",
        &mux,
        metadata_core.clone(),
        true,
        handshake_hash,
    )
    .await;
    download_remote_head(&mut metadata).await;

    let content_core = derived_content_reader(&metadata_core).await;
    assert_eq!(Some(content_core.key().await.unwrap()), js.content_key);
    let mut content =
        attach_core("content", &mux, content_core.clone(), true, handshake_hash).await;
    let drive = Hyperdrive::from_cores(metadata_core, content_core)
        .await
        .unwrap();
    let blobs_length = drive.get_blobs_length().await.unwrap();
    assert!(blobs_length > 20, "fixture should span many content blocks");
    download_content_range(&mut metadata, &mut content, blobs_length).await;

    let entry = drive.entry("/wire.txt", false).await.unwrap().unwrap();
    assert_eq!(
        entry.value.metadata,
        Some(json!({ "direction": "js-to-rust" }))
    );
    assert!(entry.value.executable);
    assert_eq!(
        drive.get("/wire.txt").await.unwrap().unwrap(),
        b"wire data from JavaScript"
    );
    assert_eq!(drive.get("/empty").await.unwrap().unwrap(), b"");
    assert_eq!(
        drive.get("/large.bin").await.unwrap().unwrap(),
        large_fixture()
    );
    for &size in BOUNDARY_SIZES {
        assert_eq!(
            drive
                .get(&format!("/sizes/{size}.bin"))
                .await
                .unwrap()
                .unwrap(),
            boundary_fixture(size),
            "content mismatch at the {size}-byte boundary"
        );
        let boundary = drive
            .entry(&format!("/sizes/{size}.bin"), false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            boundary.value.metadata,
            Some(json!({ "size": size, "boundary": true }))
        );
    }
    assert_eq!(
        drive
            .get("/nested/deep/file with spaces.txt")
            .await
            .unwrap()
            .unwrap(),
        b"nested JavaScript"
    );
    assert_eq!(
        drive.get("/unicode-π-雪.txt").await.unwrap().unwrap(),
        b"unicode JavaScript"
    );
    assert_eq!(
        drive.get("/overwritten").await.unwrap().unwrap(),
        b"new JavaScript"
    );
    assert_eq!(drive.entry("/deleted", false).await.unwrap(), None);
    let link = drive.entry("/wire-link", false).await.unwrap().unwrap();
    assert_eq!(link.value.linkname.as_deref(), Some("/wire.txt"));
    let followed = drive.entry("/wire-link", true).await.unwrap().unwrap();
    assert_eq!(followed.key, "/wire.txt");
    let relative = drive.entry("/relative-link", true).await.unwrap().unwrap();
    assert_eq!(relative.key, "/nested/deep/file with spaces.txt");

    metadata.channel.close();
    content.channel.close();
    mux_task.abort();
}
