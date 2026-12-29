# MySync for Linux

The Qt account manager uses SmallThingz/ui at the revision in shared-ui.pin.
Build with the pinned workspace dependencies and the shared UI checkout in ../ui.

```sh
cargo build --locked --release --no-default-features --features desktop-owned-data --bin mysync
make -C desktop-native -f account.mk
```

Install the single Rust executable at /usr/bin/mysync and the Qt shared library at /usr/lib/mysync/libmysync-ui.so (non-executable). After setup, MySync starts the provider and notification services automatically. Use Settings to change the appearance, view your account ID or pause sync. A pause survives app restarts and sign-in until you select Resume sync. Create an account or join with a five-minute invite. The inviting device must approve the request. Refresh to see new requests. Select a linked device to remove it.

Desktop apps use the versioned shared native client library in the separate
`smallthingz.mysync-client` package. The installed dispatcher is not an
application-to-application CLI. Each consumer must retain its actual account,
generation, resource and operation-receipt semantics against the typed API;
the generic client alone does not imply specialized consumer readiness.

## Wake handlers

Install the provider and wake user units with the runtime package. They invoke mysync provider and mysync wake directly. Enable `centeral-wake.service` before starting the provider. For on-demand app handlers register a user systemd path unit with `PathChanged=%t/centeral/sync` and a matching oneshot service. MyPass watches `%t/centeral/passwords-changed` only while open. Locked vaults wait for unlock.

The native account window uses a normal Qt toolbar, resizable native device
roster, context actions, and a compact progress indicator. Settings and pairing
stay in the same window. The account manager deliberately uses flat palette
surfaces rather than the shared Android-inspired texture. Launching again in
the same graphical login activates the existing window (forwarding the genuine
Wayland activation token when provided), without starting a second account owner or modifying account state. The
provider remains an independent service. Account operations execute on an
owned Qt worker through the launcher’s private in-process callback; the
original cancellation pipe and runtime retire before that request is released.

Apps shows the account's registered apps. Removing an app deletes its exact
registration and synced resources. Local files stay on disk. The underlying account actor retains the existing inventory semantics;
`registrations` includes apps with no saved resources.

`account_owner_fixture.rs` is a test-only native SDK/provider fixture linked
against the qualified release library. Run it only inside a private XDG
namespace with the owned standalone test fixture; it verifies the account-scoped
registry path and authentic metadata, including unavailable/wrong owner cases.

## Native deployment

Use the v9 artifact-bound API proof receipt in scripts/package-native-linux.py to create the single
`smallthingz.centeral` app package and qualify it together with the separate client ABI package. The app owns the only executable
and the unchanged provider/wake unit names, Qt library, launcher and icon. Do not
install one output while still depending on old executable paths.

Only provider, wake and GUI/startup are installed dispatcher roles. Previous
account/control-sync/folders/resource-exchange/ui-host invocations are
rejected in the normal product. The standalone source harnesses are not
installed executable aliases and do not qualify consumer operation through
the shared runtime library.

Do not deploy the app or separately versioned client package until
actual direct-ABI consumer and provider generation qualification is complete.
A matching package dependency alone does not prove that a previously running
daemon has been retired. Preserve current operations and active account/vault
state; never force a lock or service restart.

The exact non-test Qt DSO owner regression is `tests/fixtures/mysync_qt_owner_probe.cpp`.
Build it separately with Qt Widgets/Network and `-ldl`, then pass the actual
`libmysync-ui.so` inside a private offscreen HOME/XDG/network namespace. It
uses the production `mysync_ui_main_v2` entry, observes a fixture roster,
clicks actual Refresh and closes while the request is pending. The worker
must receive the original pipe cancellation and retire before window exit.
The fixture is never part of the installed package.
