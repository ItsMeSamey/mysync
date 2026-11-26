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
APK notices and standalone Linux packaging. The Linux notice source checks
passed. The final distribution ZIP and its runtime checks remain open.

The Kotlin-UI port targets Android 9+ (API 28). Main8 passed 148 of 162
ordinary JVM cases and Sync4 passed 54 of 55. Both exited 1 with no skips.
Sync5 reran the 19-case native UI class after a fixture correction: all 19
passed, exit 0, with no skips. The other 36 Sync cases passed in Sync4 on the
same production code. Debug and Release APK assembly passed, including Release
vital lint. Both APKs have the expected application ID, API 28 minimum and API
37 target, pass ZIP alignment, and contain the two exact first-party files and
all 34 Kotlin-UI notice/provenance files. Neither Sync APK contains native
libraries. Release remains an unsigned qualification artifact. Physical phone
checks and a complete indexed external runtime dependency notice collection
remain open. Use Main's migration status for the full platform evidence.

Build outputs, generated data/logs and dependency caches stay outside Git.
Main's handoff gives the pinned download and checksum for the omitted Gradle
wrapper JAR. CI remains disabled.

This branch began from a parentless source snapshot. The original local base
was `7cefe507202f827b2f1e1043b70476360d473b7c`. The original local main
branch and working tree were preserved.
