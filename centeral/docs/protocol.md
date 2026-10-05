# Centeral IPC and storage protocol

Centeral is in alpha. The current schema is authoritative and intentionally has
no version negotiation or legacy compatibility layer.

## Local IPC

Centeral binds an ephemeral `127.0.0.1` TCP port and writes the port plus a
random 256-bit authentication token to `endpoint.json` in the current user's
runtime directory, or config directory when no runtime directory exists. Unix
endpoint files are created with mode `0600`.

Every message is `u32be length || JSON`, capped at 16 MiB. An application keeps
the connection open for multiple request/response pairs. A blocking event loop
should use a second connection obtained with `Client::event_client`.

On desktop, the endpoint token authenticates the current OS-user boundary only.
`app_id` is caller-supplied and is not independently attested by the operating
system, so mutually untrusted processes running as the same user must not rely
on application IDs as an isolation boundary. Android is stricter: the provider
binds `app_id` to the Binder calling package.

The envelope contains:

- `token`: the endpoint authentication secret;
- `app_id`: the calling application's opaque identifier;
- `request`: a tagged operation.

Application IDs and resource IDs are not namespaces. Centeral only requires a
non-empty string of at most 1024 bytes. Resource ownership is keyed by the pair
`(app_id, resource_id)`. Before constructing a storage path, Centeral hashes
the length-prefixed pair with BLAKE2b.

## Accounts and connections

Account IDs are lowercase hexadecimal 32-byte Ed25519 public keys. Applications
can list connected accounts, send connection requests, accept or reject
incoming requests, and disconnect.

The account connection policy is either:

- `open`: an incoming request can be accepted without a matching outgoing
  request;
- `mutual`: both accounts must request one another before the connection forms.

There are no application-visible discovery topics.

Internally, Centeral derives one rendezvous key from the account public key.
The provider announces on its own key and performs a client lookup when an app
sends a connection request. Peeroxide retains the resulting Noise-encrypted UDX
stream. Physical peer establishment never grants account access: an explicit
encrypted request and decision must complete first, while disconnect closes the
retained transport. Generic messages and reliable/datagram session frames are
routed only to a locally registered app that declared the matching protocol.

## Devices

An account can contain multiple devices. Each device has an opaque 32-byte
public identifier distinct from the account key, a user-facing name, platform,
join time, last-seen time, and revocation state. Applications can list these
records and use `Target::Device` to address a message, session, or tunnel to one
device instead of every device on the account.

Targets belonging to the same account are implicitly trusted. Applications do
not create ACL grants for their own devices; explicit permission remains
required for connected accounts and groups.

New devices are linked with a short-lived, single-use invite. The provider
caps invite lifetime at 24 hours; the desktop interface uses 15 minutes. A
device can be renamed or independently revoked. The active device cannot revoke
itself, and revoked devices immediately fail target validation. Device records
sync between device transport identities; cross-provider pairing transfers the
account seed only through the encrypted, single-use pairing stream.

## Groups

A group is a collection of account public keys. Each member has one role:

- `admin`: manage members, resources, and group metadata; read and write data;
- `member`: read, create, modify, and remove group data;
- `spectator`: read only.

Applications may list the account's groups and attach resources they own to a
group. Resources retain their `(app_id, resource_id)` identity, so unrelated
applications never collide.

Group state and resource mutations propagate to members and linked devices.
Administrative changes require an Admin sender; data writes require Admin or
Member. Reconnecting peers receive snapshots with stable mutation IDs.

## Generic application primitives

Storage resources:

- `key_value`: LWW state rebuilt from revisioned Hypercore mutations;
- `append_only_log`: binary Hypercore blocks for chat, notes, operations, or
  application-defined databases;
- `hyperdrive`: persistent folder/file storage using `hyperdrive-rs`;
- `blob_store`: Hyperdrive-backed blobs suitable for one-time transfer offers.

Communication:

- protocol-tagged reliable messages;
- ordered reliable-stream sessions for chat delivery, signaling, SSH, remote
  desktop control, or application-defined byte protocols;
- message-boundary-preserving datagram sessions capped at 65,535 bytes for
  voice, video, games, or telemetry;
- authorized TCP and UDP tunnels connected to their registered target sockets.

Centeral never interprets application payloads.

## Events and notifications

Events have a monotonically increasing per-provider sequence number and are
retained per app. `wait_events` blocks until matching events arrive or a
bounded timeout expires, avoiding busy polling.

Notification requests are forwarded to the operating system's native
notification service. Delivery correlation is reported back through the app's
event queue when the platform accepts the notification.

The desktop UI waits on this channel instead of periodically rereading disk.
Android uses a JNI callback into NotificationManager.

## Hypercore and Hyperdrive

Core discovery keys use Hypercore's keyed BLAKE2b derivation. KV operations and
append-log blocks are stored as binary Hypercore values.

Non-`Send` Hypercore/Hyperdrive handles remain open on one dedicated storage
thread. The provider registry contains metadata, not KV/log mirrors, and is
XChaCha20-Poly1305 encrypted with a key derived from the account seed.

The external [`hyperdrive-rs`](https://github.com/SmallThingz/hyperdrive)
crate implements Hyperbee metadata under `files\0` and a Hyperblobs content
feed using 65,536-byte blocks. Its metadata values use the camel-case blob
offset fields consumed by JavaScript Hyperdrive.

## Framing and tunnel transport

Centeral's generic binary frames are `u32be length || payload`, capped at
16 MiB. Datagram payloads are capped at 65,535 bytes. TCP tunnel traffic is an
ordered byte stream; UDP tunnel traffic preserves datagram boundaries.

Peeroxide 1.7 exposes one SecretStream per peer. Centeral uses session-ID
multiplexing and independent bounded tunnel queues on that encrypted transport;
it does not claim cryptographic per-session stream isolation.
