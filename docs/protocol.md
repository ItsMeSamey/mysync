# Centeral protocol v1

Centeral treats Hypercore/Hyperswarm as the compatibility substrate and keeps
application semantics versioned separately.

## Identity and discovery

- Account IDs are 32-byte Ed25519 public keys.
- Stored secrets use the libsodium `seed || publicKey` convention.
- Topic keys use BLAKE2b-256 through HyperDHT's `hash(topic)` operation.
- Core discovery keys use Hypercore's keyed BLAKE2b derivation. Call
  `CoreLog::discovery_key`; do not substitute a plain hash.

## Hypercore blocks

Open Centeral cores in JavaScript with binary value encoding:

```js
const Hypercore = require('hypercore')
const core = new Hypercore(storage, Buffer.from(keyHex, 'hex'), {
  valueEncoding: 'binary'
})
```

KV operations and manifests are UTF-8 JSON in individual blocks. Unknown
versions must be rejected. JSON byte arrays are encoded as integer arrays by
Serde. A JavaScript decoder should turn `value` and 32-byte key arrays into
`Buffer` instances after validating their exact length.

## KV merge

A revision is `(counter, writerPublicKey)`. Compare the unsigned 64-bit counter
first, then compare the 32 writer bytes lexicographically. Apply only a strictly
newer revision. `value: null` is a tombstone and must remain in materialized
state so older writes cannot resurrect a key.

## Capability grants

Grant signatures are Ed25519 detached signatures over:

1. ASCII `centeral/grant/v1` and a NUL byte.
2. Protocol version as big-endian `u16`.
3. Issuer and subject public keys.
4. Big-endian `u32` JSON resource length and compact resource JSON.
5. Big-endian `u16` capability count and one byte per sorted capability.
6. Start and expiry as big-endian `u64`; no expiry is `u64::MAX`.
7. The 16-byte nonce.

Capability discriminants in v1 are `read=0`, `write=1`, `admin=2`, and
`open_tunnel=3`. Write implies read. Admin implies all capabilities for the
resource.

## Framing and tunnels

Centeral frames are `u32be length || payload` and are capped at 16 MiB.
Datagrams inside a frame are `u16be length || payload`, capped at 65,535 bytes.
TCP tunnel payload is a raw byte stream after authorization. UDX remains the
underlying low-latency UDP transport and provides reliable encrypted stream
semantics for TCP/SSH-style traffic.

## Local application IPC

Centeral listens only on an ephemeral `127.0.0.1` TCP port. It publishes the
port, protocol version, and a random 256-bit token in `endpoint.json` under the
current user's runtime directory (or config directory when no runtime directory
exists). Unix endpoint files are created with mode `0600`.

Each frame is `u32be length || JSON envelope` and is capped at 16 MiB. The
envelope contains `version`, `token`, `app_id`, and a tagged `request`.
Connections are persistent and may carry multiple request/response pairs.

Application and entry IDs are lowercase dot-separated namespaces. Examples are
`com.example.calendar`, `general.calendar`, `general.contacts`, and
`fs.family-photos`. Registration is idempotent for the same owner and kind.
Another app cannot claim or operate on an owned namespace.

KV/database mutations are materialized in the service registry and appended to
the entry's Hypercore. File operations use the entry's JavaScript-compatible
Hyperdrive. All group and RO/RW ACL mutation requests over public IPC are
rejected; those operations are available only inside the Centeral desktop UI.

## Hyperdrive

The external [`hyperdrive-rs`](https://github.com/SmallThingz/hyperdrive) crate
implements the native two-core layout:
Hyperbee metadata under the byte prefix `files\0`, and a Hyperblobs content
feed named by the Hyperbee header's `contentFeed`. Content uses 65,536-byte
blocks. The metadata values use the exact camel-case JSON blob offsets consumed
by JavaScript Hyperdrive.
