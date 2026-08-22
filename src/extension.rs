use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, OnceLock};

use futures_lite::StreamExt;
use hypercore::replication::{
    DownloadOptions, Extension as CoreExtension, ExtensionHandler, PeerId, SessionHook,
    SessionOptions,
};
use prost::Message;
use tokio::sync::RwLock;

use crate::messages::{extension, Extension};
use crate::traverse::{LimitValue, TraverseConfig};
use crate::{Hyperbee, HyperbeeError, Tree};

const FLUSH_BATCH: usize = 128;
const MAX_ACTIVE_BATCH: usize = 2048 + FLUSH_BATCH;

impl Hyperbee {
    pub(crate) async fn register_extension(&self) -> Result<(), HyperbeeError> {
        let tree = Arc::downgrade(&self.tree);
        let extension = Arc::new(OnceLock::<CoreExtension>::new());
        let outgoing = extension.clone();
        let core = self.tree.read().await.blocks.read().await.core();
        let registered = core.register_extension(
            "hyperbee",
            Some(ExtensionHandler::new(move |message, peer| {
                let tree = tree.clone();
                let outgoing = outgoing.clone();
                tokio::spawn(async move {
                    let Some(tree) = tree.upgrade() else { return };
                    let Some(outgoing) = outgoing.get().cloned() else {
                        return;
                    };
                    handle_message(tree, outgoing, peer, message).await;
                });
            })),
        )?;
        let _ = extension.set(registered);
        Ok(())
    }
}

async fn handle_message(
    tree: Arc<RwLock<Tree>>,
    outgoing: CoreExtension,
    peer: PeerId,
    bytes: Vec<u8>,
) {
    let Ok(message) = Extension::decode(bytes.as_slice()) else {
        return;
    };
    let core = tree.read().await.blocks.read().await.core();

    if let Some(cache) = message.cache {
        if !cache.blocks.is_empty() {
            let download = core.download(DownloadOptions {
                blocks: Some(cache.blocks),
                ..DownloadOptions::default()
            });
            tokio::spawn(async move {
                let _ = download.done().await;
            });
        }
    }

    if let Some(get) = message.get {
        answer_get(tree.clone(), outgoing.clone(), peer, get).await;
    }
    if let Some(iterator) = message.iterator {
        answer_iterator(tree, outgoing, peer, iterator).await;
    }
}

async fn tracing_bee(
    tree: Arc<RwLock<Tree>>,
    version: u64,
) -> Result<(Hyperbee, Arc<Mutex<Vec<u64>>>), HyperbeeError> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hook_seen = seen.clone();
    let core = tree
        .read()
        .await
        .blocks
        .read()
        .await
        .core()
        .session(SessionOptions {
            wait: Some(false),
            onseq: Some(SessionHook::new(move |seq| {
                hook_seen
                    .lock()
                    .expect("extension trace poisoned")
                    .push(seq);
            })),
            ..SessionOptions::default()
        })
        .await?;
    let traced_tree = Tree::from_hypercore(core)?;
    let bee = Hyperbee {
        tree: Arc::new(RwLock::new(traced_tree)),
    }
    .checkout(version)
    .await?;
    Ok((bee, seen))
}

async fn answer_get(
    tree: Arc<RwLock<Tree>>,
    outgoing: CoreExtension,
    peer: PeerId,
    get: extension::Get,
) {
    let Some(version) = get.version else { return };
    let current = tree.read().await.version().await;
    if version == 0 || version > current {
        return;
    }
    let Ok((bee, seen)) = tracing_bee(tree, version).await else {
        return;
    };
    let _ = bee.get(get.key.as_deref().unwrap_or_default()).await;
    send_blocks(&outgoing, peer, take_unique(&seen, 0)).await;
}

async fn answer_iterator(
    tree: Arc<RwLock<Tree>>,
    outgoing: CoreExtension,
    peer: PeerId,
    iterator: extension::Iterator,
) {
    let Some(version) = iterator.version else {
        return;
    };
    let current = tree.read().await.version().await;
    if version == 0 || version > current {
        return;
    }
    let Ok((bee, seen)) = tracing_bee(tree, version).await else {
        return;
    };
    let (min_value, min_inclusive) = if let Some(gt) = iterator.gt {
        (LimitValue::Finite(gt), false)
    } else if let Some(gte) = iterator.gte {
        (LimitValue::Finite(gte), true)
    } else {
        (
            LimitValue::Infinite(crate::keys::InfiniteKeys::Negative),
            true,
        )
    };
    let (max_value, max_inclusive) = if let Some(lt) = iterator.lt {
        (LimitValue::Finite(lt), false)
    } else if let Some(lte) = iterator.lte {
        (LimitValue::Finite(lte), true)
    } else {
        (
            LimitValue::Infinite(crate::keys::InfiniteKeys::Positive),
            true,
        )
    };
    let config = TraverseConfig {
        min_value,
        min_inclusive,
        max_value,
        max_inclusive,
        reversed: iterator.reverse.unwrap_or(false),
        limit: iterator
            .limit
            .filter(|limit| *limit != 0)
            .and_then(|limit| usize::try_from(limit).ok()),
    };
    if let Ok(mut stream) = bee.traverse(config).await {
        while stream.next().await.is_some() {
            if seen.lock().expect("extension trace poisoned").len() >= MAX_ACTIVE_BATCH {
                break;
            }
        }
    }
    send_blocks(
        &outgoing,
        peer,
        take_unique(&seen, iterator.checkpoint.len()),
    )
    .await;
}

fn take_unique(seen: &Mutex<Vec<u64>>, skip: usize) -> Vec<u64> {
    let mut unique = BTreeSet::new();
    seen.lock()
        .expect("extension trace poisoned")
        .iter()
        .skip(skip)
        .copied()
        .filter(|seq| unique.insert(*seq))
        .take(MAX_ACTIVE_BATCH)
        .collect()
}

async fn send_blocks(outgoing: &CoreExtension, peer: PeerId, blocks: Vec<u64>) {
    for blocks in blocks.chunks(FLUSH_BATCH) {
        let Some(start) = blocks.iter().min().copied() else {
            continue;
        };
        let end = blocks.iter().max().copied().unwrap_or(start) + 1;
        let message = Extension {
            cache: Some(extension::Cache {
                start,
                end,
                blocks: blocks.to_vec(),
            }),
            get: None,
            iterator: None,
        };
        let _ = outgoing.send(message.encode_to_vec(), peer).await;
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, ChildStdout, Command, Stdio};
    use std::time::Duration;

    use hypercore::{HypercoreBuilder, Storage};
    use peeroxide_dht::noise::generate_keypair;
    use peeroxide_dht::secret_stream::SecretStream;
    use serde_json::Value;
    use tokio::net::TcpStream;

    use super::*;

    struct JsPeer(Child);

    impl Drop for JsPeer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn_js_peer(
        mode: &str,
        key: Option<[u8; 32]>,
    ) -> (JsPeer, BufReader<ChildStdout>, u16, [u8; 32]) {
        let mut command = Command::new("node");
        command.arg("tests/common/js/wire-peer.js").arg(mode);
        if let Some(key) = key {
            command.arg(hex(&key));
        }
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start JavaScript Hyperbee peer");
        let mut stdout = BufReader::new(child.stdout.take().expect("JavaScript stdout"));
        let mut line = String::new();
        stdout
            .read_line(&mut line)
            .expect("read JavaScript peer address");
        let mut fields = line.split_whitespace();
        let port = fields.next().expect("port").parse().expect("numeric port");
        let key = decode_hex(fields.next().expect("Hypercore key"));
        (JsPeer(child), stdout, port, key)
    }

    async fn run_wire(
        core: hypercore::replication::SharedCore,
        port: u16,
    ) -> Result<(), HyperbeeError> {
        let socket = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|error| HyperbeeError::PeeroxideReplication(error.to_string()))?;
        let mut stream = SecretStream::new(true, socket, generate_keypair())
            .await
            .map_err(|error| HyperbeeError::PeeroxideReplication(error.to_string()))?;
        let handshake_hash = *stream.handshake_hash();
        let (channel, open) = core
            .create_protocol_channel(1, true, handshake_hash)
            .await?;
        stream
            .write(&open)
            .await
            .map_err(|error| HyperbeeError::PeeroxideReplication(error.to_string()))?;
        loop {
            for packet in channel.drain()? {
                stream
                    .write(&packet)
                    .await
                    .map_err(|error| HyperbeeError::PeeroxideReplication(error.to_string()))?;
            }
            match tokio::time::timeout(Duration::from_millis(20), stream.read()).await {
                Ok(Ok(Some(packet))) => {
                    channel.receive(&packet).await?;
                }
                Ok(Ok(None)) => break,
                Ok(Err(error)) => {
                    return Err(HyperbeeError::PeeroxideReplication(error.to_string()));
                }
                Err(_) => {}
            }
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rust_reads_javascript_hyperbee_over_live_wire() -> Result<(), HyperbeeError> {
        let (_js, _stdout, port, key) = spawn_js_peer("writer", None);
        let core = hypercore::replication::SharedCore::from_hypercore(
            HypercoreBuilder::new(Storage::new_memory().await?)
                .key(key)
                .build()
                .await?,
        );
        let bee = Hyperbee::from_hypercore(core.clone())?;
        bee.register_extension().await?;
        let wire = tokio::spawn(run_wire(core, port));

        tokio::time::timeout(Duration::from_secs(15), async {
            while bee.version().await <= 1 {
                bee.update().await?;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<(), HyperbeeError>(())
        })
        .await
        .expect("JavaScript update timed out")?;
        assert_eq!(
            bee.get(b"key-000").await?.unwrap().1,
            Some(b"value-0".to_vec())
        );
        assert!(bee.get(b"key-010").await?.is_none());
        assert_eq!(
            bee.get(b"key-050").await?.unwrap().1,
            Some(b"replacement".to_vec())
        );
        assert_eq!(bee.get(&[0, 255]).await?.unwrap().1, Some(vec![0, 1, 255]));
        wire.abort();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn javascript_sparse_queries_rust_hyperbee_extension() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        let batch = bee.batch().await?;
        for i in 0..96 {
            let key = format!("key-{i:03}");
            let value = format!("value-{i}");
            batch.put(key.as_bytes(), Some(value.as_bytes())).await?;
        }
        batch.put(&[0], Some(&[])).await?;
        batch.put(&[0, 255], Some(&[0, 1, 255])).await?;
        batch.put(&[255], Some(&[255, 0])).await?;
        batch.flush().await?;
        bee.del(b"key-010").await?;
        bee.put(b"key-050", Some(b"replacement")).await?;
        bee.register_extension().await?;

        let core = bee.tree.read().await.blocks.read().await.core();
        let key = core.key().await?;
        let (_js, mut stdout, port, advertised_key) = spawn_js_peer("reader", Some(key));
        assert_eq!(advertised_key, key);
        let wire = tokio::spawn(run_wire(core, port));

        let result = tokio::task::spawn_blocking(move || {
            let mut line = String::new();
            stdout
                .read_line(&mut line)
                .expect("read JavaScript query result");
            serde_json::from_str::<Value>(&line).expect("valid JavaScript result JSON")
        });
        let result = tokio::time::timeout(Duration::from_secs(15), result)
            .await
            .expect("JavaScript sparse queries timed out")
            .expect("result reader task");
        assert_eq!(result["first"], "value-0");
        assert!(result["deleted"].is_null());
        assert_eq!(result["replaced"], "replacement");
        assert_eq!(result["binary"], "0001ff");
        assert_eq!(
            result["range"],
            serde_json::json!(["key-090", "key-091", "key-092"])
        );
        wire.await.expect("wire task")?;
        Ok(())
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn decode_hex(value: &str) -> [u8; 32] {
        assert_eq!(value.len(), 64);
        let mut bytes = [0; 32];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).expect("hex byte");
        }
        bytes
    }
}
