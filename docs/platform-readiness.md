# Platform readiness

Production readiness remains incomplete. Build targets describe intended support;
the evidence below describes what has actually been qualified. The source and
artifact checkpoint is in [HANDOFF.md](../HANDOFF.md). First-party licensing is
GPL-3.0-only; imported components retain their notices.

Round 26 publishes the Android Mode cancellation fix in Sync
`f2962b3d4fb1fbd78a7a671b77c9dca36bdc32f5`. Six selected standalone JVM cases passed on
SDK 28/35. Main ARM64 and universal Sync Debug/Release and QA checks passed on
the same source inventory. The exact six APK identities and the verified
242-entry R26 archive are recorded in [the current handoff](../HANDOFF.md#current-checkpoint-r26-publication-and-r2829-findings).
R26 physical validation remains open.

| Target | Qualified evidence | Remaining release validation |
| --- | --- | --- |
| Linux x86-64 | Earlier Main Desktop/TUI checks apply to their recorded revisions. Sync R18 produced a Release package. R19–20 exercised startup and draft controls in private X11. R25 used real Zenity for WM-close/Cancel, rapid double activation and continuation at the existing caret. | R29 on the same R18 Release found a selection-retention failure. After full Name selection and native Cancel, unassisted `Z` produced `alphaomegaZ` instead of `Z`. Independent review is pending. Portal chooser, selected-folder/save workflows, other desktop environments and distributions older than GLIBC 2.39 remain open. |
| Linux ARM64 | Declared by both launchers and Linux packagers. | Release builds, dependency compatibility and native UI/runtime for both apps; no qualified ARM64 artifact is recorded. An x86-64 Linux host cannot establish native ARM64 behavior. |
| Windows x86-64 | Historical GNU cross-build/static checks exist for both apps. | Current-source GNU and MSVC artifacts, installation and native UI/runtime. No Windows host is available. GNU cross-builds do not establish these results. |
| Windows ARM64 | Declared by both launchers. | Build, installation and native UI/runtime for both apps. The launchers require a Windows host for this target; none is available. |
| macOS x86-64 and ARM64 | Both are declared targets; no successful build/runtime qualification is recorded. | Both architectures’ builds, deliverable packaging and native UI/runtime. No Mac is available; cross-building additionally requires an Apple SDK and target compiler/linker setup. |
| Android Main ARM64, Android 9+ | R26 Debug/Release, R8/vital lint, retained JNI/alignment, notices and QA checks passed. R24 has six earlier Main-hosted JVM controls on SDK 28/35 and remains the installed phone APK. R28 API 35 initial-focus key and timestamp cases passed in JVM. | The R24 phone lost Name focus and IME after accepting text in the same portrait dialog. The cause, physical continued editing and landscape geometry remain open, as do fullscreen IME extraction and R26 installation. |
| Android Main x86-64, Android 9+ | Selectable build target. | APK/JNI packaging and native Android runtime/UI. ARM64 APKs and host JVM tests do not qualify this target. |
| Android standalone Sync, Android 9+ | R26 universal APK without native libraries. Debug/Release and package/QA checks passed, with six selected standalone JVM cases on SDK 28/35. R24 retains 20 earlier standalone JVM passes, including the stronger landscape-IME label case. R21 exercised an R17 install physically on API 36. | R26 installation and physical Mode dismissal, recreation and additional API/device/IME combinations. R24 and R26 JVM evidence remains bound to its individual test scope. |

The Android apps target API 37 and require API 28 or later. SDK 28/35 host JVM
results and physical Android observations are tracked separately.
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
qualification is inferred from that historical configuration check. R23’s
18 standalone and six Main-hosted JVM passes and its qualified APKs remain tied
to their original inventory. R24’s distinct final2 matrix has 20 standalone and
six Main-hosted passes; earlier weak-oracle/clock-diagnostic runs are excluded.
No new CI outcome is inferred. Completed R24 APK checks are recorded separately
from the JVM matrix and from installation/physical observations.

R25's 55-entry native evidence archive is verified locally and on DC
(`council-round25-native-retention.json`, SHA `6ee9570f4535ae5a0c80b700070bc93b97fd8a12b7b9abfc7f7fd99a3451a104`).
R23's 181-entry physical archive is retained on DC after verified local-duplicate
retirement (SHA `a17b8e768981bef9ae0f5598d1152916486a41a1e557e439c0def9af69a5de6e`;
`council-r23-main-physical-retention.json`). Interrupted attempts and original
caller supersession remain preserved; neither record supplies an R24 phone pass.

The R24 regression archive has 376 entries/15 retained phases, SHA
`0eceb36cbe7d561b8cb9fd38f791e3680790d037a389c575e9749fbe597073d2`.
Its DC full-member verification `144726/0` is in the separate remote-verification
sidecar; the original local receipt is preserved. Main's installed QA identity
is `d5f76963df02b35f5caee510f0d7c2a44825f563057e740dddd1552b891c425d`
(`145396/0`). The qualified Sync QA identity is
`1265b1f6abaa2ac204655663c0cbef488993583d1469b3baf274eb431c9ac6ac`;
that Sync artifact remains uninstalled in the recorded evidence. The R28
portrait observation is bound to the installed R24 Main QA identity above.
Fullscreen IME extraction and whole-product readiness remain open.
