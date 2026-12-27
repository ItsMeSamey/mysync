# Centeral account

Build with Android SDK 37, JDK 21, Gradle 9.7.1 and the sibling UI project at `../../../ui`. Supply the ARM64 Android executables from one provider build.

```sh
gradle --offline :app:assembleRelease :app:assembleDebug -PunsignedDebug -Phelpers=/absolute/path/to/android
```

Release is unsigned. The validation command also leaves debug unsigned. Omit `-PunsignedDebug` for the usual debug key.

| Build | Centeral | MyPass | MySync |
|---|---|---|---|
| Release | `com.smallthingz.centeral` | `dev.mypass` | `dev.itsmesamey.mysync` |
| Debug | `com.smallthingz.centeral.syncqa` | `dev.mypass.syncqa` | `dev.itsmesamey.mysync.syncqa` |

Each pair needs matching signatures. The provider uses the Centeral application ID followed by `.passwords`. Its signature permission ends in `.permission.SYNC`. Identity lookup is read-only. The duplex stream carries the bridge frames, one bounded encrypted reply and a one-byte local commit result. Peer delivery is asynchronous.

The helper directory contains `centeral-provider`, `centeral-account`, `centeral-passwords` and `centeral-folders`. Packaging renames them for extraction to the app's read-only native library directory. All account files stay in private app storage.

Sync starts automatically after setup, when opening a configured account, after updates and after reboot. An explicit pause survives all four. Allow local network access when prompted. For pairing, tap **Invite device** on the existing device and **Join account** on the other one. Check the name and approve the matching request. Use the Settings gear to change **Automatic sync**, rename this device and manage permissions. Centeral runs a connected-device foreground service while linked.

## MyPass unlock session

The password provider accepts `call("unlockedSession", null, null)` from the signed MyPass app with its own verified UID. A running provider returns a copy of a 32-byte random nonce in the `nonce` byte array only on a secure, unlocked and interactive device. No available session returns null. The nonce stays in memory and changes across screen-off and service restarts. Discard the returned bytes after use.

## App subscriptions

Register an exported broadcast receiver for `com.smallthingz.centeral.SYNC_REQUESTED` and require `com.smallthingz.centeral.permission.SYNC` on both the receiver and the app. Use the same signing certificate. Check the shared sender UID and package before processing. The generic notification has no payload. Password changes go only to MyPass.

## Linked device notifications

With sync running, tap a linked device and **Notify device**, or **Settings** then **Notify all devices**. To show these alerts on Android, open **Settings** and tap **Notifications** on the receiving device. Delivery needs a live connection. Send success means the local provider accepted the send, with no receipt from the remote UI.

The foreground service owns one watcher. It dispatches only fixed topics. MyPass gets a signature-protected explicit broadcast when the encrypted snapshot on another active device changes. It carries no extras. The receiver checks the package, signing identity and shared sender UID. A locked vault can mark a pending change without unlocking.

| Helper | Effect |
|---|---|
| `centeral-passwords --notify ACCOUNT DEVICE` | Send one empty event to a linked device. Use `all` instead of DEVICE to contact all other active devices. Prints sent and eligible counts. Exit 0 means at least one eligible device and all sends accepted. |
| `centeral-passwords --watch` | Print `sync` for a linked-device hint or `passwords` for a changed remote snapshot. The provider must already be running. |

## Check a linked drive

On the phone, run `dumpsys activity provider com.smallthingz.centeral/.Folders check-start` from an authorized Android shell. The provider must be running. For three minutes, paired devices can access a single 4 KiB test file in Centeral's cache. The check grants no access to personal folders.

On the mounted peer, read `Transfer check/roundtrip.txt` and expect `CM-read-check`. Replace the contents with `DC-write-test` without a newline. Run `dumpsys activity provider com.smallthingz.centeral/.Folders check-finish` on the phone. It checks the file locally, reports `verified` on success and removes the share.
