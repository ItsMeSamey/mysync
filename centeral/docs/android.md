# Android

The Android client is a native Jetpack Compose application backed by the same
Rust provider, account format, HyperDHT transport, and serialized
`centeral-sdk` protocol as the desktop application. JNI is intentionally a thin
transport layer; Android applications can send any current alpha `Request`
through `RustBridge.nativeRequest` without waiting for a Kotlin-specific API.

## Requirements

- Android Studio with Android SDK 37.2 and NDK 29.0.14206865 installed
- JDK 17 through 26 (the app still targets Java 17 bytecode)
- Gradle 9.7.1 or newer
- Rust target for the ABI being built (`aarch64-linux-android` by default;
  `x86_64-linux-android` when selecting x86_64)
- cargo-ndk: `cargo install cargo-ndk`

Set `ANDROID_HOME`; the build pins and selects NDK 29.0.14206865 automatically.
Then build the default ARM64 APK:

```bash
cd android
gradle :app:assembleDebug -PcenteralAndroidAbi=arm64-v8a
```

Use `-PcenteralAndroidAbi=x86_64` for an x86_64 APK. The matching variant's
`preDebugBuild` or `preReleaseBuild` task invokes `cargo-ndk`, clears stale JNI
outputs, and packages only the selected ABI under `app/src/main/jniLibs`. The
`build-debug.py android --arch ...` entry point sets the same property.

The UI follows Android light/dark mode and Material You dynamic system colors on
Android 12 and newer. QR codes always render black on white so scanners do not
receive an inverted payload in dark mode.

Device invites contain the account public ID plus a short-lived, single-use
code—not the recovery key. A joining phone uses a fresh device-specific Ed25519
identity to contact the inviting account through HyperDHT. Only a device that
created the still-valid invite returns the account seed, and it does so over the
encrypted peeroxide stream. A public account ID by itself can only create a
pending connection request; the receiving device must accept it.

Android backup and device-transfer rules exclude every app-private data domain.
Account credentials, transport identities, encrypted registries, and provider
state must move between devices only through Centeral's explicit pairing flow;
they are never copied by Android backup or restore.

Recovery-key entry and export temporarily block screenshots and screen capture.
Copying an exported key is available only on Android 10 and newer, marks the
clipboard content as sensitive, and attempts to clear it after one minute without
overwriting a newer clipboard entry. Older Android releases keep the key out of the system
clipboard because background applications can read it.

Pairing capabilities receive the same screen-capture protection: manual/QR join,
the camera scanner preview, and generated invite QR/code display all use
`FLAG_SECURE` while the capability can be observed.

## SDK interoperability

Installed Android apps call the exported `content://com.smallthingz.centeral.ipc`
provider with method `request`. Its bundle contains `app_id` and serialized
`request`; the result contains serialized `response`. Client applications must
declare `com.smallthingz.centeral.permission.USE_PROVIDER` and request that
dangerous permission at runtime; provider calls are unavailable until the user
grants it. The grant covers Centeral's local control plane, including account,
group, and linked-device operations, so clients should request it only when the
user enables Centeral integration. Centeral also requires the app ID to exactly
match the Android caller package, preventing namespace impersonation. Native
Rust apps can depend directly on `centeral-sdk`; it is checked for
`aarch64-linux-android` during development. This provider and the Serde request
schema are alpha APIs and may break without negotiation.
