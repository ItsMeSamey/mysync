# Centeral

Centeral is a cross-platform management app plus a reusable Rust provider crate
for identity, P2P discovery, synchronized application data, sharing policy, and
encrypted service tunnels.

The desktop app is an Iced 0.14 application. Local calendar, contact, photo,
file, or database apps use [`centeral-sdk`](crates/centeral-sdk); it discovers
the running desktop app and sends operations over authenticated local IPC.
Protocol/storage primitives live in [`centeral-core`](crates/centeral-core).

## What works

- Ed25519 HyperDHT accounts with owner-only account files on Unix.
- HyperDHT/Hyperswarm discovery and Noise-encrypted UDX connections through
  `peeroxide`.
- Genuine Hypercore 10-compatible binary logs on disk or in memory.
- A deterministic, tombstone-aware LWW key/value model suitable for calendars
  and configuration data.
- Signed RO, RW, admin, and tunnel grants, including group policy expansion.
- A dedicated [`hyperdrive-rs`](https://github.com/SmallThingz/hyperdrive) crate implementing the
  Hyperbee metadata and Hyperblobs content-core filesystem layout.
- Authorized bidirectional TCP tunnels and framed UDP datagram relays.
- Durable desktop registry, real Hypercore creation, topic management, peer
  events, groups, RO/RW entry policy, and tunnel service registration.
- A single persistent local IPC connection per client app, stable entry
  namespaces such as `general.calendar`, `general.contacts`, and
  `fs.family-photos`, namespace ownership, and management-only ACL mutation.
- Centralized persistent KV/database operations and Hyperdrive-backed file
  operations; apps never open their own HyperDHT connection.

## App integration

```rust
use centeral_sdk::{Client, protocol::EntryKind};

# async fn example() -> centeral_sdk::Result<()> {
let centeral = Client::connect("com.example.calendar").await?;
centeral
    .register_entry("general.calendar", "Calendar", EntryKind::Kv)
    .await?;
centeral
    .kv_put("general.calendar", "event/42", b"Lunch".to_vec())
    .await?;
# Ok(())
# }
```

Registration is idempotent and an entry namespace has one owning application.
Registered entries appear in Centeral's Entries screen, where their public key
can be assigned to a group with read-only or read-write access.

## Compatibility boundary

The Hypercore and Hyperswarm layers are wire-compatible with their JavaScript
counterparts. Centeral app messages are versioned JSON or explicitly framed
binary as documented in [docs/protocol.md](docs/protocol.md).

`blob::FileManifest` remains a lightweight generic format. Applications needing
native Hyperdrive semantics should use the separate `hyperdrive-rs` crate,
which implements its Hyperbee `files` database and Hyperblobs content feed.

## Develop

```bash
rtk cargo test --workspace --all-targets
rtk cargo clippy --workspace --all-targets -- -D warnings
rtk cargo run
```

The CI matrix checks Linux, macOS, and Windows.
