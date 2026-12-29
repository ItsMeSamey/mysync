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
// Only on initial explicit binding, capture/store the identity:
MySyncClient.inspect(context, trust).completion.thenAccept { result ->
    if (result is Result.Ok) {
        // Retain result.value (account and local) in your owner's secure storage.
    }
}
// On subsequent app opens receive that retained identity from your own storage:
val client = MySyncClient(context, retainedIdentity, trust)
client.register("example", "Example").completion.thenAccept { result ->
    // Proceed with get/put/etc only with Result.Ok(Unit).
}
```

Each method returns a `Call<T>`: `completion` is asynchronous (continuations may run on the completion thread or the caller if already completed;
use thenAcceptAsync with your chosen executor for explicit dispatch), and
`cancel()` requests cancellation without blocking UI. Do not cancel the derived
completion stage instead of the Call. Deadlines include queue and IPC time;
default 5000 ms, range 1–60000 ms. One fresh rw descriptor per operation.
No automatic retries, especially after uncertain writes. Account or local
identity mismatch returns IdentityChanged before handing over any effecting
request; do not silently replace a retained identity. Explicit rebind is an app
decision. Call ordering is not guaranteed for concurrently submitted requests;
chain dependent operations by their results.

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
The observation call is separate from the socket identity probe; provider
independently enforces current installation and account at the call boundary.

The receiver must check `trust.verifyWake(context, this, intent)` before
scheduling reconciliation. API34+ verifies system-disclosed sender UID and
package against pinned installation (missing sender information fails closed).
Older Android uses the receiver's required provider-owned signature permission
as framework sender check. Wake has no data extras; never derive identities,
credentials, commands, or data from an intent. Reconcile on app open regardless
of notification delivery.

## Build

With an installed compatible Android SDK 36, JDK 17+ and Gradle for AGP 9.5.3:
`gradle :testDebugUnitTest :assembleRelease`. The output AAR belongs in the
consuming app's normal Gradle dependency resolution process. Tests are synthetic
and never contact an installed Centeral or real user data. Actual deployment
requires a provider version implementing this protocol; older installations
may return Unavailable. No APK or service is supplied here.

## Qualification status

The complete Kotlin client and its 11 synthetic JVM tests compiled and passed
with Kotlin 2.5 and JDK 21 against a cached Android Gradle Plugin-generated
mockable Android API jar. Tests cover framing, response validation, bounds,
identity, roster and cancellation/effect state. They do not qualify actual
Android socket-descriptor behavior, provider availability, permissions, or
broadcast delivery. Gradle AAR assembly and physical Android-provider
qualification remain pending. No native binary or installed service is
included.
