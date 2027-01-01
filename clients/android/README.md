# MySync Android client

Independent MIT Kotlin/AAR client for the installed Centeral own-resource IPC.
No native library, daemon, account token, network transport, or provider code is
bundled. Every consuming Android app uses the same small typed binding; the
installed provider determines its actual Binder/installation/signer/account
authority. The AAR only carries Kotlin/JVM bytecode and manifest declarations.
Android API 24+.

## Usage

Supply a trusted release certificate SHA-256 (lowerhex) from your product's
distribution/installer trust configuration. The client checks the actual
installed provider package, resolved authority, UID and current signing
certificate. Unknown/mismatching providers are unavailable, never trusted by
authority name alone.

```kotlin
val trust = ProviderTrust("com.smallthingz.centeral", trustedReleaseSha256)
// At each sync pass inspect the current account, local device and epoch:
MySyncClient.inspect(context, trust).completion.thenAccept { result ->
    if (result is Result.Ok) {
        // Persist only account and local after explicit owner binding.
        // Compare both against the persisted owner on subsequent opens.
        // Retain the full result.value only for this pass in memory.
    }
}
// Once that comparison or explicit initial binding succeeds, use this pass identity:
val client = MySyncClient(context, passIdentity, trust)
client.register("example", "Example").completion.thenAccept { result ->
    // Proceed with get/put/etc only with Result.Ok(Unit).
}
```

Each method returns a `Call<T>`: `completion` is asynchronous (continuations may run on the completion thread or the caller if already completed;
use thenAcceptAsync with your chosen executor for explicit dispatch), and
`cancel()` requests cancellation without blocking UI. Do not cancel the derived
completion stage instead of the Call. Deadlines include queue and IPC time;
default 5000 ms, range 1–60000 ms. One fresh rw descriptor per operation.
No automatic retries, especially after uncertain writes. Account or local device mismatch returns AccountChanged before handing over
any effecting request; changed provider generation with the same account/local
returns OwnerChanged. Stop the current sync pass on either result. Persist only
account/local, never epoch; require explicit rebind for a different account/local.
A new pass may inspect a new epoch after the app reconciles state. Do not silently
retry or re-open a request across epoch changes. Android ORE2 has no ORE1 fallback. Call ordering is not guaranteed for concurrently submitted requests;
chain dependent operations by their results.

For a verified cross-platform family call `describeResource(resource)` on this
same client before registering. Compare the returned family with the expected
application family. ODR1 discovery is read-only and works before registration.
A successful registration alone cannot prove family membership. Stop the pass
if discovery fails or returns a different family. Never cache descriptions.

register/delete/put return Ok(Unit) when applied. get returns Ok(ByteArray),
including an empty value, or Absent only when absent. seal/open return opaque
bytes; roster returns sorted active 64-character IDs, including local exactly
once. Rejected is an explicit rejection. Unavailable means request effect
boundary not crossed. Cancelled/TimedOut apply before that boundary. Unknown
means incomplete/invalid response or interruption after a request may have
reached the provider; reconcile state before a further write. All input limits
are validated locally; invalid input throws IllegalArgumentException. No
automatic half-close, replay, recapture, or identity-change retry.

## Optional wakes

Declare your own exported receiver in your application's manifest with
`android:permission="com.smallthingz.centeral.permission.SYNC"`, accepting the
action `com.smallthingz.centeral.RESOURCE_CHANGED`. After actual registration
applied, call `observe(resource, receiver.javaClass.name, true)` from your
app. The observer API queues best-effort interest only, not authorization,
persistence, or guaranteed delivery. Missing/changed resource is not created
or granted. Provider replacement, app update and account changes can retire the
interest; re-register on a later actual sync/open. False means not queued.
The observation call is separate from the socket identity probe and sends
the exact pass epoch; provider independently enforces current installation,
account and epoch at final admission. The epoch is also sent in every effect
confirmation and is not a credential. No extra Binder call is needed for it.

The receiver must check `trust.verifyWake(context, this, intent)` before
scheduling reconciliation. API34+ verifies system-disclosed sender UID and
package against pinned installation (missing sender information fails closed).
Older Android uses the receiver's required provider-owned signature permission
as framework sender check. Wake has no data extras; never derive identities,
credentials, commands, or data from an intent. Reconcile on app open regardless
of notification delivery.

## Build

With Android SDK 37.0, JDK 17+ and Gradle compatible with AGP 9.5.3
(qualified with Gradle 9.8.2 and JDK 21):
`gradle :testDebugUnitTest :assembleRelease :lintRelease`. The release AAR
requires the consuming app's compile SDK to be at least 37.0; the client
supports Android API 24 and later at runtime. In an existing Kotlin app,
consume the built artifact once with
`implementation(files("libs/mysync-android-client-release.aar"))`.
The app's normal Kotlin standard library remains its responsibility; the AAR
does not bundle a Kotlin runtime or duplicate native library. Tests are synthetic
and never contact an installed Centeral or real user data. Actual deployment
requires a provider version implementing this protocol; older installations
may return Unavailable. No APK or service is supplied here.

## Qualification status

The release AAR was assembled offline with Android SDK 37.0, AGP 9.5.3,
Gradle 9.8.2, and JDK 21. All 15 synthetic ORE2 Gradle JVM tests passed and release
lint reported no issues. A separate synthetic Kotlin
consumer compiled against this AAR and official Android SDK platform jar. The AAR contains
the client bytecode and its MIT license; no native libraries or service
implementation. These tests cover framing, response validation, bounds,
identity, roster and cancellation/effect state. They do not qualify actual
Android socket-descriptor behavior, provider availability, permissions or
broadcast delivery. Physical Android-provider qualification remains pending.
