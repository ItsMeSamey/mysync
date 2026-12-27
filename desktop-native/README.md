# Centeral for Linux

The Qt account manager uses SmallThingz/ui at the revision in shared-ui.pin.
Build with the pinned workspace dependencies and the shared UI checkout in ../ui.

```sh
cargo build --locked --release --no-default-features --features desktop-provider-owner --bin centeral-provider --bin centeral-account --bin centeral-passwords
make -C desktop-native -f account.mk
```

Keep centeral-account next to centeral-qt. The Start provider button launches /usr/bin/centeral-provider. Create an account or join with a five-minute invite. The inviting device must approve the request. Refresh to see new requests. Rename or revoke linked devices from the account window.

MyPass calls centeral-passwords next to its own executable. It checks the account and publishes only encrypted login history in an account-only key-value resource. Each linked device owns one key. The provider replicates data in the background. Sync again in MyPass after the other device publishes. A successful local write does not confirm remote receipt.

The dashboard has no social, connected apps, mail or file sections. The earlier status view is retained only for regression tests. Gallery and notes sync are out of scope.
