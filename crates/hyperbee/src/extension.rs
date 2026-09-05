use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};

use compact_encoding::CompactEncoding;
use futures::StreamExt;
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

struct TraceCollector {
    skip_remaining: usize,
    unique: HashSet<u64>,
    blocks: Vec<u64>,
}

impl TraceCollector {
    fn new(skip: usize) -> Self {
        Self {
            skip_remaining: skip,
            unique: HashSet::with_capacity(MAX_ACTIVE_BATCH),
            blocks: Vec::with_capacity(MAX_ACTIVE_BATCH),
        }
    }

    fn record(&mut self, seq: u64) {
        if self.skip_remaining > 0 {
            self.skip_remaining -= 1;
            return;
        }
        if self.blocks.len() >= MAX_ACTIVE_BATCH {
            return;
        }
        if self.unique.insert(seq) {
            self.blocks.push(seq);
        }
    }

    fn is_full(&self) -> bool {
        self.blocks.len() >= MAX_ACTIVE_BATCH
    }

    fn take_blocks(&mut self) -> Vec<u64> {
        self.unique.clear();
        std::mem::take(&mut self.blocks)
    }
}

impl Hyperbee {
    pub(crate) async fn register_extension(&self) -> Result<CoreExtension, HyperbeeError> {
        let tree = self.tree.read().await;
        let blocks = Arc::downgrade(&tree.blocks);
        let write_lock = tree.write_lock.clone();
        drop(tree);
        let extension = Arc::new(OnceLock::<CoreExtension>::new());
        let outgoing = extension.clone();
        let core = self.tree.read().await.blocks.read().await.core();
        let registered = core.register_extension(
            "hyperbee",
            Some(ExtensionHandler::new(move |message, peer| {
                let blocks = blocks.clone();
                let write_lock = write_lock.clone();
                let outgoing = outgoing.clone();
                tokio::spawn(async move {
                    let Some(blocks) = blocks.upgrade() else {
                        return;
                    };
                    let Some(outgoing) = outgoing.get().cloned() else {
                        return;
                    };
                    let tree = Arc::new(RwLock::new(Tree {
                        blocks,
                        write_lock,
                        checkout: None,
                        owns_core_session: false,
                    }));
                    handle_message(tree, outgoing, peer, message).await;
                });
            })),
        )?;
        let _ = extension.set(registered.clone());
        Ok(registered)
    }

    pub(crate) async fn request_extension_get(&self, key: &[u8]) -> Result<(), HyperbeeError> {
        let version = self.version().await?;
        if version <= 1 {
            return Ok(());
        }
        let core = self.tree.read().await.blocks.read().await.core();
        if core.has(version - 1).await? {
            return Ok(());
        }
        let outgoing = self.register_extension().await?;
        outgoing
            .broadcast(
                Extension {
                    cache: None,
                    get: Some(extension::Get {
                        version: Some(version),
                        key: Some(key.to_vec()),
                    }),
                    iterator: None,
                }
                .encode_to_vec()
                .to_encoded_bytes()
                .map_err(|error| {
                    HyperbeeError::InvalidArgument(format!("extension payload: {error}"))
                })?
                .into_vec(),
            )
            .await?;
        Ok(())
    }

    pub(crate) async fn request_extension_iterator(
        &self,
        config: &TraverseConfig,
    ) -> Result<(), HyperbeeError> {
        if config.limit == Some(0) {
            return Ok(());
        }
        let version = self.version().await?;
        if version <= 1 {
            return Ok(());
        }
        let core = self.tree.read().await.blocks.read().await.core();
        if core.has(version - 1).await? {
            return Ok(());
        }
        let (gte, gt) = encode_lower_bound(config);
        let (lte, lt) = encode_upper_bound(config);
        self.register_extension()
            .await?
            .broadcast(
                Extension {
                    cache: None,
                    get: None,
                    iterator: Some(extension::Iterator {
                        version: Some(version),
                        gte,
                        gt,
                        lte,
                        lt,
                        limit: Some(config.limit.unwrap_or(0) as u64),
                        reverse: Some(config.reversed),
                        checkpoint: Vec::new(),
                    }),
                }
                .encode_to_vec()
                .to_encoded_bytes()
                .map_err(|error| {
                    HyperbeeError::InvalidArgument(format!("extension payload: {error}"))
                })?
                .into_vec(),
            )
            .await?;
        Ok(())
    }
}

fn encode_lower_bound(config: &TraverseConfig) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    match &config.min_value {
        LimitValue::Finite(value) if config.min_inclusive => (Some(value.clone()), None),
        LimitValue::Finite(value) => (None, Some(value.clone())),
        LimitValue::Infinite(_) => (None, None),
    }
}

fn encode_upper_bound(config: &TraverseConfig) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    match &config.max_value {
        LimitValue::Finite(value) if config.max_inclusive => (Some(value.clone()), None),
        LimitValue::Finite(value) => (None, Some(value.clone())),
        LimitValue::Infinite(_) => (None, None),
    }
}

async fn handle_message(
    tree: Arc<RwLock<Tree>>,
    outgoing: CoreExtension,
    peer: PeerId,
    bytes: Vec<u8>,
) {
    let Ok((payload, rest)) = <Vec<u8> as CompactEncoding>::decode(bytes.as_slice()) else {
        return;
    };
    if !rest.is_empty() {
        return;
    }
    let Ok(message) = Extension::decode(payload.as_slice()) else {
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
    skip: usize,
) -> Result<(Hyperbee, Arc<Mutex<TraceCollector>>), HyperbeeError> {
    let trace = Arc::new(Mutex::new(TraceCollector::new(skip)));
    let hook_trace = trace.clone();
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
                if let Ok(mut trace) = hook_trace.lock() {
                    trace.record(seq);
                }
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
    Ok((bee, trace))
}

async fn answer_get(
    tree: Arc<RwLock<Tree>>,
    outgoing: CoreExtension,
    peer: PeerId,
    get: extension::Get,
) {
    let Some(version) = get.version else { return };
    let Ok(current) = tree.read().await.version().await else {
        return;
    };
    if version == 0 || version > current {
        return;
    }
    let Ok((bee, trace)) = tracing_bee(tree, version, 0).await else {
        return;
    };
    let _ = bee
        .tree
        .read()
        .await
        .get(get.key.as_deref().unwrap_or_default())
        .await;
    send_blocks(&outgoing, peer, take_trace_blocks(&trace)).await;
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
    let Ok(current) = tree.read().await.version().await else {
        return;
    };
    if version == 0 || version > current {
        return;
    }
    let Ok((bee, trace)) = tracing_bee(tree, version, iterator.checkpoint.len()).await else {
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
    if let Ok(mut stream) = bee.tree.read().await.traverse(config).await {
        while stream.next().await.is_some() {
            if trace.lock().is_ok_and(|trace| trace.is_full()) {
                break;
            }
        }
    }
    send_blocks(&outgoing, peer, take_trace_blocks(&trace)).await;
}

fn take_trace_blocks(trace: &Mutex<TraceCollector>) -> Vec<u64> {
    trace
        .lock()
        .map(|mut trace| trace.take_blocks())
        .unwrap_or_default()
}

async fn send_blocks(outgoing: &CoreExtension, peer: PeerId, blocks: Vec<u64>) {
    for blocks in blocks.chunks(FLUSH_BATCH) {
        let Some(start) = blocks.iter().min().copied() else {
            continue;
        };
        let Some(end) = blocks
            .iter()
            .max()
            .copied()
            .and_then(|end| end.checked_add(1))
        else {
            continue;
        };
        let message = Extension {
            cache: Some(extension::Cache {
                start,
                end,
                blocks: blocks.to_vec(),
            }),
            get: None,
            iterator: None,
        };
        let Ok(payload) = message.encode_to_vec().to_encoded_bytes() else {
            continue;
        };
        let _ = outgoing.send(payload.into_vec(), peer).await;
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

    #[test]
    fn trace_collector_skips_deduplicates_and_bounds_storage() {
        let mut trace = TraceCollector::new(1);
        for seq in [99, 4, 4, 7, 8] {
            trace.record(seq);
        }
        assert_eq!(trace.take_blocks(), vec![4, 7, 8]);

        let mut trace = TraceCollector::new(0);
        for seq in 0..(MAX_ACTIVE_BATCH as u64 + 32) {
            trace.record(seq);
        }
        assert!(trace.is_full());
        assert_eq!(trace.take_blocks().len(), MAX_ACTIVE_BATCH);
    }

    struct JsPeer(Child);

    impl Drop for JsPeer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn is_real_node(path: &std::path::Path) -> bool {
        Command::new(path)
            .args([
                "-p",
                "process.release?.name === 'node' && !process.versions.bun ? 'node' : ''",
            ])
            .output()
            .is_ok_and(|out| out.status.success() && out.stdout == b"node\n")
    }

    fn node_runtime() -> std::path::PathBuf {
        if let Some(path) = std::env::var_os("HYPERBEE_NODE").map(std::path::PathBuf::from) {
            assert!(
                is_real_node(&path),
                "HYPERBEE_NODE does not point to a real Node.js executable: {}",
                path.display()
            );
            return path;
        }
        if let Some(home) = std::env::var_os("HOME") {
            let path = std::path::PathBuf::from(home).join(".local/bin/node-real");
            if is_real_node(&path) {
                return path;
            }
        }
        let path = std::path::PathBuf::from("node");
        assert!(
            is_real_node(&path),
            "Hyperbee JS wire oracles require Node.js; the `node` on PATH is Bun or unavailable"
        );
        path
    }

    fn spawn_js_peer(
        mode: &str,
        key: Option<[u8; 32]>,
    ) -> (JsPeer, BufReader<ChildStdout>, u16, [u8; 32]) {
        let mut command = Command::new(node_runtime());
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
        mut stop: tokio::sync::oneshot::Receiver<()>,
    ) -> Result<(), HyperbeeError> {
        let socket = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|error| HyperbeeError::PeeroxideReplication(error.to_string()))?;
        let mut stream = SecretStream::new(true, socket, generate_keypair())
            .await
            .map_err(|error| HyperbeeError::PeeroxideReplication(error.to_string()))?;
        let handshake_hash = *stream.handshake_hash();
        let remote_public_key = *stream.remote_public_key();
        let (channel, open) = core
            .create_protocol_channel(1, true, handshake_hash)
            .await?;
        core.set_replication_remote_public_key(channel.peer(), remote_public_key)
            .await?;
        stream
            .write(&open)
            .await
            .map_err(|error| HyperbeeError::PeeroxideReplication(error.to_string()))?;
        let result = async {
            loop {
                for packet in channel.drain()? {
                    stream
                        .write(&packet)
                        .await
                        .map_err(|error| HyperbeeError::PeeroxideReplication(error.to_string()))?;
                }
                tokio::select! {
                    _ = &mut stop => break Ok(()),
                    incoming = tokio::time::timeout(Duration::from_millis(20), stream.read()) => {
                        match incoming {
                            Ok(Ok(Some(packet))) => {
                                channel.receive(&packet).await?;
                            }
                            Ok(Ok(None)) => break Ok(()),
                            Ok(Err(error)) => break Err(HyperbeeError::PeeroxideReplication(
                                error.to_string(),
                            )),
                            Err(_) => {}
                        }
                    }
                }
            }
        }
        .await;
        if let Ok(close) = channel.close().await {
            let _ = stream.write(&close).await;
        }
        result
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rust_reads_javascript_hyperbee_over_live_wire() -> Result<(), HyperbeeError> {
        let (_js, mut stdout, port, key) = spawn_js_peer("writer", None);
        let core = hypercore::replication::SharedCore::from_hypercore(
            HypercoreBuilder::new(Storage::new_memory().await?)
                .key(key)
                .build()
                .await?,
        );
        let bee = Hyperbee::from_hypercore(core.clone())?;
        bee.register_extension().await?;
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let wire = tokio::spawn(run_wire(core.clone(), port, stopped));

        tokio::time::timeout(Duration::from_secs(15), async {
            while bee.version().await? <= 1 {
                bee.update().await?;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<(), HyperbeeError>(())
        })
        .await
        .expect("JavaScript update timed out")?;
        let initial_version = bee.version().await?;
        let range = bee
            .traverse(TraverseConfig {
                min_value: LimitValue::Finite(b"key-090".to_vec()),
                limit: Some(3),
                ..TraverseConfig::default()
            })
            .await?;
        let range = range.collect::<Vec<_>>().await;
        assert_eq!(range.len(), 3);
        assert_eq!(range[0].as_ref().unwrap().key, b"key-090");
        assert_eq!(range[2].as_ref().unwrap().key, b"key-092");
        assert_eq!(
            bee.get(b"key-000").await?.unwrap().1,
            Some(b"value-0".to_vec())
        );
        assert!(bee.get(b"key-010").await?.is_none());
        assert_eq!(
            bee.get(b"key-050").await?.unwrap().1,
            Some(b"replacement".to_vec())
        );
        assert_eq!(bee.get(&[0]).await?.unwrap().1, Some(Vec::new()));
        assert_eq!(bee.get(&[0, 255]).await?.unwrap().1, Some(vec![0, 1, 255]));
        assert_eq!(bee.get(&[255]).await?.unwrap().1, Some(vec![255, 0]));
        let exclusive = bee
            .traverse(TraverseConfig {
                min_value: LimitValue::Finite(b"key-020".to_vec()),
                min_inclusive: false,
                max_value: LimitValue::Finite(b"key-024".to_vec()),
                max_inclusive: false,
                ..TraverseConfig::default()
            })
            .await?
            .collect::<Vec<_>>()
            .await;
        assert_eq!(
            exclusive
                .into_iter()
                .map(|entry| entry.unwrap().key)
                .collect::<Vec<_>>(),
            [b"key-021", b"key-022", b"key-023"]
        );
        let reverse = bee
            .traverse(TraverseConfig {
                max_value: LimitValue::Finite(b"key-005".to_vec()),
                reversed: true,
                limit: Some(3),
                ..TraverseConfig::default()
            })
            .await?
            .collect::<Vec<_>>()
            .await;
        assert_eq!(
            reverse
                .into_iter()
                .map(|entry| entry.unwrap().key)
                .collect::<Vec<_>>(),
            [b"key-005", b"key-004", b"key-003"]
        );
        let old = bee.checkout(initial_version - 2).await?;
        assert_eq!(
            old.get(b"key-010").await?.unwrap().1,
            Some(b"value-10".to_vec())
        );
        assert_eq!(
            old.get(b"key-050").await?.unwrap().1,
            Some(b"value-50".to_vec())
        );
        let markers = tokio::task::spawn_blocking(move || {
            let mut markers = Vec::new();
            for _ in 0..2 {
                let mut line = String::new();
                stdout
                    .read_line(&mut line)
                    .expect("read JavaScript extension marker");
                markers.push(line);
            }
            markers
        });
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), markers)
                .await
                .expect("JavaScript did not receive the Rust extension request")
                .expect("extension marker reader"),
            vec!["extension-request\n", "live-appended\n"]
        );
        let _ = stop.send(());
        wire.await.expect("first wire task")?;

        let (stop, stopped) = tokio::sync::oneshot::channel();
        let wire = tokio::spawn(run_wire(core, port, stopped));
        tokio::time::timeout(Duration::from_secs(15), async {
            while bee.version().await? <= initial_version {
                bee.update().await?;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<(), HyperbeeError>(())
        })
        .await
        .expect("JavaScript reconnect update timed out")?;
        assert_eq!(
            bee.get(b"live-key").await?.unwrap().1,
            Some(b"live-value".to_vec())
        );
        let _ = stop.send(());
        wire.await.expect("second wire task")?;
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
        // A historical sparse read may re-register the session extension. It must
        // not make the shared handler serve only that checkout afterward.
        bee.checkout(bee.version().await? - 2)
            .await?
            .register_extension()
            .await?;

        let core = bee.tree.read().await.blocks.read().await.core();
        let key = core.key().await?;
        let (_js, mut stdout, port, advertised_key) = spawn_js_peer("reader", Some(key));
        assert_eq!(advertised_key, key);
        let (_stop, stopped) = tokio::sync::oneshot::channel();
        let wire = tokio::spawn(run_wire(core, port, stopped));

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
        assert_eq!(result["empty"], "");
        assert_eq!(result["binary"], "0001ff");
        assert_eq!(result["high"], "ff00");
        assert_eq!(
            result["range"],
            serde_json::json!(["key-090", "key-091", "key-092"])
        );
        assert_eq!(
            result["exclusive"],
            serde_json::json!(["key-021", "key-022", "key-023"])
        );
        assert_eq!(
            result["reverse"],
            serde_json::json!(["key-005", "key-004", "key-003"])
        );
        assert_eq!(result["oldDeleted"], "value-10");
        assert_eq!(result["oldReplaced"], "value-50");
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
