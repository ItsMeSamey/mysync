# Add application settings and file sync to Centeral

Use Centeral for device/account connections, replicated resources and explicit sharing. Your application owns its settings schema and local files. It can advertise its own sync points without embedding SSH or remote-desktop clients in Centeral; separate clients can use sessions or authorized tunnels.

## Pick the right primitive

| Need | Current API | Application responsibility |
| --- | --- | --- |
| Extension settings/configuration | `ResourceKind::KeyValue`; `kv_put`, `kv_get`, `kv_delete` | Schema validation, migrations and choosing independently editable keys |
| Account-private application secrets | `seal_app_data`, `open_app_data` with an account-only KeyValue resource | Store only sealed output; bind reads and writes to the same app and resource |
| Persistent shared file data | Hyperdrive/BlobStore; `file_put`, `file_get`, `file_list`, `file_delete` | Local file access, watching, reconciliation and conflict recovery |
| Discoverable folder/configuration sync point | `SyncPointDescriptor` metadata | Register every associated resource; implement the consumer/attachment behavior |
| Folder sync managed by Centeral | `request_managed_folder_sync` with an existing supported folder bundle | Persist the request identity and intent; let the user choose the local folder and direction in Centeral |
| Send a file once | `file_transfer` protocol over explicitly accepted sessions | Recipient consent, destination selection, streaming and durable completion |

A one-time transfer creates neither a sync attachment nor a resource grant. A folder descriptor alone does not start synchronization. Applications can explicitly request Centeral-managed synchronization of supported bundles in their own namespace; the user must approve a local attachment. Arbitrary descriptors and configuration resources are not automatically mounted as folders.

## Ask Centeral to manage an application folder

The public `managed_sync` API supports the existing CenteralSync version-one folder format: three resources named `sync/<set_id>/files` (Hyperdrive), `sync/<set_id>/manifest` (KeyValue), and `sync/<set_id>/entries` (AppendOnlyLog), with the required matching folder metadata. `ManagedFolderDescriptor::CenteralSyncV1` describes that format; `SyncPointV1` additionally requires the same version-one Folder descriptor on all three records. Other schemas are rejected. Configuration descriptors continue to use the KeyValue API below.

1. Pin the Provider with `pin_provider_generation()` and verify `identity()` against the intended account before provisioning. Register or discover the existing bundle in your application's namespace and retain all three complete `ResourceRecord` values. Do not rewrite metadata or recreate resources to make them fit. Stop and join your application's own reconciliation for the folder before handing its local writer ownership to Centeral.
2. Persist a stable `ManagedSyncOperationId` namespace, increasing sequence and complete `ManagedSyncIntent` before calling `request_managed_folder_sync`. The intent contains the expected account, descriptor, exact bundle and suggested display name; it conveys neither a local path nor permission to attach it.
3. The user reviews the request in Centeral's App folders controls and chooses a local folder and Send/receive, Send only or Receive only. This local approval is separate from remote resource sharing. On Android, Centeral must obtain its own ordinary SAF access; the requesting app's URI grant is not borrowed. Once approved, Centeral's scheduler owns the work and does not require the requesting application to remain open. The Centeral runtime and valid local/resource access are still required.
4. Query `managed_folder_sync(operation_id)` or `managed_folder_syncs()` for the actual status. Recover an uncertain response with the original operation and intent; do not generate a new namespace or request to hide uncertainty. These receipts belong to the original local Provider/account, not every device on that account.
5. To cancel, use `cancel_managed_folder_sync(operation_id, expected_revision)` with the current receipt. `Stopping` and `Pausing` mean work has not yet finished draining; neither is a successful stop. Retire only a durably acknowledged terminal prefix with `retire_managed_folder_sync_through`. The external API cannot approve its own request or choose a local folder.

Keep caller-managed engines and Centeral-managed attachments separate; do not run both against the same local tree. A changed bundle, account or authority can require review instead of silently continuing. Cancelling a managed attachment does not delete local files or revoke existing remote group grants.

### Create and rediscover a Folder sync point

For a new folder, generate 16 random bytes once, encode them as **32 lowercase hexadecimal digits**, and persist that `set_id` with the folder in your app. Use a separate display name such as `Bookmarks`. On each of the three registrations above, set the string metadata `centeralsync.set_id` to that ID and `centeralsync.alpha` to `"true"`. If you set `centeralsync.name`, use the descriptor’s exact display name. Build one `SyncPointDescriptor` with that ID, name, `Folder`, schema version `1` and all three `ResourceKey`s under `client.app_id()`. Call `attach_to_registration` on each registration before `register_resource`. An existing ID returns its existing record and preserves its metadata. The [executable caller example in the integration test](../src/app/features/managed_caller_exit_tests.rs) shows these calls and persists the original intent before dispatch.

To reopen an advertised folder, use the saved set ID and your app’s pinned client. This read-only lookup verifies the entire returned bundle, including each resource’s kind, public key format, metadata and matching descriptor. Missing or inconsistent records produce an error without creating resources.

```rust
use centeral_sdk::{Client, managed_sync::{ManagedFolderDescriptor, ManagedSyncIntent},
    sync_point::SyncPointDescriptor};

async fn rediscover_folder(client: &Client, account: &str, set_id: &str)
    -> Result<ManagedSyncIntent, Box<dyn std::error::Error>>
{
    if client.identity().await?.0 != account { return Err("account changed".into()); }
    let ids = ["files", "manifest", "entries"].map(|part| format!("sync/{set_id}/{part}"));
    let bundle: Vec<_> = client.list_resources().await?.into_iter()
        .filter(|r| r.key.app_id == client.app_id() && ids.contains(&r.key.resource_id))
        .collect();
    let files = bundle.iter().find(|r| r.key.resource_id == ids[0]).ok_or("missing files resource")?;
    let descriptor = SyncPointDescriptor::from_resource(files)?.ok_or("missing folder descriptor")?;
    let intent = ManagedSyncIntent {
        expected_account: account.to_owned(), suggested_name: descriptor.display_name.clone(),
        descriptor: ManagedFolderDescriptor::SyncPointV1(descriptor), expected_bundle: bundle,
    };
    intent.validate_for(client.app_id())?;
    Ok(intent)
}
```

Use the returned intent for a new review request as described above. If a submission already has a saved operation ID and intent, recover with that exact pair. `managed_folder_syncs()` lists your app’s retained request receipts on this Provider. A registered folder can exist before it has a receipt.

## Example: settings for one browser extension

[extension_settings.rs](../crates/centeral-sdk/examples/extension_settings.rs) is an executable SDK example. It does not inspect a browser profile. It writes one supplied JSON setting, reads its current value, and optionally asks for confirmation before sharing that resource with an existing group.

From the Centeral workspace, use a dedicated example app ID and your **public account ID**, not a recovery key:

```sh
cargo run -p centeral-sdk --example extension_settings -- \
  com.example.centeral.settings-demo PUBLIC_ACCOUNT_ID \
  example-extension appearance.theme '"system"'
```

`PUBLIC_ACCOUNT_ID` must be replaced with the 64-hex account ID shown in Centeral. Appending a group ID opens the example's sharing review. The example owns the supplied app registration, so do not use an unrelated application's ID. Running it performs real registration and a setting write. Omitting the group adds no new grant; existing grants still apply. Writing the setting and adding a group grant are separate operations: a declined or failed share does not undo the write.

The implementation uses only current SDK APIs:

1. `Client::connect(...).await?.pin_provider_generation().await?`, then `identity()` checked against the expected account before changes. A pinned client fails when that Provider generation goes away; reconnect and re-establish the account context rather than following a replacement silently.
2. One KeyValue resource per independently shared extension, for example `extension/example-extension/settings`.
3. A `SyncPointDescriptor` with `kind: Configuration`, `schema_version: 1` and the full `(app_id, resource_id)` key. Attach it using `attach_to_registration`, then call `register_resource`.
4. Check `SyncPointDescriptor::from_resource` on the returned record. Re-registering an existing ID does not replace its metadata; do not treat registration as schema migration.
5. Check `resource_access(resource_id, public_key)` for current local-account rights, then write separate setting keys such as `appearance.theme` and `toolbar.position`. The Provider reauthorizes operations; this lookup is not a lease or a write compare-and-set. Serialize your own resource lifecycle with ongoing writes.

Do not store all extension settings as one JSON blob if they should merge independently. Share a separate resource when two extensions need different audiences; a key prefix inside one shared resource is not an ACL boundary.

## Merge behavior

KeyValue is an eventually consistent per-key last-writer-wins map. Revisions compare a counter and writer identity, so peers that receive the same valid operations converge deterministically. Concurrent changes to different keys survive independently. Competing changes to the same key choose one revision; this is not wall-clock "latest user action," a multi-key transaction, or a guarantee that every conflicting intent survives.

Validate incoming values against your schema before applying them to the browser. Use an explicit application migration strategy for incompatible schemas. Deletion uses `kv_delete`; absence is distinct from a stored JSON `null`. Observe Provider events through a separate `event_client`/`wait_events` connection and reread the affected values. Initial reads and reconnection reconciliation remain necessary.

## Share with people deliberately

Own linked devices are implicitly authorized. Sharing with another account uses a group. Spectator means **Read only**, Member means **Read & write**, and Admin additionally manages that group. Each role applies to every resource in the group, including resources added later. Grants combine: a read-only role in one group cannot restrict a write grant from another.

The current account must be a group admin to change its resource grants. For reviewed sharing, fetch `group_access_snapshot(group_id)`, show the actual group members/roles and resource identities, then retain its opaque revision through confirmation. Submit `share_resources_if_current(group_id, revision, identities)` for one resource or the complete same-app bundle. A native CenteralSync folder needs its files, manifest and entries resources together. All identities and the group revision are checked before that bundle changes; a changed group/resource requires a fresh review, not an automatic retry.

`unshare_resources_if_current` removes the reviewed bundle from one group. It neither removes grants from other groups nor deletes copies already received. Missing-resource cleanup is a separate explicit legacy `unshare_resource` operation. The descriptor is presentation metadata, never an authorization token.

## Android and desktop integration boundaries

On desktop, local Provider admission uses the current OS-user trust boundary. The caller supplies `app_id`; it is not isolation between mutually untrusted processes under that same user.

On Android, an external application must obtain the dangerous `com.smallthingz.centeral.permission.USE_PROVIDER` permission, then call the exported `content://com.smallthingz.centeral.ipc` ContentProvider. Its `app_id` must exactly match the Binder calling package. Centeral also binds its local grant to the verified package, UID, signing identity and account. The Android permission admits calls; it does not itself authorize account, group or linked-device administration. The app's internal `RustBridge` is not the external integration surface.

The user reviews local app access in Centeral. Resource read, write (including deletion) and share grants name exact resource identities. Registration/discovery, managed-folder requests, connection use, service publication and account/group/device administration are separate scopes. Connection and publication rules constrain the supported targets, protocols, tunnel IDs and endpoints; they are not an arbitrary policy language. The typed Provider dispatcher enforces the approved scope as well as existing remote ACLs. New work without its required grant is rejected; basic identity/current-device discovery and narrowly verified cleanup of already-owned operations do not confer data access or new-work authority.

For a single sharing change, the user can approve the exact folder/configuration bundle, group snapshot revision and Share or Unshare action without granting group membership administration. The application uses `share_resources_if_current` or `unshare_resources_if_current` with precisely that full bundle and revision. A matching approval also permits reading that group's reviewed access snapshot, including members, roles and existing shared-resource keys. It does not permit listing unrelated groups, changing members/roles, or reading/writing resource contents. Existing remote group-admin checks still apply.

Saving this approval does not perform the sharing change. Any group revision change, including an effective share/unshare, expires its applicability. An already-satisfied no-op may succeed without a revision change; this approval is tied to the reviewed state, not consumed merely by a call. A review-required rejection needs fresh explicit user review; never fetch a replacement revision and retry automatically. Existing broad group-administration and resource-share grants remain effective until the user changes them; a one-change approval does not restrict those older grants. Old saved policies acquire no new sharing approval automatically.

Use the current serialized `Request`/`Response` schema through the Provider. For account/runtime-bound work, `request_for_owner` takes `expected_account` and `expected_provider_generation` in addition to `app_id` and the JSON `request`. First call `request` with `{"operation":"get_identity"}`. From that single successful response, retain `data.public_key` and the top-level `provider_generation`; require both to be present and match the intended account. Use them for `request_for_owner`, and reject a changed owner instead of replaying the write. See [Android interoperability](android.md#sdk-interoperability). Release and QA variants have different provider identities; use the intended installed variant's declared contract.

Caller-managed Android folder access needs that application's own SAF/local-storage authority; Centeral-managed folders need Centeral's own access. A network grant does not grant a filesystem URI permission. **Revoke app access** blocks future caller work but leaves separately approved Centeral-managed folders running until the user pauses or stops them through **Manage app folders**. Exact owned-operation cleanup remains available only while the dangerous permission and caller checks still pass; revoking the Android permission does not create an external cleanup bypass. Centeral retains its own management controls. **Remove saved integration data** drains Centeral-managed work before unregistering; it does not delete local folder contents or revoke the Android permission or desktop OS-user access.

An Android cleanup-only response uses `LocalIntegrationCleanup` (`local_integration_cleanup` on the wire), not the full managed-folder record. Handle it with `managed_folder_cleanup_operation` and `cancel_managed_folder_cleanup`, or parse that limited response in a Binder client; the full-record helpers above do not accept it. Keep the original account, Provider binding and operation ID. Cleanup receipts expose status needed to finish owned work, not folder metadata or authority to start another operation.

## Files are separate from settings

`file_list` returns names, sizes and hashes; it does not watch a local directory or resolve local edits. Folder engines must preserve conflicting file copies and handle changes in remote write authority. Send/receive direction is a local synchronization policy, not permission to bypass a remote ACL.

For one-time sending, use `file_transfer::TransferOffer`, `TransferFrame`, `TransferFrameDecoder` and `ReceiveJournal` with the authenticated peer from `Client::session_peer`. The receiver chooses the destination; the offer name is not a destination path. Flush staged bytes before persisting a checkpoint, and persist it before acknowledgment. The [file-transfer module](../crates/centeral-sdk/src/file_transfer.rs) and [storage adapter](../crates/centeral-sdk/src/file_transfer_storage.rs) define that separate lifecycle. Calling `file_put` on a shared resource is not a one-time Send operation.

These APIs are alpha. Build against the same SDK/Provider schema and handle rejection explicitly. This recipe makes no transport-route, throughput, VPN or latency guarantee.
