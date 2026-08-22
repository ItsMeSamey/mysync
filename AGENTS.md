# centeral

Cross-platform P2P control plane for accounts, devices, groups, synchronized
application resources, sessions, notifications, and TCP/UDP tunnels.

## Workspace

- `src/app.rs` — Iced 0.14 desktop management UI; provider changes arrive via
  the SDK event wait stream, while appearance comes from Mundy.
- `src/service.rs` — authenticated IPC handler, encrypted registry, ACLs,
  replication protocol, device pairing, and live tunnel relays.
- `src/backend.rs` — dedicated storage thread retaining non-`Send` Hypercore and
  Hyperdrive handles. Do not move these handles onto Tokio worker tasks.
- `src/net/mod.rs` — retained peeroxide SecretStreams, account discovery,
  device-specific transport identities, disconnects, and network events.
- `crates/centeral-core` — reusable identity, ACL, KV CRDT, Hypercore, framing,
  blob, and tunnel primitives.
- `crates/centeral-sdk` — public local IPC API and the alpha request/response
  protocol. IDs are opaque strings.
- `crates/centeral-android-bridge` — JNI facade over the same Rust provider and
  serialized SDK protocol.
- `android/` — Jetpack Compose client using Material You and Google Code Scanner.
- Hyperdrive is maintained separately at
  `https://github.com/SmallThingz/hyperdrive` and consumed by pinned git revision.

## Architecture invariants

- The 32-byte Ed25519 account key is the public connection ID. Linked devices
  use separate transport keys and receive the account seed only over an
  encrypted, single-use pairing exchange.
- Unknown physical peers are never account connections. Connection approval is
  represented by explicit encrypted request/decision frames.
- Own devices are implicitly authorized. Accounts and groups require explicit
  resource/tunnel grants; group writes require Admin or Member.
- `registry.json` is XChaCha20-Poly1305 encrypted in production with a key
  derived from the account seed. KV/log payloads live only in Hypercore.
- Resource replication is operation-based with reconnect snapshots and stable
  mutation IDs. Hyperdrive file mutations use the Hyperdrive-compatible backend.
- Registered tunnels terminate in actual TCP/UDP sockets only after target ACL
  authorization. App session payloads are never treated as tunnel metadata.
- The alpha IPC intentionally has no legacy/version negotiation until the
  protocol is frozen.

## Iced 0.14 notes

- Use `iced::application(boot, update, view)`, not an application trait.
- `boot` returns `(State, Task<Message>)`; `update` returns `Task<Message>`.
- `view` returns `Element<'_, Message>` and `subscription` returns
  `Subscription<Message>`.
- Use `column.spacing`, `rule::horizontal`, and `Space`; there are no
  `vertical_space`/`horizontal_rule` helpers.
- Avoid closures returning borrowed styled containers because `Container` is
  invariant over its lifetime; prefer top-level style/view helpers.

## Validation

```bash
rtk cargo test --workspace --all-targets
rtk cargo clippy --workspace --all-targets -- -D warnings
rtk cargo check -p centeral-sdk --target aarch64-linux-android
```

Real public-HyperDHT tests are ignored in the offline default suite. Run them
explicitly when network access is available:

```bash
rtk cargo test two_peeroxide_instances_exchange_encrypted_frames -- --ignored
rtk cargo test two_real_peers_replicate_kv_and_relay_tcp -- --ignored
```
