# CenteralSync

First-party code is licensed under the [GNU General Public License, version 3
only](LICENSE) (`GPL-3.0-only`). See [NOTICE](NOTICE). Third-party dependencies
retain their own licenses and copyright notices.

## Debug builds

```bash
python3 build-debug.py linux
python3 build-debug.py windows
python3 build-debug.py macos
python3 build-debug.py android
```

On Windows, use `py -3 build-debug.py windows` with the standard Python
launcher.

Use `--arch x86_64` or `--arch aarch64` for desktop builds. The script checks
the Rust target, cross-linker, Java, and Android SDK before it starts compiling.

The macOS target produces a debug executable. On macOS it uses the configured
Rust/Xcode toolchain. Cross-compiling from another host requires an Apple SDK
and target-specific compiler/linker wrappers; `python3 build-debug.py --help`
describes the required environment variables.

Alpha two-way folder synchronization for [Centeral](../centeral). A sync space
can stay private to every device on your account or be granted to one or more
Centeral groups. Group Admins and Members can change its contents; Spectators
receive read-only updates through Centeral's ACLs.

This is intentionally an alpha application and protocol consumer. Configuration
and manifest formats may change without migration or a version bump.

## Platform validation

Desktop build targets are Linux, Windows and macOS on x86-64 and ARM64.
Native Linux x86-64 workflows have been checked on the recorded artifacts;
Linux ARM64, native Windows and both macOS architectures remain unqualified.
Historical Windows GNU cross-builds do not establish MSVC or native runtime
behavior, and Windows ARM64 builds require an unavailable Windows host.
Android uses a universal APK without native libraries, requires Android 9+,
and has bounded JVM and API 36 phone evidence. See
[Platform readiness](../centeral/docs/platform-readiness.md) for remaining checks. Intended target
support is not a production-readiness claim.

## Implemented capabilities

- Desktop UI using Iced, system light/dark mode and system accent color
- Android 9+ client using Kotlin-UI native Views, Reverb appearance, Storage Access Framework,
  and periodic WorkManager synchronization
- sync-space discovery on another linked device
- explicit group sharing while every linked device receives implicit access
- three-way reconciliation against the last applied state, with independent
  append-only metadata records for each path
- propagated deletions, deterministic conflict resolution, SHA-256 verification,
  portable-path validation, and downloads staged before replacement
- immediate desktop sync after Centeral resource events, plus local scan fallback

Centeral must be running and signed in. On Android, install the current Centeral
APK first; CenteralSync talks to its exported, caller-authenticated content
provider and does not create another account or P2P connection.

Upgrade CenteralSync on every participating device for the per-path metadata
format. Existing `manifest` values and path-addressed file chunks remain readable;
new changes are published to the `sync/<id>/entries` append-only resource. Each
record contains a `path` and an `entry`. Records merge independently by timestamp,
origin, content hash, deletion state, size, chunk count, and object key, so a
concurrent change to another file cannot replace this file's metadata. Deleted
entries remain as tombstones. New content uses immutable
`.centeralsync/objects/<content_hash>-<chunk_size>/<index>` keys, with 32 KiB
chunks. Prior objects are retained for older snapshots; automatic garbage
collection is not implemented.

Desktop downloads and propagated deletions retain prior local files in
`.centeralsync-preserved-<id>/` directories beside their original locations.
The sync result reports these copies, and **Open folder** lets you review them
with hidden files enabled. Existing editor handles keep writing to the retained
inode, and a concurrently recreated destination is preserved. Review and remove
unneeded copies manually; the app never automatically deletes them. A filesystem
that cannot perform safe hard-link publication reports an error before replacement.
The `.centeralsync` name and `.centeralsync-*` prefix are reserved for sync
storage and recovery and are excluded from synchronization.

Use the current Centeral provider on every device. Legacy manifest reads use
`kv_get_snapshot_range` with a pinned SHA-256 identity and bounded responses, then
verify the complete snapshot before reconciliation. Android also requires
`file_get_range` to read legacy file chunks in 32 KiB Binder responses. A missing
operation or unavailable document tree is reported as an error and leaves known
contents intact. Local configuration and synchronization operations are
serialized; interrupted SAF replacements retain a backup and recovery record.

Android replacements and propagated deletions retain originals beside their old
locations as `.centeralsync-backup-<UUID>` documents. Interrupted incoming files
may also be retained as `.centeralsync-recovery-<UUID>`. The app shows the retained
count and paths. Inspect or copy those documents through the selected folder's
document provider before explicitly deleting an unneeded copy. Retained originals
and recovery documents are never automatically deleted, including documents
changed through an editor handle after they were renamed.

## Desktop

Use Rust 1.91 or newer for the shared Centeral SDK.

On Linux, folder selection uses the desktop session's XDG Desktop Portal.
Install a portal backend that provides file selection, such as the GTK, GNOME
or KDE backend. The locked file-dialog implementation tries `zenity` from
`PATH` if it cannot start the portal request. Desktop packages must provide a
working chooser; copying the executable alone does not install one. Run the
app in a graphical desktop session with its session bus available.

```bash
cargo run --bin centeralsync
```

You can open Sync and edit or cancel a local folder draft while Centeral is
unavailable. For connected folder operations, start Centeral under the same OS
user. Choose **Add folder**, optionally select groups, and choose a local folder.
Leaving all groups unchecked keeps the sync space on your own linked devices.

## Android

Requirements: Android SDK 37.2, build tools 37.0.0, JDK 21 recommended,
Gradle 9.7.1, and an Android 9+ (API 28) device. Keep the sibling `centeral`
checkout: it supplies the pinned Kotlin-UI source at `android/native-ui`.
Standalone and embedded Sync share the native controls and theme resources.
The UI migration and final platform verification remain in progress; see
`../centeral/docs/kotlin-ui-migration.md`.

```bash
cd android
./gradlew assembleDebug
```

The APK is written beneath `android/app/build/outputs/apk/debug/`. Install and
open the current Centeral APK, then sign in. In CenteralSync, tap **Grant access**
and approve Android's Centeral permission prompt before discovery or sync. If
access was denied, use **Grant access** again or **App settings** to enable it,
then return to CenteralSync; access is rechecked on return and with **Retry**.
Use **Open Centeral** when that action is shown to open the installed app.

Centeral also reviews this app's access to the current account. Open **Apps →
Review permissions** for CenteralSync. Folder creation and discovery use
**Create/manage this app's resources**, **See this app's resources**,
**Request managed folder sync**, and **Manage groups and membership**. The last
capability includes group discovery. These are separate from Android's system
permission and the document-tree picker.

After choosing a folder, review that folder under **Resource access** in the
same screen. Enable **Read contents**. **Send and receive** and **Send only**
also require **Change or delete contents**, including for an empty folder;
**Receive only** needs read access. The folder controls apply to its contents
and its sync records together. Sharing with a group is a separate choice.
Save the review, then return to CenteralSync and use **Refresh and sync**.

At startup, discovery runs after access is granted; automatic sync starts only
if discovery succeeds. If Centeral is unavailable, open it and sign in, then use
**Retry discovery and sync**. **Sync now** runs an immediate pass for a saved
space when access is available. Android's folder picker grants persistent access
to the selected document tree. Background sync is scheduled at Android's minimum
periodic interval after Centeral access is available.

## Validation

```bash
cargo test --workspace --all-targets
cargo clippy --workspace --all-targets --all-features -- -D warnings
cd android
./gradlew :app:testDebugUnitTest :app:assembleDebug
```
