//! M9.3: Live announce & lookup on the public HyperDHT network.
//!
//! Run with: `cargo test -p peeroxide-dht --test live_announce_lookup -- --ignored`

#![deny(clippy::all)]

#[path = "../../tests/node_runtime.rs"]
mod node_runtime;
use node_runtime::node_runtime;

#[path = "support/live_dht.rs"]
mod live_dht;

use std::io::{self, BufRead, BufReader, Write};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use libudx::UdxRuntime;
use live_dht::guarded;
use peeroxide_dht::hyperdht::{self, HyperDhtConfig, KeyPair};
use serde_json::{Value, json};
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::time::{Instant, timeout, timeout_at};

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

type CaseResult<T = ()> = Result<T, &'static str>;

struct JsLivePeer {
    child: Child,
    lines: UnboundedReceiver<String>,
    reader: JoinHandle<io::Result<()>>,
    next_id: u32,
}

impl JsLivePeer {
    fn spawn() -> CaseResult<Self> {
        let manifest = std::env::var("CARGO_MANIFEST_DIR").map_err(|_| "crate path is missing")?;
        let mut command = Command::new(node_runtime());
        command
            .arg(format!("{manifest}/../tests/node/hyperdht-live-peer.js"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        // Start the reader before acquiring a child so reader creation failure
        // cannot leave a live peer whose shutdown reply has no consumer.
        let (stdout_tx, stdout_rx) = std::sync::mpsc::channel::<ChildStdout>();
        let (line_tx, lines) = mpsc::unbounded_channel();
        let reader = thread::Builder::new()
            .spawn(move || {
                if let Ok(stdout) = stdout_rx.recv() {
                    for line in BufReader::new(stdout).lines() {
                        if line_tx.send(line?).is_err() {
                            break;
                        }
                    }
                }
                Ok(())
            })
            .map_err(|_| "could not start the Node stdout reader")?;
        let mut child = match catch_unwind(AssertUnwindSafe(|| command.spawn())) {
            Ok(Ok(child)) => child,
            failure => {
                drop(stdout_tx);
                let join = reader.join();
                eprintln!(
                    "live_cross node_started=false reader_joined_ok={}",
                    matches!(&join, Ok(Ok(())))
                );
                return match failure {
                    Ok(Err(_)) => Err("could not start the Node peer"),
                    Err(panic) => resume_unwind(panic),
                    Ok(Ok(_)) => unreachable!(),
                };
            }
        };
        if let Some(stdout) = child.stdout.take() {
            let _ = stdout_tx.send(stdout);
        }
        Ok(Self {
            child,
            lines,
            reader,
            next_id: 1,
        })
    }

    async fn next_message(&mut self) -> CaseResult<Value> {
        let line = self.lines.recv().await.ok_or("Node peer closed stdout")?;
        serde_json::from_str(&line).map_err(|_| "invalid Node peer message")
    }

    async fn ready(&mut self) -> CaseResult<[u8; 32]> {
        let msg = timeout(Duration::from_secs(60), self.next_message())
            .await
            .map_err(|_| "timed out waiting for Node bootstrap")??;
        if msg["ready"] != true {
            return Err("Node bootstrap failed");
        }
        let key = msg["publicKey"].as_str().ok_or("missing Node public key")?;
        let mut bytes = [0; 32];
        hex::decode_to_slice(key, &mut bytes).map_err(|_| "invalid Node public key")?;
        Ok(bytes)
    }

    fn send(&mut self, mut msg: Value) -> CaseResult<u32> {
        let id = self.next_id;
        self.next_id += 1;
        msg["id"] = json!(id);
        let stdin = self.child.stdin.as_mut().ok_or("Node stdin is closed")?;
        writeln!(stdin, "{msg}").map_err(|_| "could not write the Node peer request")?;
        Ok(id)
    }

    async fn reply(&mut self, id: u32) -> CaseResult<Value> {
        loop {
            let msg = self.next_message().await?;
            if msg["id"].as_u64() == Some(u64::from(id)) {
                return Ok(msg);
            }
        }
    }

    async fn request(&mut self, cmd: &str, topic: [u8; 32]) -> CaseResult<Value> {
        let id = self.send(json!({ "cmd": cmd, "topic": hex::encode(topic) }))?;
        timeout(Duration::from_secs(60), self.reply(id))
            .await
            .map_err(|_| "timed out waiting for a Node peer reply")?
    }

    async fn shutdown(mut self) -> CaseResult {
        let ack = guarded(async {
            let sent = self.send(json!({ "cmd": "shutdown" }));
            // EOF is also a normal stop request if writing the command failed.
            drop(self.child.stdin.take());
            self.reply(sent?).await
        })
        .await;
        drop(self.child.stdin.take());

        let waited = tokio::task::spawn_blocking(move || {
            let exit = self.child.wait();
            let reader = self.reader.join();
            (
                exit.is_ok_and(|status| status.success()),
                matches!(reader, Ok(Ok(()))),
            )
        })
        .await;
        let (exit_ok, reader_joined_ok) = waited.unwrap_or((false, false));
        let ack_ok = matches!(&ack, Ok(Ok(msg)) if msg["ok"] == true
            && msg["unannounceOk"] == true && msg["destroyOk"] == true);
        eprintln!(
            "live_cross node_shutdown_ack_ok={ack_ok} node_exit_ok={exit_ok} reader_joined_ok={reader_joined_ok}"
        );
        ack.unwrap_or_else(|panic| resume_unwind(panic))?;
        if !ack_ok || !exit_ok || !reader_joined_ok {
            return Err("Node peer retirement failed");
        }
        Ok(())
    }
}

#[tokio::test]
#[ignore = "requires internet + Node.js — cross-language announce/lookup on public HyperDHT"]
async fn cross_language_live_announce_lookup() -> CaseResult {
    let deadline = Instant::now() + Duration::from_secs(120);
    let runtime = UdxRuntime::new().map_err(|_| "could not create the UDX runtime")?;
    let js_topic = rand::random::<[u8; 32]>();
    let rust_topic = rand::random::<[u8; 32]>();
    let rust_key = KeyPair::generate();
    let mut js_owner = None;
    let mut rust_owner = None;
    let mut rust_announced = false;

    let outcome = guarded(timeout_at(deadline, async {
        let js = js_owner.insert(JsLivePeer::spawn()?);
        let js_key = js.ready().await?;
        let (_, rust, _) = rust_owner.insert(
            hyperdht::spawn(&runtime, HyperDhtConfig::with_public_bootstrap())
                .await
                .map_err(|_| "could not start the Rust DHT")?,
        );
        rust.bootstrapped()
            .await
            .map_err(|_| "Rust public bootstrap failed")?;

        if js.request("announce", js_topic).await?["ok"] != true {
            return Err("Node announce failed");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        let js_found = rust
            .lookup(js_topic)
            .await
            .map_err(|_| "Rust lookup failed")?
            .iter()
            .flat_map(|page| &page.peers)
            .any(|peer| peer.public_key == js_key && peer.relay_addresses.is_empty());
        eprintln!("live_cross rust_found_node_key_and_relays={js_found}");
        if !js_found {
            return Err("Rust lookup missed the announced Node identity or relay list");
        }

        rust_announced = true;
        rust.announce(rust_topic, &rust_key, &[])
            .await
            .map_err(|_| "Rust announce failed")?;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let reply = js.request("lookup", rust_topic).await?;
        if reply["ok"] != true {
            return Err("Node lookup failed");
        }
        let expected_key = hex::encode(rust_key.public_key);
        let rust_found = reply["peers"].as_array().is_some_and(|peers| {
            peers
                .iter()
                .any(|peer| peer.as_str() == Some(expected_key.as_str()))
        });
        eprintln!("live_cross node_found_rust_key_and_relays={rust_found}");
        if !rust_found {
            return Err("Node lookup missed the announced Rust identity or relay list");
        }
        Ok(())
    }))
    .await;

    let (rust_cleanup, js_cleanup) = tokio::join!(
        guarded(async {
            let Some((task, rust, _server_rx)) = rust_owner else {
                return Ok(());
            };
            let unannounce = guarded(async {
                if rust_announced {
                    rust.unannounce(rust_topic, &rust_key).await
                } else {
                    Ok(())
                }
            })
            .await;
            let destroy = guarded(rust.destroy()).await;
            let join = task.await;
            eprintln!(
                "live_cross rust_unannounce_attempted={rust_announced} rust_unannounce_ok={} rust_destroy_ok={} rust_outer_join_ok={} rust_inner_join_ok={}",
                matches!(&unannounce, Ok(Ok(()))),
                matches!(&destroy, Ok(Ok(()))),
                join.is_ok(),
                matches!(&join, Ok(Ok(())))
            );
            unannounce
                .unwrap_or_else(|panic| resume_unwind(panic))
                .map_err(|_| "Rust unannounce failed")?;
            destroy
                .unwrap_or_else(|panic| resume_unwind(panic))
                .map_err(|_| "Rust DHT destroy failed")?;
            join.map_err(|_| "Rust DHT task join failed")?
                .map_err(|_| "Rust DHT task returned an error")
        }),
        guarded(async {
            match js_owner {
                Some(js) => js.shutdown().await,
                None => Ok(()),
            }
        })
    );
    outcome
        .unwrap_or_else(|panic| resume_unwind(panic))
        .map_err(|_| "cross-language live test timed out after 120s")??;
    rust_cleanup.unwrap_or_else(|panic| resume_unwind(panic))?;
    js_cleanup.unwrap_or_else(|panic| resume_unwind(panic))
}
