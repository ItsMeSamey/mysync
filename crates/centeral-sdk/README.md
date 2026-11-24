# centeral-sdk

`centeral-sdk` is the local control-plane API for building P2P applications.
Centeral owns the account, peer connections, storage feeds, group membership,
tunnels, and operating-system notifications. Applications define their own
data model and wire protocols.

See [application settings and file sync](../../docs/application-sync.md) for an
executable browser-extension settings recipe and the distinct configuration,
folder-sync, file-send and local-integration permission contracts.

Calendar, chat, SSH and call applications compose the general primitives below.
Live-folder reads also have a bounded operation contract described below:

- opaque application IDs and application-scoped resource IDs;
- KeyValue, AppendOnlyLog, Hyperdrive, and BlobStore resources;
- connected accounts and connection requests;
- linked, independently revocable devices and device-specific targets;
- groups with Admin, Member, and Spectator roles;
- reliable messages, reliable byte streams, and datagram sessions;
- authorized TCP/UDP tunnels;
- blocking event delivery and native desktop notifications.

## Applications and resources

IDs are opaque strings. They may contain spaces, slashes, Unicode, or any other
JSON string content. Centeral hashes IDs before using them in filesystem paths.
The resource key is always `(app_id, resource_id)`, so two calendar apps can
both own a resource called `events`.

On desktop, the endpoint token authenticates access at the current OS-user
boundary; `app_id` itself is caller-supplied and is not a security boundary
between mutually untrusted processes running as that same user. Android calls
through the exported provider instead, which binds `app_id` to the Binder
calling package.

```rust
use centeral_sdk::{
    Client,
    protocol::ResourceKind,
};
use std::collections::BTreeMap;

# async fn example() -> centeral_sdk::Result<()> {
let centeral = Client::connect("com.somebody.calendar").await?;
centeral
    .register_app("Somebody Calendar", vec!["calendar.sync".into()])
    .await?;
centeral
    .register_resource(
        "events",
        "Calendar events",
        ResourceKind::KeyValue,
        BTreeMap::new(),
    )
    .await?;
centeral
    .kv_put("events", "event/42", br#"{"title":"Lunch"}"#.to_vec())
    .await?;
# Ok(())
# }
```

Hyperdrive and blob resources expose `file_put`, `file_get`, `file_delete`, and
`file_list`. Listing returns path, size, and SHA-256 digest without transferring
file contents, allowing sync applications to reconcile directories efficiently.

## Sharing

Desktop clients operate within the current OS-user trust boundary and can inspect
the account's connected people and groups. Android callers need the corresponding
local grants for discovery and sharing; see the
[integration permission boundaries](../../docs/application-sync.md#android-and-desktop-integration-boundaries).
A resource owned by the calling app can be attached to a group:

```rust
# use centeral_sdk::{Client, protocol::GroupRole};
# async fn sharing(centeral: &Client) -> centeral_sdk::Result<()> {
let group = centeral.create_group("Family").await?;
centeral
    .add_group_member(&group.id, &"ab".repeat(32), GroupRole::Spectator)
    .await?;
centeral.share_resource(&group.id, "events").await?;
# Ok(())
# }
```

Roles apply to all group data:

- Admin can manage people, resources, and group metadata.
- Member can read, create, modify, and remove group data.
- Spectator can only read.

## Devices

The API supports inspecting account devices and routing generic messages,
sessions, or tunnels to a particular device. On Android, device discovery is
filtered by local grants, and starting a connection requires approved local
access.

Own-device targets are implicitly authorized by remote ACL checks. This does not
replace Android's local app permissions. Remote ACL grants apply to other
accounts and groups.

```rust
# use centeral_sdk::{Client, protocol::{SessionTransport, Target}};
# use std::collections::BTreeMap;
# async fn devices(centeral: &Client) -> centeral_sdk::Result<()> {
let devices = centeral.devices().await?;
if let Some(phone) = devices.iter().find(|device| !device.current && !device.revoked) {
    centeral
        .open_session(
            Target::Device { device_id: phone.id.clone() },
            "com.example.sync",
            SessionTransport::ReliableStream,
            BTreeMap::new(),
        )
        .await?;
}
# Ok(())
# }
```

`create_device_invite`, `join_device`, `rename_device`, and `revoke_device`
provide the account-linking lifecycle. Invites are short-lived and single-use.

## Messages, calls, SSH, and remote desktop

Apps choose an arbitrary protocol identifier and payload encoding. Reliable
messages work for chat and signaling. Sessions carry either ordered reliable
bytes or boundary-preserving datagrams.

```rust
# use centeral_sdk::{Client, protocol::{SessionTransport, Target}};
# use std::collections::BTreeMap;
# async fn call(centeral: &Client, group_id: String) -> centeral_sdk::Result<()> {
let call = centeral
    .open_session(
        Target::Group { group_id },
        "voice.opus",
        SessionTransport::Datagram,
        BTreeMap::new(),
    )
    .await?;
centeral.accept_session(&call.id).await?;
centeral
    .session_send_datagram(&call.id, b"encoded audio packet".to_vec())
    .await?;
# Ok(())
# }
```

SSH and remote-control protocols can use `ReliableStream`. Real-time media can
use `Datagram`. An app may instead register an authorized local TCP or UDP
tunnel when it needs Centeral to expose an existing service.

### Persistent local UDP forwarding

Include `centeral.tunnel.udp` in the protocol list passed to `register_app`
before opening a local UDP port, preserving the app's other protocol declarations.
A fresh Open without this declaration is rejected before a local listener is
created. Remote ACLs and local connection grants still apply; changing the
declaration does not remove existing cleanup obligations.

For an external UDP client, use `open_persistent_forward_operation` with
`TunnelTransport::Udp`, the shared tunnel ID and one exact `Target::Device` or
`Target::AccountDevice`. Account-wide and group targets are not supported for this
local forwarding mode. The port binds IPv4 loopback; `local_port: 0` requests an
available port. Read the actual address from the returned forward record. Each
local source address and port has its own remote session; this does not identify
or authorize a local process. The local socket accepts datagrams up to 65,507
bytes, including zero-length datagrams; oversized input is dropped rather than
truncated. UDP delivery remains best effort. This local-socket bound is separate
from the raw datagram-session framing contract.

Call `pin_provider_generation` and retain that returned `Client`. Save a
caller-owned `SessionOperationId`, expected account, transport and exact request
before Open. Recover with `get_persistent_forward_operation` for that same
identity; a missing record or lost response does not authorize a new operation ID or
an automatic TCP fallback. Use `close_persistent_forward_operation` to stop the
original operation. An unsupported Provider response remains an error rather
than changing transport or ownership.

UDP closure is separate from TCP's remote confirmation. A terminal UDP close
requires the local listener and workers to have joined, all required original
local session closes to be accepted, and no pending or untracked cleanup.
Exactly observed, terminal rejected admissions never opened and are counted
separately; that count cannot replace cleanup evidence. `remote_socket_join`
remains `NotObserved`. Save the terminal receipt before retiring a completed
prefix with `retire_persistent_forward_operations_through`; the generic method
supports mixed TCP/UDP prefixes. Legacy TCP methods and receipt shapes remain
available.

Remote ACLs and the caller's approved device/tunnel connection rule remain in
force. After Android grant revocation, verified original-owner cleanup can use
`transport_forward_cleanup_operation` and
`close_transport_forward_cleanup_operation`. These restricted receipts omit
the original request, endpoint and arbitrary error payload; cleanup authority
does not authorize a fresh Open. Preserve pending cleanup and original identity
across retry or account/Provider changes.

## Live read-only folders

Live-folder browsing is separate from replicated Hyperdrive files, managed folder
sync and one-time Send. `Client::folder_exports()` returns validated
`live_folder_catalog::FolderCatalogEntry` values containing the exact resource
record and export descriptor. The Provider filters this catalog by the registered
app and its current resource read access. It is discovery only: a descriptor does
not approve a local path, confer a filesystem capability, or guarantee permission
for a later session. There is no resource-metadata fallback. Android's local
integration policy does not admit these new operations by default.

The Linux desktop host retains an explicitly reviewed local root and the original
Provider owner. The first mounted mode supports one active read-only folder per
device. Its reviewed audience uses existing resource grants; Start adds no grant.
Requests use `centeral.live-folder.v1` over an ordinary authenticated reliable
session. Retain the exact account, Provider registration, peer, resource key and
public key, export ID/revision, session and request sequence. The host rechecks
authority before admitting output after local I/O. Bytes committed before a
revocation cannot be recalled.

`live_folder_request::FolderRequester` correlates typed list/stat/range and copy
results with that original context. Handles are opaque and scoped to the original
export/session; they are not ambient paths. Copy completion reports the observed
source version, exact byte count, EOF and cumulative SHA-256. It is not snapshot
isolation. A requester must finish and join its destination worker before treating
the local copy as committed. A source completion or local session Close alone does
not establish destination commit or a remote worker join.

Acknowledge only results the caller has actually consumed; retire only the settled
acknowledged prefix. Keep unknown outcomes and original cleanup receipts rather
than reusing IDs or reopening automatically. Stop closes admission and retains
original I/O and sender work until their actual settlement. Reapproval uses the
same export's checked higher revision only after the original owner closes.

`CLQ1` requests and `CLF1` results are bounded frames; chunks use a binary header
and raw bytes. The existing outer session envelope still has JSON encoding cost.
Current chunk/range bounds are implementation limits, not measured throughput or
user file-size promises. Desktop same-OS-user trust and Android Binder/grant
boundaries remain unchanged; this SDK contract does not claim a complete Android
live-folder workflow.

### New-file upload chunk support

`Client::folder_upload_offers()` keeps the original 8KiB offer ceiling and wire
request. New callers can explicitly use
`folder_upload_offers_with_chunk_limit(STREAM_CHUNK_BYTES)` for a 32KiB ceiling.
The Provider filters unsupported offers; it never rewrites an approval. Bind the
exact returned profile to the original session and confirm live Capabilities
before capturing a source or sending Begin. An old Provider ignores the optional
query field and returns its original profiles. Never infer 32KiB support from the
query or retry a failed/uncertain Open with another profile.

`UploadProfile::streaming()` and missing persisted `max_chunk_bytes` retain 8KiB.
Fresh owners can explicitly review `streaming_with_chunk_bytes(STREAM_CHUNK_BYTES)`.
New-profile journals keep that exact profile; old journals retain canonical bytes.
Each chunk ACK still follows durable payload and journal storage. File/aggregate
limits, no-overwrite semantics and original-owner cleanup are unchanged.

Android's **Shared folders > Add file** caller now selects an authenticated offer
with `folder_upload_offers_with_large_chunks()` before Open. It matches the exact
account/device, resource identity, export and revision, retains the selected
profile and ceiling in its original operation journals, and binds that profile
to Open metadata and `UploadRequester::adopt_for`. Live Capabilities must agree
before capture or Begin. StreamV2 permits up to 64MiB per file only within the
host's explicit approval; LegacyV1 retains 16MiB files and 8KiB chunks. Legacy
selection is possible before Open when supported, never as fallback after a
query error or failed/uncertain Open. Optional discovery metadata does not opt
older callers into a larger profile, and the registered transport remains
`centeral.live-folder.upload.v1`.

Android captures through bounded input buffers into a retained private disk
stage, checking actual bytes, EOF and SHA-256 rather than trusting source size
metadata. Its binary JNI chunk entry checks array length against the immutable
negotiated ceiling before copying (at most 65,503 bytes); the JSON control limit
is unchanged. Unknown outcomes retain the original task/session for result and
cleanup reconciliation, without automatic chunk replay. Joining the sender alone
does not retire its source descriptor or cleanup debt. The shared 64MiB receiving
quota, eight retained operations, no-overwrite rule and durable per-chunk ACKs
remain unchanged. Android SAF hosting stays read-only; separate Send is unchanged.
This bounded Add-file support does not establish arbitrary-size support, measured
throughput or native runtime acceptance.

**Raw Rust request migration:** the alpha `Request::ListFolderUploadOffers` unit
variant is now `Request::ListFolderUploadOffers { supported_max_chunk_bytes: None,
include_large_chunks: None }`.
Match it with `{ .. }` when support is irrelevant. Existing compiled clients and
the existing `Client` method keep their wire behavior; raw enum source callers
must update when recompiling. Direct `UploadLimits` Rust struct literals also
need `max_chunk_bytes: 8192`, or limits obtained from the selected profile's
constructor. The absent serialized field still means 8192 and is omitted again
on serialization. No app protocol registration change is required.

## Events and notifications

Use a second IPC connection for a blocking event loop so the main client
remains available for writes:

```rust
# use centeral_sdk::Client;
# async fn events(centeral: &Client) -> centeral_sdk::Result<()> {
let events = centeral.event_client().await?;
let mut sequence = 0;
loop {
    for event in events
        .wait_events(sequence, 100, std::time::Duration::from_secs(30))
        .await?
    {
        sequence = event.sequence;
        // Decode event.event using your application's protocols.
    }
#   break;
}
# Ok(())
# }
```

`Client::notify` sends a real native desktop notification through Centeral.
On Linux/BSD, macOS, and Windows this is backed by `notify-rust`.

On Android, installed applications send the same serialized alpha requests to
`content://com.smallthingz.centeral.ipc`. The caller must declare and obtain the
user-granted dangerous permission `com.smallthingz.centeral.permission.USE_PROVIDER`
before calling the provider. This admits calls, not unrestricted account, group
or linked-device administration. Centeral binds the app ID to the verified Binder
package and its local grant to that package's UID, signing identity and account.
The user separately approves resource read/write/share access and the scopes for
registration, discovery, managed-folder requests, connection use, service
publication and administration. Remote ACLs remain in force. Use the account and
Provider generation from `get_identity` with `request_for_owner` for bound work;
handle missing or revoked grants explicitly. Basic identity/current-device
discovery and verified cleanup of already-owned operations do not grant new work.

Applications can request user-approved Centeral-managed folder attachments with
`request_managed_folder_sync`; descriptor metadata alone starts no work. See the
[application sync guide](../../docs/application-sync.md) for the supported bundle,
durable request lifecycle, Android grants and the separate desktop OS-user trust
boundary.
