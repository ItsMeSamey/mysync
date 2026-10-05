# centeral-core

Reusable provider APIs for Centeral applications.

```rust
use centeral_core::acl::{AccessControl, Capability, Grant, Resource};
use centeral_core::kv::{KvOp, KvStore, Revision};
use centeral_core::{AccountStore, Result};

fn main() -> Result<()> {
    let account = AccountStore::new("./account.json");
    let owner = if account.exists() { account.load()? } else { account.create()? };

    let resource = Resource::Kv("app.calendar".into());
    let mut acl = AccessControl::default();
    acl.register(resource.clone(), owner.public_key())?;

    let mut calendar = KvStore::default();
    calendar.apply(KvOp::put(
        "event/1",
        br#"{"title":"Lunch"}"#.to_vec(),
        Revision { counter: 1, writer: owner.public_key() },
    )?);
    Ok(())
}
```

See the workspace [protocol documentation](../../docs/protocol.md) for the
JavaScript interoperability boundary.
