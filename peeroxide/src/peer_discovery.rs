use std::fmt;
use std::time::Duration;

use rand::Rng;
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

pub(crate) enum DiscoveryEvent {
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
    },
}

pub(crate) struct PeerDiscoveryConfig {
    pub topic: [u8; 32],
    pub generation: u64,
    pub is_server: bool,
    pub is_client: bool,
    pub first_announce: bool,
    pub limit: Option<usize>,
}

pub(crate) async fn run_discovery(
    config: PeerDiscoveryConfig,
    dht: HyperDhtHandle,
    key_pair: KeyPair,
    event_tx: mpsc::UnboundedSender<DiscoveryEvent>,
    mut cancel_rx: tokio::sync::oneshot::Receiver<bool>,
) {
    let mut first_announce = config.first_announce;
    do_refresh(
        &config,
        first_announce,
        &dht,
        &key_pair,
        &event_tx,
    )
    .await;
    if config.is_server {
        first_announce = false;
    }

    let unannounce_on_cancel = loop {
        let jitter_ms = rand::rng().random_range(0..REFRESH_JITTER_MS);
        let delay = REFRESH_INTERVAL + Duration::from_millis(jitter_ms);

        tokio::select! {
            _ = tokio::time::sleep(delay) => {
                do_refresh(
                    &config,
                    first_announce,
                    &dht,
                    &key_pair,
                    &event_tx,
                ).await;
                if config.is_server {
                    first_announce = false;
                }
            }
            cancel = &mut cancel_rx => break cancel.unwrap_or(true),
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
    event_tx: &mpsc::UnboundedSender<DiscoveryEvent>,
) {
    if config.is_server {
        // Hyperswarm advertises the HyperDHT server announcer's active
        // FE-holder addresses here. A configured blind `relayThrough` node is
        // a different concept and must never be published as a topic relay.
        let topic_relays = dht.current_relay_addresses();
        let mut opts = AnnounceOptions::default();
        opts.clear = clear;
        match dht
            .announce_with_options(config.topic, key_pair, &topic_relays, opts)
            .await
        {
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
                let mut remaining = config.limit.unwrap_or(usize::MAX);
                for result in results {
                    tracing::debug!(
                        from = %format!("{}:{}", result.from.host, result.from.port),
                        peer_count = result.peers.len(),
                        "lookup result"
                    );
                    for peer in result.peers {
                        if remaining == 0 {
                            break;
                        }
                        remaining = remaining.saturating_sub(1);
                        tracing::debug!(
                            pk = %hex_short(&peer.public_key),
                            relay_count = peer.relay_addresses.len(),
                            "discovered peer"
                        );
                        let _ = event_tx.send(DiscoveryEvent::PeerFound {
                            public_key: peer.public_key,
                            relay_addresses: peer.relay_addresses,
                            topic: config.topic,
                            generation: config.generation,
                        });
                    }
                }
            }
            Err(e) => tracing::warn!(err = %e, "lookup failed"),
        }
    }

    let _ = event_tx.send(DiscoveryEvent::RefreshComplete {
        topic: config.topic,
        generation: config.generation,
    });
}
