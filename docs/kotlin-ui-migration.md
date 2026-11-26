# Kotlin-UI migration

Status: this Main revision publishes the application port; Sync is published.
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
| Source checkpoints | Main `cab6038` publishes the Kotlin-UI foundation. Sync `d1ee11a` publishes the Android port and includes Linux notice packaging. This revision publishes Main's application port and follow-up fixes. |
| Library and compilation | Kotlin-UI Debug and Release AAR assembly and exact verification of all 34 library notices passed. Earlier app and embedded Sync sources compiled in the working trees. The inspected production and test runtime graphs contain no Compose components. |
| Ordinary Android JVM tests | Main9: 158 passed, 11 failed, no skips across 169 fresh results, exit 1 and source unchanged. Production/test compilation passed. Remaining failures cover recreation fixtures, focus/teardown, accessible button setup, and managed-folder/transfer layout. The appearance model and Settings Back regressions passed; repairs continue. Sync: all 55 selected cases have passing evidence on identical production code (36 in Sync4; all 19 native UI cases in Sync5 after a fixture-only correction). The 15 archived Compose cases are inactive and excluded. |
| Optional physical layout fixture | The source uses native views and tests real layout and focus. Compilation with `-PcenteralPhysicalLayoutFixture=true` and device execution remain pending. |
| Android APKs | Sync Debug and Release assembly and vital lint passed; both match the app ID, API 28 minimum/API 37 target, ZIP alignment, first-party files and 34 exact Kotlin-UI notices. Sync has no native libraries. Complete external runtime attribution remains open. Main Debug/Release assembly, JNI provenance and 16 KiB alignment remain pending. |
| Android phones | Install the final candidate and exercise ordinary onboarding, navigation, folder selection/save/reopen, transfer presentation, theme, back, keyboard, large text and rotation. The previous phone results qualify the pre-migration app. |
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
