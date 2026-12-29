# MySync for Linux

The Qt account manager uses SmallThingz/ui at the revision in shared-ui.pin.
Build with the pinned workspace dependencies and the shared UI checkout in ../ui.

```sh
cargo build --locked --release --no-default-features --features desktop-provider-owner --bin centeral-provider --bin centeral-account --bin centeral-passwords --bin centeral-folders
make -C desktop-native -f account.mk
```

Keep centeral-account next to mysync. After setup, MySync starts the provider and notification services automatically. Use Settings to change the appearance, view your account ID or pause sync. A pause survives app restarts and sign-in until you select Resume sync. Create an account or join with a five-minute invite. The inviting device must approve the request. Refresh to see new requests. Select a linked device to remove it.

MyPass calls centeral-passwords next to its own executable. It checks the account and publishes only encrypted login history in an account-only key-value resource. Each linked device owns one key. The provider replicates data in the background. Opted-in vaults sync on unlock, edits and MySync changes. A successful local write does not confirm remote receipt.

## Wake handlers

Install `packaging/linux/centeral-wake` as `/usr/lib/centeral/wake` and install the provider and wake user units. Enable `centeral-wake.service` before starting the provider. For on-demand app handlers register a user systemd path unit with `PathChanged=%t/centeral/sync` and a matching oneshot service. MyPass watches `%t/centeral/passwords-changed` only while open. Locked vaults wait for unlock.

The native account window uses a normal Qt toolbar, resizable native device
roster, context actions, and a compact progress indicator. Settings and pairing
stay in the same window. The account manager deliberately uses flat palette
surfaces rather than the shared Android-inspired texture. Launching again in
the same graphical login activates the existing window (forwarding the genuine
Wayland activation token when provided), without starting a second account
helper or modifying account state. The provider remains an independent service.

Apps shows the account's registered apps. Removing an app deletes its exact
registration and synced resources. Local files stay on disk. The helper keeps
the existing `apps` inventory contract for other clients. The Qt and terminal
clients use `registrations` to include apps with no saved resources.

`account_owner_fixture.rs` is a test-only native SDK/provider fixture linked
against the qualified release library. Run it only inside a private XDG
namespace with the actual account helper; it verifies the account-scoped
registry path and authentic metadata, including unavailable/wrong owner cases.
