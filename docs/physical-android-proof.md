# Physical Android connection proof

The ignored `live_physical_android_device_pairs_with_host` test runs the real
Rust provider on desktop and the installed Rust/JNI provider on a physical
Android device. It pairs a fresh synthetic account, verifies device identities,
replicates exact 2 MiB varied-byte files in both directions, closes the owned
desktop's encrypted peer stream, waits for automatic reconnection, and repeats
with new payloads. Two recovery cycles are the default.

This is provider/transport evidence. It does not exercise Compose/Iced gestures,
SSH terminal interaction, SAF folder selection, radio handover, or performance
budgets. Timings are observations, not benchmarks. The 2 MiB payload respects
the provider's 3 MiB local binary limit and 16 MiB serialized SDK frame limit.

## Ownership and preservation

Use a fresh, test-owned default-package Centeral debug installation in Android
user 0 and keep its host fixture for later passes. This harness supports only
user 0: package lookup, private-file access and Activity launches explicitly
select that user. It never switches, starts or queries other users. The harness
never uninstalls, clears storage, logs out, restores a
seed onto Android, grants permissions, or changes network/device settings.

Initial adoption requires an empty app-private files directory. It writes a
test-owner marker, then bootstraps and requires an unauthenticated state.
Subsequent runs require the same owner marker, host fixture and account public
ID. Any unknown files, owner, or account cause refusal. Failed runs preserve
state for diagnosis; they never automatically reset or repurpose it.

The persistent host fixture contains a synthetic account seed in a private
file. Keep `.tmp` out of commits and published artifacts. Do not point this test
at a personal account. One advisory lock per explicit serial prevents concurrent
runs of this harness; the shared physical device must also be reserved with any
other testing lanes.

The argument order follows AOSP's parsers:
[`pm path --user 0 PACKAGE`](https://android.googlesource.com/platform/frameworks/base/+/refs/heads/main/services/core/java/com/android/server/pm/PackageManagerShellCommand.java),
[`run-as PACKAGE --user 0 COMMAND`](https://android.googlesource.com/platform/system/core/+/master/run-as/run-as.cpp), and
[`am start --user 0 ...`](https://android.googlesource.com/platform/frameworks/base/+/refs/heads/main/services/core/java/com/android/server/am/ActivityManagerShellCommand.java).

## Build receipt and invocation

Run every command from the Centeral repository. Select the desired toolchain
and JDK through the calling environment; the helper changes no global settings.
ADB and Python may be on PATH or specified using repository-relative paths.

Set these variables once for the owned fixture, preserving the owner token
across passes:

```sh
export CENTERAL_ANDROID_TEST_OWNED=I_OWN_THIS_FRESH_TEST_INSTALL
export CENTERAL_ANDROID_SERIAL="<explicit-authorized-device-serial>"
export CENTERAL_ANDROID_OWNER="<persistent-random-32-lowercase-hex-token>"
export CENTERAL_ANDROID_FIXTURE=.tmp/quality-20261006/android-fixture
export CENTERAL_ANDROID_EVIDENCE=.tmp/quality-20261006/android-pass-1
export CENTERAL_ANDROID_APK=android/app/build/outputs/apk/debug/app-debug.apk
export CENTERAL_ANDROID_BUILD_RECEIPT=.tmp/quality-20261006/android-build.json
export CENTERAL_ANDROID_TEST_EXECUTABLE=.tmp/physical-proof/artifacts/live_android_pairing
export CENTERAL_ANDROID_TEST_BUILD_RECEIPT=.tmp/physical-proof/test-build.json
```

After all source changes settle, wrap the actual Android build. For example,
with the selected Gradle on PATH:

```sh
python3 scripts/android-proof.py record-build -- gradle -p android :app:assembleDebug --no-daemon
```

A receipt is written only after that command succeeds, source fingerprints
remain equal before/after, and the resulting APK is hashed. The fingerprint
includes the current tracked and untracked source and Git HEAD of all three
sibling repositories: `centeral`, `centeralsync` and `centeralssh`. This covers
the included Sync Android feature and sibling Rust sources; missing repositories
and source symlinks are rejected. Generated/ignored files are excluded.
The flat Main fingerprint fields remain available, with the full map in
`source_repositories`. Older receipts without that map are stale and must be
recreated by a real successful build (or authenticated hosted import).

Both runtime guards recheck all three source fingerprints and compare the
installed user-0 base APK's SHA-256 with this artifact. Install that exact APK
through the owning device lane before running the test; do not launch it before
the harness establishes its fresh-install marker. The helper never installs.

For a cloud build transferred to a physical host, copy the current three source
working trees and their Git metadata into a fresh sibling layout, including all
dirty and untracked source changes. Copy the original receipt and APK under
repository-relative paths. Do not regenerate a receipt around a no-op command
to label an existing artifact.

Record the host test separately, wrapping the entire actual Cargo build and
staging command. For example, with a build-owner-supplied runner:

```sh
python3 scripts/android-proof.py record-test-build -- \
  python3 .tmp/physical-proof/build-and-stage.py
```

That runner must execute this Cargo command successfully, then select the sole
`compiler-artifact` executable for the `live_android_pairing` test from its JSON
output and copy it to `CENTERAL_ANDROID_TEST_EXECUTABLE` (mode `0700`):

```sh
cargo test --locked -p centeral --no-default-features --test live_android_pairing \
  --features physical-android-proof --no-run --message-format=json
```

The integration target requires `physical-android-proof`. This opt-in feature
exposes only Centeral's qualification shutdown wrappers and retains original
network-task/connection-child join results. It is absent from normal app and
Android bridge feature selections, adds no dependencies, and does not change
the imported Peeroxide API. Hosted builders compiling this target need the
same feature.

Cargo may use an external shared `CARGO_TARGET_DIR`; execution uses only the
staged copy under Main's `.tmp`. The staging destination must be absent before
`record-test-build` starts, so an old executable cannot satisfy a successful
no-op command. A failed build/stage or any change to the three source trees
produces no new receipt. After an unsuccessful attempt, preserve diagnostics
and remove only that attempt's known staged artifact before retrying.

The separate test receipt records the executable's relative path, SHA-256 and
the same three-repository fingerprint as the APK receipt. Both runtime guards
require these sources to match current source and hash the executable identified
by Rust's `current_exe()`. The Rust test supplies
`CENTERAL_ANDROID_RUNNING_TEST_EXECUTABLE` itself; do not set it as a substitute
for running the recorded binary. A missing/stale test receipt, alternate running
path, symlink or changed binary fails before ADB access. The final guard also
requires the test receipt to equal the one captured at preflight.

Copy both build receipts and the staged executable to the physical host,
preserving their repository-relative paths. Run the staged test directly:

```sh
.tmp/physical-proof/artifacts/live_android_pairing \
  live_physical_android_device_pairs_with_host --ignored --exact --nocapture --test-threads=1
```

Use a fresh evidence directory for every run while retaining the fixture and
owner token. Set `CENTERAL_ANDROID_RECOVERY_CYCLES` to 1–5 if needed.
`CENTERAL_ADB` and `CENTERAL_PYTHON` override executable lookup.
The helper requires the correlated debug command interface
(`request_id`, atomic result envelope, `request_file=quality-request.json`).
Requests and results use `run-as`; no root access is needed. Multi-MiB request
JSON is streamed to that private file instead of placed into shell arguments.

## Acceptance evidence

Require all of:

- Successful actual builds and the staged test's successful exit/completion
  summary, retained by the runner.
- `CENTERAL_ANDROID_PROOF_COMPLETE` for the selected evidence directory.
- `runtime-complete.json`, with exact bidirectional payload matches.
- Per-cycle closure/reconnection and exchange records.
- Actual host provider retirement through `ServiceRuntime::shutdown()` before
  the final guard and completion marker. A retirement timeout fails the test.
- Ordinary network destruction while the Provider still consumes events, then
  exclusive ownership and successful joins of the original Swarm tasks and
  connection children. Require `provider_retired` and `network_tasks_joined`
  in `runtime-complete.json`; dropping or aborting a Swarm cannot satisfy this.
- `source-guard.json` proving current source, both build receipts, the running
  test executable and installed APK still match at the end.

The private directory also records device metadata, request correlation IDs,
response lengths/digests, and source/APK fingerprints. It does not publish
pairing capabilities or raw account credentials. A timeout, missing completion,
stale source, or build/APK mismatch is incomplete/failed evidence, never a pass.

The shutdown preparation waits for the original tasks to finish while the
Provider can release event capacity. Task readiness alone is not a successful
join receipt. After Provider retirement, `Arc::get_mut` requires exclusive
ownership (including no weak aliases), and the retained original join results
and child errors determine completion. Any unexpected owner, interrupted
destroy, timeout, panic or failed join prevents the completion marker. A failed
exclusivity check leaves the Arc intact; the harness never clears other owners
or replaces the network. Cancellation during a join retains its handle and any
previously cached result. Destruction during failed-test unwinding remains
unconfirmed cleanup, never passing evidence.

After changing this feature, harness, or its source, rebuild both artifacts
through their actual build receipt commands once all source changes settle.
Even when an APK does not enable this feature, an older source fingerprint
cannot qualify the final source tree.

The real loopback regression fills a peer's event-admission window, verifies
ordinary destroy cannot bypass the pending connection child, cancels/retries
only the readiness waiter, drains exact accepted frames and final disconnect,
and requires both original peers to join:

```sh
cargo test --locked -j 1 -p centeral --no-default-features \
  --features physical-android-proof --lib \
  net::transport_tests::qualification_shutdown_waits_for_real_connection_child_backpressure \
  -- --exact --test-threads=1
```

The no-device safety regressions can run independently:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 scripts/test_android_proof.py
```

## Importing hosted build evidence

A Linux-hosted build can supply both the Android APK and the compiled physical
test. Retain the original GitHub artifact ZIPs and safely extract their inner
tarballs into separate project-relative .tmp directories. Both artifacts must
come from the same successful runtime workflow attempt and exact snapshot.

Set CENTERAL_ANDROID_APK to the extracted provider debug APK, for example:

```sh
export CENTERAL_ANDROID_APK=.tmp/quality-20261006/hosted/android/build/evidence/android/artifacts/centeral/debug/app-debug.apk
python3 scripts/android-proof.py import-hosted \
  .tmp/quality-20261006/hosted/android \
  .tmp/quality-20261006/hosted/linux \
  .tmp/quality-20261006/hosted/android-artifact.zip \
  .tmp/quality-20261006/hosted/linux-artifact.zip
```

The importer requires authenticated gh access. It checks the exact successful
GitHub run/attempt/commit, fetches that commit's source manifest, authenticates
each original ZIP against GitHub's SHA-256 digest, compares selected extracted
members against the archive, and verifies the APK and test executable against
successful build and hard-cgroup receipts. It compares the snapshot's app
source bytes against the current three sibling repositories and rejects extra
or missing provider source inventory. It preserves the actual remote build
origin separately from the local repository HEAD; importing never claims that
a local build happened.

After the owning device lane installs that exact APK, execute the imported
binary directly from the Centeral repository with the fixture variables above:

```sh
.tmp/quality-20261006/hosted/linux/build/evidence/linux/artifacts/live_android_pairing \
  live_physical_android_device_pairs_with_host --ignored --exact --nocapture --test-threads=1
```

The imported receipt records physical_test_executable and
physical_test_sha256. Its preflight and final gates also recheck the original
archives and selected extracted evidence, including that binary, and require
the actual running executable to match that authenticated path/hash. Hosted
imports use their authenticated test evidence instead of a local test-build
receipt; the separate local build step is not required for this path. Keep those
files available through the entire runtime pass. A release APK cannot satisfy
this debug-interface proof.


