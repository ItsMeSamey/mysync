# Hyperbee

A peer-to-peer append-only B-tree built on Hypercore. Compatible with the [JavaScript version](https://github.com/holepunchto/hyperbee).
```
$ cargo add hyperbee
```

# Usage

From the [examples](/examples/ram.rs):

```rust
use hyperbee::Hyperbee;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let hb = Hyperbee::from_ram().await?;
    // Insert "world" with key "hello"
    hb.put(b"hello", Some(b"world")).await?;

    // Get the value for key "hello"
    let Some((_seq, Some(val))) = hb.get(b"hello").await? else {
        panic!("could not get value");
    };
    assert_eq!(val, b"world");

    // Trying to get a non-exsitant key returns `None`
    let res = hb.get(b"no key here").await?;
    assert_eq!(res, None);

    // Deleting a key returns `true` if it was present
    let res = hb.del(b"hello").await?;
    assert!(res.is_some());

    // Getting deleted key returns `None`
    let res = hb.get(b"hello").await?;
    assert_eq!(res, None);

    Ok(())
}
```

## Parity with JS Hyperbee

The compatibility baseline is JavaScript Hyperbee **2.27.3** with Hypercore
**11.35.4**. New disk stores use HypercoreStorage/Corestore; legacy seven-file
Hypercore stores remain readable. Corestore disk support requires the default
`corestore` feature. With default features disabled, only legacy disk stores are
supported and opening a Corestore directory returns an error without writing
legacy files into it. The disk interoperability tests run in the Corestore
feature graph in `scripts/test-holepunch-compat.sh`.

- [x] full functional interoperability with JS Hyperbee files
- [x] read, write, and delete operations
- [x] in-order key streaming like JS's [`createReadStream`](https://docs.pears.com/building-blocks/hyperbee#db.createreadstream)
- [x] support `gt`, `lt`,  etc bounds for key streaming
- [x] accept compare-and-swap for `put` and `del`.
- [x] support prefixed key operations like JS's [`sub`](https://docs.pears.com/building-blocks/hyperbee#db.sub)
- [x] one-to-one binary output [#23](https://github.com/cowlicks/hyperbee/pull/23/)
- [x] atomic write batches
- [x] checkout and snapshot views
- [x] history, diff, and peek queries
- [x] `getBySeq`, header, identity, and lifecycle APIs
- [x] key and version watchers
- [x] Hypercore 11 replication over Peeroxide/Hyperswarm
- [x] Hyperbee `cache`, `get`, and range-iterator extension protocol
- [x] bidirectional sparse replication against JS Hyperbee 2.27.3

Compatibility is continuously checked with byte-for-byte disk fixtures and
live Rust-to-Node and Node-to-Rust wire tests. The wire suite covers sparse
point/range reads, binary and empty data, deletes/replacements, historical
checkouts, reverse and exclusive ranges, live appends, and reconnects.

## Future work

- [ ] configurable tree parameters

## Development

Running the JavaScript interoperability tests requires [GNU Make](https://www.gnu.org/software/make/) to be installed.

Each significant pull request should include an update the [`CHANGELOG.md`](CHANGELOG.md)
