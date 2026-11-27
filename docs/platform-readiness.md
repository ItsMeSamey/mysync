# Platform readiness

Production readiness remains incomplete. Build targets describe intended support;
the evidence below describes what has actually been qualified. The source and
artifact checkpoint is in [HANDOFF.md](../HANDOFF.md). First-party licensing is
GPL-3.0-only; imported components retain their notices.

Round 24's compact Add-dialog spacing fix is published as Main
`2fab231acaaaf5d7cd50d3ed49ff27a22deff2fa` / Sync
`426db706c3e7d2c4f521e2bb02bc837dc37eeb04`. Original production fails the
strong pre-input label oracle on SDK 28/35; all 26 final2 JVM cases pass on
unchanged inventory `c888436375dd8589ff1b5377cc5a4a535c4a9affb55e837352433481216ec305`.
R24 Main2 and Sync2 Debug/Release builds and package/QA checks have completed
successfully on that inventory (Main v3 `654479/0`, Sync v4 `02cf07/0`). Main1's
vital-lint daemon failure and Sync1's explicit compiler Java-heap failure remain
separate. Sync's serial staging used cached/up-to-date output before combined
Sync2 succeeded; it does not prove a fresh compiler pass. The 119-entry R24
APK/source archive is verified locally and on DC (`146251/0`), SHA-256
`f2d28ef76f1b5b7d04fc2ed4f81d68adcef49dd4240e1c1541a847088eb9df19`.
Earlier physical results keep their original APK
identities, and the new Main install does not establish R24 geometry acceptance.

| Target | Qualified evidence | Remaining release validation |
| --- | --- | --- |
| Linux x86-64 | Earlier Main Desktop/TUI checks apply to their recorded source revisions. Sync R18 produced a Release package; R19–20 exercised that executable in private X11. R25 additionally qualifies real Zenity chooser WM-close/Cancel, one invocation after a rapid double-click burst, and continued draft typing without refocusing; normal exit and cleanup completed. | Broader current-artifact workflows, portal chooser, selected-folder/save behavior and other desktop environments. R25 selected/saved no folder. The Sync package imports GLIBC 2.39; older distributions are unqualified. |
| Linux ARM64 | Declared by both launchers and Linux packagers. | Release builds, dependency compatibility and native UI/runtime for both apps; no qualified ARM64 artifact is recorded. An x86-64 Linux host cannot establish native ARM64 behavior. |
| Windows x86-64 | Historical GNU cross-build/static checks exist for both apps. | Current-source GNU and MSVC artifacts, installation and native UI/runtime. No Windows host is available. GNU cross-builds do not establish these results. |
| Windows ARM64 | Declared by both launchers. | Build, installation and native UI/runtime for both apps. The launchers require a Windows host for this target; none is available. |
| macOS x86-64 and ARM64 | Both are declared targets; no successful build/runtime qualification is recorded. | Both architectures’ builds, deliverable packaging and native UI/runtime. No Mac is available; cross-building additionally requires an Apple SDK and target compiler/linker setup. |
| Android Main ARM64, Android 9+ | R24 Main2 Debug/Release, R8/vital lint, JNI/alignment and package/QA checks passed; six Main-hosted JVM controls passed on SDK28/35. The exact R24 QA APK was installed preserving UID/caller. Phone turn A reached Files and returned to its exact Inject caller. R23's earlier bounded recreation/draft/Cancel/reset result retains its old APK identity and caller-supersession limits. | R24 physical cramped-IME label/editor/title/action validation remains pending. Turn B refused before input on an ambiguous resumed-window configuration; it was closed/released, with revised admission pending. No R24 geometry pass or fullscreen IME extraction result is established. |
| Android Main x86-64, Android 9+ | Selectable build target. | APK/JNI packaging and native Android runtime/UI. ARM64 APKs and host JVM tests do not qualify this target. |
| Android standalone Sync, Android 9+ | Universal APK without native libraries. R24 Sync2 Debug/Release and package/QA checks passed after the separately retained Sync1/staging attempts. R24 has 20 final2 standalone JVM passes on SDK28/35, including the strengthened landscape-IME label regression. R21 exercised the installed R17 APK’s physical IME/Back/draft reset on API36. | R24 installation and physical validation, recreation and additional supported API/device combinations. Modeled JVM insets and universal packaging do not establish a device/IME matrix. |

The Android apps target API 37 and require API 28 or later. The R24 final2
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
no installation of that Sync artifact is claimed here. Phone turn A/B outcomes
above are the parent's `145801`, `145860` and `145867` status, not an independent
geometry audit. Fullscreen IME extraction and whole-product readiness remain open.
