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
- `android/` — Android 9+ client migrating to pinned Kotlin-UI native Views,
  Reverb appearance, CameraX, and the ZXing-C++ scanner wrapper. See
  `docs/android.md` for build configuration; do not introduce new Compose UI.
- `crates/hyperdrive` is the in-tree Hyperdrive implementation used by the workspace.

## Architecture invariants

- The 32-byte Ed25519 account key is the public connection ID. Linked devices
  use separate transport keys and receive the account seed only over an
  encrypted, single-use pairing exchange.
- A device with a valid account-key signature may join that same account
  automatically. Other account connections still require explicit encrypted
  request/decision frames.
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
cargo test -p centeral -p centeral-core -p centeral-sdk -p centeral-android-bridge
cargo clippy -p centeral -p centeral-core -p centeral-sdk -p centeral-android-bridge --all-targets --all-features --no-deps -- -D warnings
cargo check -p centeral-android-bridge --target aarch64-linux-android
scripts/test-holepunch-compat.sh
```

Real public-HyperDHT tests are ignored in the offline default suite. Run them
explicitly when network access is available:

```bash
cargo test two_peeroxide_instances_exchange_encrypted_frames -- --ignored
cargo test two_real_peers_replicate_kv_and_relay_tcp -- --ignored
```

## Tooling and cross-target notes

- Kotlin-UI source is pinned in `android/native-ui/UPSTREAM.json`; preserve its
  component licenses. Run `python3 scripts/check_kotlin_ui.py`, and use
  `--archive <APK-or-AAR>` to verify exact packaged attribution. Keep generated
  library resources and compiled output outside the source snapshot.
- Native Android controllers retain their views, drafts and scroll owners
  across palette changes. Register Activity Result callbacks before STARTED,
  keep them available for hidden routes, and dispose route jobs and modal
  owners explicitly. Preserve existing account-generation checks.
- Desktop Commander may shadow `node` with Bun. For Node/UDX interop use real
  Node by prepending `/home/a/.local/lib/node-v24.20.0-linux-x64/bin` to `PATH`;
  Bun does not provide sufficient N-API/libuv compatibility for `udx-native`.
- Android/JNI changes must be checked on `aarch64-linux-android`; host Rust checks
  can miss code hidden behind `#[cfg(target_os = "android")]`. After JNI, AGP,
  Kotlin, or CameraX changes, run both Gradle `assembleDebug` and `assembleRelease`.
- The exported Android `CenteralProvider` is a control-plane boundary. Keep it
  guarded by the user-granted dangerous `USE_PROVIDER` permission and keep
  `callingPackage` bound to the request app ID; a normal permission is not an
  authorization boundary for third-party Android applications.
- Android account/device secrets must never enter platform backup or device
  transfer. Keep every credential-encrypted and device-protected backup domain
  excluded; `root` alone does not cover the separately traversed `file` domain.
- Recovery-key UI is a sensitive-display boundary: guard entry/export with
  `FLAG_SECURE`; do not put recovery material on the pre-Android-10 clipboard,
  and keep modern clipboard copies marked sensitive and short-lived.
- AGP 9.4 registers some variant lifecycle tasks lazily. Attach Rust build tasks
  with lazy task matching/configuration rather than eager `tasks.named(...)`.
- Under Desktop Commander, Gradle can inherit a JVM user home different from
  `$HOME`; use explicit writable Gradle/Android user-home state and keep generated
  Android/Gradle files out of the repository.
- Android builds pin stable NDK 29.0.14206865. Feed cargo-ndk the AGP-selected
  `sdkComponents.ndkDirectory`; do not inherit an arbitrary host NDK override.
- Desktop UI changes must be checked at the 520x480 logical minimum; keep modal action rows visible without relying on content that clips below the window.
- TUI recovery keys and device-pairing capabilities may be displayed only in alternate-screen overlays; never send either through OSC 52 or another terminal clipboard channel because the TUI cannot safely compare-and-expire clipboard contents without overwriting newer user data.
- Desktop pairing-capability clipboard copies must use the same hash-only compare-before-clear expiry as recovery keys; never leave invite codes or payloads indefinitely in the system clipboard.
- Desktop sensitive clipboard cleanup must track only the active digest plus a non-secret copy generation and intercept normal window-close requests so compare-before-clear completes before the window exits; stale expiry tasks, including an older copy of identical text, must never clear a later clipboard owner.
- Android delayed recovery-clipboard cleanup may retain only a cryptographic digest of the copied key; never capture the plaintext recovery key in a delayed `Handler`/coroutine just to compare clipboard contents before clearing.
- Android pairing-capability screens, including manual/QR join and generated invite display, must use `FLAG_SECURE`; the scanner preview can itself contain the live pairing QR.
- Debug-only Android command surfaces that stay exported for ADB integration must require `android.permission.DUMP`; debug manifests must never export the QR scanner.
- SDK protocol mismatch errors must identify only the response variant; never `Debug`-format a whole response because values, blocks, events, and device invites can contain private payloads or capabilities.
- SDK endpoint `Debug` output must redact the IPC bearer token; the endpoint JSON is a credential file, not safe diagnostic data.
- Desktop IPC authenticates the OS-user boundary, not `app_id`; do not describe caller-supplied desktop application IDs as an isolation boundary. Android is separately package-bound by Binder caller identity.
- CI Android release APKs are unsigned qualification artifacts; keep signing credentials and distribution signing outside the repository.
- GitHub Actions in release/CI workflows must be pinned to immutable full commit SHAs; keep the human-readable release/channel in a trailing comment so Dependabot can update the pin.
- Normal workspace CI must keep imported Corestore/RocksDB defaults disabled; exercise RocksDB explicitly in one unified Hypercore/Hyperbee/Hyperdrive feature graph in the Holepunch compatibility lane; Corestore Clippy must reuse that exact static native build via its emitted metadata rather than compiling RocksDB again. Use `cargo check --all-targets` to compile benches, never `cargo test --all-targets` for correctness/compatibility because it executes Criterion benchmarks.
- Android JitPack resolution is restricted to `com.github.markusfisch`; do not let JitPack satisfy unrelated dependency groups.
- SDK device-invite `Debug` output must redact the single-use pairing code while preserving non-secret diagnostic fields.
- Device-invite expiry tasks may retain only the hashed pairing capability while sleeping; resolve the plaintext code from live state only when unannouncing it.
- Desktop pairing codes are capabilities: clear join input when opening/closing the join modal and after a successful join, and discard generated device invites when their modal closes instead of retaining plaintext codes in UI state. Late invite-generation completions must not repopulate a closed modal.
- Test the final Desktop application window settings, not only clipboard helpers: Iced `.window(...)` replaces earlier `.exit_on_close_request(...)` settings. Keep automatic exit disabled in the final settings.

- Keep application, UI, and protocol/storage libraries `forbid(unsafe_code)`. JNI export attributes are explicit exceptions; their implementation closures forbid unsafe code. Raw RocksDB calls stay private to `rocksdb-background` with operation-local safety proofs.
- Drive encrypted read/write halves independently. Cancel framed I/O only when permanently closing the connection, and retain its generation until disconnect publication so local close/timeouts cannot bypass service cleanup. Connection tasks must be owned, not detached.

- Use `scripts/qualify-network.sh` for opt-in isolated NAT/relay/recovery checks. Require payload integrity, lifecycle events and full worker completion markers; never substitute manually invoked connection handlers or connection counters. The private WAN has no external default route, and all route/firewall changes stay in private mount/network namespaces.
- Observe underlying transport closure independently of application queue capacity. A suspended/closed UDX stream must close admission even while its read loop is waiting to publish a frame.
