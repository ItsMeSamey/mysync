# Hyperdrive 13.3.3 compatibility

Reference implementation: `holepunchto/hyperdrive` 13.3.3, with Hypercore
11.35.x, Hyperbee 2.x, Hyperblobs 2.x, and Corestore 7.

## Interoperability status

The authenticated data model and transport stack now use the current sibling
Rust implementations:

- `../hypercore`: Hypercore 11 manifests, manifest-keyed identities,
  signatures, proofs, Protomux replication, and the Corestore 7 /
  hypercore-storage 3 RocksDB schema;
- `../hyperbee`: byte-compatible Hyperbee blocks and tree operations;
- `../peeroxide`: Hyperswarm-compatible discovery and encrypted transport.

Hyperdrive creates a non-compat metadata core by default. Its content core is
derived exactly like JavaScript `generateContentManifest`:

1. retain manifest version, `allowPatch`, quorum, signer public keys, and
   signer order;
2. derive each signer namespace as
   `hash(BLOBS_NAMESPACE || metadataKey || signerNamespace)`;
3. clear prologue, linked cores, and manifest user data;
4. hash the resulting manifest for the content key;
5. reuse the metadata keypair for content writes;
6. omit the legacy Hyperbee `metadata.contentFeed` field.

The `BLOBS_NAMESPACE` vector and resulting content manifest/key are checked
against JavaScript 13.3.3. This test caught the important detail that
`crypto.namespace('hyperdrive', 1)` requests one namespace whose id is zero.

`Hyperdrive::open_corestore` opens JavaScript-created drives directly by
metadata key. The feature-gated integration test performs a bidirectional
same-directory sequence:

1. JavaScript creates a Corestore drive and writes a file and symlink;
2. Rust opens it, verifies the content key/data/metadata, and writes a file;
3. JavaScript reopens it and verifies the Rust data, metadata, and content key.

Both metadata and content `SharedCore`s are exposed and
`Hyperdrive::replicate` multiplexes them over one Peeroxide connection.

The live-wire suite also connects Rust directly to the JavaScript reference
over TCP, Noise SecretStream, and Protomux. It exercises upload and download in
both directions, including key-only remote bootstrap: Rust first downloads the
metadata manifest and Hyperbee, derives the JavaScript blobs manifest and key,
then opens the second Hypercore channel. The fixture covers empty and
multi-block files, 13 boundary payload sizes, executable bits, nested/spaced
and Unicode paths, JSON metadata, overwrites, tombstones, and absolute and
relative symlinks.

## Filesystem encoding covered

- `files\0` SubEncoder key prefix and UTF-8 paths;
- JSON property names and order for entries and Hyperblobs IDs;
- 65,536-byte Hyperblobs blocks, offsets, empty files, and block-map v0 reads
  and clears;
- `unix-path-resolve` normalization, symlink resolution, and the 16-hop limit;
- recursive and JavaScript's unusual shallow list/readdir cursor behavior;
- put/delete/exists/clear, inclusive ranged reads, and blob-length scanning;
- discovery-key derivation.

## API surface

The Rust facade now implements the major Hyperdrive 13 lifecycle and data APIs:

- checkout/snapshot and historical shallow diff;
- atomic metadata batches with JavaScript-compatible eager Hyperblobs writes;
- folder-scoped watching with immutable current/previous checkouts;
- streaming and collecting entry/diff traversal;
- local-availability `has`, `clearAll`, coordinated metadata/blob truncation, and purge;
- `findingPeers`, update/activity control, and a Hyperblobs facade;
- bounded file read/write streams;
- cancellable file/folder, diff, and explicit metadata/blob range downloads, including block maps;
- Hyperdrive-to-Hyperdrive mirroring with prune/dry-run/batch/prefix/entries/ignore/filter,
  metadata-only updates, incremental change callbacks, streaming transform pipelines, the exact
  Holepunch librabin content-defined chunking defaults, Hyperblobs v0 block-map deduplication,
  source preload, and snapshot/callback progress reporting;
- transfer monitoring with real metadata/content replication counters, entry-range filtering,
  peer counts, targets, percentages, and sampled upload/download rates without a background task;
- JavaScript-compatible read defaults (`wait: true`, no timeout), explicit per-operation
  wait/timeout controls for get/entry/list/readdir/entries/diff/download/read-stream/update paths,
  and recursive String/Array-style ignore filtering for list/entries/download enumeration.

These surfaces are `implemented-unverified` until the pinned JavaScript 13.3.3
behavioral oracle runs successfully. Mirror dedup uses the same 64-byte-window librabin
polynomial and 512 KiB / 8 MiB / 20-bit boundary defaults as current Holepunch rabin-native,
then writes Hyperblobs v0 maps. Rust exposes progress as snapshots/callbacks instead of Node's
EventEmitter timer object; the transfer counters, preload state and final progress semantics are
preserved without requiring a background task. Rust stream/future shapes intentionally do not
reproduce Node's EventEmitter object model. These are API-semantic differences, not alternate
wire encodings.

## Tests

Run the normal suite:

```bash
cargo test
```

Run the JavaScript Corestore interoperability test against an installed
Hyperdrive 13.3.3 checkout:

```bash
HYPERDRIVE_JS_DIR=/path/to/hyperdrive-13.3.3 \
  cargo test --features js_interop_tests --test js_interop
```

Run the real encrypted live-wire suite:

```bash
HYPERDRIVE_JS_DIR=/path/to/hyperdrive-13.3.3 \
  cargo test --features js_interop_tests --test wire_interop
```
