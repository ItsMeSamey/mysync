# CenteralSync source checkpoint

## Current checkpoint: R26 publication and R28–29 findings

Round 26 publishes Sync `f2962b3d4fb1fbd78a7a671b77c9dca36bdc32f5` (`165eb5/0`).
The Mode dialog joins the existing dismissal guard so an accepted Back before
the exit frame does not restore the canceled draft after Activity replacement.
With original production, the corrected regression failed on SDK 28/35.
The unchanged candidate tests pass six standalone Sync cases, with Mode Back, open-Mode draft survival
and canceled Add on each SDK. The final JVM phases and both APK builds share
unchanged source inventory `c7594b3685b81b17cb3ca791b890829d6a10a597615e57bb485f90952f4d7d46`.
See `council-round26-qualified-tests.json` and `council-round26-source-publication.json`.

Main and Sync completed Debug/Release assembly and package qualification
(Main `c33dfd/0`, `728033/0`; Sync `3dc79e/0`, `9c6ddc/0`).
Both meet min API 28 / target API 37, notice and alignment checks. Main uses
the retained ARM64 JNI payload and passed R8 and Release vital lint. Sync is
universal with no native libraries. Exact identities from both completion receipts:

| R26 artifact | Bytes | SHA-256 |
| --- | ---: | --- |
| Main Debug | 64,560,706 | `67f85018e04d6c338dd32876ad7296d271771595bf2613dd499626392c6930df` |
| Main unsigned Release | 35,459,467 | `8753c296dc94628e9f2a891a4475a8519230a8f41a620abd06ac7d5f384538cb` |
| Main signed QA Release | 35,467,451 | `493ea6d635b17a7fc589604342404996cc75725c5314488c500ffab861166000` |
| Sync Debug | 18,948,585 | `804dfcd5257c9ea294bc960deb828895ee8bb62a82462b55cc2673bb2adf62cc` |
| Sync unsigned Release | 14,775,760 | `eff8ea0f51c05b7540f9f8d16103a58169071cfbf67ec31fdf644411d6142c18` |
| Sync signed QA Release | 14,780,300 | `71fa1bdf414d883a8de0a4b72eff65ebfcc77cdb01fd1e942f36d3de5315e9b2` |

The R26 archive contains 242 entries, including the APKs, qualified JVM phases
and separately retained baseline and fixture-failure evidence. Its SHA-256 is
`4af379adff99b4c4103a860981171f503508aa5b97ae8591cf7ff475b878f659`.
Local verification and DC full-member verification `148187/0` are recorded
in `council-round26-retention.json` and `council-round26-remote-verification.json`.
R26 installation and physical behavior remain unqualified.

**R28 Main portrait editing remains open.** The phone still used the exact R24
Main QA APK `d5f76963df02b35f5caee510f0d7c2a44825f563057e740dddd1552b891c425d`.
Name was focused with the IME visible, accepted exact `R24-main-draft`, then
lost focus and the keyboard in the same portrait dialog. A read-only inspect
confirmed the interruption. Cancel and exact caller/settings restoration
completed. The timestamp change does not establish a cause. R28 v1 timed out
at initial Name admission before either assertion path. V3 passed both API 35
cases (`ec1c84/0`) after a single fixture focus operation. Virtual-key typing
and a timestamp-only refresh each preserved editing and continuation. A held
busy transition and the physical tap/IME path remain untested in v3. Landscape
geometry remains unqualified. See `council-r28-main-portrait-focus-observation.json`
and the v3 phase `council-r28-main-name-focus-v3-sdk35-1`.

**R29 Linux selection retention remains open.** Native private X11/Zenity
observations on the exact R18 Sync Release show all of `alphaomega` selected
before Enter, then the caret at the end after Cancel. Unassisted `Z` appended
to give `alphaomegaZ`; the expected replacement was `Z`. Sync exited normally,
the owned chooser and session were cleaned up, and the store was unchanged.
The result is in `/dev/shm/council-r25-native-73rj_obb/result.json` under case
`r29-native-name-selection`. Independent review is pending. R25's typing at
the existing caret remains qualified within its scope.

## Earlier round 24: Android JVM and APK checkpoint

Round 24 addresses the landscape-IME clipping observed on Main's then-installed
round-23 APK. Its three-file production/provenance change lets
`NativeBoundedDialogContentLayout` reclaim only available top spacing when the
naturally measured Name field needs more body height. Only the Add
`SyncNativeDialog` opts in; `UPSTREAM.json` records the adaptation. Title,
horizontal gutters and footer/action dimensions are preserved. The existing
oversized-field native fallback and R23 reveal behavior remain intact.

Original production failed the stronger **pre-input** label-paint oracle on
API 28 and 35. The identical frame-driven regression now passes, with the label
and full editor visible before typing and after unassisted continued input.
The final2 matrix has 26 passes: ten standalone checks and three Main-hosted
controls per SDK, with no failures, errors or skips. All four phases retain the
same unchanged 3,218-entry source inventory, SHA-256
`c888436375dd8589ff1b5377cc5a4a535c4a9affb55e837352433481216ec305`.
Earlier weak-oracle passes and the diagnosed out-of-frame fixture clock failure
are retained separately and excluded from these 26. See
`council-round24-qualified-tests-v2.json`, Astra's framed regression review and
Sol's final2 Main/matrix review in the qualification kit.

Published source is Main `2fab231acaaaf5d7cd50d3ed49ff27a22deff2fa` and
Sync `426db706c3e7d2c4f521e2bb02bc837dc37eeb04`; pushes `95efb6/0` and
`d28f88/0` and exact remote heads are recorded in
`council-round24-source-commits.json`.

Both R24 applications now have completed Debug/Release assemblies and package
checks on inventory `c8884363…`. Main2 completed `61929c/0`; v3 verification/QA
checks completed `654479/0`, with independent artifact review. Sync2 completed
`8d6b30/0`; v4 verification/QA checks completed `02cf07/0`, independently
reviewed in `council-r24-sync-apk-review.md`. The receipts record
package/API 28/37, notices and alignment success; QA packaging preserves all
payload entries (Main 736, Sync 168). Main R8 and Release vital lint passed.
The exact QA Release identities are:

- Main: `d5f76963df02b35f5caee510f0d7c2a44825f563057e740dddd1552b891c425d`.
- Sync: `1265b1f6abaa2ac204655663c0cbef488993583d1469b3baf274eb431c9ac6ac`.

Main1's daemon disappearance during vital analysis after R8 remains a separate
unchanged-source failure. Sync1 failed with explicit Java heap exhaustion during
native-ui Kotlin compilation. Separate serial stages then restored Debug output
FROM-CACHE and reused Release UP-TO-DATE output; they did not establish a fresh
compiler pass or a heap-problem fix. Combined Sync2 subsequently assembled both
variants successfully. No source or toolchain resource-setting change is claimed.

The 376-entry R24 regression archive retains 15 phases and the 26 final2 passes,
with invalid/diagnostic attempts kept separate. Archive SHA-256:
`0eceb36cbe7d561b8cb9fd38f791e3680790d037a389c575e9749fbe597073d2`.
Local verification and the exact DC full-member readback `144726/0` are recorded
in `council-round24-regression-retention.json` and its
`council-round24-regression-remote-verification.json` sidecar.
The completed 119-entry APK/source archive retains all six exact APKs, their
qualification and independent artifact reviews, failed attempts and both
compiler-staging phases. Local verification `2b514d/0` and DC full-member
verification `146251/0` agree on SHA-256
`f2d28ef76f1b5b7d04fc2ed4f81d68adcef49dd4240e1c1541a847088eb9df19`.
See `council-round24-apk-retention.json`; the source freeze is closed. The R23
APK/archive records below remain historical.

A preserving update installed Main's exact R24 QA APK (`145396/0`).
The earlier Files-only turn returned to its exact Inject caller (`145801/0`).
The separate launch refusal before input (`145860/1`) was closed and released.
The later portrait editing observation and remaining geometry gap are recorded
in the current checkpoint. Standalone Sync's last confirmed install remains R17.

## Round 25: completed Linux chooser cancellation flow

Round 25 exercised the unchanged R18 Sync Linux Release executable
`6253165ec43b359add9f9631f5e7d213c3fea0b3597f14d7152f99e94fd41713`
with a real Zenity directory chooser on private X11. A rapid double-click burst
produced one chooser invocation. Ordinary WM close returned to the draft;
typing `1` without refocusing succeeded. Reopening and visible Cancel returned
again; unassisted `2` produced exact `R25 chooser draft12`. No folder was
confirmed or saved; persisted configuration stayed unchanged. Sync exited
normally with code 0 and the recorded owned processes were cleaned up.

Independent review accepted the images, hashes and ownership/closure records.
The black transitional chooser capture received no input; a fresh visible
capture preceded closing. The earlier display-number fixture failure occurred
before app launch and remains separate. This is Zenity fallback evidence, not
portal, connected-operation, saved-folder or other-platform qualification.
The 55-entry archive was verified locally and on DC (`144339/0`), SHA-256
`6ee9570f4535ae5a0c80b700070bc93b97fd8a12b7b9abfc7f7fd99a3451a104`.
See `council-round25-native-retention.json` and
`council-r25-native-chooser-independent-review.md`.

Whole-product readiness remains open. Platform gaps remain as recorded in
Main's `docs/platform-readiness.md`. Older sections below retain their
round-specific artifact identities and historical status.

## Earlier round 23: historical source and APK checkpoint

Round 23 fixes the floating Name label being clipped after hardware keyboard
navigation returns from a lower mode chip in a short Add dialog. The reveal
includes the full named field when it fits the visible viewport, including
Android's direct child-focus path. Oversized or unsettled fields retain native
caret behavior; disabled focus-reveal hints are respected. Tested source and
regressions are upstream as `58a02bf23b593f391ea3f7373050ab9e96d3a73c`.

The original regression failed before the fix on SDK 28 and 35, with captured
paint showing the clipped label. The unchanged regression now passes on both.
Nine standalone checks per SDK cover keyboard navigation, oversized validation,
continued input, Cancel/reset and earlier restoration controls. Three Main-hosted
checks per SDK cover recreation, rotation and large-font rotation: 24 selected
passes, no failures or skips. All four final runs used the same unchanged
3,218-entry source inventory, SHA-256
`1bc5910efbbd5aba39c95b197900a178f0a3e07d84108c9c28b4b6eb4d475456`.
Sol and Astra accepted the retained evidence within those JVM scopes.

The 234-entry `council-round23-regression-evidence.zip` is verified locally and
on DC, including all member hashes, sizes, modes and CRCs. Archive SHA-256:
`67d64d53be70ef2bbc2bd78da43362784d0a4fdb682a827347ef8ed3e92c940b`.
It preserves invalid fixture/oracle attempts separately from valid baseline
failures and final qualification. See `council-round23-regression-retention.json`.

Both applications' fresh Debug and Release builds and package checks passed
against that same source inventory. Main passed R8 and Release vital lint;
Sync passed Release vital lint and is not R8-minified. Package/API 28/37,
attribution, alignment and Main ARM64 JNI provenance checks passed. QA packaging
preserved all payload entries (Main 736, Sync 168). Independent artifact reviews
accepted the exact outputs. The QA Release SHA-256 identities are:

- Main: `d34e94479c916d9d562fd82456346d4480e8feb52e124b54bb397b3e29e2f655`.
- Sync: `398a3831194c02400b97db271e9af1d394ad0e9e3c44aec8d615371a508e76bb`.

All six APKs and their build/check/review records are retained in the 73-entry
`council-round23-apk-evidence.zip`, verified locally and on DC. SHA-256:
`b9565764a53bc053ede582a58476f04f52eeceb745feca39491808f05efdc4d2`.
See `council-round23-apk-retention.json` for paths and verification receipts.

Main's round-23 QA Release is now installed by an ordinary preserving update.
The exact installed digest matches the qualified APK above; UID and incoming
caller task/window/user were unchanged. Sol accepted the original installation
receipts. The 164-entry `council-r23-main-preparation.zip` retains those receipts,
the reviewed UI helper and its clearly separated synthetic recovery checks;
all member hashes, sizes, modes and CRCs were verified locally and on DC.
Archive SHA-256:
`402139c7085d5f72d81bedfcf788ef144906a9271384c29a575b691cdac13e0c`.
See `council-r23-main-preparation-retention.json` in the qualification kit.

The bounded round-23 Main physical flow is now completed and reviewed on that
exact QA APK: shell-requested portrait-to-landscape replacement has same-PID
destroy/create/resume evidence; `-after` typing continued without refocusing;
one Back hid the IME with Send only retained, and Cancel closed the draft.
Original angle 0/free mode was restored. A later HOT resume and fresh Add showed
empty Name/default Send and receive; Cancel and final return completed.

The first caller (Inject task39082/windowdc537bd) was superseded during a yielded
interval; its exact restoration is not claimed. Peer update/reopen is reported
context, while the changed identity is observed. Final Back restored the exact
fresh caller, user0/task39151/windowae2bc5a. Closure `142214/0`, release
`142216/0` and message40971 record no remaining job, claim or restoration debt.

The R23 landscape capture clips the Name label on that APK. R24 addresses it
in JVM tests and is now installed in Main; its physical geometry validation is
still pending.
No fullscreen IME extraction occurred. No chooser/Save/new-folder, hardware-key
traversal or whole-product qualification follows. See
`council-r23-main-physical-summary.json`, the final physical review and the
independent closure review. The 181-entry archive was verified locally and on
DC, SHA-256
`a17b8e768981bef9ae0f5598d1152916486a41a1e557e439c0def9af69a5de6e`.
After fresh DC readback `144903/0`, its local duplicate was retired; the verified
DC archive remains. See `council-r23-main-physical-retention.json` and
`council-r24-memory-archive-retirement.json`. Standalone Sync's last confirmed
installation remains round17; the completed standalone Back flow is separate.

Whole-product readiness remains open. Main's `docs/platform-readiness.md`
records each target's remaining build/runtime gaps. Authenticated Actions
queries found no runs for Main `dfee1c83` or Sync `58a02bf2`; both checked-in CI
workflows are manual and their jobs are disabled, so they supply no additional
platform evidence. All implementation and compilation remained local.

## Earlier round 22

Round 22 fixes deferred Name restoration stealing newer accepted Cancel keyboard
focus while an Add draft waits for readiness. A single temporary input observer
now tracks Name and scroll restoration independently and returns the original
accessibility delegates when both finish. Source and regression tests are
upstream as `e984da4b682cc604a937cfa04137f968f064d678`.

The same regression failed at the intended assertion before the fix on SDK 28
and 35. Seven standalone cases per SDK now pass, including no-input and rejected
input controls plus both restoration-completion orderings. Main's existing
embedded draft recreation/cancellation control also passed on both SDKs:
16 final cases, with independent source and runtime review. This establishes
ACTION_FOCUS keyboard-focus behavior, not general TalkBack or physical input.

Both applications' fresh Debug and Release builds passed. Every build and all
four final JVM runs used the same unchanged 3,217-entry source inventory
(SHA-256 `7d611052aa60376ac74490b36e580c301eab0f6e8b976379848e4d62a58805ac`).
All four APKs passed package/API 28/37, attribution and alignment checks. Main
passed R8 and Release vital lint, with five ARM64 libraries, 86 Maven artifacts
and 164 Rust package notices. Sync passed Release vital lint, has no native
libraries and includes 49 Maven artifact notices. Each app preserves all
34 Kotlin-UI attribution files. QA packaging preserved every non-signature
payload entry (Main 736, Sync 168).

The new QA Release SHA-256 identities are:

- Main: `0c1c3e004b4ad54e21d4773beb254d71cc3e2dec06856d5f71287e0ec10008bc`.
- Sync: `516230fd630ce951a2ed8c6b52dc92db7f987fbb2aeeea9f401686eb7ed1aa3a`.

Neither round-22 APK has been installed. Current physical installs remain
Sync round 17 and Main round 14; earlier phone results retain their original
artifact identities. The final JVM evidence is retained in the verified
97-entry `council-round22-regression-evidence.zip` on DC (SHA-256
`9dce77ca117fc84e7a54a485064ed4fcd6c527fc70408ef23225c9df6ecbd9f3`).
APK completion records are `council-r22-main-apk-completion.json` and
`council-r22-sync-apk-completion.json` in the qualification kit.

Independent Main and Sync artifact reviews accepted these exact outputs.
The 72-entry `council-round22-apk-evidence.zip` retains all six APKs, original
build/check receipts and reviews. Its SHA-256 is
`4100e81613068e3abc069b6778f5909a1dad89ede0aeee2b911c7010679a307c`;
all member hashes, sizes, modes and CRCs were verified locally and on DC.
See `council-round22-apk-retention.json` for retained paths.

Whole-product readiness remains open. Linux ARM64, Windows ARM64, both macOS
architectures and Main Android x86-64 lack required artifact/runtime evidence;
Windows x86-64 has historical GNU cross-builds, not current MSVC/native proof.
Only Linux desktop hosts are available. The next distinct local acceptance
probe exercises real Tab/Shift+Tab navigation through Add; it is written but
has not run. All implementation and compilation remain local.

## Earlier round 21

Round 21 now qualifies the current standalone Sync QA Release's physical unsaved
Add flow on the API 36 phone. With `R21-local-draft` entered and Send only
selected, one ordinary system Back hid the visible keyboard while preserving the
same draft. A second Back closed it. Reopening Add showed an empty Name and
Send and receive selected; visible Cancel returned to the unchanged folder page.
The final ordinary Back restored the exact incoming launcher task/window/user
(actual `136586/0`). Rotation settings were unchanged. No folder was chosen or
saved, and no phone job, claim or restoration debt remains.

Installed SHA-256 is
`39dcd6d9df546704516a3bd280e2c00b03dcd761d4244b25723e6c84a10efbf3`.
The earlier preserving update remains recorded separately. The first launch-only
turn was interrupted and restored independently; its screenshots do not count as
draft acceptance. A later Cancel preflight stopped on an expired cooperative
lease before input (`136567/1`); a fresh cleanup turn completed Cancel and caller
restoration. Original records and all captures are retained, including these
interruptions. See `council-r21-physical-draft-summary.json` and
`council-r21-physical-records` in the qualification kit. Independent review of
all 13 raw records and 10 original PNGs accepted this bounded result; see
`council-r21-physical-independent-review.md`. The 16 allocated temporary XML
paths all record successful cleanup. The complete 43-entry archive is retained
on DC with all member hashes and CRCs verified; SHA-256
`07d889e76a8253691d66ded11633cd15b3e3f26e58735874c312e3a7ea059706`.
See `council-round21-physical-retention.json` for the exact path.

These observations cover ordinary Back key events, not canceled predictive
gestures, Activity recreation or the zero-frame JVM race. Main's current APK
remains uninstalled; its phone installation is still round 14. Windows/macOS
native hosts are unavailable. Whole-product readiness remains open. Do not
replay the completed standalone IME/Back/cancel/reset sequence.

## Earlier round 20

Round 20 qualified default-renderer startup/resize/close for the unchanged
packaged Release. With renderer/driver overrides absent, the real app rendered
a settled prerequisite page at 1180x760, reflowed at 560x480 with visible text
and controls, and exited normally through Alt+F4 with actual exit 0. All four
captures were inspected. The 32.36-second run reaped its five held direct
children and retained binary SHA-256
`6253165ec43b359add9f9631f5e7d213c3fea0b3597f14d7152f99e94fd41713`.

This is unforced selection on a fresh private X11 desktop; the selected
compositor, physical GPU use and other desktop environments were not identified
or qualified. No chooser, Save, persistence or Main integration was exercised.
Shared cgroup limit/OOM counters did not increase; they are not app-attributed
resource measurements. See `council-r20-native-ngnb38mm.json` and
`council-r20-native-completion.json` in the qualification kit. No app source
change or rebuild was needed.

Independent Astra visual/runtime and Sol process reviews accepted the bounded
result. The 28-entry `council-round20-native-evidence.zip` retains captures,
logs, the helper, reviews and prior artifact/publication references. Archive
SHA-256 `6353209c74919f7906a135a03762a57aa5c041c33e6bf665c4d042fb101247a9`
and all member hashes/CRCs/modes were verified locally and on DC. See
`council-round20-native-retention.json` for retained paths.

Whole-product readiness remains open. Current round-17 Android APKs still need
physical Back/recreation validation, and Windows/macOS native hosts remain
unavailable. Do not replay the completed round-19/20 Linux sequences.

## Earlier round 19

Round 19 qualified the packaged Release's local draft flow on a fresh, owned
private X11 desktop with `ICED_BACKEND=tiny-skia`. With Main unavailable, the
real executable opened its prerequisite page, retained selected Name text
through 560x480 -> 1180x760 -> 560x480 resizing, accepted replacement text without
refocusing, canceled to the empty page, and reopened with an empty Name. Normal
Alt+F4 completed with actual app exit 0. The executable remained unchanged at
SHA-256 `6253165ec43b359add9f9631f5e7d213c3fea0b3597f14d7152f99e94fd41713`.
No app source change or rebuild was needed. Setup documentation now separates
offline draft editing from chooser and connected-operation prerequisites.

Independent visual/runtime review accepted settled captures, excluding loading
and resize-transition frames. Mode reset was not visually rechecked because the
compact reopened form's mode controls were outside its viewport. A separate
process audit verified held direct-child cleanup, not all possible descendants.
Folder selection, Save, persistence, Main integration, default renderer selection,
physical desktop behavior and other platforms remain outside this run.
Whole-product readiness remains open; the next distinct gap is unforced
default-selection startup/resize/close, not another software draft-flow replay.

The 44-entry `council-round19-native-evidence.zip` contains 22 captures, the event
record, logs, frozen helper, reviews and artifact references. Archive SHA-256
`dfc580b356069e93a96b86dc474f960323a2d7321c64a68e274efd92c69dcb5e`
and every member's hash/CRC/mode were verified locally and on DC. See
`council-r19-native-completion.json` and `council-round19-native-retention.json`
in the qualification kit for exact retained paths and scope.

## Earlier round 18

Round 18 fixes Linux Name Enter after canceling a replacement folder chooser.
Opening that chooser clears the previous error while preserving the chosen path.
Retry is now primary whenever a path remains, so cancellation returns Name Enter
to Save instead of reopening the chooser. No-path drafts still choose a folder;
the explicit Choose folder action remains available. The fix and additive
regression are upstream as `acc425f1432446eb9d21ab3ada82f7eed4ba5ce9`.

The real widget/reducer regression at 560x480 reproduced the intended final
failure before the fix and passed afterward. Each invocation ran exactly one
named test, with 123 others filtered; actual exits were 101 and 0. Both runs
preserved their 1,614-entry source inventories. Across runs, only the staged UI
file changed, by one production line; the same 57-line regression and every
original assertion remained intact. Independent source and runtime reviews
accepted the causal result. Both test executables, logs and source snapshots are retained in the 56-entry
regression archive verified locally and on DC. Raw duplicates and the test target
were retired to make room for the Release build.

The fresh x86-64 Linux production Release from Sync `acc425f1` and Main support
`e54bad99` completed locally with actual exit 0. It used the unchanged production
profile, offline dependencies and one compile job. All 1,702 live/staged inputs
matched before and after. The ZIP, executable, manifest and notices for 311
observed packages passed verification. Package SHA-256:
`139bac106b7c71791dbb7902513a154bd6fa9bbe43e79dd37e7d70ad8e9667ba`.
Executable SHA-256:
`6253165ec43b359add9f9631f5e7d213c3fea0b3597f14d7152f99e94fd41713`.

Five additional existing widget tests passed individually from the unchanged
archived candidate test executable, without recompilation: compact form/focus
pixels, retry-feedback paging, form paging/thumb dragging, resize/clamping of
returned scroll positions, and Cancel after a chooser detour. Each ran one case
with 123 filtered, no failures or skips. They exercise local rendering and
widget/reducer operations; picker/save/provider tasks remain unpolled.

Static ELF inspection found the interpreter and all four direct libraries on
this host. This exact artifact imports GLIBC 2.39 symbols; the host has GLIBC
2.41. That is a compatibility floor for this artifact, not evidence for older
Linux systems, transitive/dynamically loaded libraries or native workflows.
The production executable was not launched in this round.

Current receipts are `council-r18-linux-package-_dybm5gf`,
`council-r18-linux-release-completion.json`, `council-r18-related-ui-rfyfcr7x.json`
and `council-r18-linux-loader-inspection.json` in the qualification kit. The
Release step and these five checks are complete; continue with a distinct
ordinary UI qualification gap. Native behavior of the new artifact and
Windows/macOS remain unqualified, and whole-product readiness remains open.

## Earlier round 17

Round 17 fixes the canceled Add dialog reopening when Activity replacement
occurs before Back's exit animation advances. Shared Kotlin-UI exposes accepted
dismissal separately from an active or canceled predictive gesture. Sync omits
only the matching closing folder route and its editing/scroll restoration keys
from saved state, without changing live callbacks or animation. Source and tests
are published as `77689df5dae97197c98061011ae324df4c8264c1`, with shared Main
library commit `d5e9eaefc047c20b6d634564fa2742d08090cd49`.

Both SDK28/35 baselines reproduce the intended post-replacement absence failure.
The unchanged regression now passes, including fresh empty/default Add checks.
Seven selected Sync JVM executions and four Main cutout/hosted-draft controls
passed, with identical unchanged full source inventories. Independent source and
runtime reviews accepted this bounded result. The Main controls do not reproduce
the new Back race inside Main; physical/IME-first Back and canceled-gesture
recreation remain unqualified.

Fresh Debug and Release assemblies match all four final JVM inventories.
Package/API28/37, alignment, all 34 Kotlin-UI provenance/notices, 49 runtime
artifact notices and Release vital lint passed. Independent review accepted the
three APK identities and unchanged 168-entry Release payload after QA signing.
The new QA Release SHA-256 is
`39dcd6d9df546704516a3bd280e2c00b03dcd761d4244b25723e6c84a10efbf3`.
It has not been installed; earlier installation claims retain their original
artifact identities.

The 175-member `council-round17-functional-evidence.zip` preserves both failing
baselines, all 11 final passes, both apps' assembly/qualification and six APKs.
Archive SHA-256
`324e9b14230d6f12d8310a96fa6b77563f889c1af4954552bdd80bd9a67da17b`
and every member were verified locally and on DC. Receipts are
`council-round17-qualified-tests.json`, `council-r17-sync-apks-1` and
`council-round17-retention.json` in the qualification kit.

## Earlier round 12

Round 12 fixes a folder-draft restoration race: a child accepting an accessibility
show-on-screen action now supersedes the old pending scroll position. Rejected
actions leave the pending restore intact. Temporary observers preserve exact
existing delegates and current accessibility importance, and are removed when
restoration completes or is cancelled. This applies to standalone and embedded
Sync; the existing Setup observer operates on a separate window tree.

The regression reproduced on Robolectric SDK 28 and 35: the child was visibly
revealed, but saved draft state still held the old offset. The baseline stopped
at that assertion; it did not observe the later jump. Eight selected cases then
passed on each SDK, including accepted/rejected reveals, exact delegate return,
viewport input, delayed rows and all three observer controls. Both final runs
had actual exit 0, no failures/errors/skips and unchanged sources. Independent
source and retained-runtime review accepted this bounded local JVM evidence.

Source checkpoint `3b9b44d` has fresh Debug and Release APKs, both completed
with actual exit 0 and unchanged inputs. Package/API 28/37, ZIP alignment,
all 34 Kotlin-UI files, 49 runtime artifact notices and Release vital lint
passed. The new local phone-test Release SHA-256 is
`2cf0242b4b5f51d6edd26b959cb5bde373ab66fe637e199a28a208f2e02777d6`.
Update114 installed it in place on API 36. Its installed hash matched, the
complete package set and both QA package presences were retained, and the exact
incoming launcher stayed in place. The phone claim was released. This is
installation evidence; older workflow observations below apply to their
explicitly identified earlier artifact. Independent artifact review accepted
the new source/build chain. The new receipts are
`council-round12-qualified-tests.json`, `council-r12-sync-apks-1` and
`sync-update114-receipt.json` in the qualification kit. The 209-member round-12
functional archive includes all JVM attempts and new APKs; its archive and every
member hash were independently verified on DC. The later phone update and
final publication are recorded separately.

## Earlier rounds 7–11

The round-7/8 council follow-up fixes deferred Setup focus restoration. Cancel
while discovery is loading now returns focus when the original launcher becomes
ready. A newer touch, key or accepted accessibility action cancels that return,
as does changing the displayed workspace identity or leaving the route. The
temporary accessibility observer preserves existing delegates, current
accessibility importance and the pinned Kotlin-UI button semantics.

The lost-return regression failed before the first fix on Robolectric SDK 28
and 35. Further council review found two focus-stealing cases: accepted
accessibility focus and a presentation-generation change while loading. Both
reproduced at the exact final assertion on each SDK. With the reviewed fix,
six selected cases passed on each SDK, with actual exit 0, no failures, errors,
skips or source changes. They include both regressions, the normal deferred
return and three observer-semantics checks. Initial test-host setup failures
are retained separately and are not defect reproductions. Receipts are
`council-round7-android-qualified-tests.json` and
`council-round8-sync-qualified-tests.json` in the qualification kit.
Fresh Debug and Release APKs from `434aa2c` passed with actual exit 0 and
unchanged sources, including package/API 28/37 checks, alignment, all 34
Kotlin-UI files, 49 Maven artifact notices and Release vital lint. The signed
phone-test Release SHA-256 is
`ebd90389bc1ae8a9a0d2a45fd4d77a470a05666e2000234fa1a7e35a6184deab`.
It installed in place on API 36 with the package set, both QA apps and exact
incoming launcher preserved. The phone run covered launch, Add folder, Name
entry, Cancel and Home. Reviewed captures show the typed editor and both
dialog actions above the keyboard. Cancel's input returned 0, but its immediate
capture failed the helper's time reserve. The subsequent fresh observation
showed the dialog closed and the existing folder visible before exact Home
return. That failed capture remains recorded; this run does not qualify the
loading/accessibility race or recreation physically.

Round 9 adds a real Main-hosted Sync integration regression. It passed unchanged
on Robolectric SDK 28 and 35: real Main Activity replacement retains Files,
the open dialog, name, mode, selection and editing focus; subsequent typing
replaces the selected word without refocusing; Cancel then reopens a fresh
empty/default draft without launching a chooser or saving a folder. This uses
a keyboard-hidden configuration change at fixed 960×640 dp, with modeled IME
visibility on the original dialog only. It is not rotation/resize or physical
IME evidence. Earlier fixture setup and compile failures are retained separately;
no new production defect was found by this test.

Round 10 adds actual portrait-to-landscape viewport coverage for standalone
Sync and the real Main-hosted screen. On Robolectric SDK 28 and 35, the display,
resources and naturally measured Activity change from 360×640 to 640×360. The
content-sized dialog fits that viewport with the complete Name field and footer
actions visible. Activity replacement retains name, mode, selection and editor
focus; typing replaces the selected word without refocusing; Cancel resets the
draft without launching a chooser or saving a folder. Seven selected checks
passed across four serial runs: Sync two on SDK 35 and one on SDK 28; Main two
per SDK. All had actual exit 0, no failures/errors/skips and identical complete
source inventories before and after execution.

Two earlier fixture failures remain recorded separately: an incorrect full
dialog-height expectation and an unsupported system non-touch-mode requirement.
Neither proved a production defect. Only tests changed; production still
matches the qualified APK sources above. Original-dialog IME visibility is
modeled, so these results do not qualify physical rotation or keyboard resizing.

Round 11 adds font-scale-2 rotation and accessibility-reachability coverage for
standalone and Main-hosted Sync. Actual rendered Name/mode text sizes follow the
library's nonlinear scaling. The complete Name field remains visible before
any reveal; rotation preserves selection/focus and accepts replacement typing
without refocusing. Accessibility paging advances the overflowing body, both
mode choices can be fully reached and activated, and Cancel clears the edited
name and non-default mode before reopening. The final eleven checks passed:
Sync three on SDK 35 and two on SDK 28; Main three per SDK. Each run had actual
exit 0, no failures/errors/skips and unchanged inputs during execution.

An earlier Main SDK 28 attempt rejected Files inside the section chooser before
the draft opened. Both diagnostic reruns passed, leaving the original cause
unestablished. Only the new Main test now waits for natural layout and the
public surface input contract before one click; the earlier failure remains
separate evidence. No production change was required. This remains JVM layout,
editing and accessibility-action evidence, without physical rotation, real IME
resizing or full screen-reader qualification.

Current receipts are `council-round11-qualified-tests.json`,
`council-round10-qualified-tests.json`,
`council-r8-sync-apks-1`, `sync-update109-receipt.json`,
`sync-ui110-summary.json` and `council-round9-main-sync-qualified-tests.json`.
Independent artifact/runtime review accepted the bounded Sync evidence. The
49-member round-8 APK archive and 172-member JVM archive have independently
verified copies on DC. Release and whole-product qualification remain open.

## Earlier qualified builds and native workflows

An earlier Android change restores the matching folder draft's body scroll
after Activity recreation. Restoration waits for ready rows, yields to newer
touch, keyboard, accessibility or editor input, and clears on dismissal.
Eleven focused JVM checks passed with unchanged sources: seven on Robolectric
SDK 35 and four on SDK 28, with no failures, errors or skips. The original
lost-scroll failure was reproduced before the fix; independent reviews also
checked the callback interleavings and evidence. Fresh Debug and Release APK
builds passed with actual exit 0 and unchanged sources, including package/API
checks, ZIP alignment, all 34 Kotlin-UI files and 49 Maven component notices.
Release vital lint passed. The verified signed Release is
`c3a2e2f6ea6368b560f21b045d7c99a4d1812e78564bc5ec1991b4d6c826348e`.
It installed in place on the physical API 36 phone with the full package set,
both QA apps and exact incoming launcher preserved. On the new Release, the
physical API 36 phone passed launch, Add folder, Name focus and typing, Cancel,
and exact launcher return. The typed draft disappeared and the existing folder
remained visible; reviewed captures show the field and both dialog actions
above the keyboard. This run did not exercise overflowing content or Activity
replacement; those remain JVM evidence. Receipts are `council-sync-apks-1`,
`sync-update106-receipt.json` and `sync-ui108-summary.json` in the qualification kit.

On Linux, Enter in the Name editor now follows the displayed primary action:
after correcting a failed save with a retained folder, it retries that save
instead of reopening the chooser. The new Iced keyboard-dispatch regression
failed on the old behavior and passed on the fix. The existing compact-form
and valid-name keyboard/readability cases also passed, each as one exact test
with actual exit 0 and unchanged sources. Sol/Astra reviewed the change;
subsequent rustfmt changed only the new assertion's formatting. The fresh
x86-64 Linux Release package built from `7973cf7` with actual exit 0, unchanged
inputs, all 311 observed-package notices and exact ZIP/executable verification.
Its executable SHA-256 is
`54e60345030b026800e1a285878b948c827cd80a62236ef8cd5c7e152e374dfb`.
At 560×480, that native executable retained the open draft, selected word and
focus through real private-system Light → Dark → Light changes. Typing replaced
the selection without refocusing; Escape cancelled and restored Add folder
focus. Sync and Main closed normally with exit 0, with no owned children left.
An additional native run on the same executable selected an owned nonempty
folder with an overlong name and observed the exact name-validation error and
retained path. After correcting the focused Name editor, one Return saved the
folder without reopening the chooser or using a footer fallback. The new saved
row appeared, and its name, path and Space ID survived normal close and reopen
in a new process. Both Sync processes and Main closed with exit 0; the marker
file was unchanged and no test children remained. Sol/Astra reviewed the input
helper, including its single-dispatch and positive saved-row proof rules.
These runs qualify the software-rendered X11 session. Receipts are
`council-linux-package-12n7i84_`, `council-linux-native-summary.json` and
`council-linux-native-retry-summary.json`. The round-7 evidence archive has a
hash-verified copy on DC; Windows and macOS native checks remain open.
Main's handoff records the full continuation.

This branch preserves standalone and embedded Sync source changes and small
regression tests. The checkpoint supports review and continuation.
Release and production qualification remain open.

The Android theme follow-up keeps the open folder editor in place when the
system switches between Light and Dark. It preserves the draft, focus, caret
and selection, then cancels back to a fresh empty draft. Main's shared Kotlin-UI
module records a local adaptation that preserves live selection endpoints while
native handles are recolored, including later animation frames. Upstream
component notices remain intact. The affected Sync suite passed 28/28 cases,
including Android 9 and Android 15 theme checks, with actual exit 0 and unchanged
sources. Main's affected suite passed 29/29 on the same application sources.
Final-3 Debug and Release builds from `727a2e4` passed with actual exit 0
and unchanged sources. Both APKs passed package identity, API 28/37, ZIP
alignment, all 34 exact Kotlin-UI notice/provenance files and notices for 49
runtime Maven artifacts. Release vital lint passed. The signed Release SHA-256
`2814f285e19e6725a237561759e7366e5f6de384a8f8b25858f560e7e68c0e29`
installed in place, preserving the package set, both QA apps and exact incoming
launcher. The local update receipt is `sync-update91-summary.json` under the
qualification kit. Physical theme/editor validation is still pending. Main's
separate phone check exposed its Settings search editor falling outside the
viewport when the keyboard opens; a fix is being qualified. The final-2 workflow
results below apply to the preceding application sources.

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
Cargo on PATH; the corrected command passed.

The prior Sync `9a2b62c` Debug/Release APKs passed identity, API 28/37, alignment,
all 34 exact Kotlin-UI notice files and 49 runtime dependency notices, with no
native libraries. The fresh physical profile still had disabled Add controls
on that baseline after normal setup. The subsequent final-2 Debug and Release
builds at `67ce9f0` passed with unchanged sources, exact packaged notices,
identity/API/alignment checks and vital lint. Signed Release SHA-256
`2b2301b84680c5af64a4b743f5a7475d677a72708add27a0ddfd09c60f3df089`
installed in place, preserving the package set, both QA apps and caller.

On the phone, Add and Choose became available with the optional group warning
visible. A newly created nonempty local Documents folder was selected through
the system picker and saved. After updating Main to its verified final-2 Release,
Sync passed a verified stop/absence/fresh-process reopen: the name, raw folder
URI, account, space ID, ownership and mode matched, and the 73-byte marker's
SHA-256 was unchanged. The original launcher was restored. Local receipts and
the exact comparison are retained under
`/workspace/.tmp/reverb-ui-migration-20261127/phone-persistence-final-2`.
After Read contents and Change or delete contents were saved for only that
Sync folder through Main's normal UI, a further verified stop/absence/fresh-process
reopen completed an automatic local cycle with “No changes.” The final 73-byte
marker hash was unchanged. The other Main folder's choices and group sharing
were unchanged. The optional group-list warning remains visible. Exact setup,
process and marker evidence is retained in the sibling `sync-cycle-final-2`
qualification directory. No manual sync or cross-device synchronization was
exercised. Main's separate nonempty Android folder also passed save, verified
cold reopen and automatic local cycles with its 74-byte marker unchanged.
Use Main's migration status for the full platform evidence. Windows native
execution and macOS build/runtime remain unavailable and unverified.

Build outputs, generated data/logs and dependency caches stay outside Git.
Main's handoff gives the pinned download and checksum for the omitted Gradle
wrapper JAR. CI remains disabled.

This branch began from a parentless source snapshot. The original local base
was `7cefe507202f827b2f1e1043b70476360d473b7c`. The original local main
branch and working tree were preserved.
