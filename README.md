# Centeral

Build inputs are pinned in [source-pins.json](source-pins.json). Place the
listed repositories in sibling directories and select their exact commit/tree
pairs before building. Dependency caches and compiled applications are not
part of this repository.

For Linux, use the [Qt account manager](desktop-native/README.md) to pair devices and sync MyPass login history.

For the older clients, see [Using Centeral](docs/using-centeral.md) for device connections,
resource access, file sending, folder sync and application tunnels. The main
pages are Devices, Files, Network, People and Apps; SSH and remote-desktop
clients remain separate. The guide distinguishes native folders, application
sync points and shared configuration, including current platform limits.

## Debug builds

Before building, verify the sibling revisions against `source-pins.json`. Desktop builds also require the static
Space Grotesk font. Restore it from the repository root in an isolated Python
environment.

```bash
python3 -m venv /tmp/centeral-source-prep
/tmp/centeral-source-prep/bin/python -m pip install fonttools==4.67.0
/tmp/centeral-source-prep/bin/python scripts/prepare-source.py font
```

On Windows, choose a local venv path and use its `Scripts\python.exe` for the
last two commands. The tracked variable source is `assets/source/SpaceGrotesk[wght].ttf`,
licensed by `assets/OFL-SpaceGrotesk.txt`; it is not the static build output.
The setup verifies that input (or its pinned download if absent) and regenerates
the 400-weight font at `assets/SpaceGrotesk.ttf`, checking both SHA-256 hashes. It preserves an existing verified font
and reports an error if an existing file differs. The generated font is ignored
by Git. See [Android](docs/android.md) for the companion Gradle launchers.

Use a current stable Rust toolchain (the workspace declares Rust 1.91 as its
minimum) and a native linker for the build target. On a small Linux build
host, run one build at a time. To reduce memory and disk use for debug builds,
set these variables in the shell running Cargo or Gradle.

```bash
export CARGO_BUILD_JOBS=1 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0
```

Linux uses the [native Qt account manager](desktop-native/README.md). Android uses the normal build entry point below. Historical Iced builds for Windows/macOS and the older Linux client are retained separately, but currently require recovery of the exact upstream Git dependencies and a qualified independent lock; see [legacy Iced](legacy-iced/README.md). The commands are preserved for that recovery, not presented as currently buildable.

```bash
python3 build-debug.py linux --legacy-iced
python3 build-debug.py windows
python3 build-debug.py macos
python3 build-debug.py android
```

On Windows, `py -3 build-debug.py windows` works with the standard Python
launcher.

The explicit historical Linux debug script installs legacy executables under
`~/.local/bin` after a successful qualified build. The active Qt build is separate. The preserved historical no-install command is
`cargo build --manifest-path legacy-iced/Cargo.toml --locked --no-default-features --features desktop --bin centeral`.

Desktop and Android builds accept `--arch x86_64` or `--arch aarch64`; Android
defaults to ARM64 and packages only the selected ABI. The script checks Rust
targets, cross-linkers, Java, the Android SDK, Gradle, and `cargo-ndk` before
building.

The macOS target produces desktop and TUI debug executables. On macOS it uses
the configured Rust/Xcode toolchain. Cross-compiling from another host requires
an Apple SDK and target-specific compiler/linker wrappers;
`python3 build-debug.py --help` describes the required environment variables.

Centeral is a cross-platform management app plus a reusable Rust provider crate
for identity, P2P discovery, synchronized application data, sharing policy, and
encrypted service tunnels.

The active Linux desktop account manager uses Qt; the older Iced 0.14 frontend is preserved in its separate legacy workspace. Android uses Kotlin-UI native Views
and Reverb appearance over a thin Rust JNI bridge. Local calendar, contact, photo,
file, or database apps use [`centeral-sdk`](crates/centeral-sdk); it discovers
the running desktop app and sends operations over authenticated local IPC.
Protocol/storage primitives live in [`centeral-core`](crates/centeral-core).

## Implemented capabilities

- Ed25519 HyperDHT accounts with owner-only account files on Unix.
- HyperDHT/Hyperswarm discovery and Noise-encrypted UDX connections through
  `peeroxide`.
- Account-scoped internal rendezvous, retained per-peer stream actors, and
  protocol-checked message/reliable-session/datagram delivery. Applications
  never see or manage discovery topics.
- Hypercore 11.35.4-compatible binary logs on disk or in memory.
- A deterministic, tombstone-aware LWW key/value model suitable for application
  data and configuration.
- Group, device, KV, append-log, and Hyperdrive mutation replication with
  reconnect snapshots, deduplication, and role enforcement.
- Account connections, mutual-connect policy, and groups with Admin, Member,
  and Spectator roles.
- Multi-device accounts with device discovery for apps, single-use linking
  invites, device-specific routing, rename, and independent revocation.
- A dedicated [`hyperdrive-rs`](https://github.com/SmallThingz/hyperdrive) crate implementing the
  Hyperbee metadata and Hyperblobs content-core filesystem layout.
- Authorized bidirectional TCP tunnels and framed UDP datagram relays.
- Encrypted desktop registries, retained storage actors, real Hypercore reads
  and writes, push peer events,
  group membership, and tunnel service registration.
- Opaque application IDs and application-scoped resource IDs. IDs are database
  keys rather than parsed namespaces and are hashed before filesystem use.
- Centralized KV, append-log, Hyperdrive, blob, reliable-message,
  stream/datagram-session, TCP/UDP tunnel, event, and native notification APIs.
- A responsive native Iced management interface with light and dark themes.
- An Android 9+ Kotlin-UI client with System, Light and Dark appearance, which scans and
  renders device-invite QR codes, and uses the same provider protocol as desktop.

## App integration

```rust
use centeral_sdk::{Client, protocol::ResourceKind};
use std::collections::BTreeMap;

# async fn example() -> centeral_sdk::Result<()> {
let centeral = Client::connect("com.example.calendar").await?;
centeral
    .register_resource(
        "events",
        "Calendar events",
        ResourceKind::KeyValue,
        BTreeMap::new(),
    )
    .await?;
centeral
    .kv_put("events", "event/42", b"Lunch".to_vec())
    .await?;
# Ok(())
# }
```

Registration is idempotent per `(app_id, resource_id)`. Applications can list
connected people and groups, attach resources they own to groups, exchange
opaque messages, and open reliable-stream or datagram sessions.

## Compatibility boundary

The Hypercore and Hyperswarm layers are wire-compatible with their JavaScript
counterparts. Centeral app messages are framed JSON or explicitly framed binary
as documented in [docs/protocol.md](docs/protocol.md). Use matching SDK and
Provider versions for the alpha IPC schema. The SDK checks support before using
optional compact encodings.

`blob::FileManifest` remains a lightweight generic format. Applications needing
native Hyperdrive semantics should use the separate `hyperdrive-rs` crate,
which implements its Hyperbee `files` database and Hyperblobs content feed.

## Develop

```bash
# Portable checks used on Linux, macOS, and Windows.
cargo check -p centeral -p centeral-core -p centeral-sdk -p centeral-android-bridge --all-targets --all-features
cargo test -p centeral -p centeral-core -p centeral-sdk -p centeral-android-bridge
cargo clippy -p centeral -p centeral-core -p centeral-sdk -p centeral-android-bridge --all-targets --all-features --no-deps -- -D warnings
cargo run --manifest-path legacy-iced/Cargo.toml --locked --bin centeral

# TUI only, without pulling the desktop renderer stack.
cargo run --no-default-features --features tui --bin centeral-tui

# Linux: pinned Holepunch compatibility, including direct Corestore storage.
scripts/test-holepunch-compat.sh
```

Hypercore's Tokio and async-std runtime features are alternatives, so do not
enable every workspace feature at once. The currently disabled CI definition
specifies checks for Linux, macOS, and Windows. Its non-Linux jobs compile and
link the complete workspace and execute the portable Centeral runtime tests,
while Linux also executes the JS-backed workspace and Peeroxide suites. It also
specifies pinned ARM64 Android debug/release APK builds and packaged JNI ABI
validation. The release APK produced by this workflow would be an unsigned
qualification artifact; production distribution must sign it through the release
channel rather than storing signing credentials in this repository.

### Portable offline Cargo dependencies

On a machine with dependency access, package the exact Cargo dependency graph
into one portable archive:

```bash
scripts/pack-cargo-offline.sh
# or choose gzip / a custom destination
scripts/pack-cargo-offline.sh /tmp/centeral-cargo-offline.tar.gz
```

The packer resolves an exact `Cargo.lock` in a temporary worktree, runs
`cargo vendor --versioned-dirs`, and verifies the result with an empty
`CARGO_HOME` using `cargo fetch --offline --locked`. It does not modify the
repository. Extract the resulting archive into the same Centeral source tree;
it supplies `Cargo.lock`, `.cargo/config.toml`, and `vendor/`, after which Cargo
can be run with `--offline --locked`.

Android build requirements and commands are in [docs/android.md](docs/android.md).


## License

Centeral's first-party code is licensed under the
[GNU General Public License, version 3 only](LICENSE) (`GPL-3.0-only`).
See [NOTICE](NOTICE) for the project notice.
Imported forks retain their upstream copyright and license notices; see
[THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
