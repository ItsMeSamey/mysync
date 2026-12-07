# Android

The Android client uses Kotlin-UI native Views, with Reverb appearance and
interaction patterns. It is backed by the same
Rust provider, account format, HyperDHT transport, and serialized
`centeral-sdk` protocol as the desktop application. Centeral uses its internal
JNI bridge for built-in features. Installed apps send serialized requests
through the exported [ContentProvider](#sdk-interoperability) under their
reviewed package and resource permissions.

## Requirements

- Android 9+ (API 28) device
- Android SDK platform 37.2, Build Tools 37.0.0, and NDK 29.0.14206865
- JDK 17 through 26, or JDK 27 with Gradle 9.8 or newer (the app targets Java 17 bytecode)
- Gradle 9.7.1 or newer for Main and Sync
- Rust target for the ABI being built (`aarch64-linux-android` by default;
  `x86_64-linux-android` when selecting x86_64)
- cargo-ndk: `cargo install cargo-ndk --version 4.1.2 --locked`

With Android SDK Command-line Tools on `PATH`, set `ANDROID_HOME` to your SDK
directory and install the required packages after reviewing the licenses.

```bash
sdkmanager --licenses
sdkmanager "platforms;android-37.2" "build-tools;37.0.0" "ndk;29.0.14206865"
rustup target add aarch64-linux-android
```

Main uses the Sync feature from the sibling checkout and builds it with the
installed Gradle. For standalone Android builds of the companion checkouts,
restore their omitted wrapper JARs from the Main repository root.

```bash
python3 scripts/prepare-source.py wrappers
```

The setup verifies the pinned launcher against the pinned SHA-256 and writes
the ignored `android/gradle/wrapper/gradle-wrapper.jar` in each checkout. The companion
Sync wrapper properties select Gradle 9.7.1 and verify its distribution hash.
The SSH companion retains its existing wrapper. Use JDK 21 for Main and Sync
builds and for Main's Robolectric tests.

Build the ARM64 APKs for Main with the installed Gradle.

```bash
cd android
gradle --no-daemon --max-workers=1 :app:assembleDebug :app:assembleRelease -PcenteralAndroidAbi=arm64-v8a
```

Use `-PcenteralAndroidAbi=x86_64` for an x86_64 APK. Debug, QA and release
stage their selected host bridge and its notices through one ABI-specific task.
A fresh build qualifies the staged cargo-ndk output before atomically replacing
only `app/build/generated/rustJni/<variant>/<abi>/libcenteral_android_bridge.so`.
Alternatively, supply `-PcenteralRustJni<Debug|Qa|Release>ReuseReceipt=<receipt>`
to qualify that exact retained file without compiling. JNI packaging consumes a
separate byte-verified copy, never a writable alias of that file. The task does
not scan its siblings. The layout fixture does not use this producer.
`build-debug.py android --arch ...` sets the same ABI property.

Use Java 21 for the current Robolectric UI tests. Set `JAVA_HOME` for the test
invocation.

```bash
cd android
JAVA_HOME=/path/to/jdk-21 gradle :app:testDebugUnitTest
```

The UI uses Kotlin-UI's Reverb palette, typography, controls and modal behavior.
System, Light and Dark appearance choices rebind retained views. QR codes always
render black on white so scanners do not receive an inverted payload in dark
mode. Validate palette changes, drafts, selection, scroll position and restored
routes against the target Android configuration; source checks alone do not
establish runtime parity.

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
grants it. This permission admits calls, not unrestricted control-plane access.
Centeral requires the app ID to match the Binder calling package and binds local
grants to its verified package, UID, signing identity and account. Users separately
approve resource read/write/share access, connection use, service publication,
managed-folder requests and account/group/device administration. Existing remote
ACLs still apply. Request the Android permission when the user enables integration,
then direct them to Centeral's app-access review for the operations they need.
Basic identity/current-device discovery and narrowly verified owned-operation
cleanup do not authorize new work or data reads. Native
Rust apps can depend directly on `centeral-sdk`; it is checked for
`aarch64-linux-android` during development. This provider and the Serde request
schema are alpha APIs and may break without negotiation.

Use `request` with `get_identity` to obtain the current public account ID and
`provider_generation`, then send account-bound work through `request_for_owner`
with both values. Reject a changed owner instead of replaying a write. Revoking
local app access does not stop separately approved Centeral-managed folders;
manage those attachments through Centeral's App folders controls. The Android
permission remains required even for external cleanup calls. See
[application sync](application-sync.md#android-and-desktop-integration-boundaries)
for resource scopes, folder approval and cleanup behavior.

## Native UI source and notices

The selected `:native-ui` inventory records upstream sources and local adaptations.
Retain its component-specific licenses and compare the complete notice inventory
with each final consuming APK, including embedded Sync when present:

```sh
python3 scripts/check_kotlin_ui.py
python3 -m unittest discover -s scripts -p test_kotlin_ui_notices.py
python3 scripts/check_kotlin_ui.py --archive path/to/app.apk
```

These checks do not establish installation, signed-update compatibility or UI
behavior. Standalone Sync requires its own selected source and APK checks.
