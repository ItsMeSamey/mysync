# Kotlin-UI migration

Status: in progress; not production ready.

Main and standalone/embedded Sync use Android 9+ (API 28) as their minimum.
The shared library lives in `android/native-ui`, included as `:native-ui` by
Main and by the sibling Sync project. Keep the `centeral`, `centeralsync` and
`centeralssh` sibling layout used by the source handoff.

## Source and appearance

Kotlin-UI is pinned to `2157cd709499b520e933ae250aa97134bf93300f` from
https://github.com/SmallThingz/kotlin-ui. Reverb is the behavior reference at
`26e892a753c73390e31d421ecf67efea9a6b4e42` from
https://github.com/SmallThingz/reverb. The snapshot records Reverb's different
native-ui gitlink and preserves upstream attribution in `UPSTREAM.json`.
Generated upstream experiment reports/logs are omitted.

Use the library's native controls, typography, grouped surfaces, scrolling,
modal windows and system/light/dark appearance. Rebind colors in retained
controls so theme changes preserve active editors, selection and scroll.
Follow Reverb's window/inset, keyboard, dismissal and lifecycle behavior where
it applies to Centeral. Keep Centeral account, folder and transfer operations
and their existing ownership checks intact.

The first-party license remains GPL-3.0-only. Imported code retains its own
component licenses. Both APKs must contain all 34 original library notice and
provenance files, including the snapshot manifest.

```sh
python3 scripts/check_kotlin_ui.py
python3 -m unittest discover -s scripts -p test_kotlin_ui_notices.py
python3 scripts/check_kotlin_ui.py --archive path/to/app.apk
```

## Completion requirements

| Area | Required evidence for the migrated sources | Current state |
| --- | --- | --- |
| Android source | No Compose UI/runtime in production; retained routes, dialogs and lifecycle owners | Port in progress |
| Main and Sync builds | Debug and Release assembly, package identities, API 28 minimum, native alignment and complete notices | New app builds pending |
| Android behavior | Actual phone checks for onboarding, navigation, account changes, folder selection/save/reopen, transfer presentation, theme, back, keyboard, large text and rotation | Pending |
| Android tests | Existing ordinary regressions and equivalent native-view state/layout tests; old Compose tests do not qualify the port | Conversion pending |
| Linux | Final Main/TUI/Sync builds, packaging and native ordinary workflows | Earlier baseline passed; final qualification pending |
| Windows | Final builds and native ordinary workflows | Earlier cross-build passed; native execution unavailable |
| macOS | Final builds, packaging and native ordinary workflows | Unverified; host unavailable |

The broader user goal remains active. Existing exclusions on network/security
qualification and SSH/VPN actions still apply; do not silently count those
areas as verified. Build and code in the connected environment. Use physical
devices for Android runtime checks and preserve unrelated apps and data.

This branch initially adds the library and build integration while screen
ports proceed. Compose dependencies are temporary until every production
screen and its tests have been converted. Library assembly alone does not
qualify either application.
