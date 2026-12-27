# Centeral account QA

Build with Android SDK 37, JDK 21 and Gradle 9.7.1. Use the same debug signing key for MyPass and Centeral. The shared UI project is at `../../../ui`. Supply the ARM64 Android executables from the same provider build.

```sh
gradle :app:assembleDebug -Phelpers=/absolute/path/to/android
```

The helper directory contains `centeral-provider`, `centeral-account` and `centeral-passwords`. Packaging renames them for extraction to the app's read-only native library directory. All account files stay in private app storage.

Open Centeral, create or join an account, and allow sync to start. Allow local network access when prompted. For pairing, tap **Invite device** on the existing device and **Join account** on the other one. Check the name and approve the matching request. Tap **Account details** to stop sync. Android limits foreground data sync time.

Only the signed `dev.mypass.syncqa` client may use the password provider. Its identity call is read-only. The duplex stream carries the bridge frames, one bounded encrypted reply and a one-byte local commit result. Peer delivery is asynchronous.
