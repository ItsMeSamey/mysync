# hyperdrive-rs

Rust implementation of the Hyperdrive filesystem **data model**, compared against the uploaded JavaScript `hyperdrive` **13.3.3** source.

This crate now matches the JS-side Hyperdrive/Hyperblobs representation for the implemented filesystem operations: `files\0` Hyperbee keys, JSON entry shape and property names/order, 64 KiB Hyperblobs blocks and IDs, block-map reads/clears, path normalization, symlink resolution/limit behavior, list/readdir ordering, and discovery-key derivation.

```rust
use hyperdrive_rs::{Hyperdrive, ListOptions, PutOptions};

# async fn example() -> hyperdrive_rs::Result<()> {
let drive = Hyperdrive::create("./my-drive").await?;
drive.put("/hello.txt", b"hello", PutOptions::default()).await?;

assert_eq!(drive.get("/hello.txt").await?, Some(b"hello".to_vec()));
let files = drive.list("/", ListOptions::default()).await?; // recursive, like JS
assert_eq!(files[0].key, "/hello.txt");
# Ok(())
# }
```

## Important compatibility boundary

The current dependency stack uses Rust `hypercore 0.14` and `hypercore-protocol 0.6.x`, which implement the Hypercore 10/legacy single-signer identity and protocol. JavaScript Hyperdrive 13.3.3 with Corestore 7 creates **non-compat Hypercore v11 manifest-keyed cores by default** and deterministically derives the blobs-core manifest/key from the metadata core.

Therefore `Hyperdrive::create` and `Hyperdrive::memory` currently create the legacy `contentFeed` layout. They are not yet able to create/open/replicate the default non-compat cores produced by JS Hyperdrive 13.3.3. This is a dependency-layer incompatibility, not a filesystem-encoding workaround.

See [`COMPATIBILITY.md`](COMPATIBILITY.md) for the completed fixes, verified semantics, remaining API gaps, and the exact dependency work required for full two-way JS 13.3.3 interoperability.
