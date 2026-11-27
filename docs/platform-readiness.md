# Platform readiness

Production readiness remains incomplete. Build targets describe intended support;
the evidence below describes what has actually been qualified. The source and
artifact checkpoint is in [HANDOFF.md](../HANDOFF.md). First-party licensing is
GPL-3.0-only; imported components retain their notices.

| Target | Qualified evidence | Remaining release validation |
| --- | --- | --- |
| Linux x86-64 | Earlier Main Desktop/TUI checks apply to their recorded source revisions. Sync round 18 produced a Release package; rounds 19–20 exercised that exact executable in private X11 sessions. | Broader current-artifact workflows and other desktop environments. The Sync package imports GLIBC 2.39; older distributions are unqualified. |
| Linux ARM64 | Declared by both launchers and Linux packagers. | Release builds, dependency compatibility and native UI/runtime for both apps; no qualified ARM64 artifact is recorded. An x86-64 Linux host cannot establish native ARM64 behavior. |
| Windows x86-64 | Historical GNU cross-build/static checks exist for both apps. | Current-source GNU and MSVC artifacts, installation and native UI/runtime. No Windows host is available. GNU cross-builds do not establish these results. |
| Windows ARM64 | Declared by both launchers. | Build, installation and native UI/runtime for both apps. The launchers require a Windows host for this target; none is available. |
| macOS x86-64 and ARM64 | Both are declared targets; no successful build/runtime qualification is recorded. | Both architectures’ builds, deliverable packaging and native UI/runtime. No Mac is available; cross-building additionally requires an Apple SDK and target compiler/linker setup. |
| Android Main ARM64, Android 9+ | Round 23 Debug/Release builds and APK checks passed, including JNI provenance/alignment and QA packaging; selected SDK 28/35 JVM checks passed. | Physical validation of the current APK. The installed Main APK is still round 14; older phone checks retain their original artifact identities. |
| Android Main x86-64, Android 9+ | Selectable build target. | APK/JNI packaging and native Android runtime/UI. ARM64 APKs and host JVM tests do not qualify this target. |
| Android standalone Sync, Android 9+ | Universal APK without native libraries. Round 23 Debug/Release builds, APK/QA packaging checks and selected SDK 28/35 JVM checks passed. Round 21 exercised the round-17 APK’s physical IME/Back/draft reset on API 36. | Physical validation of the current APK, recreation and additional supported API/device combinations. Universal packaging does not establish a device test matrix. |

The Android apps target API 37 and require API 28 or later. Round 23’s selected
JVM checks run on SDK 28 and 35; they are not native Android device execution.
Main’s macOS launcher sets Desktop 12.3 and TUI 11.0 deployment minima; Sync has
no matching declared floor. Main’s Windows package template declares Windows
10.0.19041.0, which has not been qualified through installation.

Only Linux desktop hosts and the separately coordinated Android phone are
available. Native Windows/macOS checks require external hosts; CPU-specific
build gaps remain open rather than being inferred from another architecture.
No iOS or Main 32-bit target is declared.

Authenticated GitHub Actions queries at the round-23 source checkpoint returned
zero runs for Main `dfee1c8327049d7e790cc47c3598171e80a503c9` and Sync
`58a02bf23b593f391ea3f7373050ab9e96d3a73c`. Both checked-in workflows expose
manual dispatch and disable their jobs with `if: false`; no additional platform
qualification is inferred from that configuration. The local round-23 matrix
has 18 standalone and six Main-hosted JVM passes across SDK 28/35. Its builds
and checks are tied to the recorded source inventory, before this documentation
and companion-pin update.
