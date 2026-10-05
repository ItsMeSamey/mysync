# Hypercore
[![crates.io version][1]][2] [![build status][3]][4]
[![downloads][5]][6] [![docs.rs docs][7]][8]

Hypercore is a secure, distributed append-only log. This crate is a Rust port of
[holepunchto/hypercore](https://github.com/holepunchto/hypercore), targeting
interoperability with Hypercore JS 11.35.4. It includes current manifest,
proof/message encoding, replication primitives, encryption, and compatible
Merkle/oplog semantics alongside the original storage API.

The optional `corestore` feature opens the `hypercore-storage` 3.2.1 RocksDB
schema directly. Root cores, named-session dependency pointers, Corestore atoms,
read snapshots, migration/recovery state, aliases and store metadata are native
Corestore records. No JavaScript conversion step is part of the compatibility
path. The bundled bridge is retained only as an offline diagnostic/import tool
for historical seven-file Rust stores.

Strict compatibility work is tracked in `compat/ledger.json`. A row is marked
`exact` only after an oracle-backed differential test passes against the bundled
Hypercore JS 11.35.4 reference.

- [Documentation][8]
- [Crates.io][2]

## Features

- [x] Create [in-memory](https://github.com/datrs/random-access-memory) and [disk](https://github.com/datrs/random-access-disk) hypercores
- [x] Append to hypercore either a single entry or a batch of entries
- [x] Get entries from hypercore
- [x] Clear range from hypercore, with optional support for sparse files
- [x] Support Hypercore 11 proof/message replication, including manifests, seeks, upgrades, reorgs, push mode, and extensions
- [x] Support `tokio` or `async-std` runtimes
- [x] Support WASM for in-memory storage
- [x] Test Javascript interoperability for supported features
- [x] Add optional read cache
- [x] Support Hypercore 11 manifests and manifest-hash identities
- [x] Optional native HypercoreStorage/Corestore RocksDB storage
- [ ] Finalize documentation and release v1.0.0

## Usage

```rust
// Create an in-memory hypercore using a builder
let mut hypercore = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
    .build()
    .await
    .unwrap();

// Append entries to the log
hypercore.append(b"Hello, ").await.unwrap();
hypercore.append(b"world!").await.unwrap();

// Read entries from the log
assert_eq!(hypercore.get(0).await.unwrap().unwrap(), b"Hello, ");
assert_eq!(hypercore.get(1).await.unwrap().unwrap(), b"world!");
```

Find more examples in the [examples](./examples) folder, and/or run:

```bash
cargo run --example memory
cargo run --example disk
cargo run --example replication
```

To use a Corestore directory directly, enable `corestore` and reuse one
`CorestoreHandle` for all cores in that database:

```rust
use hypercore::{CorestoreHandle, HypercoreBuilder, Storage};

let store = CorestoreHandle::open("./corestore").unwrap();
let storage = Storage::new_corestore(&store, None).await.unwrap();
let mut core = HypercoreBuilder::new(storage).build().await.unwrap();

core.append(b"native Corestore").await.unwrap();
```

Pass a discovery key to `Storage::new_corestore` to reopen a specific existing
core. `CorestoreHandle::default_discovery_key()` returns the store's default
core when one is recorded.

The native backend uses the same `CORE_SESSIONS` and `DATA_DEPENDENCY`
records as `hypercore-storage` for named sessions. Corestore atomic sessions use
private logical record overlays and a `SharedAtom` spanning several cores in one
`CorestoreHandle` publishes one RocksDB batch. Read-only snapshots hold one
RocksDB read snapshot instead of copying a checkpoint directory. Legacy v0/v1
stores are migrated by Rust, and `CORESTORE`/`RECOVERING` lifecycle files are
handled by the native backend. A Corestore directory must not be opened by JS
and Rust at the same time because both implementations enforce exclusive store
locking.

## Installation

```bash
cargo add hypercore
```

The native Corestore backend is opt-in:

```bash
cargo add hypercore --features corestore
```

The feature uses the maintained `rust-rocksdb` 0.52 binding (renamed to
`rocksdb` internally) with compression codecs disabled. This keeps the native
dependency current while avoiding the binary-size cost of Snappy, LZ4, Zstd,
zlib, and bzip2 that this Corestore column family does not use. The repository
keeps the Corestore table format at version 6 for interoperability; opening a
database written by this newer RocksDB build with an older JS RocksDB build
should still be validated in the target deployment before relying on
bidirectional same-directory operation.

## Safety

This crate uses ``#![forbid(unsafe_code)]`` to ensure everything is implemented in
100% Safe Rust.

## Development

To test interoperability with Javascript, enable the `js_interop_tests` feature:

```bash
cargo test --features js_interop_tests
```

The executable compatibility oracle lives under `tests/js` and is pinned to
Hypercore JS 11.35.4, hypercore-storage 3.2.1, and Corestore 7.12.3. The legacy
external `tools/js-oracle.js` smoke utility and `tools/corestore-bridge.js` are
diagnostic tools only; native compatibility tests and runtime code do not depend
on them.

The public logical `byte_length()`/`Info::byte_length` is signed so it can match
Hypercore JS when encryption is enabled over pre-existing short plaintext. Use
`encoded_byte_length()` when an unsigned authenticated storage offset is needed.

Run benches with:

```bash
cargo bench
```

## Contributing

Want to join us? Check out our ["Contributing" guide][contributing] and take a
look at some of these issues:

- [Issues labeled "good first issue"][good-first-issue]
- [Issues labeled "help wanted"][help-wanted]

## License

[MIT](./LICENSE-MIT) OR [Apache-2.0](./LICENSE-APACHE)

[1]: https://img.shields.io/crates/v/hypercore.svg?style=flat-square
[2]: https://crates.io/crates/hypercore
[3]: https://github.com/datrs/hypercore/actions/workflows/ci.yml/badge.svg
[4]: https://github.com/datrs/hypercore/actions
[5]: https://img.shields.io/crates/d/hypercore.svg?style=flat-square
[6]: https://crates.io/crates/hypercore
[7]: https://img.shields.io/badge/docs-latest-blue.svg?style=flat-square
[8]: https://docs.rs/hypercore

[releases]: https://github.com/datrs/hypercore/releases
[contributing]: https://github.com/datrs/hypercore/blob/master/.github/CONTRIBUTING.md
[good-first-issue]: https://github.com/datrs/hypercore/labels/good%20first%20issue
[help-wanted]: https://github.com/datrs/hypercore/labels/help%20wanted
