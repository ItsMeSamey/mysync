use centeral_core::acl::{AccessControl, Capability, Grant, Resource};
use centeral_core::kv::{KvOp, KvStore, Revision};
use centeral_core::{AccountStore, Result};

fn main() -> Result<()> {
    let path = std::env::temp_dir().join("centeral-provider-example-account.json");
    let account = AccountStore::new(path);
    let owner = if account.exists() {
        account.load()?
    } else {
        account.create()?
    };
    let member = centeral_core::Identity::generate();
    let resource = Resource::Kv("example.calendar".into());

    let mut acl = AccessControl::default();
    acl.register(resource.clone(), owner.public_key())?;
    acl.apply(
        Grant::issue(
            &owner,
            member.public_key(),
            resource.clone(),
            [Capability::Read],
            0,
            None,
        )?,
        1,
    )?;

    let mut kv = KvStore::default();
    kv.apply(KvOp::put(
        "event/1",
        br#"{"title":"P2P lunch"}"#.to_vec(),
        Revision {
            counter: 1,
            writer: owner.public_key(),
        },
    )?);
    println!(
        "account={} member_can_read={} entries={}",
        owner.public_key_hex(),
        acl.check(&member.public_key(), &resource, Capability::Read, 1),
        kv.live_entries().count()
    );
    Ok(())
}
