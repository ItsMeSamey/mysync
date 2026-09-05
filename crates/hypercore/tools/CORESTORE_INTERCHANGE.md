# Hypercore JS 11.35.4 Corestore interchange

The normal compatibility path is native. With the `corestore` feature,
`CorestoreHandle` opens the `hypercore-storage` 3.2.1 `corestore` column family
directly. JavaScript does not need to pre-migrate or convert a store.

Native storage includes root records, named `CORE_SESSIONS` and
`DATA_DEPENDENCY` records, Corestore atoms, read snapshots, v0/v1 migration,
recovery markers, aliases, groups and store metadata. A `SharedAtom` containing
several cores from one physical Corestore publishes one RocksDB batch. Snapshots
hold one RocksDB read sequence point and do not create checkpoint directories.

`hypercore-storage` 3.2.1 fixes the group-pointer inconsistency in 3.2.0: both
the writer and reader now address group records by `corePointer`. The native
writer follows the corrected layout and deliberately does not reproduce the
3.2.0 defect.

## Legacy diagnostic bridge

`tools/corestore-bridge.js` remains only for inspecting, importing, or exporting
the historical Rust seven-file format. It is not used by the native runtime,
compatibility oracle, migration path, or compatibility tests.

The source must be closed or otherwise quiescent during bridge conversion.

```sh
node tools/corestore-bridge.js from-corestore ./js-corestore ./legacy-rust-storage
node tools/corestore-bridge.js to-corestore ./legacy-rust-storage ./js-corestore
```

The bridge vendors its JavaScript dependencies under
`tools/corestore-bridge-vendor`, so this diagnostic workflow does not require
network access.
