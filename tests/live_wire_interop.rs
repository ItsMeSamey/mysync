#![cfg(all(feature = "js_interop_tests", not(target_arch = "wasm32")))]

use std::{
    io::{BufRead, BufReader},
    process::{Child, ChildStdout, Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use compact_encoding::CompactEncoding;
use data_encoding::HEXLOWER;
use hypercore::{
    HypercoreBuilder, RequestBlock, Storage,
    messages::{WireHandshake, WireRequest},
    replication::{DownloadOptions, ExtensionHandler, SharedCore, wire::WireMessage},
};
use peeroxide_dht::{
    noise::generate_keypair,
    protomux::{ChannelEvent, Mux},
    secret_stream::SecretStream,
};
use tokio::{net::TcpStream, time};

struct JsPeer(Child);

impl Drop for JsPeer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_js_peer(
    mode: Option<(&str, Option<[u8; 32]>)>,
) -> (JsPeer, BufReader<ChildStdout>, u16, [u8; 32]) {
    // Bun currently aborts in HypercoreStorage's fs-native-extensions N-API
    // module (unsupported uv_get_osfhandle), so the live storage peer must run
    // under Node. Pure codec oracles continue to use Bun.
    let mut child = Command::new("node");
    child.arg("tests/js/live_replication.js");
    if let Some((mode, key)) = mode {
        child.arg(mode);
        if let Some(key) = key {
            child.arg(HEXLOWER.encode(&key));
        }
    }
    let mut child = child
        .env("NODE_PATH", ".tmp/jsref/node_modules")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn JavaScript Hypercore peer with Node");
    let mut line = String::new();
    let mut stdout = BufReader::new(child.stdout.take().expect("JavaScript stdout"));
    stdout
        .read_line(&mut line)
        .expect("read JavaScript peer address");
    let mut fields = line.split_whitespace();
    let port = fields.next().expect("port").parse().expect("numeric port");
    let key_bytes = HEXLOWER
        .decode(fields.next().expect("key").as_bytes())
        .expect("hex key");
    let key: [u8; 32] = key_bytes.try_into().expect("32-byte Hypercore key");
    (JsPeer(child), stdout, port, key)
}

fn encode_handshake(handshake: &WireHandshake) -> Vec<u8> {
    let mut encoded = vec![0; handshake.encoded_size().expect("handshake size")];
    let rest = handshake.encode(&mut encoded).expect("encode handshake");
    assert!(rest.is_empty());
    encoded
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_downloads_from_live_javascript_hypercore_channel() {
    let (_js, _stdout, port, key) = spawn_js_peer(Some(("writer-encrypted", None)));
    let socket = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect to JS peer");
    let secret = SecretStream::new(true, socket, generate_keypair())
        .await
        .expect("Noise + SecretStream handshake with JS");
    let handshake_hash = *secret.handshake_hash();
    let (mux, run_mux) = Mux::new(secret);
    let mux_task = tokio::spawn(run_mux);

    let storage = Storage::new_memory().await.expect("memory storage");
    let core = SharedCore::from(
        HypercoreBuilder::new(storage)
            .key(key)
            .encryption_key([0x42; 32])
            .build()
            .await
            .expect("reader core"),
    );
    let discovery_key = core.discovery_key().await.expect("discovery key");
    let extension_reply = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let extension_reply_handler = extension_reply.clone();
    let extension = core
        .register_extension(
            "compat-x",
            Some(ExtensionHandler::new(move |message, _peer| {
                extension_reply_handler.lock().unwrap().push(message);
            })),
        )
        .unwrap();
    let (peer, local_handshake) = core
        .add_replication_peer(true, handshake_hash)
        .await
        .expect("attach replication peer");
    let mut channel = mux
        .create_channel(
            "hypercore/alpha",
            Some(discovery_key.to_vec()),
            Some(encode_handshake(&local_handshake)),
        )
        .await
        .expect("open Hypercore channel");
    let remote_handshake = time::timeout(Duration::from_secs(10), channel.wait_opened())
        .await
        .expect("JS channel open timeout")
        .expect("JS channel open")
        .expect("JS Hypercore handshake");
    let (remote_handshake, rest) =
        WireHandshake::decode(&remote_handshake).expect("decode JS handshake");
    assert!(rest.is_empty());
    core.accept_replication_handshake(peer, &remote_handshake)
        .await
        .expect("authenticate JS capability");
    extension.send(b"rust-ping".to_vec(), peer).await.unwrap();

    let download = core.download(DownloadOptions {
        start: 0,
        end: Some(3),
        ..DownloadOptions::default()
    });
    let download_task = tokio::spawn(async move { download.done().await });

    let transfer = async {
        loop {
            for message in core.replication_outgoing_for(peer) {
                let mut payload = vec![0; message.encoded_payload_size()?];
                let rest = message.encode_payload(&mut payload)?;
                debug_assert!(rest.is_empty());
                channel
                    .send(message.message_id() as u32, &payload)
                    .map_err(|error| hypercore::HypercoreError::InvalidOperation {
                        context: format!("Protomux send failed: {error}"),
                    })?;
            }
            if extension_reply.lock().unwrap().as_slice()
                == [b"js-reply-one".to_vec(), b"js-reply-two".to_vec()]
                && core.length().await? == 3
                && core.has(0).await?
                && core.has(1).await?
                && core.has(2).await?
            {
                break Ok::<(), hypercore::HypercoreError>(());
            }
            match time::timeout(Duration::from_millis(50), channel.recv()).await {
                Ok(Some(ChannelEvent::Message { message_type, data })) if message_type <= 9 => {
                    let message = WireMessage::decode(message_type as u64, &data)?;
                    core.replication_message(peer, message).await?;
                }
                Ok(Some(ChannelEvent::Closed { .. })) | Ok(None) => {
                    break Err(hypercore::HypercoreError::InvalidOperation {
                        context: "JavaScript closed the Hypercore channel early".into(),
                    });
                }
                Ok(Some(_)) | Err(_) => {}
            }
        }
    };
    time::timeout(Duration::from_secs(15), transfer)
        .await
        .expect("replication timeout")
        .expect("replication failed");
    download_task
        .await
        .expect("download task joined")
        .expect("download completed");

    assert_eq!(core.get(0).await.unwrap(), Some(b"alpha".to_vec()));
    assert_eq!(core.get(1).await.unwrap(), Some(b"beta".to_vec()));
    assert_eq!(core.get(2).await.unwrap(), Some(b"gamma".to_vec()));
    channel.close();
    mux_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_respects_live_javascript_sparse_availability() {
    let (_js, _stdout, port, key) = spawn_js_peer(Some(("writer-sparse", None)));
    let socket = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect to sparse JS peer");
    let secret = SecretStream::new(false, socket, generate_keypair())
        .await
        .expect("Noise handshake with sparse JS peer");
    let handshake_hash = *secret.handshake_hash();
    let (mux, run_mux) = Mux::new(secret);
    let mux_task = tokio::spawn(run_mux);
    let core = SharedCore::from(
        HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(key)
            .build()
            .await
            .unwrap(),
    );
    let discovery_key = core.discovery_key().await.unwrap();
    let (peer, local_handshake) = core
        .add_replication_peer(false, handshake_hash)
        .await
        .unwrap();
    let mut channel = mux
        .create_channel(
            "hypercore/alpha",
            Some(discovery_key.to_vec()),
            Some(encode_handshake(&local_handshake)),
        )
        .await
        .unwrap();
    let remote = time::timeout(Duration::from_secs(10), channel.wait_opened())
        .await
        .expect("sparse JS channel timeout")
        .unwrap()
        .unwrap();
    let (remote, rest) = WireHandshake::decode(&remote).unwrap();
    assert!(rest.is_empty());
    core.accept_replication_handshake(peer, &remote)
        .await
        .unwrap();

    // Ask explicitly for the cleared tail block. The JS peer must answer with
    // wire.noData rather than closing or sending an invalid proof.
    let unavailable_request = WireMessage::Request(WireRequest {
        id: 9_999,
        fork: 0,
        block: Some(RequestBlock { index: 2, nodes: 0 }),
        hash: None,
        seek: None,
        upgrade: None,
        manifest: false,
        priority: 0,
    });
    let mut unavailable_payload = vec![0; unavailable_request.encoded_payload_size().unwrap()];
    assert!(
        unavailable_request
            .encode_payload(&mut unavailable_payload)
            .unwrap()
            .is_empty()
    );
    channel
        .send(
            unavailable_request.message_id() as u32,
            &unavailable_payload,
        )
        .unwrap();

    let download = core.download(DownloadOptions {
        blocks: Some(vec![0, 1]),
        ..DownloadOptions::default()
    });
    let download_task = tokio::spawn(async move { download.done().await });
    let transfer = async {
        let mut saw_no_data = false;
        loop {
            for message in core.replication_outgoing_for(peer) {
                let mut payload = vec![0; message.encoded_payload_size()?];
                let rest = message.encode_payload(&mut payload)?;
                debug_assert!(rest.is_empty());
                channel
                    .send(message.message_id() as u32, &payload)
                    .map_err(|error| hypercore::HypercoreError::InvalidOperation {
                        context: format!("Protomux send failed: {error}"),
                    })?;
            }
            if saw_no_data && core.length().await? == 3 && core.has(0).await? && core.has(1).await?
            {
                break Ok::<(), hypercore::HypercoreError>(());
            }
            match time::timeout(Duration::from_millis(50), channel.recv()).await {
                Ok(Some(ChannelEvent::Message { message_type, data })) if message_type <= 9 => {
                    let message = WireMessage::decode(message_type as u64, &data)?;
                    if matches!(&message, WireMessage::NoData(no) if no.request == 9_999) {
                        saw_no_data = true;
                    } else {
                        core.replication_message(peer, message).await?;
                    }
                }
                Ok(Some(ChannelEvent::Closed { .. })) | Ok(None) => {
                    break Err(hypercore::HypercoreError::InvalidOperation {
                        context: "JavaScript closed sparse channel early".into(),
                    });
                }
                Ok(Some(_)) | Err(_) => {}
            }
        }
    };
    time::timeout(Duration::from_secs(15), transfer)
        .await
        .expect("sparse replication timeout")
        .expect("sparse replication failed");
    download_task.await.unwrap().unwrap();
    assert_eq!(core.get(0).await.unwrap(), Some(b"alpha".to_vec()));
    assert_eq!(
        core.get_with_options(
            2,
            hypercore::replication::ReadOptions {
                wait: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap(),
        None,
    );
    assert_eq!(core.get(1).await.unwrap(), Some(b"beta".to_vec()));
    channel.close();
    mux_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_follows_live_javascript_fork_and_redownloads_replaced_blocks() {
    let (_js, _stdout, port, key) = spawn_js_peer(Some(("writer-reorg", None)));
    let socket = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect to JS peer");
    let secret = SecretStream::new(true, socket, generate_keypair())
        .await
        .expect("Noise + SecretStream handshake with JS");
    let handshake_hash = *secret.handshake_hash();
    let (mux, run_mux) = Mux::new(secret);
    let mux_task = tokio::spawn(run_mux);
    let core = SharedCore::from(
        HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(key)
            .build()
            .await
            .expect("reader core"),
    );
    let discovery_key = core.discovery_key().await.expect("discovery key");
    let (peer, local_handshake) = core
        .add_replication_peer(true, handshake_hash)
        .await
        .unwrap();
    let mut channel = mux
        .create_channel(
            "hypercore/alpha",
            Some(discovery_key.to_vec()),
            Some(encode_handshake(&local_handshake)),
        )
        .await
        .expect("open Hypercore channel");
    let remote_handshake = time::timeout(Duration::from_secs(10), channel.wait_opened())
        .await
        .expect("JS channel open timeout")
        .expect("JS channel open")
        .expect("JS Hypercore handshake");
    let (remote_handshake, rest) = WireHandshake::decode(&remote_handshake).unwrap();
    assert!(rest.is_empty());
    core.accept_replication_handshake(peer, &remote_handshake)
        .await
        .unwrap();
    // An open-ended download remains attached across live fork changes, like
    // Hypercore JS's live range request. A finite `.done()` range is settled
    // and detached once the original three blocks arrive.
    let download = core.download(DownloadOptions::default());
    let download_task = tokio::spawn(async move { download.done().await });

    let transfer = async {
        loop {
            for message in core.replication_outgoing_for(peer) {
                let mut payload = vec![0; message.encoded_payload_size()?];
                let rest = message.encode_payload(&mut payload)?;
                debug_assert!(rest.is_empty());
                channel
                    .send(message.message_id() as u32, &payload)
                    .map_err(|error| hypercore::HypercoreError::InvalidOperation {
                        context: format!("Protomux send failed: {error}"),
                    })?;
            }
            let no_wait = hypercore::replication::ReadOptions {
                wait: Some(false),
                ..Default::default()
            };
            if core.fork().await? >= 1
                && core.length().await? == 3
                && core.get_with_options(1, no_wait.clone()).await?.as_deref() == Some(b"fork-beta")
                && core.get_with_options(2, no_wait).await?.as_deref() == Some(b"fork-gamma")
            {
                break Ok::<(), hypercore::HypercoreError>(());
            }
            match time::timeout(Duration::from_millis(50), channel.recv()).await {
                Ok(Some(ChannelEvent::Message { message_type, data })) if message_type <= 9 => {
                    let message = WireMessage::decode(message_type as u64, &data)?;
                    core.replication_message(peer, message).await?;
                }
                Ok(Some(ChannelEvent::Closed { .. })) | Ok(None) => {
                    break Err(hypercore::HypercoreError::InvalidOperation {
                        context: "JavaScript closed during fork replication".into(),
                    });
                }
                Ok(Some(_)) | Err(_) => {}
            }
        }
    };
    time::timeout(Duration::from_secs(15), transfer)
        .await
        .expect("fork replication timeout")
        .expect("fork replication failed");
    download_task.abort();
    assert_eq!(core.get(0).await.unwrap(), Some(b"alpha".to_vec()));
    assert_eq!(core.get(1).await.unwrap(), Some(b"fork-beta".to_vec()));
    assert_eq!(core.get(2).await.unwrap(), Some(b"fork-gamma".to_vec()));
    channel.close();
    mux_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn javascript_downloads_from_live_rust_hypercore_channel() {
    let storage = Storage::new_memory().await.expect("memory storage");
    let core = SharedCore::from(
        HypercoreBuilder::new(storage)
            .encryption_key([0x42; 32])
            .build()
            .await
            .expect("writer core"),
    );
    core.append_batch([b"alpha".as_slice(), b"beta".as_slice(), b"gamma".as_slice()])
        .await
        .expect("append Rust blocks");
    let key = core.key().await.expect("Rust Hypercore key");
    let (mut js, mut stdout, port, advertised_key) =
        spawn_js_peer(Some(("reader-encrypted", Some(key))));
    assert_eq!(advertised_key, key);

    let socket = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect to JS peer");
    let secret = SecretStream::new(true, socket, generate_keypair())
        .await
        .expect("Noise + SecretStream handshake with JS");
    let handshake_hash = *secret.handshake_hash();
    let (mux, run_mux) = Mux::new(secret);
    let mux_task = tokio::spawn(run_mux);
    let discovery_key = core.discovery_key().await.expect("discovery key");
    let (peer, local_handshake) = core
        .add_replication_peer(true, handshake_hash)
        .await
        .expect("attach replication peer");
    let mut channel = mux
        .create_channel(
            "hypercore/alpha",
            Some(discovery_key.to_vec()),
            Some(encode_handshake(&local_handshake)),
        )
        .await
        .expect("open Hypercore channel");
    let remote_handshake = time::timeout(Duration::from_secs(10), channel.wait_opened())
        .await
        .expect("JS channel open timeout")
        .expect("JS channel open")
        .expect("JS Hypercore handshake");
    let (remote_handshake, rest) =
        WireHandshake::decode(&remote_handshake).expect("decode JS handshake");
    assert!(rest.is_empty());
    core.accept_replication_handshake(peer, &remote_handshake)
        .await
        .expect("authenticate JS capability");

    let serve = async {
        loop {
            for message in core.replication_outgoing_for(peer) {
                let mut payload = vec![0; message.encoded_payload_size()?];
                let rest = message.encode_payload(&mut payload)?;
                debug_assert!(rest.is_empty());
                channel
                    .send(message.message_id() as u32, &payload)
                    .map_err(|error| hypercore::HypercoreError::InvalidOperation {
                        context: format!("Protomux send failed: {error}"),
                    })?;
            }
            match time::timeout(Duration::from_millis(50), channel.recv()).await {
                Ok(Some(ChannelEvent::Message { message_type, data })) if message_type <= 9 => {
                    core.replication_message(
                        peer,
                        WireMessage::decode(message_type as u64, &data)?,
                    )
                    .await?;
                }
                Ok(Some(ChannelEvent::Closed { .. })) | Ok(None) => {
                    break Ok::<(), hypercore::HypercoreError>(());
                }
                Ok(Some(_)) | Err(_) => {}
            }
        }
    };
    time::timeout(Duration::from_secs(15), serve)
        .await
        .expect("upload timeout")
        .expect("upload failed");
    let mut result = String::new();
    stdout
        .read_line(&mut result)
        .expect("read JS download result");
    assert_eq!(result.trim(), "received alpha,beta,gamma");
    let status = js.0.wait().expect("wait for JS reader");
    assert!(status.success(), "JS reader exited with {status}");
    mux_task.abort();
}
