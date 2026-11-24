//! M9.2: Live bootstrap smoke test against the public HyperDHT network.
//!
//! Run with: `cargo test -p peeroxide-dht --test live_bootstrap -- --ignored`

#![deny(clippy::all)]

#[path = "support/live_dht.rs"]
mod live_dht;

use std::panic::resume_unwind;
use std::time::Duration;

use libudx::UdxRuntime;
use live_dht::guarded;
use peeroxide_dht::hyperdht::{self, HyperDhtConfig};
use tokio::time::{Instant, timeout_at};

#[tokio::test]
#[ignore = "requires internet — connects to public HyperDHT bootstrap nodes"]
async fn bootstrap_against_public_dht() -> Result<(), &'static str> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let runtime = UdxRuntime::new().map_err(|_| "could not create the UDX runtime")?;
    let (task, handle, _server_rx) = timeout_at(
        deadline,
        hyperdht::spawn(&runtime, HyperDhtConfig::with_public_bootstrap()),
    )
    .await
    .map_err(|_| "live bootstrap timed out after 30s")?
    .map_err(|_| "could not start the Rust DHT")?;

    let outcome = guarded(timeout_at(deadline, async {
        handle
            .bootstrapped()
            .await
            .map_err(|_| "public bootstrap failed")?;
        let table_ok = handle
            .dht()
            .table_size()
            .await
            .map_err(|_| "could not read the routing table size")?
            >= 10;
        eprintln!("live_bootstrap table_ok={table_ok}");
        if !table_ok {
            return Err("public bootstrap routing table has fewer than ten nodes");
        }
        let port_ok = handle
            .dht()
            .local_port()
            .await
            .map_err(|_| "could not read the local port")?
            != 0;
        eprintln!("live_bootstrap bound_port_ok={port_ok}");
        if !port_ok {
            return Err("public bootstrap has no bound UDP port");
        }
        Ok(())
    }))
    .await;

    let destroy = guarded(handle.destroy()).await;
    let join = task.await;
    eprintln!(
        "live_bootstrap destroy_ok={} outer_join_ok={} inner_join_ok={}",
        matches!(&destroy, Ok(Ok(()))),
        join.is_ok(),
        matches!(&join, Ok(Ok(())))
    );
    outcome
        .unwrap_or_else(|panic| resume_unwind(panic))
        .map_err(|_| "live bootstrap timed out after 30s")??;
    destroy
        .unwrap_or_else(|panic| resume_unwind(panic))
        .map_err(|_| "Rust DHT destroy failed")?;
    join.map_err(|_| "Rust DHT task join failed")?
        .map_err(|_| "Rust DHT task returned an error")
}
