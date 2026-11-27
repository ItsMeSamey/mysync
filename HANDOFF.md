# Centeral source handoff

## Active continuation: Kotlin-UI and platform readiness

### Current checkpoint: R26 publication and R28–29 findings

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

### Earlier round 24: Android JVM and APK checkpoint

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

### Round 25: completed Linux chooser cancellation flow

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

### Earlier round 23: historical source and APK checkpoint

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

### Earlier round 22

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
Only Linux desktop hosts are available. See [Platform readiness](docs/platform-readiness.md)
for the complete per-target disposition. The next distinct local acceptance
probe exercises real Tab/Shift+Tab navigation through Add; it is written but
has not run. All implementation and compilation remain local.

### Earlier round 21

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

### Earlier round 20

Round 20 closed the separate default-renderer startup gap for the unchanged
packaged Sync Release. With renderer/driver overrides absent, the real app
rendered a settled prerequisite page at 1180x760, reflowed at 560x480, and exited
normally through Alt+F4 with actual exit 0. All four captures were inspected;
both sizes kept the text and controls visible. The run took 32.36 seconds and
reaped its five held direct children. The binary hash remained
`6253165ec43b359add9f9631f5e7d213c3fea0b3597f14d7152f99e94fd41713`.

This qualifies unforced renderer selection on the fresh private X11 desktop.
The selected compositor was not identified; neither physical GPU acceleration
nor another desktop environment is established. No chooser, Save, persistence
or Main integration was exercised. Shared cgroup counters showed no new limit
or OOM events, but are not per-app resource measurements. Current receipts are
`council-r20-native-ngnb38mm.json` and `council-r20-native-completion.json` in the
qualification kit. No source change or rebuild was needed for this check.

Independent Astra visual/runtime and Sol process reviews accepted this bounded
result. The 28-entry `council-round20-native-evidence.zip` retains the helper,
all captures/logs, reviews, prior artifact references and publication receipts.
Archive SHA-256
`6353209c74919f7906a135a03762a57aa5c041c33e6bf665c4d042fb101247a9`
and all member hashes/CRCs/modes were verified locally and on DC; exact paths are
in `council-round20-native-retention.json`.

Whole-product readiness remains open. Current round-17 Android APKs still need
their physical Back/recreation validation; Windows/macOS lack available native
hosts. Do not replay the completed round-19 draft or round-20 startup sequences.

### Earlier round 19

Round 19 qualified the packaged Sync Release's local draft flow on a fresh,
owned private X11 desktop with software rendering (`ICED_BACKEND=tiny-skia`).
With Main unavailable, the real executable opened its prerequisite page,
retained the selected Name draft through 560x480 -> 1180x760 -> 560x480 resizing,
accepted replacement text without refocusing, canceled back to the empty page,
and reopened with an empty Name. Normal Alt+F4 completed with actual app exit 0.
The executable hash remained
`6253165ec43b359add9f9631f5e7d213c3fea0b3597f14d7152f99e94fd41713`;
no app source change or recompilation was needed.

Independent visual/runtime review accepted the settled captures and excluded
loading/resize-transition frames. The reopened compact form's mode controls
were outside the viewport, so mode reset was not visually qualified. A separate
process audit verified the held direct children were reaped; it is not a
descendant-process census. Folder selection, Save, persistence, Main integration,
default renderer selection, physical desktop behavior and other platforms are
outside this run. Whole-product readiness remains open. The README prerequisites
now distinguish opening/editing a draft from folder selection and connected use.

The 44-entry `council-round19-native-evidence.zip` retains all 22 captures,
the guided event record, logs, frozen helper, reviews and artifact references.
Archive SHA-256
`dfc580b356069e93a96b86dc474f960323a2d7321c64a68e274efd92c69dcb5e`
and every member's hash/CRC/mode were verified locally and on DC. Current receipts
are `council-r19-native-completion.json` and
`council-round19-native-retention.json` in the qualification kit. The unchanged
production binary is retained in the round-18 Release archive below. Continue
with the unforced default-selection startup/resize/close gap; do not repeat the
completed software-rendered draft sequence.

### Earlier round 18

Round 18 fixes Linux folder-form keyboard continuation after canceling a
replacement chooser. The retained path now keeps Retry primary after the chooser
clears the old error, so Name Enter emits Save instead of opening the chooser
again. No-path behavior and the explicit Choose folder action remain available.
Sync source and the regression are upstream as
`acc425f1432446eb9d21ab3ada82f7eed4ba5ce9`.

The selected widget/reducer regression reproduced the intended final assertion
failure at 560x480, then passed with the one-line fix. Each run executed exactly
one named case, with 123 filtered; actual exits were 101 and 0. Both retained
1,614-entry before/after inventories are unchanged. Only staged `src/ui.rs`
differs between runs, by that production line; the identical 57-line additive
regression preserves every original assertion. Independent source and runtime
reviews accepted the causal result. Both test executables, complete logs and source snapshots are retained in the
56-entry regression archive verified locally and on DC; duplicate raw test
executables and the test target were retired to fit the Release build.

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

Independent final artifact and retained-test reviews accepted these bounded
results. The 49-entry `council-round18-release-evidence.zip` retains the package,
all five logs, source inventories, reviews and publication receipts. SHA-256
`0a96094b6ed058e74e88761280aa8147d39d56a5d2036f99b5aee487a15ccf31`
and every member's hash/CRC/mode were verified locally and on DC. See
`council-round18-release-retention.json` for the exact retained paths.

### Earlier round 17

Round 17 fixes standalone Sync's canceled Add dialog reopening when Activity
replacement occurs before Back's exit animation advances. Shared Kotlin-UI now
exposes read-only accepted-dismissal state; Sync omits only the matching closing
folder route and its editing/scroll restoration keys from saved state. Active
and canceled predictive gestures remain distinct from accepted dismissal. Live
callbacks and animation are unchanged, and upstream provenance/notices remain
intact. Published source checkpoints are Main
`d5e9eaefc047c20b6d634564fa2742d08090cd49` and Sync
`77689df5dae97197c98061011ae324df4c8264c1`.

Both SDK28/35 baselines fail the intended absence assertion after tracked Back,
zero-frame retirement and real Activity replacement. The unchanged 135-line
regression now passes, including fresh empty/default Add checks. Eleven selected
JVM executions passed: four Sync35, three Sync28 and two Main controls per SDK.
All final runs share identical unchanged 3,217-entry inventories. Independent
source/runtime reviews accepted this bounded result. Main's controls cover
cutout/dismissal and hosted open-draft recreation, not the new Back race inside
Main. Baseline queued-work diagnostics remain retained. Physical/IME-first Back
and canceled-gesture recreation remain unqualified.

Fresh Main and Sync Debug/Release assemblies match all four final JVM inventories.
Both passed package/API28/37, notices, alignment and QA-signing payload checks.
Main completed R8 and vital lint; Sync completed vital lint. Independent artifact
reviews accepted all six APKs. The new QA Release SHA-256 values are Main
`fe1a91e033d91820bf204ad374bf66b8262e7d7e8549b87ec6edcc6ac63391ba`
and Sync `39dcd6d9df546704516a3bd280e2c00b03dcd761d4244b25723e6c84a10efbf3`.
Neither has been installed; the phone remains on Main round 14 and Sync round 12.

The 175-member `council-round17-functional-evidence.zip` preserves all six JVM
phases, two APK phases, six artifacts, reviewed proposals and original receipts.
Archive SHA-256
`324e9b14230d6f12d8310a96fa6b77563f889c1af4954552bdd80bd9a67da17b`
and every member were verified locally and on DC. Current receipts are
`council-round17-qualified-tests.json`, `council-r17-main-apks-1`,
`council-r17-sync-apks-1` and `council-round17-retention.json` in the qualification
kit. Current APKs, JNI reuse inputs and the round-16/17 archives remain retained.
Regenerable Android intermediates, older compiler caches and Robolectric test
SDK jars were retired after verification to fit the next Linux build locally;
future Android JVM work must regenerate/reacquire those cached inputs.

### Earlier round 16

Round 16 prevents a canceled Rename draft from reopening when the Activity is
replaced before its exit animation finishes. Saved state omits Rename fields
while the current sheet has accepted dismissal; ordinary open drafts keep their
existing restoration behavior. Source and the regression are upstream as
`28038e54945b4358788264be88588dced6a31e83`.

Six selected local JVM executions passed: the accepted-Cancel/recreation case on
SDK28 and SDK35, plus four SDK35 controls for edit validation, rejected-draft
selection/focus/scroll restoration, blocked dismissal and silent nested teardown.
Both final runs use identical unchanged 3,217-entry source inventories. The
focused SDK35 baseline fails at the intended post-replacement absence assertion;
its green run changes only the two production files. SDK28's clean baseline
also reproduces, but the final test additionally adopts the reviewed focused
entry. Earlier entry/readiness failures remain separate; the original direct
click timing is unresolved. Independent source and runtime reviews accepted this
bounded result, not general or physical recreation readiness.

Fresh Main Debug/Release assemblies match that complete tested inventory and
passed package/API28/37, attribution and 16 KiB alignment checks. Release finished
R8 and vital lint. Independent artifact review accepted all three APK identities
and the unchanged 736-entry Release payload in the local QA signed copy, SHA-256
`21004fe987cfbf9c822a289d29119dd967f4b69df811b78428359f80c8339415`.
This artifact has not been installed; the phone remains on the round-14 Release.

The 186-member `council-round16-functional-evidence.zip` retains all eight JVM
attempts, fresh assembly, three APKs, proposals, reviews and original receipts.
Archive SHA-256
`886a05db2f230a8770b15bff4a19829ec4760889b9103a9b8ded0aa570b0fcc4`
and every member were verified locally and on DC. Current receipts are
`council-round16-qualified-tests.json`, `council-r16-main-apks-1` and
`council-round16-retention.json` in the qualification kit. The older round-13
local archive duplicate was retired only after a fresh DC CRC/hash/all-126-member
verification; its remote archive remains intact. Round-12 retention is also on DC.

### Earlier round 15

Round 15 fixes a compact large-text layout defect in Main's appearance guidance.
At 320×480 with font scale 2 and 24/48-pixel system-bar insets, rejecting a section
change used five lines of guidance and reduced the Settings scroll viewport to
zero. The concise message, “Apply or Undo first. Press Back twice to discard.”,
retains all choices while leaving a 54-pixel viewport for the 48-pixel theme chip.
No navigation, draft, persistence or Back-confirmation transition changed.

The intended regression reproduced on Robolectric SDK 28 and 35, after the
shorter Back-warning controls passed in the same window. The final matrix passed
18 selected executions: 14 model cases once and two UI cases on each SDK. It
checks complete paragraph painting, fully usable navigation and toolbar actions,
a reachable theme choice that accepts a click, unchanged preferences and fresh
two-Back discard behavior. Both final runs have actual exit 0, no failures,
errors or skips, and the same unchanged complete source inventory. Independent
source and retained-runtime reviews accepted this bounded result. The first
Settings-locator failure, first API28 inset-delivery failure and earlier
zero-inset passes remain separately recorded.

Source and tests are upstream as `69782ad`. SDK28 uses a test-local OS root/stable
inset model; SDK35 uses public content-inset dispatch. These are local JVM checks,
not physical system-bar or general screen-reader qualification. The installed
phone Release remains the round-14 artifact until a separately verified update.
Fresh Main Debug and Release assemblies completed from the identical full source
inventory as both final JVM runs. Packaging, API28/37, notices, 16 KiB ZIP/native
alignment and the exact new/retired guidance strings passed verification; Release
completed R8 and vital lint. Independent artifact review accepted all three APKs
and the unchanged payload of the local QA signed copy. Its SHA-256 is
`79adea5090fbdd3277dc96b4d7829600b4e141171eaee2c1b814d996b165086e`.
The 175-member `council-round15-functional-evidence.zip` retains all eight JVM
attempts, the APK assembly, three artifacts, proposals, reviews and original
receipts. Archive SHA-256
`0fc8705b81f8df48311b0bc4931294d839b84a9d3c562daa9f9fde5f3c0aa8c4`
and every member were verified locally and on DC. Current receipts are
`council-round15-qualified-tests.json`, `council-r15-main-apks-1` and
`council-round15-retention.json` in the qualification kit.

The older round-12 archive remains on DC; its duplicate local ZIP was removed
only after a fresh archive/CRC/all-209-member verification. The separate
`council-r15-space-retirement.json` also records disposable build-cache eviction.
No source or current APK was removed.

### Earlier round 14

Round 14 fixes an unsaved appearance-preview loss: after one system Back,
selecting a destination could consume the pending discard confirmation. Ordinary
destination selection now retains the draft, clears that confirmation and shows
Apply/Undo guidance. Two fresh system Back presses still discard and return.
Dirty Settings exposes Undo in its toolbar; this is a system-Back contract.

The original UI regression reproduced at its intended assertion on Robolectric
SDK 28 and 35. The final strengthened matrix passed 19 selected cases: 14 pure
model cases once, three SDK 35 UI cases and two SDK 28 UI cases. It verifies
visible replacement guidance, a fresh public Back confirmation and discard,
unchanged preferences, normal Apply/relaunch and Activity-recreation focus.
All runs had actual exit 0, no failures/errors/skips and unchanged sources.
Independent source and retained-runtime reviews accepted this bounded result.
Two failing baselines and the earlier shorter 19-case candidate remain separate.

Production fix `f7dbf08` and strengthened tests `bc211dd` are upstream. Fresh Main
Debug and Release assemblies completed with the exact same complete source
inventory as both final JVM runs. Packaging, API 28/37, notices and 16 KiB
ZIP/native-library alignment checks passed; Release completed R8 and vital lint.
The new phone-test Release SHA-256 is
`65d32e6e0c6fa42d168f1bf18bd2414ce2be215259d8edaccd4cccffe5697d43`.
Independent artifact review accepted all three APK identities, packaged notices,
alignment and the unchanged payload of the signed test copy. The 137-member
`council-round14-functional-evidence.zip` retains all six JVM attempts, the APK
assembly, three artifacts, source proposals and reviews. Its archive and every
member were independently verified on DC; physical evidence is separate.
Receipts are `council-round14-qualified-tests.json` and `council-r14-main-apks-1`
under the qualification kit. Main update118 installed this exact Release on
API 36. The complete package set, both QA package presences and exact incoming
launcher were preserved, all 24 update commands returned 0, and the phone claim
was released. `main-update118-receipt.json` records installation only.

Main119 then passed ordinary keyboard navigation on that installed API 36
Release. Nine individual ADB Tab events reached the unselected Files button
while Devices remained selected; one Enter selected Files. All 12 inputs
returned 0 and guarded Home restored the exact original launcher before release.
Reviewed images show the separate focus/selection state and the selected Files
page. The immediate Files image still shows updating; its later XML observes
selected Folder sync and enabled Add folder. These are successive observations,
not a same-frame readiness claim. The 389-member `main-ui119-evidence.zip` on DC
retains every original capture/command, with all member hashes verified.
Hardware-keyboard delivery, recreation and the appearance-discard sequence remain
outside this physical check. The earlier 116/117 failures remain preserved.
Sync remains at `5e3db85`, and SSH is excluded from this UI continuation.
Production readiness remains open; continue ordinary UI work within the recorded
platform and user scope below.

### Earlier round 13

Round 13 fixes keyboard focus loss when Main's Activity is recreated. The saved
keyboard destination is now separate from the selected page: an unselected
Files button can regain focus while Devices remains selected. Restoration waits
for the replacement navigation to be ready and yields permanently to newer key
input or another focus owner. Existing page editors keep their text, selection
and focus; navigation changes and lifecycle disposal cancel the pending return.

The original regression failed at its final focus assertion on Robolectric SDK
28 and 35 after actual Activity replacement and all geometry, route and input-mode
preconditions. With the fix, 11 selected checks passed on each SDK (22 total),
with actual exit 0, no failures/errors/skips and unchanged complete source
inventories. Independent review verified the source transitions and original
XML. The two failing baselines and one passing pilot are retained separately.
These are local JVM checks: replacement uses an unhandled keyboard-hidden
configuration change at fixed geometry. The accessibility control exercises
keyboard `ACTION_FOCUS`, not accessibility focus or general TalkBack behavior.

Main source/test commit `696a330` produced fresh Debug and Release APKs, with
actual exit 0 and exactly the same input inventory as the final JVM runs. Both
passed package/API 28/37, 16 KiB ZIP/native-library alignment and exact packaged
notices; Release completed R8 and vital lint. The phone-test Release is
`e1a48cbcaf53a4b21589388d77c80587a1f4c5a1c3ab3c0475f92996cc49207c`.
The build and verification receipts are in `council-r13-main-apks-1`; the final
test receipt is `council-round13-qualified-tests.json`. Independent artifact
review confirmed the exact source/test/build linkage and all three APK hashes.
The 126-member `council-round13-functional-evidence.zip` retains the five JVM
attempts, APK assembly, three artifacts and source/review inputs. Its archive
and every member were independently hash-verified on DC.

Main update115 installed this Release in place on API 36. The installed hash
matched; the complete package set, both QA package presences and exact incoming
launcher were preserved, with all update commands returning 0. The phone claim
was released. `main-update115-receipt.json` records installation only. Subsequent
Main116 and Main117 keyboard attempts remain incomplete. Main116 reached neutral
root focus but exhausted its per-step time reserve; a fresh cleanup restored the
exact caller. The finite Main117 driver reached the focused search editor after
three Tabs, then refused its normal accessibility placeholder text. No Enter was
sent; all inputs returned 0 and guarded Home restored the exact caller before
release. Original PNG/XML/command evidence is retained in separately verified
`main-ui116-evidence.zip` and `main-ui117-evidence.zip` on DC. The parser correction
uses those observations; neither attempt qualifies destination activation or
physical recreation. Sync's round-12 installed artifact is unchanged.

### Earlier round 12

Round 12 fixes three ordinary UI defects. Main preserves the keyboard destination
when navigation changes between bar, rail and chooser, including Settings. A
newer page focus wins over a pending handoff. When only the rail height shrinks,
the focused unselected row stays visible; later manual scrolling is preserved.
Standalone and embedded Sync cancel a pending folder-draft scroll restore when
a child accepts an accessibility show-on-screen action. Rejected actions retain
the pending restore, and temporary observers preserve the exact delegates.

All three defects reproduced on Robolectric SDK 28 and 35 before their fixes.
The final selected matrix passed 31 cases in four serial runs: Main 6 on SDK 28
and 9 on SDK 35, Sync 8 on each SDK. Every run had actual exit 0, no failures,
errors or skips, and unchanged source inventories. These are local JVM component
checks. The Sync baseline proves a stale saved offset after an accepted reveal;
it stopped before the later jump-back checks. Supplemental and failed attempts
remain separate from the final totals. Repeated independent Sol/Astra reviews
corrected Settings mapping, repeated-measure focus retention and test preconditions
before accepting the final source and retained results.

Fresh Debug and Release APK assemblies from Main `e4469c2` and Sync `3b9b44d`
completed with actual exit 0 and unchanged inputs. All four passed package/API
28/37, ZIP alignment and exact first-party/Kotlin-UI/component-notice checks.
Main completed R8 and its five native libraries passed 16 KiB alignment; both
releases completed vital lint. The local phone-test Release hashes are Main
`393586723527e35107e58d46756f8432377417c56c86c69eb3e2e1a2aa53ad26`
and Sync
`2cf0242b4b5f51d6edd26b959cb5bde373ab66fe637e199a28a208f2e02777d6`.
These are newly qualified artifacts; older phone observations below apply to
their explicitly identified earlier APKs.

Main update113 and Sync update114 installed the new Releases in place on API 36.
Each installed APK hash matched its qualified artifact; the complete package
set, both QA package presences and exact incoming launcher were preserved.
Both phone claims were released. These checks establish installation only.

Current receipts are `council-round12-qualified-tests.json`,
`council-r12-main-apks-1`, `council-r12-sync-apks-1`,
`main-update113-receipt.json` and `sync-update114-receipt.json` in the
qualification kit. Independent artifact reviews accepted both source/build
chains. The 209-member `council-round12-functional-evidence.zip` retains all
12 JVM attempts, both APK assemblies, six artifacts and exact source/review
inputs. Its archive and every member hash were independently verified on DC.
The later phone updates and final publication are recorded separately.
The round-12 handoff tests cover the existing view's measure/layout changes.
The separate Activity-recreation defect was subsequently reproduced and fixed
in round 13 above.

### Earlier rounds 7–11

The round-7/8 council follow-up fixes Main's restored Settings search being
partly clipped after a font-size reflow. A one-shot reveal runs after layout
and saved-scroll restoration, only while the restored editor still owns focus.
It preserves the text, selection and subsequent editing. The same regression
reproduced a two-pixel bottom clip on Robolectric SDK 28 and 35. After the fix,
Main passed three selected checks on SDK 35 and two on SDK 28, including stable
full-editor visibility and replacement typing without refocusing. Each run had
actual exit 0, no failures, errors, skips or source changes. Independent source
and retained-evidence reviews accepted this bounded result.

Standalone and embedded Sync now defer Setup focus return through loading but
yield to newer input and displayed workspace changes. Accepted accessibility
actions count as input; observing them preserves the existing delegates and
Kotlin-UI button semantics. The original lost-return case and two subsequent
focus-stealing cases were reproduced before their fixes on SDK 28 and 35.
The final six selected Sync cases passed on each SDK, including normal return
and observer semantics, with actual exit 0 and unchanged sources. Failed
test-host setup attempts remain separate from the valid defect reproductions.

Fresh Debug/Release builds from Main `5e1581cd` and Sync `434aa2c` passed with
actual exit 0 and unchanged sources. Both pairs passed package/API 28/37,
ZIP alignment, all 34 Kotlin-UI files and exact component-notice checks. Main
completed R8, with 86 Maven artifacts, 164 retained-JNI input packages and all
five native libraries aligned to 16 KiB. Both releases passed vital lint.
Independent review verified each artifact against its build and source receipt.
The signed phone-test Releases are Main
`2fdcb99180e5423639259f1c980c5cf8c1980a49fdea71db5e29c9f4e9109fbd`
and Sync
`ebd90389bc1ae8a9a0d2a45fd4d77a470a05666e2000234fa1a7e35a6184deab`.
Both installed in place on API 36, preserving the complete package set, both
QA apps and exact incoming launcher. Main's new Release then passed launch,
Files, Add folder, Cancel and Home. All five inputs returned 0 and every
after-capture completed. The new dialog had visible footer actions; Cancel
closed it with both existing folder labels still visible, and Home restored
the exact original caller. This flow does not qualify keyboard editing,
recreation or the font-reflow fix physically.
Sync's new Release passed launch, Add folder and Name entry. Cancel's input
returned 0, but its immediate capture failed the helper's time reserve; the
later fresh observation showed the dialog closed and existing folder visible
before exact Home return. Reviewed images show the editor and dialog actions
above the keyboard. The failed immediate capture remains recorded. This run
does not physically qualify the loading/accessibility race or recreation.

Round 9 adds a real Main-hosted Sync integration regression. It passed unchanged
on Robolectric SDK 28 and 35, with actual exit 0 and no failures, errors, skips
or source changes. A real Main Activity replacement retains Files, the open
dialog, name, mode, selected word and editing focus; typing replaces that word
without refocusing. Cancel resets the draft before reopening, with no chooser
or saved folder. The trigger is an unhandled keyboard-hidden configuration
change at fixed 960×640 dp. Only the original dialog's IME visibility is modeled;
this is not rotation/resize or physical IME qualification. Earlier fixture
setup/compile failures remain separate; no production defect was found here.

Round 10 adds measured portrait-to-landscape coverage for standalone Sync and
the real Main-hosted Sync screen. The display, resources and naturally measured
Activity change from 360×640 to 640×360; the content-sized dialog must fit that
viewport with the complete Name field and footer actions visible. Both tests
retain the draft, mode, selected word and actual editor focus after Activity
replacement, then type without refocusing and prove Cancel resets the draft.
Seven selected cases passed across four serial Robolectric SDK 28/35 runs,
including the existing restoration regressions: Main two per SDK, Sync two on
SDK 35 and one on SDK 28. Every run had actual exit 0, no failures/errors/skips
and identical complete source inventories before and after execution.

The council corrected two invalid fixture assumptions before those passes:
floating dialogs need not fill the screen height, and restored editing need
not preserve system non-touch mode. Those failed attempts remain separate from
product-defect evidence; no production change was required. This round adds
tests only, so production still matches the qualified APK sources above. The
original dialog's IME visibility is modeled; physical rotation, real keyboard
resizing and broader platform readiness remain unqualified.
Independent source and retained-evidence reviews accepted this bounded matrix.
The 77-member `council-round10-rotation-evidence.zip` preserves all six runs,
failed/corrected test sources and reviews; its archive and every member hash
were independently verified on DC. Code and tests ran in the connected environment.

Round 11 extends the rotation scenario to font scale 2 in standalone and
Main-hosted Sync. The tests verify actual nonlinear text sizing, complete Name
wrapper/editor visibility before any reveal, retained selection/focus and
typing without refocusing. Public accessibility paging must move the overflowing
body; both mode choices must be fully reachable before activation, retain the
edited name, and end on Send only so Cancel/reopen proves the default is restored.
Main also checks each footer action through its independent scroll viewport.
The final eleven selected checks passed in four serial SDK 28/35 runs: Main
three per SDK, Sync three on SDK 35 and two on SDK 28. Every run had actual
exit 0, no failures/errors/skips and unchanged inputs during execution. The
later Main-only fixture edit does not alter the previously tested Sync inputs.

An earlier SDK 28 attempt rejected the Files item inside the section chooser,
before opening the draft. Two diagnostic reruns passed; the original rejected
state was not captured, so its exact cause remains unestablished. The new
large-font Main fixture now waits for the current target's natural layout and
public surface input readiness before one click. It does not retry clicks or
change input ownership; the established navigation helpers remain unchanged.
The failure and diagnostic passes remain separate from the final matrix.
Only tests and handoff documentation changed; production still matches the
qualified APK sources above. Physical large-text rotation, real IME resizing
and complete screen-reader behavior remain unqualified.
Independent source and retained-runtime reviews accepted the bounded final
matrix. The 97-member `council-round11-large-font-evidence.zip` retains all eight
runs, candidate sources and reviews; its archive and every member hash were
independently verified on DC. All coding, compilation and JVM tests stayed in
the connected environment.

Receipts include `council-round11-qualified-tests.json`,
`council-round10-qualified-tests.json`,
`council-round8-main-qualified-tests.json`,
`council-round8-sync-qualified-tests.json`, `council-round9-main-sync-qualified-tests.json`,
`main-update111-receipt.json`, `main-ui112-summary.json`,
`sync-update109-receipt.json` and `sync-ui110-summary.json` in the qualification
kit. The 49-member round-8 APK, 172-member JVM and 82-member round-9 integration
archives have independently verified copies on DC. Round 9's exact source and
retained JVM results received independent review; all failed fixture attempts
remain separate from passing test evidence. Main's 42 retained phone files and
Add/Cancel images also received independent review; the 43-member physical
archive (including its summary) has a verified copy on DC.
The goal remains active; production readiness is not established.

### Previous round-6 Android and Linux evidence

The round-6 council follow-up fixed three ordinary Android UI defects. Main
disarms a pending Back-to-discard confirmation when its window loses focus or
pauses, while retaining the appearance draft and pending save. Theme choices
reject input immediately while Apply is pending and expose disabled state.
Standalone and embedded Sync retain a folder draft's body scroll across Activity
replacement, wait for ready content, and let newer input supersede restoration.
Closing the draft resets its position.

The focused JVM checks passed in four serial runs: Main 17/17 on Robolectric
SDK 35 and 4/4 on SDK 28; Sync 7/7 on SDK 35 and 4/4 on SDK 28. All runs had
actual exit 0, no failures/errors/skips and unchanged sources. The original
Back, pending-Apply and lost-scroll failures were reproduced before applying
their fixes. Independent Sol/Astra reviews checked the changes and retained
failure/pass evidence. Fresh Main and Sync Debug/Release APK builds passed with
actual exit 0 and unchanged sources. Both pairs passed package identity,
API 28/37, ZIP alignment and exact component notices. Main completed R8 and its
five native libraries passed 16 KiB alignment; both releases passed vital lint.
Main's signed Release (`8b73f88145f6840f6baca495155237685b8f6191a83cabe58c7372dc09a13118`)
installed in place with the full package set, both QA apps and exact incoming
launcher preserved. Sync's new signed Release
(`c3a2e2f6ea6368b560f21b045d7c99a4d1812e78564bc5ec1991b4d6c826348e`)
also installed with those checks passing. Main's API 36 Settings run passed
Light preview, dirty-Back warning and Undo restoring Auto. A clean Back input
returned 0, but its immediate capture stopped at the helper's time reserve;
the next fresh observation showed Devices before Home restored the exact caller.
That failed capture remains recorded. This does not physically qualify the
sub-two-second interruption race or pending-save input; their JVM regressions
passed. Sync's new Release passed physical API 36 launch, Add folder, Name
focus and typing, Cancel and exact launcher return. Its draft disappeared,
the existing folder remained visible, and reviewed captures showed the editor
and dialog actions above the keyboard. Overflowing-content recreation remains
covered by JVM tests; this phone run did not exercise that case.

The Linux Name/Enter correction now follows the visible Retry Save action when
a folder is retained after a failed save. Its actual Iced keyboard-dispatch
test reproduced the old chooser behavior and passed on the fix; both affected
compact-form and valid-name keyboard/readability cases also passed. Each pass
was one exact test with exit 0 and unchanged sources. A later rustfmt change
only formatted the new assertion. The fresh x86-64 Linux Release package from
Sync `7973cf7` passed with exit 0, unchanged inputs, exact ZIP/executable checks
and all 311 observed-package notices. Its executable SHA-256 is
`54e60345030b026800e1a285878b948c827cd80a62236ef8cd5c7e152e374dfb`.
At 560×480, the same packaged executable retained draft text, selection and
focus through real private-system Light → Dark → Light changes. Replacement
typing proved focus retention; Escape cancelled and returned focus to Add
folder. Sync and Main both closed normally with exit 0, with no test children
left. A subsequent native run on this same executable selected an owned
nonempty folder with an overlong name, observed the exact validation error and
retained path, then corrected the focused Name editor. One Return saved that
folder without reopening the chooser or using a footer fallback. The saved row
appeared, and its name, path and Space ID matched after normal close and reopen
in a new process. Both Sync processes and Main exited normally with code 0;
the marker file was unchanged and cleanup left no test children. The driver
and its input/outcome rules received independent Sol/Astra review. These runs
qualify the software-rendered X11 session; Windows execution and macOS
build/runtime remain unverified. The retained native Retry receipt is
`council-linux-native-retry-summary.json`; its evidence archive has an
independently hash-verified copy on DC.
The final Sol source review and Astra artifact/native-evidence review found no
concrete discrepancy within that scope. Their round-6 reports are retained in
the qualification kit; this is a bounded review, not whole-product signoff.
These checkpoints do not establish production readiness. Receipts are under
`council-*`, `main-update105-receipt.json`, `sync-update106-receipt.json` and
`main-ui107-summary.json` and `sync-ui108-summary.json` in the qualification kit.
The 184-file Android evidence archive has a hash-verified copy on DC; coding and
compilation remain in the connected environment.

### Previous optimized-release evidence

Production readiness remains open. Main's final-6 optimized Release passed the
physical API 36 keyboard check and retained its focused search draft and selected
range through System-theme changes. The selection assertion completed in a
separate continuation of the same task; the original helper failure is retained
below. Standalone Sync's corresponding physical assertions have passed. Native
Linux workflow results are recorded below. Windows native execution and macOS
build/runtime remain unverified: the user confirmed that only Linux hosts are
available. These scoped results do not establish whole-product readiness.

The earlier Android theme follow-up preserves Main Settings search text,
selected characters, caret and focus across system-theme recreation. Standalone
Sync now retains its open folder editor across system Light/Dark changes.
A documented local Kotlin-UI adaptation preserves live selection endpoints
while native text handles are recolored, including animated updates; original
component notices remain intact. The affected Main suite passed 29/29 and Sync
passed 28/28, including API 28 and 35, with actual exit 0, no failures, errors
or skips and unchanged application sources. Final-3 Debug and Release builds
passed for Main `422e4adc3bcc0efb59be591ca72147f692dc80bd` and Sync
`727a2e40b13696646a60c90e1d20e4620f3fb74f`, with actual exit 0 and unchanged
sources. Both pairs passed identity, API 28/37, alignment and exact attribution
checks: all 34 Kotlin-UI files, Main's 86 Maven and 164 Rust build-input packages,
and Sync's 49 Maven artifacts. Main's five native libraries passed provenance
and 16 KiB alignment. Main Release completed R8; both completed vital lint.

The new signed Release APKs installed in place, preserving the package set,
both QA apps and exact incoming launcher: Main SHA-256
`4b06fcb240793c0b8e283b4f6a66b21ec5fa1bbc0afa3e9c7fe8c93733f4762c`
and Sync SHA-256
`2814f285e19e6725a237561759e7366e5f6de384a8f8b25858f560e7e68c0e29`.
Receipts are `main-update88-summary.json` and `sync-update91-summary.json`
under the local qualification kit. Main's ordinary Settings check then exposed
a defect: opening the search keyboard moved the editor out of the visible
viewport. The guarded text step sent no input. Theme testing was not started.
The original window could not complete its caller check within the claim;
a fresh restoration-only window returned to the exact launcher and released.
The defect and original incomplete attempt remain recorded in
`main-ime89-diagnostic.json`. Main now requests that the focused search editor
be revealed after its Settings viewport shrinks. The affected Main suite passed
30/30 with actual exit 0, no failures, errors or skips, and unchanged sources.
The new touch-input/inset case also passes on the old API 35 implementation:
it covers ordinary keyboard interaction but does not reproduce the observed
API 36 failure. Final-4 Main Debug/Release builds from
`b908c673a89b9df7286da8026dd4337043ff79b9` subsequently passed with actual exit 0,
unchanged sources, R8/vital lint and the same exact package, notice, native
provenance and alignment checks. Signed Release SHA-256
`d391c7281142bd0886189aca8b9b72be4acb7de0659ef74fbc33cfc495cd9842`
installed in place with the package set, both QA apps and caller preserved.
The physical API 36 check still failed: the keyboard reduced the Settings
viewport from 1,957 to 1,152 pixels, but Search requests disappeared below it.
No text was sent; Home returned to the exact incoming launcher, with no cleanup
debt. This candidate did not resolve the observed defect. Main's physical
System-theme draft check was still pending at that checkpoint.

The local keyboard test now advances the platform scroll animation between
frames and uses the phone's 432×960 dp layout, 40 dp top inset and 322 dp IME.
It still passes on API 35 with the unchanged final-4 production implementation;
this is broader interaction coverage, not a reproduction of the API 36 defect.
Both diagnostic runs passed 1/1 with actual exit 0 and unchanged sources.
Receipts are `main-ime-animation-red-1` and `main-ime-animation-red-2` (the
historical phase names do not imply a failing regression), plus
`main-update94-summary.json` and `main-ime95-summary.json` in the local kit.
All 97 selected final-4 build/test/signing files are covered by the verified
`android-retained-final-4-chain` archive and its three retained dependencies.

A subsequent Main-only candidate applies Kotlin-UI's existing Android 16
source-aware automatic-focus guard to the platform ScrollView. It suppresses
only the duplicate `View.onFocusChanged` rectangle request; platform child-focus
reveal and explicit caller rectangles remain enabled. The affected dashboard
and native-control suites passed 32/32, including an explicit four-argument
focus-request fallback on API 28 and 35, with actual exit 0 and unchanged
sources (`main-focus-rectangle-candidate-tests-2`). The preceding 30-case attempt
had one API 28 native-font extraction failure from temporary-disk exhaustion;
that original failed run is retained. Verified archived duplicates were retired
before the successful rerun.

Main final-5 Debug and Release built from
`69585c7fcb654d081c5db55fce72b13a5065a89e` with actual exit 0 and
`source-changes.json` equal to `[]`. The process, APK-check and signing receipts
are under `/dev/shm/centeral-kotlin-ui.nxkiudmo/evidence/main-native-apks-final-5`.
The APK SHA-256 hashes were verified.

- Debug `466b01f96970574b50311d3a357c9169da5fb5a7afa453bb275e5641be5340de`
- Unsigned Release `d0e51bb5a3b550179f83722750a07757e9f0c95f057127af375072f4794fbb6f`
- Signed phone-test Release `540e6e900890e6bca2b24e24b40f9f08aa6f009eba02bc83fd9c3e79de37a849`

The in-place update exited 0, the installed APK matched the signed Release
hash exactly, and the package set, both QA apps and the incoming caller were
preserved (`main-update97-summary.json`). Main96 originally exited 1 on the
helper's open-IME precondition. Its screenshot and metadata show the focused,
empty Search requests field above the IME after reopening final-4 Settings
(`main-ime96-summary.json`). Both summaries are in
`/workspace/.tmp/reverb-ui-migration-20261127`. The final-5 physical API 36
check still failed: opening the keyboard left Search requests outside the
visible hierarchy. No text was sent, and Home returned to the exact incoming
launcher with no uncertain inputs or cleanup debt (`main-ime98-summary.json`).
The focus guard did not resolve this observed defect. System-theme draft
retention remained pending at that checkpoint. The investigation then continued
into viewport resizing and scroll animation.


The next Settings candidate makes programmatic focus scrolling synchronous in
its owned viewport, preserving platform touch scrolling and flings. The
strengthened keyboard test settles tap-time scrolling, then checks immediately
after layout and on every animation frame. On unchanged final-5 code it failed
on the first frame: the visible post-layout editor moved below the viewport
(`main-ime-per-frame-baseline-1`, actual exit 1, unchanged sources). With the
Settings change, that case and 30 others passed. The remaining API 28 theme
case failed while extracting Robolectric ICU data because temporary storage was
full, before app assertions. An isolated retry passed both API 28 and 35 theme
cases with actual exit 0. All 32 unique affected cases have now passed on
identical application sources, with the original infrastructure failure retained
(`main-ime-candidate6-test-collation.json`). This proves the local animation
regression. Final-6 Debug and Release then built from
`fe6c2bc3ed1c7031b962d5ab4a91ae52f4da83d5` with actual exit 0, unchanged sources,
R8/vital lint and the same exact notice, package, native-provenance and 16 KiB
alignment checks. Signed Release SHA-256
`ed074d84397c7abea081fd7c976c8470bf1915b68ba956c1d248a43f59d198b2`
installed in place with the package set, both QA apps and caller preserved.
The physical API 36 first-keyboard check passed: Search requests remained
fully visible above the IME, accepted the harmless draft, and retained focus
and text. All five input commands completed with exit 0; Home restored the
exact incoming launcher, with no failures or cleanup debt. The parent reviewed
`typed.png`; receipts are `main-update100-summary.json` and
`main-ime101-summary.json`. The final-6 archive retains all 55 selected build
and regression files, with every member verified, plus a hash-verified DC copy.
Main's physical System-theme assertions subsequently passed through the original
attempt plus a separate continuation. Attempt 102 selected the whole draft,
requested Dark then Light, restored the original Dark mode and returned Home.
All six input commands completed with exit 0. Its helper exited 1 because it
mistook the ordinal among visible XML siblings for the editor's native index;
the saved Light XML retained the focused draft and the same native ancestry.
The original failure and mode/caller restoration receipts remain unchanged.
Continuation 103 resumed the same Main task and window, then sent only the text
`retained`, without selecting, tapping or refocusing the field. It replaced the
entire draft, proving that the selected range survived those theme changes and
the additional Home/resume. All continuation steps exited 0; the reviewed
screenshot shows the complete focused editor above the keyboard. Home restored
the exact incoming launcher and the short device claim was released, with no
uncertain input or restoration debt. No global appearance setting changed in
103. This is not an uninterrupted rerun of the theme helper. Receipts are
`main-theme102-summary.json`, `main-theme103-summary.json` and the verified
20-file `main-theme103-evidence.json.xz` bundle in the local qualification kit.
A final guarded cleanup cleared only that test search query and returned to the
exact incoming launcher. All four inputs exited 0; the parent reviewed the empty
field, and the claim was released with no uncertain input or restoration debt
(`main-cleanup104-summary.json`). Sync's own unsaved draft was already cancelled
in turn 99. No test draft remains in either app.


Standalone Sync's final-3 Release passed the physical System-theme draft
assertions: the same focused editor retained its text and selection through
Dark and Light, and typing replaced the selected text without refocusing.
The original system theme was restored. The runner exited 1 because its return
check required the original Launcher window token, which changed during theme
recreation. A separate input-free observation confirmed the same incoming
Launcher activity/task and restored theme; the original failed runner receipt
is retained alongside that evidence in `sync-theme93-summary.json`. No folder
was selected or saved. The final-2 workflow results below apply to the preceding
application sources. Production readiness remains open.

Production readiness is open. Final-2 Debug and Release APK builds passed for
Main `a282df0c0fe5d79c4591b02041c7f9b87985f7dc` (app code `15d5beb`,
embedded Sync `67ce9f0`) and standalone Sync
`67ce9f0be9d98acabc92b0d8752fcd3076a28810`, with actual exit 0 and unchanged
sources. All four APKs passed package identity, API 28/37, ZIP alignment and
exact attribution checks. Each includes all 34 Kotlin-UI notice/provenance
files. Main includes notices for 86 Maven artifacts and 164 Rust build-input
packages. Its five native libraries match their AGP inputs and meet 16 KiB
alignment. Sync includes notices for 49 Maven artifacts and has no native
libraries. Main Release completed R8, and both releases completed vital lint.

The signed Main Release SHA-256
`4e67cd8d1601d93a08dab2271a8442f1402b529602f1d75a5e9feaa48011ac43`
also installed in place, preserving the package set, both QA apps and the exact
launcher. Its separate nonempty Documents folder saved through the normal
Android picker. A verified stop/absence/fresh-process reopen retained the exact
name, raw folder URI, account, space ID, ownership and Send and receive mode.
Automatic local sync completed with “No changes” before and after reopening,
and the 74-byte marker's SHA-256 remained unchanged. The exact comparison and
source observations are retained in `main-phone-persistence-final-2` under the
local qualification kit. Each phone turn returned to the incoming launcher.
This verifies ordinary local persistence, not cross-device synchronization.
The signed Sync
Release SHA-256
`2b2301b84680c5af64a4b743f5a7475d677a72708add27a0ddfd09c60f3df089`
installed in place with the same package set, both QA apps and the exact
incoming launcher preserved. On the phone, Add a folder and Choose were enabled
with the optional group warning visible. The system picker saved a newly created
nonempty local Documents folder. After Main's update, Sync passed a verified
stop/absence/fresh-process reopen: the name, raw folder URI, account, space ID,
ownership and Send and receive mode matched. The 73-byte marker's SHA-256 was
unchanged. The exact comparison and source observations are retained in
`phone-persistence-final-2` under the local qualification kit. Read contents
and Change or delete contents were then saved for only that Sync folder through
Main's normal UI, preserving the other folder's choices and leaving group
sharing off. A further verified stop/absence/fresh-process reopen completed an
automatic local cycle with “No changes.” The final 73-byte marker hash was
unchanged. Exact setup, process, cycle and marker evidence is retained in
`sync-cycle-final-2` under the kit. The optional group-list warning remains
visible. No manual sync or cross-device synchronization was exercised. The
launcher returned.
The earlier companion pin `41b13fe986795e829f385af33eb5d31c81f2f834` added only
this qualification record to the tested Sync `67ce9f0` application sources.

Sync `67ce9f0` separates optional group-list availability from mandatory
account/folder discovery. Unavailable selected groups must be cleared before
choosing. Existing access checks are unchanged. The affected standalone Sync
suite passed 59/59 and Main's embedded
dashboard/folder suite passed 50/50, with actual exit 0, unchanged sources and
zero failures, errors or skips. An earlier Main notice-staging attempt stopped
before tests because Cargo was missing from PATH.

Local receipts are under `/dev/shm/centeral-kotlin-ui.nxkiudmo/evidence` in
`main-native-apks-final-2`, `sync-native-apks-final-2`,
`main-embedded-sync-ui-final-3` and `sync-native-ui-tests-7`. The in-place
install receipt is `/workspace/.tmp/reverb-ui-migration-20261127/sync-update56-summary.json`.
The final-2 outputs and reports are also retained in the verified
`android-retained-final-2` delta archive under that kit. Keep its
`android-retained-final-1` baseline: the delta manifest references both archives.
All 639 current logical files were checked against the retained content.

At the prior baseline, Main's ordinary Android suite passed all 182 cases with
no failures, errors or skips (actual exit 0, source unchanged). This includes
dashboard recreation, API 28/34/35 system bars, Android 9 startup/dialogs,
Settings icon and card pixels, managed folders, local integration views and
transfer layouts.
The transfer workflow passes compact light/dark and wide layouts, including
large text, receipt disclosure/keyboard focus and retained Recipient focus when
its model owner refreshes. Compact defaults now wait for current text metrics.
Sync6 passed all 57 selected cases, including its Android 9 folder dialog and
standalone header insets. These broader suite results are historical.

The original `main-native-apks-final-1` and `sync-native-apks-final-1` Debug and
Release builds passed with Main `15d5beb` and Sync `9a2b62c`. Package identity,
API levels, alignment, notices and Main native provenance passed. The earlier
Main memory-limit termination remains diagnostic evidence. On the phone, the
original optimized Main Release passed Light preview, dirty-Back warning, Undo
and clean Back, restoring Auto and the incoming launcher. Captures show a visible
Settings icon and the full public ID inside its card. Devices → Files (Folder
sync) → Apps → People → Devices passed with matching selected tabs and settled
headings. The separate native fixture passed its synthetic paused-transfer case
at 360×640 dp with double text size and the dark palette, including native
scrolling, complete references, retained disclosure/Tab focus and one accessible
Resume callback. The fixture closed and the original launcher returned.

On the Sync `9a2b62c` phone baseline, the Release installed in place preserving
the package set and QA app. Main showed all three saved local-folder capabilities
(create/manage resources, see resources and request managed folder sync), while
standalone Sync showed setup errors and no Add folder control after a verified
cold restart. The subsequent fresh reinstalls matched both original Release APK
hashes and preserved the final package set, QA apps and incoming launcher. Fresh
Main account creation reached Devices, Sync passed its Android setup prompt, and
Main saved all three capabilities. A verified standalone cold restart still
displayed “This operation is outside the app's approved permissions.” with Add a
folder disabled. Main's embedded Folder sync on the same account showed a clean
empty state and enabled Add controls. Shared Documents were outside those
operations.

The new x86-64 Linux Sync distribution built from published Main `76425148`
and Sync `9a2b62c` with actual exit 0. Its ZIP, extracted executable and manifest
matched, and all 311 compiled-package notices passed. In a private native
desktop session, a nonempty local folder passed keyboard draft/picker
cancellation, save and fresh-process reopen at the 560×480 minimum. The name,
path, account and space ID matched across launches; both showed a completed
local cycle. The marker's name, size and SHA-256 were unchanged. Both Sync
processes and the source-equivalent Main closed normally with exit 0; no owned
process remained. The native chooser's autocomplete required correcting its
location text before confirmation, using the keyboard in the same picker.
The test helper's full-frame guard also required fresh observations when the
Last Sync timer changed; rejected stale inputs were not app failures. This is
ordinary local persistence evidence, not cross-device synchronization evidence.
The source-equivalent Main also passed a separate native Settings appearance
check at 520×480 in a private profile: Light, Dark and System applied immediately,
Escape retained Dark, and Dark and System each survived a normal close/relaunch.
All three Main processes exited 0 and all owned processes were reaped. A
subsequent native 520×480 check selected explicit Light and confirmed it remained
selected after a normal close and fresh-process relaunch of the same private
profile. Both additional Main processes exited 0 and all owned processes were
reaped. A separate native 520×480 System-theme check then used genuine
GSettings changes and private desktop portal services: the same running Main
Welcome window followed light → dark → light, with matching typed portal values
2 → 1 → 2. Main closed normally with exit 0 and all owned processes were reaped.
The private session preserved the existing home variables and did not change
shared desktop settings. Its receipts and reviewed screenshots are retained in
`linux-system-theme-final-1` under the qualification kit. This verifies that
isolated Linux session, not every desktop environment. The first infrastructure
attempt and the earlier welcome-only attempt remain incomplete evidence.
See [migration status](docs/kotlin-ui-migration.md).
Earlier results below apply to their baseline sources. Linux is the only
available desktop host; Windows native execution and macOS build/runtime
remain unverified.

Standalone Sync also passed a native System-theme check at its 560×480
minimum. In the same focused window, genuine portal preferences changed
Light → Dark → Light while an open folder draft retained its text and selected
word. Typing replaced that selected word without refocusing. Escape cancelled
the draft and returned focus to Add folder on the empty page. Sync and Main
both closed normally with exit 0, and all owned processes were reaped. This
used isolated profiles and desktop settings; no folder picker or save was
performed. Reviewed captures and receipts are retained in
`linux-sync-theme-final-1` under the local qualification kit. The preceding
setup/resize failures remain failed evidence. This qualifies the observed
Linux session, not every desktop environment.

This is a source-only handoff. It preserves the needed source, lockfiles,
licenses and regression tests. Build outputs, credentials, generated files,
fonts and dependency caches stay outside Git.

## Obtain the matching sources

All three snapshots are branches of https://github.com/SmallThingz/centeral.
Clone them into sibling directories with these exact names:

```sh
git clone --single-branch --branch android-kotlin-ui-20261127-main https://github.com/SmallThingz/centeral.git centeral
git clone --single-branch --branch handoff-20261124-centeralssh https://github.com/SmallThingz/centeral.git centeralssh
git clone --single-branch --branch android-kotlin-ui-20261127-sync https://github.com/SmallThingz/centeral.git centeralsync
```

`handoff-sources.json` pins each companion commit and tree. Check out those
exact commits after cloning, even if the companion branches have advanced.
The Main checkout's HEAD identifies its revision. The manifest preserves
the original snapshot ancestry.

Main Cargo uses sibling Sync and SSH paths. Main Android includes Sync's
`android/feature` and test support. Keep the sibling layout even when building
only Main. Read each repository's AGENTS.md before edits. CI remains disabled;
this handoff does not authorize enabling it or publishing releases.

## Current product direction

Centeral connects devices and people with explicit access control. Native file
sending is separate from Syncthing-style folder synchronization. Other apps can
create sync points and share configuration through the convergent database API.
The main UI provides Devices, Files, Network, People and Apps, including tunnels
and Internet/VPN routing. SSH and remote desktop use external clients; do not
revive the superseded embedded-client UI. Their standalone source and legacy
opt-in regressions remain available.

The user wants a substantial improvement in visual finish and Android/desktop
consistency, with Tailscale and Syncthing as comparison points. Preserve accounts,
peer/group grants, folders, standalone app ownership and saved configuration.
Do not claim maximal throughput, conflict-free arbitrary file merges, or overall
product superiority from isolated tests. Database convergence and ordinary file
conflicts have different semantics.

## Ordinary application checks (updated 2026-11-27, Australia/Brisbane)

Current user direction limits this continuation to ordinary builds, UI and
local file/storage behavior. Network qualification, SSH/VPN actions, and
security auditing or testing are outside this continuation.

Coding and compilation run in the connected cloud environment. DC is used for
physical Android checks when needed. Verified source checkpoints are pushed
regularly to these handoff branches; generated artifacts remain local.

### Prior ordinary-goal completion status

The earlier ordinary application goal passed on its recorded baseline. That
baseline includes the folder-setup guidance fix and GPL packaging changes.
The following entries preserve the scope and outcomes of those checks.

| Area | Completed checks |
| --- | --- |
| Android Main and Sync | Final Debug and Release assembly, exact packaged notices, package identity, 16 KiB alignment and native-library provenance. |
| Physical Android | Disposable Main/Sync clean installation, Main account creation, Sync discovery, normal local folder setup and save/cold reopen in both apps. |
| Linux | Main Desktop/TUI and Sync release builds, five focused ordinary regressions, native local UI and empty-folder save/reopen. |
| Windows | Main Desktop/TUI and Sync cross-builds and static executable/import checks. |
| Licensing | First-party GPL-3.0-only, matching Reverb; third-party notices preserved; actual Android notice assets and resolved Linux/Windows desktop notice collections verified. |

The final APKs use Main `61b006c` and Sync `09873e0`. Main's later `534082b`
checkpoint changes desktop notice packaging and documentation only. Its Android
and native application sources are unchanged. The APK rebuilds reuse verified
native producers; the new setup-message behavior has three passing focused JVM
tests. Physical phone flows used the previously qualified runtime before the
final notice/message-only packaging; these final APKs were not retested on the
phone. The artifacts and detailed records are retained locally, outside Git.

Native Windows runtime and macOS build/runtime checks remain unverified.
Cross-device synchronization, network/security qualification and SSH/VPN
functionality are outside this goal. The retained full Android lint results
contain seven findings in excluded network/VPN sources and no ordinary findings;
a new full lint pass is not claimed. Linux artifacts require at least GLIBC 2.35 for Desktop
and Sync, and 2.34 for TUI; older systems are unqualified.

### Earlier checkpoints and detailed evidence

The early results below qualify retained working-source inventories, which
contain earlier uncommitted changes. They are not claims that each partial Git
checkpoint has independently passed the complete build. Published checkpoints
include Main's Sync package visibility, complete saved-record publication and
source-preparation helpers, plus Sync's desktop focus and paging regressions,
bounded local case-change journal reads and Android UI test refinements.
Main's later picker checkpoint also restores retry after an unavailable picker
and preserves file review state across a rejected share or a restored result.
The corresponding focused source hashes were checked against the retained
passing results. Remaining working changes must be reviewed separately.

The latest Sync checkpoint retains oversized case-change recovery records and
original folder contents. Its regression passed in the retained core run
(182 passed, one ignored). The Android test refinements wait for an enabled
folder name field, check the full historical status label, and record fixture
mutation diagnostics. Their exact file hashes match the retained 488-test JVM
pass. Earlier intermittent extra fixture mutations have no established cause;
the diagnostics are not a claim that their cause was fixed.

Further source checkpoints preserve local database format handling and desktop
accessibility names. A build without Corestore now rejects a Corestore directory
before creating legacy storage beside it; existing legacy values still reopen.
The eight published files match the retained three storage regression passes
and twenty Corestore interoperability passes. Desktop headings, paragraphs and
status text now expose explicit accessible names. The two corresponding files
match the retained 62-test pass and strict Clippy result. These historical checks
used the combined working-source dependencies; the partial Git checkpoints are
not independent release qualifications.
The database checkpoint `df0c769` subsequently passed all three storage-format
tests from isolated committed sources with its own committed lockfile and
offline dependencies. Cargo and the resource-bounded local runner both exited
0; no test was ignored. The Corestore and desktop accessibility evidence above
remains the retained combined-source qualification.

- **Linux Main Desktop and TUI.** Both release builds passed. At 520×480,
  Desktop UI checks covered account creation, Devices, Files, cancelling Add
  folder, People, Apps and a return to Devices. Desktop closed with exit 0.
  TUI checks covered account creation, Overview, Apps and People. Quitting
  restored the terminal modes and alternate screen and returned exit 0.
  A later source checkpoint preserves two compact Files-card spacing changes
  that keep Choose local folder within the initial 520×480 viewport. The exact
  patched file matches a retained passing keyboard/viewport regression covering
  light and dark at 520×480 and 900×600. The earlier committed layout extended
  the button 5.7 logical pixels below the viewport. This is retained combined-
  source evidence; the partial Git checkpoint was not independently rebuilt.
- **Linux standalone Sync.** The release build passed. In the combined Main/Sync
  run, OCR missed the Add a folder button text. Visual review confirmed the
  button and the ready, empty view at 560×480. Separate local UI checks verified
  picker cancellation and persistence of a saved empty-folder entry after
  reopening. Attachment remained unconfirmed and the status read “Not synced yet”.
  A subsequent connected Main/Sync run saved a fresh empty folder under the
  confirmed account and reopened it with the same name, full path, Space ID and
  account. Sync remained ready; its displayed Last sync was “Just now” before
  reopening and “19s ago” afterward. The local status reported “No changes
  needed on this device”. Both Sync launches and Main closed with exit 0, and
  the fixture remained empty. This verifies local persistence with the account
  attached, not remote synchronization.
- **Main Android builds.** All three focused picker JVM tests passed, including
  cold restore with a file selected. The arm64-v8a debug and release native
  builds passed. The saved-record initialization change then passed 13 focused
  JVM tests: ten requester-journal cases and three process-owner cases, with
  zero failures, errors or skips. Its debug and release APK assembly and lint
  also passed. Those builds reused the qualified native libraries after a full
  source inventory confirmed that native inputs were unchanged. Lint reported
  38 debug warnings and 39 release warnings, with 8 hints and zero errors or
  fatals in each variant. Both current APKs passed the manifest, packaged JNI
  and 16 KiB alignment checks. A private release copy signed for device testing
  passed the same checks and retained every ZIP entry payload. Earlier failed
  dependency-resolution attempts and the original release runner loss remain
  recorded separately from these completed runs.
  Three additional ordinary picker JVM methods subsequently passed with zero
  failures, errors or skips: retry after Android reports no picker activity,
  preserving the current review when a second share is rejected, and retaining
  a synchronously restored result until the activity resumes. An initial run
  stopped at its disk reserve before test completion. The successful local
  continuation reused its compiled outputs and explicitly placed the test
  worker's temporary files in the available memory filesystem. An intermediate
  runner-property check failed before tests and remains recorded separately.
  A later isolated five-method file-handling run passed the destination-mode
  regression and two descriptor-lifecycle methods. Two other lifecycle methods
  failed with a test-shadow class-cast error. Only the destination implementation
  and its passing regression were published in that checkpoint. The subsequent
  four-file test-fixture correction explicitly maps the ContentResolver wrapper
  and refreshes the reused Android test sandbox's OS wrappers. A fresh isolated
  offline run passed all five selected methods with Gradle exit 0, including all
  four default/owned descriptor transitions in the same sandbox. The original
  two failures remain recorded separately. This is a selected five-test pass,
  not an independently rerun full Android suite.
  Main's subsequent refresh after the shared Sync guidance/discovery changes
  passed both debug and release assembly and full lint with actual process
  exits of 0. Lint retained 38/39 warnings and 8 hints, with zero errors. Both
  artifacts passed identity, normal Sync package visibility, unchanged packaged
  native-library and 16 KiB alignment checks. A private release test copy passed
  the same checks and retained every ZIP entry payload. It then installed in
  place with app data, QA apps and the incoming launcher preserved. A separate
  cold launch retained the exact Main folder name and full local path across
  two settled observations, reported a fresh local No changes result, and kept
  Sync now and Pause enabled. The normal Available folders section also showed
  the Sync test folder with Set up folder enabled. The final PNG independently
  confirmed both rows. The existing Shared folders recovery notice was preserved;
  this check neither resolved nor hid that separate missing-record issue.
- **Saved-record initialization.** A new requester record is now written and
  synced in a preparation directory before the complete directory is published
  into the inventory. Interrupted preparation remains outside that inventory.
  This prevents a normal interruption from exposing the formerly possible empty
  record directory. Existing missing records are preserved and still reported;
  the change does not silently discard them or claim to repair them.
- **Android phone.** After a cold restart, Main debug showed the same account
  and device. Files opened empty, and cancelling a blank Add folder draft
  returned to empty Files. Cleanup restored the launcher and preserved the QA
  apps. The private release copy then installed over Main debug with its app
  data preserved and passed the same cold-start/account/empty Files and blank
  draft cancellation checks. A typed draft also cancelled correctly and reopened
  blank. The normal system folder picker opened, and Back followed by Cancel
  returned to empty Folder sync without selecting a folder. The picker helper's
  early foreground check failed during the activity transition; subsequent
  observation and cleanup confirmed the actual UI outcome without replaying
  the tap. These checks used the prior qualified release copy.
  Standalone Sync debug installed fresh, cold launched, and completed Android's
  normal Centeral access prompt. It then displayed “This app needs permission
  review in Centeral” with Add a folder disabled. Main's Apps page showed the
  corresponding CenteralSync request and its normal review dialog. That first
  inspection ended with Cancel and made no changes. All completed phone turns
  restored the launcher and preserved the existing QA apps and task app data.
  The current saved-record release test copy then installed over Main with its
  data, Sync, QA apps and exact incoming launcher preserved. That update did
  not launch either app. A subsequent cold start showed the same account and
  Devices page. The setup helper's first three observations still showed the
  loading spinner, so it stopped before any tap; later observation confirmed
  the ready page, and cleanup restored the launcher. Setup was not attempted in that turn.
  The next attempt reached Apps, but Main displayed the installed CenteralSync
  as unavailable and disabled Review permissions. One normal Apps refresh kept
  that state; no review, checkbox or save action was sent. Cleanup again
  preserved the caller and app data. Main's manifest now declares visibility
  of the matching Sync companion for normal and QA builds. This packaging-only
  change passed fresh debug and release assembly and lint, with zero errors or
  fatals and the same 38/39 warnings and 8 hints. Normal merged and packaged
  manifests contain `com.smallthingz.centeralsync`; the QA manifest contains
  `com.smallthingz.centeralsync.qa`. Both APKs passed identity, packaged native
  library and 16 KiB alignment checks. A private release test copy retained
  every ZIP entry payload and installed over Main with app data and the caller
  preserved. Main then recognized the installed Sync companion while Sync was
  stopped. The normal review saved the three requested app capabilities, and
  the settled Apps page displayed them under Saved capabilities. Cleanup returned
  to the incoming launcher and preserved the QA apps. Two earlier host preflight
  checks refused entry before any device command; no UI actions were replayed.
  A subsequent cold Sync launch reached the normal empty view with Add a folder
  enabled. The check completed with the exact incoming launcher, app data and
  QA packages preserved. Standalone Sync subsequently saved a new empty local
  Documents folder through the normal picker and confirmation. A cold restart
  retained the same name and full local path, with no second save. The settled
  view also displayed “This operation is outside the app's approved permissions”
  and “No sync recorded”; persistence passed, while the complete setup flow
  remains unresolved. The first post-save PNG caught the updating draft before
  its later XML showed the saved row; the cold-restart PNG independently shows
  the persisted row and error. Neither observation is a successful sync claim.
  Main then discovered that Sync folder under Available folders, marked
  “Not set up here”. An older empty-list check stopped before creating a draft
  or folder. A fresh check accepted that known available entry, saved a separate
  empty Main Documents folder, and observed its local row across two settled
  observations. The row reported “Last local sync … No changes”. Main then
  cold-reopened the same name and full local path without a second save. Its
  PNG shows the persisted row during the local refresh; the subsequent XML
  shows the settled “No changes” result. An earlier observation helper rejected
  the normal Devices search field before navigation; that incomplete attempt
  remains separate from the successful restart check. All these turns restored
  the exact incoming launcher and preserved app and QA data; both empty test
  folders remain saved.
  Sync's subsequent source checkpoint replaces the generic setup denial with
  instructions for the existing Main Apps review screen, naming the operation
  that failed. An isolated test from the committed Sync sources plus this patch
  passed: guidance survives reopening, the saved folder remains, and retry after
  normal review does not register duplicate resources. Its Gradle process exited
  0. A second isolated run retained the previously qualified Android runtime
  inputs and added the two published guidance files. Its selected regression,
  debug assembly/lint and release assembly/lint all exited 0. Both variants had
  zero lint errors; APK identity, unchanged native payloads and 16 KiB alignment
  passed. The debug signer matched the installed test copy. An earlier debug
  attempt stopped at the local memory guard and is not counted as a pass.
  Normal phone review then saved Read and Change contents for the exact empty
  Sync test folder and its two records. The other folder and sharing choices
  were unchanged. A subsequent cold launch retained the saved folder and its
  final XML reported a completed local sync with no changes. The general error
  banner and unverified-access label remained, so full setup is still open.
  That PNG preceded the final XML and captured the updating view. The newly
  qualified guidance APK then updated Sync in place, preserving app data, QA
  apps and the exact launcher. Two subsequent settled observations showed the
  new Read-contents review guidance, the same saved folder and its earlier local
  no-change result. Discovery still left the folder-access label unverified and
  normal row controls unavailable. A separate Main-created folder remains
  unreviewed by standalone Sync. The subsequent source fix omits only an
  unattached folder with that specific review response and continues discovery
  for other readable folders. It retains their returned read/write flags and
  keeps unexpected failures visible. Six focused discovery tests and the
  existing setup-guidance regression passed in one local Gradle run. Fresh
  standalone debug and release assembly/lint also exited 0, with zero lint
  errors (33/32 warnings and 7 hints). APK identity, unchanged native payloads
  and 16 KiB alignment passed. The debug APK updated Sync in place, preserving
  app data and the caller. On the next cold launch, both settled observations
  retained the exact saved folder, cleared the review error and unverified label,
  enabled Sync now and Pause, and reported a fresh local “No changes” result.
  The final PNG independently confirmed that ready view. The observation helper
  retained two false flags because it expected the unavailable view's older
  status caption; offline review verified the ready view's actual “Last local
  sync” caption and newer timestamp without replaying phone actions. The exact
  incoming launcher and own/QA app data were preserved. Standalone normal setup
  and local folder reopening now pass for this retained working-source build.
  These checks do not qualify remote sync.
  The interrupted earlier run
  reported a successful debug build but lost its process-completion receipt;
  the fresh run above has complete actual process results for all three phases.
- **Committed Android Sync source.** A focused cleanup fix now includes local
  sync setup in the existing activity-finalization block. The unfixed committed
  source failed a dedicated test because the folder remained busy after setup
  threw; the same test passed with the fix, while preserving the original error.
  The isolated source then passed all eight selected methods: that local UI
  regression, six discovery cases and the setup-guidance regression, with zero
  failures, errors or skips and actual Gradle exit 0. All 85 prepared Android
  source/build files were checked against the published Git contents. Debug and
  release assembly and lint both passed on that frozen source, with actual
  Gradle exit 0 and zero lint errors (33/32 warnings and 7 hints). Independent
  package checks confirmed identity, native payloads and 16 KiB alignment. A
  private release test copy retained all 140 unsigned ZIP entry payloads and
  passed the same package checks. It then updated Sync in place, preserving
  existing app data and the caller. A cold launch retained the exact saved
  folder; both settled observations showed enabled Sync now and Pause controls
  and a fresh local "No changes" result. The final PNG independently confirmed
  the ready view. The initial loading observations included a temporary
  bootstrap message that cleared before those settled observations. The check
  made no folder saves or display inputs and restored the exact caller and
  own/QA app data. This qualifies normal setup and local folder reopening for
  the committed standalone release; remote sync remains outside this check.
  An earlier local Gradle configuration failure occurred before the test task;
  its original result is retained separately from these completed runs.
- **Windows Main and Sync.** Both ordinary release builds passed. Main used
  its full default features and normal release profile. Both copied executables
  passed static import classification with no unresolved module names or
  external MinGW DLLs required.
- **Committed Main source and pending checks.** A fresh arm64 debug native build
  and debug APK assembly passed from the pinned published inputs. The packaged
  native library matched its fresh producer, and the APK passed the identity
  and 16 KiB alignment checks. A narrow annotation for the public keyboard
  dispatch override removed three ordinary UI lint findings. Full debug lint
  still exits 1 with seven errors in the excluded network/VPN code: six API-level
  findings and one foreground-service manifest finding. Those sources remain
  unchanged; this is not a full lint pass. All 21 selected JVM regressions then
  passed with zero failures, errors or skips and actual Gradle exit 0. The fresh
  release native build and APK assembly subsequently passed in the connected
  environment. Full release lint also retained exactly the seven excluded errors,
  with zero ordinary errors; this remains a scoped result, not a full lint pass.
  Both APKs passed identity, normal Sync visibility, native-producer and 16 KiB
  alignment checks. The private device-test release copy passed signer and
  payload-preservation checks. The preserving physical Main update and Main
  cold folder reopen passed with existing data and caller state preserved. The
  subsequent cold Sync reopen retained its saved folder but failed normal setup:
  “Centeral has not been bootstrapped” appeared and Sync now/Pause were disabled.
  The original test completed and returned the caller; that does not count as a
  functional pass. Startup ordering is under investigation in the connected
  environment; the earlier passing Sync test used a different Main native build.
  A separate cold launch with the same new APK pair then reached normal ready
  controls and a fresh local result without a manual refresh. The earlier failure
  remains valid: startup is intermittent. The request-context acquisition fix
  now waits for an active lifecycle lease to restore the runtime. Its four local
  lock regressions pass; the old acquisition behavior fails the waiting case.
  From published source `4c9b6cc`, the fresh arm64 debug native build and debug
  APK assembly subsequently passed with actual exit 0. The release native build
  stopped at the 7168 MiB working-memory guard with actual exit 143; the outer
  runner exited 2, and this attempt is not a pass. Its remaining children exited
  and the owned source/partial target were preserved. A separate release-only
  continuation used a 768 MiB Gradle heap for native compilation, retaining
  the 1536 MiB package-build heap and unchanged Rust profile/options. Both
  release processes passed with recorded actual waits and exit 0; source
  inventories matched and the owned build root was retired. The final outer
  tool response was truncated, so its exit is unavailable and is not asserted.
  Independent debug/release APK checks passed, including native payloads,
  normal Sync discovery metadata and 16 KiB alignment. The private release
  test copy is SHA-256 `968d4ae3b99cd337ebf994237dd13b5ab4323281efd3b13e5e8df2ba78eef0df`.
  Assembly ran its standard release lintVital tasks; no fresh full-lint or JVM
  invocation is claimed. The unchanged Android source retains the earlier
  21 JVM passes and seven excluded full-lint findings. The test APK then updated
  Main in place, preserving Main/Sync data, QA packages and the launcher. Main's
  saved folder reopened with a fresh local result. Two separate cold Sync
  launches, both starting with Main and Sync stopped, showed the saved folder,
  ready controls, no bootstrap error and newer local results without refresh or
  setup input. The four lock regressions and these two physical observations
  support the startup fix; they do not prove the race can never recur. The
  separate pre-existing shared-folder recovery notice remains unresolved below.
  A later fresh empty Sync folder was saved through the normal Android picker.
  The exact new name and full local path appeared in two settled observations,
  with Sync now and Pause enabled. Its first local sync did not complete:
  the app displayed instructions to review Read contents for this folder in
  Centeral, and the new row showed “No sync recorded”. The older folder still
  showed a fresh No changes result. A separate cold launch retained the new
  name and full local path in two settled observations; the review guidance
  and “No sync recorded” state remained. No permissions were changed. These
  observations confirm save/reopen persistence, not first-sync completion.
  The interrupted picker from earlier attempts was closed through normal Back
  navigation and Cancel folder selection; existing folders and app data remained
  intact. All these phone turns returned the incoming launcher.
  Two earlier native attempts stopped at the memory guard with actual child exit
  143 and no OOM event; neither is credited as a pass.
  Historical APKs used additional uncommitted runtime changes and remain distinct
  from this published-source qualification. Fresh desktop qualification now
  uses the committed native inputs; earlier desktop results used working-source
  inventories. Linux's test compilation completed
  within the existing 8 GiB environment after removing the runner's early 7 GiB
  cutoff and setting only Main's test package to eight codegen units. That
  invocation selected the library target for a desktop-only method, so it ran
  zero tests and is not a regression pass. Desktop UI tests require
  `--bin centeral`; the TUI regression belongs to `--lib`. The corrected local
  continuation subsequently passed both selected regressions: visible TUI
  navigation after resizing, and Desktop Files cancel restoring keyboard focus
  with Enter reopening the editor. Each ran exactly one test, with no failures
  or skips. All three selected Sync regressions also passed with one test each
  and no failures or skips: minimum-size folder form visibility, retaining a
  saved folder after first-sync failure, and preserving drafts when reopening
  Add during a background sync. Main's normal Linux release command subsequently
  exited 0 and retained both Desktop and TUI executables. Both passed the retained
  source, default-feature, release-profile and 64-bit ELF checks. The existing
  8 GiB environment completed the build with no new OOM event; release
  optimization settings were unchanged. Sync's normal release build also exited
  0 and passed the same source/default-feature/profile/ELF checks. The local
  build runner completed with actual exit 0 after all nine Cargo invocations;
  the two test-listing calls earn no regression credit. The new TUI executable
  then displayed Welcome at 80×24 and exited 0 after one `q`, with terminal
  modes restored and no forced cleanup. The new GUI save/reopen check also
  completed with actual runner exit 0. At 520×480 Main created an account and
  reached Ready for local apps; at 560×480 Sync discovered that account,
  canceled a draft and a native picker, saved one empty local folder, and
  reopened with the exact same name, full path, Space ID and account. Its
  LAST SYNC label showed Just now before and after reopening; the saved view
  also reported No changes needed on this device. Main remained alive between
  both Sync launches. All three app exits were normal exit 0, and the fixture
  remained empty. Picker navigation used visible mouse controls after the
  helper's keyboard commands produced no visible change; keyboard navigation
  is not qualified by this check. The first usable run stopped when a picker opened during
  screenshot capture; no folder was saved, and its failed result is retained.
  The helper now discards that observation and requires a fresh inspection;
  three isolated helper regressions passed, and the fresh run completed after
  that correction. Static loader inspection of these exact GNU/Linux artifacts
  lists `libgcc_s.so.1`, `libm.so.6`, `libc.so.6` and the x86-64 loader. Their
  highest non-weak GLIBC version requirements are 2.35 for Desktop and Sync,
  and 2.34 for TUI. This does not qualify an older distribution or the desktop
  libraries loaded at runtime. Sync's Linux chooser also needs a working
  desktop portal or its Zenity fallback; that prerequisite is now documented
  in the Sync branch's README. Windows target dependencies were fetched with
  both committed lockfiles unchanged. Main's normal Windows GNU release command
  subsequently exited 0 and produced both Desktop and TUI executables. Both
  passed the committed-source, default-feature, release-profile and AMD64 PE32+
  checks. Regular and delay imports were inspected; the delay tables were empty
  and no import remained unclassified. This local build stayed within the
  existing 8 GiB environment with no new OOM event. Sync's normal Windows release
  command subsequently exited 0 and passed the same source, profile, PE and
  import checks. The complete runner exited 0; all 17 original subprocesses
  completed successfully, and all three retained executable hashes and file
  identities matched during the final review. These are build and static
  artifact results, not Windows execution or distribution packages.
  Native Windows and macOS runtime checks remain unverified.
  A later Main release cold start showed “Shared folders · New copies paused”
  on the empty Files page. The normal recovery dialog reported one Browsing
  issue: “A saved record was missing during the check.” The initialization defect
  above is consistent with that symptom, but the phone record's cause has not
  been established. Closing the dialog restored Files and then the launcher;
  no saved records were reset or modified to bypass the notice.

The owner selected `GPL-3.0-only` for first-party code, matching the explicit
license declaration in SmallThingz/Reverb's `.fdroid.yml`. Main, Sync and SSH
now include the standard GPLv3 text and their own project notices. Imported
components retain their existing licenses. Cargo metadata checks passed for
all three workspaces without changing their lockfiles. Sync's notice list
contains `LICENSE` and `NOTICE`. Real Gradle notice staging passed for Main,
its embedded Sync library, and standalone Sync in Debug and Release, with
byte-identical output. Main's original outer exit could not be recovered;
its Gradle success log and exact outputs are retained. Standalone Sync's
original command exited zero. Eight focused staging fixtures and fifteen
notice-packaging regressions passed. Imported components cannot inherit the
first-party GPL through an ancestor-directory fallback; their own license
texts and attribution are packaged separately.

The owner also authorized uninstalling and reinstalling the disposable Main
and Sync test apps. Both removals and both fresh installations succeeded on
the physical Android phone. The QA package metadata and incoming launcher
activity/window were unchanged. The old test-app recovery record above is
historical; fresh app state is the current baseline. Production signing keys
and preservation of these disposable test installations are not prerequisites
for continuing ordinary app testing.

On fresh app state, Main completed normal account creation and showed this
Android device. Sync requested ordinary app access; Main saved exactly the
three capabilities for app-owned resources and managed folder sync. A later
refresh requested group discovery; enabling the existing Manage groups and
membership capability through normal UI made the empty folder page ready.
The system picker showed the owned `000CenteralCheck-Sync4cLocal02` fixture
empty. Normal folder confirmation saved `Sync 6c02ee`, and returning from the
launcher retained that same row. Normal Read contents review saved three
read resources for that folder.
The subsequent refresh and one explicit Sync now each reported “The original
folder execution admission ended.” That read-only setup attempt did not sync;
the failure was preserved for ordinary setup diagnosis. The incoming
launcher was restored; no synthetic app records were used.

A subsequent normal review enabled Change or delete contents for that same
empty folder, retaining Read contents and leaving Share with groups off.
Refresh then recorded a successful local sync with No changes. An owned-app
force-stop and explicit cold launch retained the same saved folder and again
showed a successful local sync. This confirms the default Send and receive
setup requires the folder's read and write grants. Sync commit `09873e0` adds
a mode-specific setup message for this failure and documents the normal setup.
Its three focused JVM tests passed with zero failures, errors or skips and an
actual Gradle exit of zero; unrelated errors retain their prior messages.
No cross-device synchronization or excluded networking feature is qualified
by this local empty-folder check.

Main's Files page also discovered that same account-owned sync space. Normal
setup selected the separate empty `000CenteralCheck-Main17668818` fixture and
recorded No changes. After an owned-app force-stop and cold launch, the account
and saved folder remained, and Files again recorded No changes. The system
notification prompt was declined, and the incoming launcher was restored.
This covers Main's embedded folder setup and cold reopen on fresh app state.

Actual Linux and Windows Sync first-party notice ZIPs passed byte checks with
the previously qualified executables. Those notice ZIP checks do not qualify
complete standalone third-party redistribution bundles. The Windows notice layout fixture also
passed. Main's resolved desktop notice collection then passed for all 486
packages in the qualified Linux build and all 437 in the Windows build. Four
Windows imports needed their own upstream texts: AccessKit Windows,
clipboard-win, gl_generator and khronos_api. Their exact-package supplements
preserve upstream attribution and licenses. Three focused notice regressions
passed. The production scripts' exact metadata options also collected all
494 Linux and 420 Windows packages with no missing notices; source and output
bytes matched. These are metadata and notice-copy checks, with no new native
build, helper execution, installer or runtime qualification. The supplements
were checked against their published archives and pinned upstream sources;
existing registry notices were byte-checked against the retained cache, not
redownloaded and independently revalidated. A Main Release APK from
`d9c6703` with Sync `2c9618d` built with actual exit zero and passed exact notice
bytes, package identity, JNI provenance and 16 KiB alignment checks. That
packaging build reused the verified native libraries. The final Debug and
Release packages incorporating the setup-message fix subsequently all passed
with actual build and checker exit zero. Each APK contains exact approved
Main/Sync notice bytes as applicable, has the expected package identity and
16 KiB alignment, and preserves the qualified native payloads. Final APK hash
prefixes are Main Debug `c272a9954e21`, Main Release `0e933ba4b39a`, Sync Debug
`7008cafe3e4a`, and Sync Release `a4eec98604b1`.

An initial Main Debug packaging attempt hit the connected environment's memory
limit. Separate compilation and assembly processes, using in-process Kotlin,
passed with the project heap and release profile unchanged. One Release
assembly was interrupted by an agent-session loss and earned no success credit;
the subsequent parent-owned assembly completed with actual exit zero. Both
Sync variants then passed serial compilation, assembly and checking. No new
native Rust build, full lint run or phone retest is claimed by this final
packaging step. Four final APKs, the earlier baseline APK and their small
records were copied to durable local storage with exact byte/hash verification.

## Historical qualification and excluded work

These are concise historical results, not tests rerun for this publication.
Generated evidence and binaries were intentionally excluded at the user's
request. Use source tests and fresh, isolated fixtures for new changes.

- Desktop Files selected-peer attribution and duplicate permission identity
  fixes were qualified with rendered and keyboard checks at 520x480. Stable
  formatting and strict checks passed at that source revision.
- The final Linux release built and passed isolated native Welcome and ordinary
  Close checks. Windows built and passed static checks; no Windows-native
  runtime pass is asserted.
- Android Sharing dark theme at 2x font scale and Send lookup recovery were
  qualified. The QA app was updated in place once with its UID and 17 persisted
  grants preserved. Debug and unsigned Release packages also built. No device
  session or build owner is carried over to this handoff.
- Native sending, paired folder/config synchronization, ACLs and IPv4 routing
  have scoped historical passes. Five ordinary 16 MiB sends completed; one
  same-subnet direct sample measured about 4.74 MiB/s at the sender. This is not
  a throughput ceiling or per-packet route proof.
- A private 2 ms receive-batching experiment was rejected. Its first controlled
  case timed out without enough timing detail to assign cause. A separate four
  transfer encrypted-loopback comparison completed correctly but both candidate
  arms were slower. Production immediate flushing is unchanged. Do not revive
  the rejected experiment or label it a production fix.
- Small opt-in source overlays for the final Apps, Files, Sharing and Send
  checks are in `qualification/fixtures/`. Their README states ordering and
  scope. They are not automatically wired into normal builds.

Earlier ordinary-workflow checks did not establish whole-product qualification.
The current readiness goal remains active. Historical network/helper/router
prerequisites remain outside the user-authorized scope of this continuation.
Native Windows runtime, a usable macOS SDK/linker
and runtime, and an enabled semantic accessibility session were unavailable for
qualification. The earlier network results are historical; this continuation
did not repeat or extend them. Previous browser and process-access refusals
remain in force; do not retry or route around those denied operations. New
work should continue the active objective above within these recorded limits.

Before device or GUI work, inspect actual current use. Shared phones use short
turns: the first actual user retains control and contenders back off. Never
replay uncertain input, reset user data, stop foreign jobs or restart shared
infrastructure. No old PC PID, device lease, QA identity or session receipt is
valid authorization in a new environment.

## Build preparation

Use the checked-in Cargo/Gradle manifests and lockfiles, plus `README.md`,
`docs/android.md` and each companion README. Download normal dependencies into
local caches; do not commit them. Start with low build parallelism and inspect
actual memory pressure rather than starting overlapping build fleets.

The font is intentionally omitted. `src/startup.rs` and the caption generator
expect `assets/SpaceGrotesk.ttf`: qualified SHA-256
`cd2f8455099d37a7962b71dac82e9af434b7095f18c28d507c6f951eae25470a`.
To reproduce it, use the designer's variable font from
`https://raw.githubusercontent.com/floriankarsten/space-grotesk/9d2b5fabceb942f139281d5cb2f0b895add8d5f7/fonts/ttf/SpaceGrotesk%5Bwght%5D.ttf`
(input SHA-256 `acad6de1fc93436f5c0f1f4137751ef04f1aea3063e7036535970ffcfbd79f72`).
With FontTools 4.67.0: load TTFont with `recalcTimestamp=False`, call
`instantiateVariableFont(font, {"wght": 400}, updateFontNames=True)`, save and
reopen with `recalcTimestamp=False`, then call `font["glyf"][name].recalcBounds(font["glyf"])`
for each glyph and save. The resulting 88,300 bytes must match the output hash.
The SIL license and generated caption SVG are retained as small text assets.

Companion Gradle launchers expect `android/gradle/wrapper/gradle-wrapper.jar`.
Download from
`https://raw.githubusercontent.com/gradle/gradle/d536ef36a19186ccc596d8817123e5445f30fef8/gradle/wrapper/gradle-wrapper.jar`
and verify SHA-256
`498495120a03b9a6ab5d155f5de3c8f0d986a449153702fb80fc80e134484f17`.
This is the existing 8.9 wrapper launcher; the companion properties select the
9.5.0 distribution. Main uses an installed Gradle instead. No wrapper upgrade
was made during publication.

The four omitted PNGs in vendored Winit are only needed for its own window
example, not the Centeral app. They can be restored from upstream commit
`e9809ef54b18499bb4f2cac945719ecc2a61061b`, `examples/data/`.
The decorative process-wrap logo and unreferenced binary VTE demo are omitted.

Do not confuse building packages with runtime qualification. Rebuild required
artifacts locally, use owned isolated state for checks, preserve real user data,
and report exact tested revisions and remaining dependencies honestly.
