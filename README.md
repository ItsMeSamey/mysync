# hyperdrive-rs

A Rust implementation of the current Hyperdrive filesystem layout.

It uses:

- a Hyperbee metadata core;
- the `files\0` sub-database used by `new SubEncoder('files', 'utf-8')`;
- compact JSON values with `executable`, `linkname`, `blob`, and `metadata`;
- a Hyperblobs content core referenced by the Hyperbee header `contentFeed`;
- 65,536-byte content blocks and the standard four-offset Hyperblobs IDs.

```rust
use hyperdrive_rs::{Hyperdrive, ListOptions, PutOptions};

# async fn example() -> hyperdrive_rs::Result<()> {
let drive = Hyperdrive::create("./my-drive").await?;
drive.put("/hello.txt", b"hello", PutOptions::default()).await?;

assert_eq!(drive.get("/hello.txt").await?, Some(b"hello".to_vec()));
let files = drive.list("/", ListOptions { recursive: true }).await?;
assert_eq!(files[0].key, "/hello.txt");
# Ok(())
# }
```

The Rust Hypercore disk backend and JavaScript Corestore do not share a disk
layout. Interoperability happens by replicating the metadata and content
Hypercores, identified by `key()` and `content_key()`, over the Hypercore wire
protocol.

The crate currently implements creation/opening, put/get/range reads, entries,
exists, delete, symlinks and following, recursive/shallow listing, readdir,
sparse content clearing, persistent keys, and JavaScript-compatible encodings.
