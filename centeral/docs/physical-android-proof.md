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

Use a fresh, test-owned Centeral installation and keep its host fixture for
later passes. The harness never uninstalls, clears storage, logs out, restores a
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

## Build receipt and invocation

Run every command from the Centeral repository. Select the desired toolchain
and JDK through the calling environment; the helper changes no global settings.
ADB and Python may be on PATH or specified using repository-relative paths.

Set these variables once for the owned fixture, preserving the owner token
across passes:

```sh
export CENTERAL_ANDROID_TEST_OWNED=I_OWN_THIS_FRESH_TEST_INSTALL
export CENTERAL_ANDROID_SERIAL=MZONCYTO5DW8Y9S8
export CENTERAL_ANDROID_OWNER="<persistent-random-32-lowercase-hex-token>"
export CENTERAL_ANDROID_FIXTURE=.tmp/quality-20261006/android-fixture
export CENTERAL_ANDROID_EVIDENCE=.tmp/quality-20261006/android-pass-1
export CENTERAL_ANDROID_APK=android/app/build/outputs/apk/debug/app-debug.apk
export CENTERAL_ANDROID_BUILD_RECEIPT=.tmp/quality-20261006/android-build.json
```

After all source changes settle, wrap the actual Android build. For example,
with the selected Gradle on PATH:

```sh
python3 scripts/android-proof.py record-build -- gradle -p android :app:assembleDebug --no-daemon
```

A receipt is written only after that command succeeds, source fingerprints
remain equal before/after, and the resulting APK is hashed. The runtime gate
rechecks current source and compares the installed base APK's SHA-256 with this
artifact. Install that exact APK through the owning device lane before running
the test. The helper itself never installs anything.

```sh
cargo test -p centeral --no-default-features --test live_android_pairing live_physical_android_device_pairs_with_host -- --ignored --exact --nocapture --test-threads=1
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

- Cargo's successful exit and test completion summary, retained by the runner.
- `CENTERAL_ANDROID_PROOF_COMPLETE` for the selected evidence directory.
- `runtime-complete.json`, with exact bidirectional payload matches.
- Per-cycle closure/reconnection and exchange records.
- `source-guard.json` proving current source, build receipt and installed APK
  still match at the end.

The private directory also records device metadata, request correlation IDs,
response lengths/digests, and source/APK fingerprints. It does not publish
pairing capabilities or raw account credentials. A timeout, missing completion,
stale source, or build/APK mismatch is incomplete/failed evidence, never a pass.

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
archives and selected extracted evidence, including that binary. Keep those
files available through the entire runtime pass. A release APK cannot satisfy
this debug-interface proof.


