//! M9.3: Live announce & lookup on the public HyperDHT network.
//!
//! Run with: `cargo test -p peeroxide-dht --test live_announce_lookup -- --ignored`

#![deny(clippy::all)]

#[path = "../../tests/node_runtime.rs"]
mod node_runtime;
use node_runtime::node_runtime;

use std::io::{BufRead, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use libudx::UdxRuntime;
use peeroxide_dht::crypto::hash;
use peeroxide_dht::hyperdht::{self, HyperDhtConfig, KeyPair};
use serde_json::Value;

fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

// ── Rust-only: two in-process HyperDHT nodes ─────────────────────────────────

#[tokio::test]
#[ignore = "requires internet — two Rust nodes announce+lookup on public HyperDHT"]
async fn rust_announce_rust_lookup() -> Result<(), Box<dyn std::error::Error>> {
    // The future borrows the fixture. An unwind during polling must reach the
    // owner as a result before it can bypass ordinary unannounce/destroy/join.
    async fn guarded<F: std::future::Future>(future: F) -> std::thread::Result<F::Output> {
        use std::task::Poll;
        let mut future = std::pin::pin!(future);
        std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(poll) => poll.map(Ok),
                Err(panic) => Poll::Ready(Err(panic)),
            }
        })
        .await
    }
    let runtime = UdxRuntime::new()?;
    let config = HyperDhtConfig::with_public_bootstrap;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let spawn_node = || async {
        let node = tokio::time::timeout_at(deadline, hyperdht::spawn(&runtime, config())).await??;
        Ok::<_, Box<dyn std::error::Error>>(node)
    };
    let kp = KeyPair::generate();
    // Independent of hash(kp.public_key), which has self-announce semantics.
    let topic = KeyPair::generate().public_key;
    let (task_a, handle_a, _rx_a) = spawn_node().await?;
    let (task_b, handle_b, _rx_b) = match guarded(spawn_node()).await {
        Ok(Ok(node)) => node,
        failure => {
            let destroy = guarded(handle_a.destroy()).await;
            let join = task_a.await;
            eprintln!(
                "live_topic second_start_failed first_destroy_ok={} first_joined_ok={}",
                matches!(&destroy, Ok(Ok(()))),
                matches!(&join, Ok(Ok(())))
            );
            return match failure {
                Ok(Err(error)) => Err(error),
                Err(panic) => std::panic::resume_unwind(panic),
                Ok(Ok(_)) => unreachable!(),
            };
        }
    };
    let mut attempted = false;
    let outcome = guarded(tokio::time::timeout_at(deadline, async {
        handle_a.bootstrapped().await?;
        handle_b.bootstrapped().await?;
        let before = handle_a.current_relay_addresses();
        attempted = true;
        handle_a.announce(topic, &kp, &[]).await?;
        if handle_a.current_relay_addresses() != before {
            return Err("topic announce changed the self-announce relay list".into());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let pages = handle_b.lookup(topic).await?;
        let found = pages
            .iter()
            .flat_map(|page| &page.peers)
            .any(|peer| peer.public_key == kp.public_key && peer.relay_addresses.is_empty());
        eprintln!(
            "live_topic usable_pages={} expected_key_and_relays={found}",
            pages.len()
        );
        if !found {
            return Err("lookup missed the generated key with the announced relay list".into());
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    }))
    .await;
    // Keep the handles outside the operation deadline so a failed oracle can retire them.
    let withdrawn = guarded(async {
        if attempted {
            handle_a.unannounce(topic, &kp).await
        } else {
            Ok(())
        }
    })
    .await;
    let (destroy_a, destroy_b) =
        tokio::join!(guarded(handle_a.destroy()), guarded(handle_b.destroy()));
    let (join_a, join_b) = tokio::join!(task_a, task_b);
    eprintln!(
        "live_topic unannounce_attempted={attempted} unannounce_ok={} destroy_ok={:?} joined_ok={:?}",
        matches!(&withdrawn, Ok(Ok(()))),
        (
            matches!(&destroy_a, Ok(Ok(()))),
            matches!(&destroy_b, Ok(Ok(())))
        ),
        (matches!(&join_a, Ok(Ok(()))), matches!(&join_b, Ok(Ok(()))))
    );
    outcome.unwrap_or_else(|panic| std::panic::resume_unwind(panic))??;
    withdrawn.unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
    destroy_a.unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
    destroy_b.unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
    join_a??;
    join_b??;
    Ok(())
}

// ── Cross-language: Node.js ↔ Rust on public DHT ─────────────────────────────

fn node_live_peer_path() -> String {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set");
    format!("{manifest}/../tests/node/hyperdht-live-peer.js")
}

struct JsLivePeer {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    lines: Arc<Mutex<Vec<String>>>,
    _reader_thread: std::thread::JoinHandle<()>,
    next_id: u32,
}

impl JsLivePeer {
    fn spawn() -> Self {
        let mut child = Command::new(node_runtime())
            .arg(node_live_peer_path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("failed to spawn node hyperdht-live-peer.js");

        let stdout = child.stdout.take().expect("no stdout");
        let stdin = child.stdin.take().expect("no stdin");
        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let lines_clone = lines.clone();

        let reader_thread = std::thread::spawn(move || {
            let reader = std::io::BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                lines_clone.lock().unwrap().push(line);
            }
        });

        Self {
            child,
            stdin,
            lines,
            _reader_thread: reader_thread,
            next_id: 1,
        }
    }

    fn wait_ready(&self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            {
                let lines = self.lines.lock().unwrap();
                if let Some(line) = lines.first() {
                    let v: Value =
                        serde_json::from_str(line).expect("invalid JSON from JS live peer");
                    assert!(
                        v["ready"].as_bool().unwrap_or(false),
                        "JS live peer not ready"
                    );
                    return;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for JS live peer ready"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn send_cmd(&mut self, cmd: serde_json::Value) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = cmd;
        msg["id"] = serde_json::json!(id);
        let line = serde_json::to_string(&msg).unwrap() + "\n";
        self.stdin
            .write_all(line.as_bytes())
            .expect("write to JS stdin");
        self.stdin.flush().expect("flush JS stdin");
        id
    }

    fn wait_reply(&self, id: u32) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            {
                let lines = self.lines.lock().unwrap();
                for line in lines.iter() {
                    if let Ok(v) = serde_json::from_str::<Value>(line)
                        && v["id"].as_u64() == Some(id as u64)
                    {
                        return v;
                    }
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for JS reply id={id}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn announce(&mut self, topic_hex: &str) -> Value {
        let id = self.send_cmd(serde_json::json!({ "cmd": "announce", "topic": topic_hex }));
        let reply = self.wait_reply(id);
        assert!(
            reply["ok"].as_bool().unwrap_or(false),
            "JS announce failed: {reply}"
        );
        reply
    }

    fn lookup(&mut self, topic_hex: &str) -> Vec<String> {
        let id = self.send_cmd(serde_json::json!({ "cmd": "lookup", "topic": topic_hex }));
        let reply = self.wait_reply(id);
        assert!(
            reply["ok"].as_bool().unwrap_or(false),
            "JS lookup failed: {reply}"
        );
        reply["peers"]
            .as_array()
            .unwrap_or(&vec![])
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect()
    }
}

impl Drop for JsLivePeer {
    fn drop(&mut self) {
        let _ = self.stdin.write_all(b"{\"cmd\":\"shutdown\",\"id\":0}\n");
        let _ = self.stdin.flush();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
#[ignore = "requires internet + Node.js — cross-language announce/lookup on public HyperDHT"]
async fn cross_language_live_announce_lookup() {
    let _ = tracing_subscriber::fmt::try_init();

    let result = tokio::time::timeout(Duration::from_secs(120), run_cross_language()).await;

    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => panic!("cross-language live test failed: {e}"),
        Err(_) => panic!("cross-language live test timed out after 120s"),
    }
}

async fn run_cross_language() -> Result<(), Box<dyn std::error::Error>> {
    let mut js = JsLivePeer::spawn();
    js.wait_ready();
    tracing::info!("JS live peer ready on public DHT");

    let runtime = UdxRuntime::new()?;
    let config = HyperDhtConfig::with_public_bootstrap();
    let (task, handle, _server_rx) = hyperdht::spawn(&runtime, config).await?;
    handle.bootstrapped().await?;
    tracing::info!("Rust node bootstrapped on public DHT");

    // ── Test 1: Node.js announces, Rust looks up ──────────────────────────
    let topic1 = hash(b"peeroxide-live-cross-js-announces");
    let topic1_hex = to_hex(&topic1);

    tracing::info!("JS announcing topic {topic1_hex}");
    js.announce(&topic1_hex);
    tracing::info!("JS announce complete");

    tokio::time::sleep(Duration::from_millis(1000)).await;

    tracing::info!("Rust looking up topic {topic1_hex}");
    let results = handle.lookup(topic1).await?;
    let found_any = results.iter().any(|r| !r.peers.is_empty());
    assert!(
        found_any,
        "Rust found no peers after JS announce on live DHT"
    );
    tracing::info!("test 1 passed: Rust discovered JS peer on live DHT");

    // ── Test 2: Rust announces, Node.js looks up ──────────────────────────
    let topic2 = hash(b"peeroxide-live-cross-rust-announces");
    let topic2_hex = to_hex(&topic2);

    let kp = KeyPair::generate();
    tracing::info!("Rust announcing topic {topic2_hex}");
    handle.announce(topic2, &kp, &[]).await?;
    tracing::info!("Rust announce complete");

    tokio::time::sleep(Duration::from_millis(1000)).await;

    tracing::info!("JS looking up topic {topic2_hex}");
    let js_peers = js.lookup(&topic2_hex);
    assert!(
        !js_peers.is_empty(),
        "JS found no peers after Rust announce on live DHT"
    );
    tracing::info!("test 2 passed: JS discovered Rust peer on live DHT");

    handle.destroy().await?;
    let _ = task.await;
    drop(js);
    drop(runtime);

    Ok(())
}
