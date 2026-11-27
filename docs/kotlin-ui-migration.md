# Kotlin-UI migration

Round 22 fixes delayed Name restoration overriding newer accepted Cancel
keyboard focus. The causal regression now passes on SDK 28/35; with controls
and Main-hosted preservation checks, 16 final JVM cases passed. Fresh Main and
Sync Debug/Release builds and APK checks passed on the identical source
inventory. The new APKs have not been installed. See the
[active handoff](../HANDOFF.md#active-continuation-kotlin-ui-and-platform-readiness)
for exact artifacts and [Platform readiness](platform-readiness.md) for every
declared architecture's validation disposition. Production readiness remains
incomplete.

## Round 21 physical evidence

Round 21 adds physical standalone Sync evidence for the current round-17 QA APK:
IME-first Back preserves a named Send-only draft; a second Back cancels; fresh
Add resets Name and mode; Cancel and ordinary root Back restore the exact caller.
No folder selection/save, Activity recreation or predictive gesture is claimed.
Main's current APK still needs physical validation. See the
[active handoff](../HANDOFF.md#active-continuation-kotlin-ui-and-platform-readiness)
for artifact identity, retained interruptions and remaining work. Production
readiness remains incomplete.

## Round 17 build and JVM evidence

Round 17 prevents accepted Sync Add-dialog Back from restoring the canceled route
during immediate Activity replacement. Main `d5e9eaef` publishes the shared
library adaptation; Sync `77689df5` publishes the saved-state fix and controls.
Independent source/runtime reviews accepted both valid SDK28/35 baselines and
11 final JVM passes, including the unchanged regression and Main hosted-draft
preservation controls. This is bounded JVM evidence; the later round-21 physical
check above covers IME-first Back, while canceled-gesture recreation remains
unqualified.

Fresh Main/Sync Debug and Release APKs match the complete final test inventories.
Package/API28/37, attribution, alignment and QA-signing payload checks passed;
Main completed R8/vital lint and Sync completed vital lint. Independent artifact
reviews accepted all six APKs. The complete 175-member evidence archive was
verified locally and on DC. Installation occurred later in round 21. See the
[active handoff](../HANDOFF.md#active-continuation-kotlin-ui-and-platform-readiness)
for exact identities and the current desktop follow-up. Production readiness remains
incomplete.

## Earlier qualification history

Round 16 prevents accepted Rename Cancel from restoring its discarded draft
when the Activity is replaced during the exit animation. Source/test commit
`28038e5` is upstream. Six selected JVM executions passed: cancellation/recreation
on SDK28/35 and four SDK35 edit-restoration/dialog-lifecycle controls. Independent
source and runtime reviews accepted the result. Earlier entry/readiness failures
remain separate; the original direct-click timing is unresolved, and SDK28's
red/green pair additionally changes the entry fixture.

Fresh Debug/Release APKs match both final test inventories and passed package/API,
notices, alignment and QA-signing payload checks; Release completed R8 and vital
lint. Independent artifact review accepted all three APKs. The complete
186-member evidence archive was verified locally and on DC. No phone update or
physical recreation is claimed.
See the [active handoff](../HANDOFF.md#active-continuation-kotlin-ui-and-platform-readiness)
for exact identities and limits. Production readiness remains incomplete.

Round 15 keeps appearance guidance usable at 320×480/font scale 2 with system-bar
insets. A five-line navigation warning could collapse the Settings viewport to
zero; concise guidance retains Apply, Undo and two-Back discard choices while
leaving the theme selector reachable. The intended defect reproduced on SDK28
and SDK35, then 18 selected local JVM executions passed. Independent source and
runtime reviews accepted the bounded result; fixture failures and zero-inset
passes remain separate.

Source/tests `69782ad` are upstream. Fresh Debug/Release APKs match the final test
source inventory and pass package/API, notice, alignment and guidance-payload
checks; Release completed R8 and vital lint. Independent artifact review accepted
the three APKs, and all 175 evidence-archive members were verified locally and on
DC. The phone still has the round-14 Release: this round does not claim a device
update or physical system-bar check. See the
[active handoff](../HANDOFF.md#active-continuation-kotlin-ui-and-platform-readiness)
for exact identities and the current continuation.

Round 14 prevents ordinary destination selection from discarding an unsaved
appearance preview after one system Back. The draft stays visible with Apply/Undo
guidance, while two fresh system Back presses retain their discard behavior.
Both intended defect baselines reproduced; the strengthened final matrix passed
14 pure model cases and five UI cases across SDK 28/35. Independent source and
runtime reviews accepted the result. Source/test revisions `f7dbf08` and
`bc211dd` are upstream, and fresh Debug/Release APKs passed packaging, notices,
alignment and the complete source-inventory match to those tests. Release also
completed R8 and vital lint. Update118 installed its exact hash on API 36 while
preserving the package set and incoming launcher. Main119 subsequently passed
ordinary ADB Tab-to-Files, Enter and exact Home return on this Release. This
does not qualify physical recreation or the appearance-discard sequence.
Independent artifact review accepted the three APKs, and the complete
137-member build/test evidence archive was independently verified on DC. See the
[active handoff](../HANDOFF.md#active-continuation-kotlin-ui-and-platform-readiness)
for exact artifact identities, evidence and remaining work.

Round 13 preserves Main's keyboard navigation destination across Activity
recreation independently of the selected page, while yielding to newer input
or page-editor focus. The original defect reproduced on SDK 28 and 35, then all
22 selected local JVM checks passed. Fresh Debug/Release APKs from `696a330`
passed packaging, notices and alignment checks; Release also completed R8 and
vital lint. Independent review accepted the exact artifact/source linkage and
the complete evidence archive was verified on DC. Main update115 installed the
Release with its exact hash, package set and incoming launcher preserved.
Physical keyboard attempts 116/117 remain incomplete: their parser/time-reserve
holds and verified caller restoration are retained separately. See the
[active handoff](../HANDOFF.md#active-continuation-kotlin-ui-and-platform-readiness)
for artifact identities and the precise scope of the current qualification.

Round 12 changes production UI behavior: Main preserves keyboard navigation focus
through bar/rail/chooser transitions and keeps a focused rail row visible after
height reflow. Sync gives accepted child accessibility reveals precedence over
pending folder-draft scroll restoration. The three baseline defects reproduced
on SDK 28 and 35; all 31 final selected local JVM checks passed. Source and
retained-runtime reviews accepted the final changes. See the
[active handoff](../HANDOFF.md#active-continuation-kotlin-ui-and-platform-readiness)
for current artifact identities, physical evidence and remaining work.

The round-7/8 source follow-up fixes Settings editor clipping after
font reflow and deferred Sync Setup focus restoration. Main passed three
selected Robolectric SDK 35 checks and two SDK 28 checks; Sync passed six on
each SDK. The unchanged regressions failed at their target assertions before
the fixes. Fresh Debug/Release APKs passed for both apps, and their exact signed
phone-test Releases installed in place with the package set, QA apps and caller
preserved. Sync's fresh draft-entry/cancellation flow has bounded physical
evidence. Main passed the ordinary Files/Add folder/Cancel/Home flow with
complete captures and existing folder labels retained. Round 9's real Main-hosted Sync
draft-recreation test passed unchanged on SDK 28 and 35, preserving route,
draft, selection and editing focus, then proving Cancel resets the draft.
It uses a keyboard-hidden configuration change at fixed geometry, not rotation.
Round 10 adds natural 360×640-to-640×360 viewport rotation coverage for standalone
and Main-hosted Sync. Seven selected SDK 28/35 cases passed with unchanged
sources, checking complete field/action visibility, retained selection and focus,
typing without refocusing and Cancel/reset. Two invalid fixture assumptions were
corrected and their failures retained separately; no production change was needed.
This remains JVM evidence, with original-dialog IME visibility modeled.
Round 11 adds font-scale-2 rotation, actual text-size checks and accessibility
scrolling through both Sync modes. Eleven final SDK 28/35 checks passed across
standalone and Main-hosted Sync, including the existing regressions. An earlier
Main navigation rejection and passing diagnostic retries remain recorded; the
new fixture now waits for current layout/input readiness before one click.
Production is unchanged; physical rotation and full screen-reader behavior
remain unqualified.
See the
[active handoff](../HANDOFF.md#active-continuation-kotlin-ui-and-platform-readiness)
for exact evidence and remaining work.

The preceding source follow-up resets interrupted Back confirmations, gates theme
choices during Apply, and retains Sync folder-draft scroll across recreation.
Its 32 focused JVM cases passed across separate Robolectric SDK 28/35 runs.
Fresh Debug/Release builds and artifact checks passed for both apps. Main's
verified Release and Sync's Release installed in place with the package set,
QA apps and exact launcher preserved. Main's ordinary Settings preview,
discard-warning and Undo flow passed on the physical phone, as did Sync's
draft entry/cancellation flow with the keyboard open. The retained capture
limitation and unfinished checks are in the
[current handoff](../HANDOFF.md#active-continuation-kotlin-ui-and-platform-readiness)
for the exact scope and continuation. The release evidence below predates these
changes except where explicitly identified as the council follow-up.

The council's Linux Enter correction passed its red/green Iced event test and
both affected layout/readability tests. Its fresh x86-64 Release package passed
with 311 verified component notices and unchanged inputs. The packaged native
executable then passed the 560×480 draft/theme/focus/cancellation workflow and
normal shutdown. A subsequent native run selected an owned nonempty folder,
retained its path after a name-validation error, and saved with one Return
after correcting Name. The saved name, path and Space ID survived normal close
and a new-process reopen; the marker was unchanged and all owned processes
closed. Windows and macOS native evidence remains unavailable.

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

Final-2 Android Debug and Release APK builds passed for Main and standalone
Sync. Main and standalone Sync passed nonempty-folder save and verified cold
reopen on the phone, with exact identity and unchanged marker bytes. Main
completed automatic local sync before and after reopening. Standalone Sync also
completed an automatic local cycle after normal folder setup and a further
verified cold reopen. Production readiness remains open.

Main and standalone/embedded Sync target Android 9+ (API 28). Main vendors
[Kotlin-UI](https://github.com/SmallThingz/kotlin-ui/tree/2157cd709499b520e933ae250aa97134bf93300f)
as `:native-ui`. Sync uses that sibling module, and Main includes Sync's
`android/feature`. The [Reverb reference](https://github.com/SmallThingz/reverb/tree/26e892a753c73390e31d421ecf67efea9a6b4e42)
guides appearance, insets, keyboard interaction and dismissal. `UPSTREAM.json`
records both references, the source inventory and Reverb's own native-ui pin.

The port uses retained native Views for navigation, theme changes, controls,
and dialogs. Verify that palette changes preserve drafts, selection and
scroll position, and that reopening restores the expected route state.

### Initial migration evidence (historical)

| Area | Evidence at that snapshot and remaining work |
| --- | --- |
| Source checkpoints | Earlier initial-migration Android artifacts used Main `fe6c2bc3ed1c7031b962d5ab4a91ae52f4da83d5` (final-6) and standalone Sync `727a2e40b13696646a60c90e1d20e4620f3fb74f` (final-3). Main includes the keyboard-animation correction and embedded Sync theme adaptation; the immediately following Main checkpoint changed documentation only; later council rounds supersede this historical checkpoint. Companion pin `922123c` adds documentation to the tested Sync application sources. Earlier local-folder results below apply to final-2 Main `a282df0` and Sync application source `67ce9f0`; the changed code since then concerns native UI theme/focus handling. |
| Library and compilation | Kotlin-UI Debug and Release AAR assembly and exact verification of all 34 library notices passed. Earlier app and embedded Sync sources compiled in the working trees. The inspected production and test runtime graphs contain no Compose components. |
| Ordinary Android JVM tests | At `67ce9f0`, the affected standalone Sync suite passed 59/59 and Main's embedded dashboard/folder suite passed 50/50, with actual exit 0, unchanged sources and zero failures, errors or skips. An earlier Main notice-staging PATH failure occurred before tests. The prior 182/182 Main and 57/57 Sync runs apply to the baseline. Main's prior coverage includes dashboard/recreation, Settings, API 28/34/35 system bars, managed folders, local integration and transfer presentation, including compact light/dark and wide layouts, large text, fresh text metrics and retained Recipient focus. The 15 archived Compose cases are inactive and excluded. |
| Optional physical layout fixture | The separate native-view fixture assembled successfully with unchanged sources. Its APK passed identity, API 28/37, exact Kotlin-UI/Maven attribution, native provenance and 16 KiB alignment. The synthetic paused-transfer case then passed on the phone at 360×640 dp, double text size and dark palette: native scrolling, full references, disclosure/Tab focus and exactly one correct accessible Resume callback. The Activity and controller closed and the exact launcher returned. No transfer worker ran. The first host-only attempt stopped before instrumentation on an activity-name spelling comparison; the corrected controller normalized equivalent names. |
| Android APKs | Initial-migration Main final-6 and Sync final-3 Debug/Release builds passed with actual exit 0 and unchanged sources. All four APKs passed package identity, API 28/37, ZIP alignment, first-party attribution and the 34 exact Kotlin-UI files. Main passed exact notices for 86 Maven artifacts and 164 Rust build-input packages, plus AGP provenance and 16 KiB alignment for all five native libraries. Sync passed exact notices for 49 Maven artifacts and contains no native libraries. Main Release completed R8, and both releases completed vital lint. |
| Initial migration theme and keyboard checks | Main final-6 passed the physical API 36 initial-keyboard check and the theme-selection assertion through attempts 102/103 described above. Sync final-3 passed its physical theme/draft assertions. Their original helper failures remain recorded. Main has 32 unique affected cases observed passing across the candidate run and identical-source isolated retry; this is not one uninterrupted 32/32 run. |
| Android phone | Signed Sync Release SHA-256 `2b2301b84680c5af64a4b743f5a7475d677a72708add27a0ddfd09c60f3df089` installed in place, preserving the package set, both QA apps and the exact incoming launcher. Add and Choose were enabled with the optional group warning visible. A nonempty local Documents folder saved through the normal picker. After Main's update, Sync passed verified stop/absence/fresh-process reopen with identical name, raw folder URI, account, space ID, ownership and mode; the 73-byte marker hash was unchanged. Read contents and Change or delete contents were then saved for only that folder through Main's normal UI, preserving the other folder's choices and leaving group sharing off. A further verified stop/absence/fresh-process reopen completed an automatic local cycle with “No changes”; the final 73-byte marker hash was unchanged. The optional group-list warning remains visible. Signed Main Release SHA-256 `4e67cd8d1601d93a08dab2271a8442f1402b529602f1d75a5e9feaa48011ac43` also installed in place with the package set, both QA apps and caller preserved. Main's separate nonempty Documents folder passed normal picker save and verified stop/absence/fresh-process reopen: name, raw folder URI, account, space ID, ownership and mode matched, and the 74-byte marker hash was unchanged. Automatic local sync completed with “No changes” before and after reopening. Each turn restored the incoming launcher. These are ordinary local persistence checks, not cross-device synchronization evidence. |
| Linux | The new x86-64 Sync distribution built from published Main `76425148` and Sync `9a2b62c`, actual exit 0, with all 311 compiled-package notices and exact ZIP/extracted manifest/executable checks passing. Its native 560×480 workflow passed keyboard draft/picker cancellation, nonempty-folder save and fresh-process reopen: name/path/account/space ID matched, a completed local cycle appeared in both launches, and the marker bytes were unchanged. Both Sync launches and the source-equivalent Main closed normally with exit 0, with no owned processes left. The chooser's autocomplete required a keyboard location correction before confirmation; no mouse picker fallback was used. Prior Main/TUI builds and five focused regressions still apply to unchanged desktop code. Broader workflows remain unverified. |
| Windows and macOS | Earlier Windows cross-build/static checks passed. Windows native execution and macOS build/runtime remain unverified because only Linux desktop hosts are available. |

First-party code uses GPL-3.0-only. Retain imported component notices.

Local receipts and verified retention archives are recorded in the qualification
kit at `/workspace/.tmp/reverb-ui-migration-20261127`. Earlier phase directories
were retired only after archive verification; use the retained manifests to
recover those receipts. Main final-6 has a separate 55-file archive and a
hash-verified DC copy. The latest phone update receipts are
`main-update100-summary.json` and `sync-update91-summary.json`.

An additional native Linux Main check passed at 520×480: Settings applied Light,
Dark and System immediately, Escape retained Dark, and Dark/System each survived
normal close/relaunch. All three app processes exited 0 and all owned processes
were reaped. A subsequent 520×480 run confirmed explicit Light remained
selected after a normal close and fresh-process relaunch; both additional Main
processes exited 0 and all owned processes were reaped. A subsequent native
System-theme check at 520×480 changed genuine GSettings preferences in a private
desktop session. Typed portal values changed 2 → 1 → 2, and the same running Main
Welcome window followed light → dark → light. Main closed normally with exit 0;
all owned processes were reaped. The session kept home variables unchanged and
did not modify shared desktop settings. Receipts and reviewed screenshots are in
`linux-system-theme-final-1` under the kit. This qualifies that isolated Linux
session, not every desktop environment. The first setup attempt stopped before
Main launched and remains failed evidence.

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

The original final-1 Debug and Release APKs passed package checks on Main
`15d5beb` with Sync `9a2b62c`. The earlier Main APK3 memory-limit failure remains
diagnostic evidence. On the phone, the original optimized Main Release passed
Light preview, dirty-Back warning, Undo and clean Back, restoring Auto and the
exact incoming launcher. The Settings icon and full public-ID card text were
visible in reviewed captures. Devices → Files (Folder sync) → Apps → People →
Devices passed with the expected selected tabs and settled headings. The
original Sync Release installed in place, preserving the package set and QA app.

At the Sync `9a2b62c` phone baseline, Main showed all three saved local-folder
capabilities while standalone Sync showed setup errors and no Add folder
control after a verified cold restart. Fresh reinstalls matched both original
Release APK hashes and preserved the final package set, QA apps and launcher.
Fresh Main account creation and Sync's setup prompt passed, and Main saved all
three capabilities. After a verified cold restart, standalone Sync reported an
operation outside its approved permissions and Add a folder was disabled. Main's
embedded Folder sync on the same account showed a clean empty state and enabled
Add controls. Shared Documents were outside those operations.

Verify the pinned library source and compare its entire notice inventory
with each final APK:

```sh
python3 scripts/check_kotlin_ui.py
python3 -m unittest discover -s scripts -p test_kotlin_ui_notices.py
python3 scripts/check_kotlin_ui.py --archive path/to/app.apk
```

Keep builds and code changes in the connected environment. Use physical
Android devices for ordinary runtime checks while preserving unrelated apps
and data. Network/security qualification and SSH/VPN actions remain outside
the current scope. Do not treat the source checkpoint, baseline workflows,
or library assembly as final application qualification.
