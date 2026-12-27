# Centeral account

Build with Android SDK 37, JDK 21, Gradle 9.7.1 and the sibling UI project at `../../../ui`. Supply the ARM64 Android executables from one provider build.

```sh
gradle --offline :app:assembleRelease :app:assembleDebug -PunsignedDebug -Phelpers=/absolute/path/to/android
```

Release is unsigned. The validation command also leaves debug unsigned. Omit `-PunsignedDebug` for the usual debug key.

| Build | Centeral | Authorized MyPass client |
|---|---|---|
| Release | `com.smallthingz.centeral` | `dev.mypass` |
| Debug | `com.smallthingz.centeral.syncqa` | `dev.mypass.syncqa` |

Each pair needs matching signatures. The provider uses the Centeral application ID followed by `.passwords`. Its signature permission ends in `.permission.SYNC`. Identity lookup is read-only. The duplex stream carries the bridge frames, one bounded encrypted reply and a one-byte local commit result. Peer delivery is asynchronous.

The helper directory contains `centeral-provider`, `centeral-account` and `centeral-passwords`. Packaging renames them for extraction to the app's read-only native library directory. All account files stay in private app storage.

Create or join an account to start sync. Allow local network access when prompted. For pairing, tap **Invite device** on the existing device and **Join account** on the other one. Check the name and approve the matching request. Tap **Account details** to stop sync. Android limits foreground data sync time.

## Existing Android profiles

The account helper opens the original Android account, device identity and registry in place. It refuses setup when identities are incomplete, pairing is unfinished or both old and new accounts exist. An upgrade still requires the original signing identity and a test on an expendable installation.
