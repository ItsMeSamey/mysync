# Imported forks and third-party licenses

Centeral's root `GPL-3.0-only` license applies to Centeral-owned code. It
does not replace the licenses or copyright notices of imported projects.

The repository contains modified source forks:

- `android/native-ui`: Kotlin-UI native Android Views from
  [SmallThingz/kotlin-ui](https://github.com/SmallThingz/kotlin-ui), pinned to
  `2157cd709499b520e933ae250aa97134bf93300f`. Its original Apache-2.0 license,
  source attributions and component-specific notices are preserved. This
  includes the separate terms for imported Reverb icons and sheet components.
  `UPSTREAM.json` records original file hashes and the local Gradle adaptations.
  Both Android applications package these notices under
  `assets/third_party/kotlin-ui/`. Reverb behavior is referenced at
  `26e892a753c73390e31d421ecf67efea9a6b4e42`; Reverb's own library pin differs
  from this snapshot and is recorded in that manifest.
- `crates/hypercore`: fork of `datrs/hypercore`, licensed `MIT OR Apache-2.0`.
  Its upstream `LICENSE-MIT`, `LICENSE-APACHE`, copyright notices, changelog,
  and compatibility material are retained in that directory.
- `crates/hyperbee`: fork of `cowlicks/hyperbee`, licensed `MIT OR Apache-2.0`
  by its upstream `Cargo.toml`. The fork retains that license expression and
  upstream repository attribution. This distribution selects the Apache-2.0
  alternative. `LICENSE-APACHE` supplies the official canonical text, not a
  recovered upstream file; `NOTICE` records its URL, hash and source bindings.
- `crates/peeroxide`: fork of `Rightbracket/peeroxide`, licensed
  `MIT OR Apache-2.0`. Its upstream license files are retained, as are
  `THIRD_PARTY_NOTICES` and the per-crate license files.
- `crates/hyperdrive`: licensed `Apache-2.0` as declared by its package
  manifest. This imported package retains its existing license.
  `LICENSE-APACHE` supplies the official canonical text, not a recovered
  upstream file; `NOTICE` records its URL, hash and source bindings.
- `crates/lru`: vendored `lru` 0.16.4 (MIT) with the upstream lru-rs#238
  panic-safety fix for `LruCache::pop`; its upstream MIT license is retained.
- `crates/vendor/iced_runtime-0.14.0`: modified Iced runtime (MIT). Its
  `LICENSE` is the exact upstream Iced license at commit
  `3997291f318a8bc06fa522f5579836fb3feb94df`, retaining Héctor Ramón and Iced
  contributor attribution; `NOTICE` records the URL, hash and source bindings.
- `crates/vendor/windows-capture`: modified `windows-capture` 2.0.1 from
  `NiiightmareXD/windows-capture` (MIT); its upstream `LICENCE` is retained.
- `crates/vendor/enigo`: modified `enigo` 0.6.1 from `enigo-rs/enigo` (MIT);
  its upstream `LICENSE` is retained.
- `crates/vendor/screencapturekit`: modified `screencapturekit` 0.3.6 from
  `svtlabs/screencapturekit-rs` (`MIT OR Apache-2.0`); its upstream
  `LICENSE-MIT` and `LICENSE-APACHE` are retained.
- `crates/vendor/vte`: modified `vte` 0.15.0 from `alacritty/vte`
  (`MIT OR Apache-2.0`), with a mode-aware newline dispatch correction.
  Its upstream `LICENSE-MIT`, `LICENSE-APACHE` and revision metadata are
  retained; `CENTERAL-PATCH.md` describes the local change.
- `../centeralssh/crates/process-wrap`: modified `process-wrap` 10.0.1 from
  `watchexec/process-wrap`, authored by Felix Saparelli and licensed
  `Apache-2.0 OR MIT`. Managed-shell hosting uses this fork for process
  lifecycle and Windows job/terminal support. Its exact `LICENSE-MIT` and
  `LICENSE-APACHE` ship in the desktop notice sidecar.
- Desktop video uses source-built `openh264` and `openh264-sys2` 0.9.9,
  declared `BSD-2-Clause`. Cisco's exact core notice is retained in
  `third_party/openh264/UPSTREAM-LICENSE`; the wrapper's original README,
  including its attribution to Ralf Biedert, is retained in
  `third_party/openh264/WRAPPER-README.md`.

`assets/SpaceGrotesk.ttf` is distributed under the SIL Open Font License 1.1;
its license is retained as `assets/OFL-SpaceGrotesk.txt`.

Android navigation drawables `android/app/src/main/res/drawable/ic_nav_*.xml`
are adapted from the filled Material Design icons in AndroidX Compose Material
1.7.8 (Google / Android Open Source Project), licensed Apache-2.0. Their path
geometry is retained and converted to VectorDrawable XML. Attribution and the
complete license ship in the APK under `assets/third_party/material_icons/`.

When redistributing a fork independently, preserve the license and notice files
inside that fork together with any copyright notices in its source or metadata.

## Desktop accessibility dependencies

Main desktop accessibility uses AccessKit from
[AccessKit/accesskit](https://github.com/AccessKit/accesskit), at upstream commit
`ce8164ba92995cfa86005b6259115e08c8244253`: `accesskit` 0.25.1,
`accesskit_consumer` 0.39.1, `accesskit_atspi_common` 0.21.0,
`accesskit_unix` 0.24.0, and `accesskit_winit` 0.34.1. The same release's
platform adapters include `accesskit_macos` 0.27.1 and `accesskit_windows` 0.35.1;
which adapter is compiled depends on the target. `accesskit_winit` is Apache-2.0;
the other listed AccessKit crates declare MIT OR Apache-2.0.

The upstream source attribution includes:

```text
Copyright 2021 The AccessKit Authors. All rights reserved.
Copyright 2022 The AccessKit Authors. All rights reserved.
Derived from Chromium's accessibility abstraction.
Copyright 2018 The Chromium Authors. All rights reserved.
```

Exact upstream `LICENSE-APACHE`, `LICENSE-MIT`, and `LICENSE.chromium` are
retained under `third_party/accessibility/accesskit/`. The Chromium notice
retains its own copyright, redistribution conditions and disclaimer.

The newly resolved accessibility dependency families also include:

- [odilia-app/atspi](https://github.com/odilia-app/atspi): `atspi` 0.29.0,
  `atspi-common` 0.13.0 and `atspi-proxies` 0.13.0, Apache-2.0 OR MIT.
  Their identical upstream `LICENSE-APACHE2.txt` and `LICENSE-MIT.txt` are
  retained under `third_party/accessibility/atspi/`.
- [rust-phf/rust-phf](https://github.com/rust-phf/rust-phf): `phf`,
  `phf_generator`, `phf_macros` and `phf_shared` 0.14.0, MIT. Their identical
  upstream `LICENSE` is retained under `third_party/accessibility/phf/`.
- [luukvanderduim/zbus-lockstep](https://github.com/luukvanderduim/zbus-lockstep):
  `zbus-lockstep` and `zbus-lockstep-macros` 0.5.2, MIT; package authors include
  Luuk van der Duim and Tait Hoyem. Their identical upstream `LICENSE-MIT` is
  retained under `third_party/accessibility/zbus-lockstep/`.
- [z-galaxy/zbus](https://github.com/z-galaxy/zbus/): `zbus_xml` 5.2.1, MIT.
  Its upstream `LICENSE`, including Zeeshan Ali Khan and zbus contributors'
  copyright notice, is retained under `third_party/accessibility/zbus_xml/`.

`distribution_notices.py` includes these exact files in the fixed desktop
notice set beside each packaged executable. Existing notices remain included.
This section covers the newly enabled accessibility dependency families; it is
not a replacement for the remaining dependency licenses.
