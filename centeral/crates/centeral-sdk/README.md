# centeral-sdk

`centeral-sdk` is the local control-plane API for building P2P applications.
Centeral owns the account, peer connections, storage feeds, group membership,
tunnels, and operating-system notifications. Applications define their own
data model and wire protocols.

There are no calendar-, chat-, SSH-, call-, or file-sharing-specific IPC
operations. Those products are composed from:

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

Applications can inspect the account's connected people and groups. A resource
owned by the calling app can be attached to a group:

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

Every app can inspect which devices belong to the account and route generic
messages, sessions, or tunnels to a particular device:

Own-device targets are implicitly authorized. ACL grants apply only to other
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
before calling the provider. This permission grants access to Centeral's local
control plane, including account, group, and linked-device operations. Android
then binds the app ID to the calling package so applications cannot impersonate
another namespace.
