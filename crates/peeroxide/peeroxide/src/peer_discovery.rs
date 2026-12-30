use std::fmt;
use std::future::Future;
use std::time::Duration;

use rand::RngExt;
use tokio::sync::mpsc;

use peeroxide_dht::hyperdht::{AnnounceOptions, HyperDhtHandle, KeyPair};
use peeroxide_dht::messages::Ipv4Peer;

fn hex_short(bytes: &[u8]) -> String {
    bytes.iter().take(4).fold(String::new(), |mut s, b| {
        fmt::Write::write_fmt(&mut s, format_args!("{b:02x}")).ok();
        s
    })
}

/// 10-minute refresh interval, matching Node.js `REFRESH_INTERVAL`.
const REFRESH_INTERVAL: Duration = Duration::from_secs(600);
/// Up to 2-minute random jitter added to refresh interval.
const REFRESH_JITTER_MS: u64 = 120_000;

// Match the first three default transport retry tiers in swarm.rs. A new
// client-only topic gets a bounded chance to observe a concurrent publication;
// established discovery keeps the original ten-minute renewal cadence.
const INITIAL_LOOKUP_RETRIES_MS: [(u64, u64); 3] = [(1_000, 500), (5_000, 1_000), (15_000, 2_000)];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefreshOutcome {
    Empty,
    FoundPeer,
    Failed,
}

impl RefreshOutcome {
    fn observe_peer(&mut self, peer: &[u8; 32], local: &[u8; 32]) {
        if peer != local {
            *self = Self::FoundPeer;
        }
    }
}

struct InitialLookupRetries {
    next: usize,
}

impl InitialLookupRetries {
    fn new(config: &PeerDiscoveryConfig) -> Self {
        Self {
            next: if config.is_client && !config.is_server {
                0
            } else {
                INITIAL_LOOKUP_RETRIES_MS.len()
            },
        }
    }

    fn next_delay(&mut self, outcome: RefreshOutcome) -> Option<Duration> {
        if outcome == RefreshOutcome::FoundPeer {
            self.next = INITIAL_LOOKUP_RETRIES_MS.len();
        }
        let &(base_ms, jitter_ms) = INITIAL_LOOKUP_RETRIES_MS.get(self.next)?;
        self.next += 1;
        Some(Duration::from_millis(
            base_ms + rand::rng().random_range(0..=jitter_ms),
        ))
    }
}

pub(crate) enum DiscoveryEvent {
    RefreshStarted {
        topic: [u8; 32],
        generation: u64,
    },
    PeerFound {
        public_key: [u8; 32],
        relay_addresses: Vec<Ipv4Peer>,
        topic: [u8; 32],
        generation: u64,
    },
    RefreshComplete {
        topic: [u8; 32],
        generation: u64,
    },
    RetryReady {
        public_key: [u8; 32],
        token: u64,
    },
}

pub(crate) struct PeerDiscoveryConfig {
    pub topic: [u8; 32],
    pub generation: u64,
    pub is_server: bool,
    pub is_client: bool,
    pub first_announce: bool,
}

async fn run_until_cancelled<F, T>(
    future: F,
    cancel_rx: &mut tokio::sync::oneshot::Receiver<bool>,
) -> Result<T, bool>
where
    F: Future<Output = T>,
{
    tokio::select! {
        result = future => Ok(result),
        cancel = cancel_rx => Err(cancel.unwrap_or(true)),
    }
}

pub(crate) async fn run_discovery(
    config: PeerDiscoveryConfig,
    dht: HyperDhtHandle,
    key_pair: KeyPair,
    event_tx: mpsc::Sender<DiscoveryEvent>,
    mut cancel_rx: tokio::sync::oneshot::Receiver<bool>,
) {
    let mut first_announce = config.first_announce;
    let mut refresh_ordinal = 1_u64;
    let mut outcome = match run_until_cancelled(
        async {
            // A client-only Hyperswarm join can start immediately after the
            // DHT task is spawned. Querying before bootstrap has populated the
            // routing table completes successfully with zero replies, which
            // makes the first discovery refresh a false empty result. Server
            // joins already wait in SwarmActor::ensure_listening(); keep the
            // same readiness guarantee for client-only discovery here.
            let bootstrap_ok = dht.bootstrapped().await.is_ok();
            tracing::debug!(
                target: "centeral_owned_discovery_diag",
                phase = "bootstrap_completed",
                local_prefix = ?&dht.default_key_pair().public_key[..4],
                topic_prefix = ?&config.topic[..4],
                generation = config.generation,
                bootstrap_ok,
            );
            if bootstrap_ok {
                do_refresh(
                    &config,
                    first_announce,
                    &dht,
                    &key_pair,
                    &event_tx,
                    refresh_ordinal,
                )
                .await
            } else {
                RefreshOutcome::Failed
            }
        },
        &mut cancel_rx,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(unannounce_on_cancel) => {
            if config.is_server && unannounce_on_cancel {
                let _ = dht.unannounce(config.topic, &key_pair).await;
            }
            return;
        }
    };
    if config.is_server {
        first_announce = false;
    }

    let mut initial_retries = InitialLookupRetries::new(&config);
    let unannounce_on_cancel = loop {
        let delay = initial_retries.next_delay(outcome).unwrap_or_else(|| {
            let jitter_ms = rand::rng().random_range(0..REFRESH_JITTER_MS);
            REFRESH_INTERVAL + Duration::from_millis(jitter_ms)
        });

        tracing::debug!(
            target: "centeral_owned_discovery_diag",
            phase = "refresh_scheduled",
            local_prefix = ?&dht.default_key_pair().public_key[..4],
            topic_prefix = ?&config.topic[..4],
            generation = config.generation,
            refresh_ordinal,
            outcome = ?outcome,
            next_delay_ms = delay.as_millis() as u64,
        );
        let refresh_cycle = async {
            tokio::time::sleep(delay).await;
            refresh_ordinal = refresh_ordinal.saturating_add(1);
            do_refresh(
                &config,
                first_announce,
                &dht,
                &key_pair,
                &event_tx,
                refresh_ordinal,
            )
            .await
        };
        match run_until_cancelled(refresh_cycle, &mut cancel_rx).await {
            Ok(refreshed) => outcome = refreshed,
            Err(unannounce_on_cancel) => break unannounce_on_cancel,
        }
        if config.is_server {
            first_announce = false;
        }
    };

    if config.is_server && unannounce_on_cancel {
        // PeerDiscovery.destroy() unannounces before the session disappears.
        let _ = dht.unannounce(config.topic, &key_pair).await;
    }
}

async fn do_refresh(
    config: &PeerDiscoveryConfig,
    clear: bool,
    dht: &HyperDhtHandle,
    key_pair: &KeyPair,
    event_tx: &mpsc::Sender<DiscoveryEvent>,
    refresh_ordinal: u64,
) -> RefreshOutcome {
    tracing::debug!(
        target: "centeral_owned_discovery_diag",
        phase = "refresh_started",
        local_prefix = ?&dht.default_key_pair().public_key[..4],
        topic_prefix = ?&config.topic[..4],
        generation = config.generation,
        refresh_ordinal,
        server = config.is_server,
        client = config.is_client,
        clear,
    );
    let mut outcome = RefreshOutcome::Empty;
    let _ = event_tx
        .send(DiscoveryEvent::RefreshStarted {
            topic: config.topic,
            generation: config.generation,
        })
        .await;

    if config.is_server {
        // Hyperswarm advertises the HyperDHT server announcer's active
        // FE-holder addresses here. A configured blind `relayThrough` node is
        // a different concept and must never be published as a topic relay.
        let topic_relays = dht.current_relay_addresses();
        let mut opts = AnnounceOptions::default();
        opts.clear = clear;
        let announcement = dht
            .announce_with_options(config.topic, key_pair, &topic_relays, opts)
            .await;
        tracing::debug!(
            target: "centeral_owned_discovery_diag",
            phase = "announce_call_completed",
            local_prefix = ?&dht.default_key_pair().public_key[..4],
            topic_prefix = ?&config.topic[..4],
            generation = config.generation,
            refresh_ordinal,
            announce_ok = announcement.is_ok(),
        );
        match announcement {
            Ok(r) => tracing::debug!(
                closest = r.closest_nodes.len(),
                advertised_relays = topic_relays.len(),
                clear,
                "announce complete"
            ),
            Err(e) => tracing::warn!(err = %e, "announce failed"),
        }
    }

    if config.is_client {
        match dht.lookup(config.topic).await {
            Ok(results) => {
                for result in results {
                    tracing::debug!(
                        from = %format!("{}:{}", result.from.host, result.from.port),
                        peer_count = result.peers.len(),
                        "lookup result"
                    );
                    for peer in result.peers {
                        // Self advertisements do not establish a remote discovery
                        // candidate; keep forwarding events with existing semantics.
                        outcome.observe_peer(&peer.public_key, &key_pair.public_key);
                        tracing::debug!(
                            pk = %hex_short(&peer.public_key),
                            relay_count = peer.relay_addresses.len(),
                            "discovered peer"
                        );
                        let _ = event_tx
                            .send(DiscoveryEvent::PeerFound {
                                public_key: peer.public_key,
                                relay_addresses: peer.relay_addresses,
                                topic: config.topic,
                                generation: config.generation,
                            })
                            .await;
                    }
                }
            }
            Err(e) => {
                outcome = RefreshOutcome::Failed;
                tracing::warn!(err = %e, "lookup failed");
            }
        }
    }

    let _ = event_tx
        .send(DiscoveryEvent::RefreshComplete {
            topic: config.topic,
            generation: config.generation,
        })
        .await;
    tracing::debug!(
        target: "centeral_owned_discovery_diag",
        phase = "refresh_completed",
        local_prefix = ?&dht.default_key_pair().public_key[..4],
        topic_prefix = ?&config.topic[..4],
        generation = config.generation,
        refresh_ordinal,
        outcome = ?outcome,
    );
    outcome
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;

    fn config(server: bool, client: bool) -> PeerDiscoveryConfig {
        PeerDiscoveryConfig {
            topic: [0; 32],
            generation: 1,
            is_server: server,
            is_client: client,
            first_announce: server,
        }
    }

    #[test]
    fn initial_empty_and_error_retries_have_a_finite_budget() {
        for outcome in [RefreshOutcome::Empty, RefreshOutcome::Failed] {
            let mut retries = InitialLookupRetries::new(&config(false, true));
            for (base_ms, jitter_ms) in INITIAL_LOOKUP_RETRIES_MS {
                let delay = retries.next_delay(outcome).expect("initial retry");
                assert!(delay >= Duration::from_millis(base_ms));
                assert!(delay <= Duration::from_millis(base_ms + jitter_ms));
            }
            assert_eq!(retries.next_delay(outcome), None);
            assert_eq!(retries.next_delay(outcome), None);
        }
    }

    #[test]
    fn only_remote_candidates_end_initial_recovery() {
        let local = [7; 32];
        let remote = [8; 32];
        let mut outcome = RefreshOutcome::Empty;
        outcome.observe_peer(&local, &local);
        let mut retries = InitialLookupRetries::new(&config(false, true));
        assert!(
            retries.next_delay(outcome).is_some(),
            "self-only result must retry"
        );
        outcome.observe_peer(&remote, &local);
        outcome.observe_peer(&local, &local);
        assert_eq!(
            retries.next_delay(outcome),
            None,
            "remote candidate ends initial recovery"
        );
    }

    #[test]
    fn discovered_peer_permanently_ends_initial_retries() {
        let mut retries = InitialLookupRetries::new(&config(false, true));
        assert!(retries.next_delay(RefreshOutcome::Empty).is_some());
        assert_eq!(retries.next_delay(RefreshOutcome::FoundPeer), None);
        assert_eq!(retries.next_delay(RefreshOutcome::Empty), None);
        assert_eq!(retries.next_delay(RefreshOutcome::Failed), None);
    }

    #[test]
    fn server_topics_keep_existing_refresh_cadence() {
        for (server, client) in [(true, false), (true, true), (false, false)] {
            let mut retries = InitialLookupRetries::new(&config(server, client));
            assert_eq!(retries.next_delay(RefreshOutcome::Empty), None);
            assert_eq!(retries.next_delay(RefreshOutcome::Failed), None);
        }
    }

    #[tokio::test]
    async fn cancellation_interrupts_inflight_refresh_future() {
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel();
        let pending = std::future::pending::<()>();
        cancel_tx.send(false).unwrap();

        let result = run_until_cancelled(pending, &mut cancel_rx).await;
        assert_eq!(result, Err(false));
    }

    struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    #[tokio::test]
    async fn cancellation_drops_a_refresh_only_after_it_has_started() {
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let refresh = async move {
            let _drop = DropSignal(Some(dropped_tx));
            started_tx.send(()).unwrap();
            std::future::pending::<RefreshOutcome>().await
        };
        let cancel = async move {
            started_rx.await.unwrap();
            cancel_tx.send(false).unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(run_until_cancelled(refresh, &mut cancel_rx), cancel)
        })
        .await
        .expect("started refresh must observe cancellation");
        assert_eq!(result, Err(false));
        dropped_rx.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_during_retry_delay_does_not_begin_another_refresh() {
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let refreshed = std::sync::atomic::AtomicBool::new(false);
        let cycle = async {
            started_tx.send(()).unwrap();
            tokio::time::sleep(Duration::from_secs(15)).await;
            refreshed.store(true, std::sync::atomic::Ordering::SeqCst);
            RefreshOutcome::Empty
        };
        let cancel = async {
            started_rx.await.unwrap();
            cancel_tx.send(false).unwrap();
        };
        let (result, ()) = tokio::join!(run_until_cancelled(cycle, &mut cancel_rx), cancel);
        assert_eq!(result, Err(false));
        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(!refreshed.load(std::sync::atomic::Ordering::SeqCst));
    }
}
