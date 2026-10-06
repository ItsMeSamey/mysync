# CenteralSSH (alpha)

CenteralSSH exposes a device's system shell to Centeral-authenticated devices.
It redirects the shell process's standard input, output, and error streams over
a single-use Centeral TCP forward. There is no SSH daemon, username, password,
or additional login prompt.

## Desktop app and CLI

Start Centeral and sign in, then open the desktop app with `cargo run`. Choose
**Expose Shell** to publish this device's managed shell. Selecting a remote
shell launches this binary's `connect` command in the platform terminal.

The same executable is a complete CLI:

```bash
centeralssh hosts
centeralssh expose --name "Workstation"
centeralssh serve
centeralssh connect <host-id-or-name>
centeralssh services
centeralssh remove <service-id>
```

`expose` creates a service and serves it in the foreground. `serve` republishes
saved services and serves them until Ctrl-C. `connect` attaches the current
terminal directly to the remote shell streams.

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

Tap **Expose** to publish Android's `/system/bin/sh`. Tap a discovered device to
open its shell in the embedded xterm.js terminal. Centeral-linked devices need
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
python3 build-debug.py android
```

Use `--arch x86_64` or `--arch aarch64` for desktop builds. The script checks
the Rust target, cross-linker, Java, and Android SDK before compiling.

## Security model

- Shell listeners and Centeral forwards bind only to loopback.
- Centeral authenticates linked devices and enforces selected group grants.
- Each discovered connection uses a single-use Centeral forward.
- Anyone authorized for a published shell can execute commands as the app's or
  desktop user's OS account; expose it only to devices and groups you trust.

This is an alpha schema: APIs and stored configuration can change without a
version-negotiation or migration promise.
