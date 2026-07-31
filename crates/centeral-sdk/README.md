# centeral-sdk

Rust client API for applications that use the locally running Centeral desktop
app as their single storage, sharing, notification, and P2P control plane.

The client discovers Centeral automatically. Centeral writes a loopback
endpoint containing a random 256-bit authentication token to the current
user's runtime/config directory; client requests use a length-delimited,
versioned protocol over one persistent TCP connection.

```rust
use centeral_sdk::{Client, protocol::EntryKind};

# async fn example() -> centeral_sdk::Result<()> {
let centeral = Client::connect("com.example.calendar").await?;

// Registration is idempotent. A namespace has exactly one owning app.
let entry = centeral
    .register_entry("general.calendar", "Calendar", EntryKind::Kv)
    .await?;

centeral
    .kv_put("general.calendar", "event/42", br#"{"title":"Lunch"}"#.to_vec())
    .await?;
let event = centeral.kv_get("general.calendar", "event/42").await?;

assert_eq!(entry.owner_app, "com.example.calendar");
assert!(event.is_some());
# Ok(())
# }
```

File applications register `EntryKind::Files` and use `file_put`, `file_get`,
and `file_delete`. Those operations are backed by Centeral's Rust Hyperdrive
implementation. `EntryKind::Database` uses the same binary KV operation API
while identifying the entry as an application database.

Group creation, membership, and RO/RW share changes are available only through
the Centeral desktop UI. Applications can list the groups that affect their
entries but cannot silently broaden access.
