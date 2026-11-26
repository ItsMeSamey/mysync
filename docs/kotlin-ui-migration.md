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
| Source checkpoints | Main `61ef642` publishes the application port. Sync `9a2b62c` adds header insets, Android 9 coverage and runtime notices. This checkpoint publishes Main's verified Settings, dialog and rename-restoration fixes plus runtime-notice packaging. |
| Library and compilation | Kotlin-UI Debug and Release AAR assembly and exact verification of all 34 library notices passed. Earlier app and embedded Sync sources compiled in the working trees. The inspected production and test runtime graphs contain no Compose components. |
| Ordinary Android JVM tests | Main11: 170/174 passed, four failed, no skips. Follow-up Main17: dashboard 20/20, Chrome 14/14 and app appearance 10/10 passed; total 55/59, with three obsolete Android 8 configurations and one receipt-spacing failure. Main18: system bars 8/8 passed on Android 9/14/15; managed-folder Details focus passed before a diagnostic-output failure later in the case. All runs recorded actual exits and unchanged source. Receipt and managed-folder repairs remain unfinished. Sync6: 57/57 passed, including Android 9 and header insets. The 15 archived Compose cases are inactive and excluded. |
| Optional physical layout fixture | Native-view fixture compilation and physical execution remain pending. A synthetic paused-transfer follow-up is being prepared for double text size, exact references, accessible Resume actions, scrolling and retained keyboard focus, without transfer workers. |
| Android APKs | Prior Sync Debug/Release assembly and vital lint passed, as did identity, API 28/37, ZIP alignment, first-party files and 34 exact Kotlin-UI notices. Follow-up header, Android 9 and runtime-notice changes require new APKs. Main APK3 reached R8 and vital lint but the daemon was killed at the memory limit; its partial output is not a qualified release. Maven notice staging covered 86 Main runtime artifacts and Rust staging covered 164 build-input packages. Exact final APK attribution, native provenance and alignment remain pending. |
| Android phones | The migrated Sync Debug screen and Main Debug startup were observed with existing app data preserved. Main's Light preview, dirty-Back warning, Undo and clean Back passed, restoring Auto and the incoming launcher. Phone screenshots identified a Settings glyph tint issue and clipped public-ID card text; fixes are included and require rebuilt-phone verification. Final optimized-release, folder save/reopen, navigation and physical-layout checks remain open. |
| Linux | Prior x86-64 Main/TUI/Sync builds, five focused regressions and ordinary local workflows still apply to the unchanged desktop code. Sync notice audits passed for both target metadata graphs and all 311 packages in the retained x86-64 build. The actual new distribution ZIP and broader local workflows remain unverified. |
| Windows and macOS | Earlier Windows cross-build/static checks passed. Windows native execution and macOS build/runtime remain unverified because only Linux desktop hosts are available. |

First-party code uses GPL-3.0-only. Retain imported component notices.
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
