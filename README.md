# CenteralSSH (alpha)

First-party code is licensed under the [GNU General Public License, version 3
only](LICENSE) (`GPL-3.0-only`). See [NOTICE](NOTICE). Imported code and assets
retain their own licenses and copyright notices.

CenteralSSH exposes a device's system shell to Centeral-authenticated devices.
It redirects the shell process's standard input, output, and error streams over
a single-use Centeral TCP forward. There is no SSH daemon, username, password,
or additional login prompt.

## Desktop app and CLI

Start Centeral and sign in, then open the desktop app with `cargo run`. Choose
**Expose Shell** to publish this device's managed shell. Select a remote shell
to review its identity, then choose **Open terminal** to launch this binary's
`connect` command in the platform terminal.

The same executable is a complete CLI:

```bash
centeralssh hosts
centeralssh expose --name "Workstation"
centeralssh serve
centeralssh connect <host-id-or-name>
centeralssh services
centeralssh owner
centeralssh confirm-owner <service-id> --account-id <account-id> --device-id <device-id>
centeralssh remove <service-id>
```

`expose` creates a service and serves it in the foreground. `serve` republishes
saved services and serves them until Ctrl-C. `connect` attaches the current
terminal directly to the remote shell streams. Saved services retain their
account and device owner. For a legacy service whose owner cannot be verified,
review `services` and `owner`, then use `confirm-owner` with the full displayed
IDs; confirmation preserves its settings and does not itself publish it.

The alpha transports command streams rather than a pseudo-terminal. Terminal
job control, remote interrupt signals, remote window sizing, and full-screen
terminal applications are unavailable. Android fits its local terminal display
to the screen, but does not negotiate a remote terminal size.

## Android

Build and install the debug app after installing Centeral on the same device:

```bash
cd android
./gradlew testDebugUnitTest assembleDebug lintDebug
adb install -r app/build/outputs/apk/debug/app-debug.apk
```

Open Centeral and sign in, then open CenteralSSH and allow its Centeral access
permission. Discovery and shell exposure wait until access is granted. If access
was denied, tap **Grant access** to retry or use **App settings** to enable it,
then return and tap **Retry**. If Centeral is unavailable, install and open it
before tapping **Retry**.

Tap **Expose** to publish Android's `/system/bin/sh`. Review a discovered device
and tap **Connect** to open its shell in the embedded xterm.js terminal. Centeral-linked devices need
no username or password.

The APK uses 16 KB-compatible native dependencies and is packaged with 16 KB
alignment. Verify a build with the Android SDK's current `zipalign`:

```bash
zipalign -c -P 16 -v 4 app/build/outputs/apk/debug/app-debug.apk
```

## Debug builds

```bash
python3 build-debug.py linux
python3 build-debug.py windows
python3 build-debug.py macos
python3 build-debug.py android
```

Use `--arch x86_64` or `--arch aarch64` for desktop and Android builds. Android
defaults to ARM64 and packages only the selected ABI. Android builds require
the pinned NDK 29.0.14206865 and `cargo-ndk` as well as Java, the Android SDK,
and the selected Rust target; the helper verifies the packaged host JNI library.

The macOS target produces a debug executable. On macOS it uses the configured
Rust/Xcode toolchain. Cross-compiling from another host requires an Apple SDK
and target-specific compiler/linker wrappers; `python3 build-debug.py --help`
describes the required environment variables.

## Security model

- Shell listeners and Centeral forwards bind only to loopback.
- Centeral authenticates linked devices and enforces selected group grants.
- Each discovered connection uses a single-use Centeral forward.
- Anyone authorized for a published shell can execute commands as the app's or
  desktop user's OS account; expose it only to devices and groups you trust.

This is an alpha schema: APIs and stored configuration can change without a
version-negotiation or migration promise.

Connections to another account retain the selected host's account and device
identities. Update Centeral on both devices together with CenteralSSH: older
Providers do not support the required account-scoped, managed session protocol,
and the client will not retry against an arbitrary device of the account. Linked devices on your own
account continue to use the existing own-device target.
