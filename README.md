# hyperdrive-rs

Rust implementation of Hyperdrive, wire- and storage-compatible with JavaScript
`hyperdrive` **13.3.3**.

It uses the sibling Rust `hypercore`, `hyperbee`, and `peeroxide` crates. New
drives use Hypercore 11 manifest-keyed identities, derive the blobs manifest in
the same way as JavaScript, reuse the metadata signer, and replicate both cores
over one Hyperswarm connection.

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

To open a drive stored by JavaScript Corestore 7 directly:

```rust
# use hyperdrive_rs::Hyperdrive;
# async fn example(path: &std::path::Path, key: [u8; 32]) -> hyperdrive_rs::Result<()> {
let drive = Hyperdrive::open_corestore(path, key).await?;
# Ok(())
# }
```

Do not open the same Corestore concurrently from JavaScript and Rust; Corestore
uses an exclusive database lock.

## Verification

```bash
cargo test
HYPERDRIVE_JS_DIR=/path/to/hyperdrive-13.3.3 \
  cargo test --features js_interop_tests --test js_interop
```

The cross-language test creates and writes a drive in JavaScript, opens and
mutates the same Corestore in Rust, then reopens and verifies the Rust mutation
in JavaScript. See [`COMPATIBILITY.md`](COMPATIBILITY.md) for the exact covered
surface and remaining convenience-API gaps.
