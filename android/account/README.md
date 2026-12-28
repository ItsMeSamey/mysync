# Centeral account

Build with Android SDK 37, JDK 21, Gradle 9.7.1 and the sibling UI project at `../../../ui`. Supply the ARM64 Android executables from one provider build.

```sh
gradle --offline :app:assembleRelease :app:assembleDebug -PunsignedDebug -Phelpers=/absolute/path/to/android
```

Release is unsigned. The validation command also leaves debug unsigned. Omit `-PunsignedDebug` for the usual debug key.

| Build | Centeral | MyPass |
|---|---|---|
| Release | `com.smallthingz.centeral` | `dev.mypass` |
| Debug | `com.smallthingz.centeral.syncqa` | `dev.mypass.syncqa` |

MyPass and Centeral need matching signatures. The provider uses the Centeral application ID followed by `.passwords`. Its signature permission ends in `.permission.SYNC`. Identity lookup is read-only. The duplex stream carries the bridge frames, one bounded encrypted reply and a one-byte local commit result. Peer delivery is asynchronous.

The helper directory contains `centeral-provider`, `centeral-account`, `centeral-passwords` and `centeral-folders`. Packaging renames them for extraction to the app's read-only native library directory. All account files stay in private app storage.

Sync starts automatically after setup, when opening a configured account, after updates and after reboot. An explicit pause survives all four. Allow local network access when prompted. For pairing, tap **Invite device** on the existing device and **Join account** on the other one. Check the name and approve the matching request. Use the Settings gear to change **Automatic sync**, rename this device and manage permissions. Centeral runs a connected-device foreground service while linked.

## Android folder clients

Any app with its own UID can request access. Launch `com.smallthingz.centeral.FolderAccess` for a result in the Centeral package. Set the boolean extra `manage` only when local share management is needed. Centeral shows the calling package, account prefix and scope. The result is `RESULT_OK` after approval, `RESULT_CANCELED` on dismissal or `RESULT_FIRST_USER` when the account or approval is unavailable.

Use `content://com.smallthingz.centeral.folders` for release and append `.folders` to the debug package for debug. An unapproved client gets a `SecurityException`. Approval is tied to the account, package, UID, install time and current signing certificates. Revoke it under **Settings → Folder access**. Revoking app access leaves existing shares and saved copies intact.

| Operation | Access |
|---|---|
| Call `identity` for the current `account` string | Linked devices |
| Open `/request` in `rw` mode for one request | Linked devices, subject to each share’s access level |
| Call `local` for the account and `items` JSON array | Management |
| Call `remove` with the share ID and `account` extra | Management |
| Start `com.smallthingz.centeral.ChooseFolder` for a result with `account` and `writable` extras | Management and explicit user selection |

Each socket carries one UTF-8 JSON request and one response, each prefixed with a four-byte big-endian byte count. Send `{"op":"roots"}` to discover linked devices. Use returned opaque IDs with `list`, `stat`, `read`, `create`, `rename`, `delete`, `write` or `truncate`. Reads return raw bytes. Other responses are JSON. An incomplete frame means the operation failed.

### Partition controls

Version code 5 accepts explicit `mount` and `unmount` requests on the same authorized folder socket. Pass only `op` and the full peer-scoped `id` from a partition directory. Listing a drive does not mount it. The optional `partition` object contains `device`, `filesystem`, `bytes`, `mounted` and `canUnmount`. Device names are for display only.

The host decides whether the operation is allowed. On `ok: true`, replace the old ID with the returned `id` and refresh the listing. On `ok: false`, show the supplied `error`. Never repeat a mount operation automatically after a transport failure.

### Trash

Version code 6 exposes one virtual **Trash** folder per linked device. Only entries with `trash: true` support moving to Trash. Send `trash` with the item ID, list the `trash` directory again, and use the new item ID for `restore` or permanent `delete`. Restoring requires the original parent directory and never replaces an existing file. A trashed folder is restored or permanently deleted as a unit.

Android stores these items in `.MyFM-Trash` on the original volume. Listings include locally trashed files on authorized writable whole-volume shares, subject to the same name exclusions. Each item carries `trashed: true`, `originalName` and a `trashedAt` timestamp in milliseconds. A daily Android job removes items at least 30 days old when the volume is available. Permanent deletion skips this recovery period.

## Shared storage on linked devices

Starting with version code 4, connecting a folder client enables automatic sharing for that account. Existing approved clients also qualify after an update. In Centeral, choose **Settings → All files access** and enable the Android permission. Current and future linked devices can read, create, edit and delete files on mounted writable storage, including root-level files and removable drives. Whole-volume shares include ordinary dotfiles. Android restrictions, link checks and secret-file exclusions still apply. Unavailable drives are skipped and retried on the next listing.

**Settings → Shared storage → Stop sharing** keeps a volume off across restarts. Version 3 did not retain removed shares, so earlier removals cannot be detected. Existing explicit volume grants retain their scope. A read-only Android external storage tree prevents automatic sharing of its volume. Explicit public-folder shares still use the public-folder filter.

Turning off All files access blocks volume access. Removing the last authorized app suspends automatic shares for that account. Separately selected folder grants remain independent. The local list marks automatic shares with `whole: true`.

With the same signing certificate, MyFM can also offer **Android (Root)** while its Root session is active. This uses the current Android user’s Android folder. File requests go through a fixed native helper. Ending the MyFM process or disabling Root stops that route.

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

## Keyboard events

Build 7 adds a wake channel for the selected dev.mykb keyboard. Set the keyboardSigner Gradle property to the lowercase SHA-256 digest of the intended keyboard signing certificate when the apps use separate certificates. Android enforces the KEYBOARD_EVENTS permission. The provider also checks the UID, package and selected input method.

The existing Central peer service waits for mykb.sync events. It broadcasts an explicit payload-free wake to the keyboard. Only linked, active devices on the same account can provide an offer. The keyboard can request a DC wake or open a single-use loopback forward for a fresh offer. It cannot specify a provider request, peer, port, tunnel or notification payload. A stopped or paused Central service cannot receive events.
