# Kotlin-UI migration

Status: Main and Sync use Kotlin-UI; follow-up fixes and qualification continue.
Full Android checks and all-platform production readiness remain open.

Main and standalone/embedded Sync target Android 9+ (API 28). Main vendors
[Kotlin-UI](https://github.com/SmallThingz/kotlin-ui/tree/2157cd709499b520e933ae250aa97134bf93300f)
as `:native-ui`. Sync uses that sibling module, and Main includes Sync's
`android/feature`. The [Reverb reference](https://github.com/SmallThingz/reverb/tree/26e892a753c73390e31d421ecf67efea9a6b4e42)
guides appearance, insets, keyboard interaction and dismissal. `UPSTREAM.json`
records both references, the source inventory and Reverb's own native-ui pin.

The port uses retained native Views for navigation, theme changes, controls,
and dialogs. Verify that palette changes preserve drafts, selection and
scroll position, and that reopening restores the expected route state.

| Area | Evidence at this snapshot and remaining work |
| --- | --- |
| Source checkpoints | Main `61ef642` publishes the application port. Sync `67ce9f0` separates optional group-list availability from mandatory account/folder discovery. It retains a visible warning and requires clearing unavailable selected groups before local folder selection; existing access checks are unchanged. New APK/phone qualification for this checkpoint remains pending. |
| Library and compilation | Kotlin-UI Debug and Release AAR assembly and exact verification of all 34 library notices passed. Earlier app and embedded Sync sources compiled in the working trees. The inspected production and test runtime graphs contain no Compose components. |
| Ordinary Android JVM tests | Prior Main: 182/182 passed, no failures/errors/skips, actual exit 0 and source unchanged. Covers all selected native UI, dashboard/recreation, Settings, system bars on API 28/34/35, managed folders, local integration and transfer presentation cases. Transfer receipts and Recipient focus pass compact light/dark and wide layouts, including large text and fresh text-metric measurement. After Sync `67ce9f0`, Sync7 passed 59/59 and Main's affected dashboard/folder suite passed 50/50, all with actual exit 0, unchanged sources and no failures/errors/skips. Main's initial notice-staging PATH failure occurred before tests and is retained separately. The 15 archived Compose cases are inactive and excluded. |
| Optional physical layout fixture | The separate native-view fixture assembled successfully with unchanged sources. Its APK passed identity, API 28/37, exact Kotlin-UI/Maven attribution, native provenance and 16 KiB alignment. The synthetic paused-transfer case then passed on the phone at 360×640 dp, double text size and dark palette: native scrolling, full references, disclosure/Tab focus and exactly one correct accessible Resume callback. The Activity and controller closed and the exact launcher returned. No transfer worker ran. The first host-only attempt stopped before instrumentation on an activity-name spelling comparison; the corrected controller normalized equivalent names. |
| Android APKs | Final Main `15d5beb` and Sync `9a2b62c` Debug/Release builds passed with actual exit 0 and unchanged sources. All four APKs passed identity, API 28/37, ZIP alignment, first-party attribution and 34 exact Kotlin-UI files. Main additionally passed exact notices for 86 Maven artifacts and 164 Rust build-input packages, plus all five native libraries' AGP provenance and 16 KiB alignment. Sync passed exact notices for 49 Maven artifacts and contains no native libraries. Main Release completed R8; both releases completed vital lint. The earlier Main APK3 memory-limit failure remains historical diagnostic evidence. |
| Android phones | The final optimized Main Release updated in place, preserving the package set and QA app. Its Light preview, dirty-Back warning, Undo and clean Back passed, restoring Auto and the exact incoming launcher without Apply. Reviewed dark/light captures confirm the Settings glyph and full public-ID card text are visible. Devices → Files (Folder sync) → Apps → People → Devices passed with correct selected tabs and settled headings; reviewed captures show readable content and controls, and the original launcher returned. Final Sync Release installed in place with the package set and QA app preserved; its folder save/reopen check remains open. The synthetic paused-transfer physical case passed separately. |
| Linux | The new x86-64 Sync distribution built from published Main `76425148` and Sync `9a2b62c`, actual exit 0, with all 311 compiled-package notices and exact ZIP/extracted manifest/executable checks passing. Its native 560×480 workflow passed keyboard draft/picker cancellation, nonempty-folder save and fresh-process reopen: name/path/account/space ID matched, a completed local cycle appeared in both launches, and the marker bytes were unchanged. Both Sync launches and the source-equivalent Main closed normally with exit 0, with no owned processes left. The chooser's autocomplete required a keyboard location correction before confirmation; no mouse picker fallback was used. Prior Main/TUI builds and five focused regressions still apply to unchanged desktop code. Broader workflows remain unverified. |
| Windows and macOS | Earlier Windows cross-build/static checks passed. Windows native execution and macOS build/runtime remain unverified because only Linux desktop hosts are available. |

First-party code uses GPL-3.0-only. Retain imported component notices.

An additional native Linux Main check passed at 520×480: Settings applied Light,
Dark and System immediately, Escape retained Dark, and Dark/System each survived
normal close/relaunch. All three app processes exited 0 and all owned processes
were reaped. Explicit Light persistence and host theme transitions remain
unverified. The private profile and display kept this separate from host settings.

The existing Android Sync state remains unqualified: Main showed the three
saved local-folder capabilities after its ordinary setup, but Sync still showed
setup errors and no Add folder control, including after a verified cold restart.
The authorized fresh reinstalls of public Main and Sync passed, with exact
Release APK hashes and preserved final package sets, QA apps and launcher.
Fresh Main account creation passed. Sync passed its ordinary Android setup
prompt, and Main saved all three local-folder capabilities. Standalone Sync
still reported an operation outside its approved permissions after a verified
cold restart, leaving Add a folder disabled. This fresh-state blocker is
unresolved. Main's embedded Folder sync screen showed a clean empty state and
enabled Add controls on the same account; folder save/reopen remains pending.
The existing-state failure is separate. Shared Documents were not targeted.
The later optional-group UI fix has passing JVM regressions but no new physical
result yet; do not treat the earlier failure as resolved by those tests.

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
