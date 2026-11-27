# CenteralSync source checkpoint

This branch preserves standalone and embedded Sync source changes and small
regression tests. The checkpoint supports review and continuation.
Release and production qualification remain open.

Clone Main from `android-kotlin-ui-20261127-main` in
[SmallThingz/centeral](https://github.com/SmallThingz/centeral). Read Main's
`HANDOFF.md` for setup and `handoff-sources.json` for the exact Sync and SSH
commits and trees to check out with that Main revision. Keep the sibling
directory names `centeral`, `centeralssh` and `centeralsync`. Use the
published source checkpoints and the pinned source preparation steps in
Main's handoff.

First-party Sync code is licensed under GPL-3.0-only. See [LICENSE](LICENSE)
and [NOTICE](NOTICE). Imported components retain their own licenses and
attribution. See the [distribution instructions](distribution/README.md) for
APK notices and standalone Linux packaging. Main's migration status records the
verified Linux distribution and native local-folder persistence check on the
unchanged desktop sources at Sync `9a2b62c`.

The Kotlin-UI port targets Android 9+ (API 28). This checkpoint separates an
unavailable optional group catalog from mandatory account and folder discovery.
Local folder selection stays available only after mandatory discovery succeeds;
the group warning remains visible. A draft with selected unavailable groups
must clear them before choosing a local folder. Existing access checks remain
unchanged.

Sync7 passed all 59 selected ordinary UI cases, including both new regressions,
with no failures, errors or skips and unchanged sources. Main's affected
dashboard and managed-folder UI checks passed all 50 cases on the same feature
sources. Its first attempt stopped before tests because the notice step lacked
Cargo on PATH; the corrected command passed. These JVM results do not establish
that the physical standalone startup blocker is fixed.

The prior Sync `9a2b62c` Debug/Release APKs passed identity, API 28/37, alignment,
all 34 exact Kotlin-UI notice files and 49 runtime dependency notices, with no
native libraries. The fresh physical profile still had disabled Add controls
on that baseline after normal setup. New Debug/Release builds, package checks
and physical folder save/cold-reopen qualification for this UI fix are pending.
Use Main's migration status for the full platform evidence. Windows native
execution and macOS build/runtime remain unavailable and unverified.

Build outputs, generated data/logs and dependency caches stay outside Git.
Main's handoff gives the pinned download and checksum for the omitted Gradle
wrapper JAR. CI remains disabled.

This branch began from a parentless source snapshot. The original local base
was `7cefe507202f827b2f1e1043b70476360d473b7c`. The original local main
branch and working tree were preserved.
