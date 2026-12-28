# Opt-in UI regression fixtures

Each patch contains one complete test scenario and its wiring for a disposable Centeral source checkout. Start each scenario in a separate checkout with the companion repositories alongside it. From its root, check and apply the selected patch. For example, the Files fixture uses these commands.

```sh
git apply --check qualification/fixtures/files-peer-overview.patch
git apply qualification/fixtures/files-peer-overview.patch
```

| Patch | Regression covered |
| --- | --- |
| `apps-group-identity.patch` | Groups with identical names and overlapping IDs resolve to the selected full group and resource in the permission review. |
| `files-peer-overview.patch` | Switching devices at desktop widths updates the associated report. Keyboard focus, radio semantics and narrow layout are checked. |
| `sharing-choices.patch` | Android accessibility distinguishes colliding group choices and opens the expected review with zero approvals. |
| `send-recipient-lookup.patch` | Android recipient lookup failure, recovery and account generation changes preserve the correct Send action and recipient. |

## Linux desktop

Restore the build assets using the root README and `source-pins.json`. Create a fresh capture directory for the selected scenario and set `CENTERAL_MINIMUM_LAYOUT_CAPTURE_DIR` to its absolute path. The Linux desktop fixtures are ignored by default. Select the matching command after applying the patch.

```sh
CENTERAL_APPS_GROUP_ARM=candidate cargo test --manifest-path legacy-iced/Cargo.toml --bin centeral app::tests::dashboard_status_tests::app_resource_duplicate_group_identity_and_exact_review -- --ignored --exact
CENTERAL_PEER_OVERVIEW_ARM=candidate cargo test --manifest-path legacy-iced/Cargo.toml --bin centeral app::tests::dashboard_status_tests::files_wide_peer_overview_ab_and_resize_keyboard -- --ignored --exact
```

## Android

Each Android patch wires its scenario into `PhysicalLayoutActivity` and `PhysicalLayoutInstrumentation` in the `layoutFixture` variant. Sharing selects `page=sharing-choices`. Send selects `page=send-lookup` and adds a test seam to the workspace in that checkout. These scenarios require a physical device, the fixture package and an operator controlling that device. The instrumentation expects a fresh `input_case` (32 lowercase hex digits) and an `input_deadline_elapsed_ms` using the device’s elapsed clock. The test source defines its action requests, short-lived grants and focus checks. A future operator must provide a controller that checks current device ownership and the focused fixture window before granting each requested input. The original host-specific controller and its run data are outside the source checkout.

**Stock first Unshare / Cancel (Compose only).** In a disposable checkout of
`4c9b6cc20e551848395fdfe49fceae24c50110ea`, check and apply its tracked
`qualification/fixtures/sharing-choices.patch` first, then check and apply
`stock-unshare-first-cancel.patch` from this directory. Do not apply to current
Main. Build the opt-in `:app:assembleLayoutFixture` with
`-PcenteralPhysicalLayoutFixture=true`. Select `arm=baseline`,
`page=unshare-first-cancel`, `theme=light`, at `scale=2` then `scale=1`
in separate cases on a physical API 34+ device. The first report records the
prepared review before footer admission; it does not certify a tap or dismissal.
The operator requirements above still apply, including explicit authorization
for the single Cancel touch. Without a compatible controller, do not run.

**Main first Unshare / Cancel (native Views only).** From a disposable Main
checkout at `26b4de61`, `3392b8c4`, or `98a4360dd48ad0cdb949991bd4325772496b23b2`,
check and apply only `main-unshare-first-cancel.patch` from this directory.
These bases include the Gradle fixes used with the original `f4c6e6af` app sources.
For the `98a4360d` base the unchanged overlay is Git blob
`5788cd6de9c1162a9f21739bdb75614ea3b57d85`.
Use the pinned companions and the arm64-v8a `:app:assembleLayoutFixture`
variant (`-PcenteralPhysicalLayoutFixture=true`). Select `arm=candidate`,
`page=unshare-first-cancel`, `theme=light`; use separate cases at `scale=2`
then `scale=1`, under the same physical operator requirements as stock.

The Bundle's `source_arm` and each observation's JSON `arm` retain the historical
`main-f4c6e6afe055bf300d0666096b594522f93f2703` scenario label on all three
bases. Neither identifies the running APK or its source revision. Attribute a case
to a revision only with an immutable build receipt binding the clean app commit,
overlay digest and pinned companions to the verified APK SHA-256 and public signing
certificate digest, and an operator record binding that exact installed artifact
to the case ID, returned Bundle and owned-window PNG if present. Without that
link, leave the app revision unverified; do not relabel historical captures.

For the reference comparison, match the **app window** at 320 × 640 dp, mdpi,
API 35, en-US across both arms. Window bounds are an input; measure the
original dialog, do not resize it to that target. Other physical API 34+
profiles are supplemental; host layouts are not physical measurements.
The report separates the prepared frame, input handoffs and observed
dismissal. Do not infer a click callback count from a hit and dismissal.
For existing Main captures from the scenario published in `db675c13`,
`evidence_type` can be present even on a partial failure. To establish the
paired finger injection and observed dismissal, require
`same_cancel_hit_original_sheet_dismissed=true`, two handoffs and two accepted
finger phases, and terminal counts of one read, zero saves and one dismissal.
Those observations do not establish a click count or a passing layout case.
No rebuild or rerun is needed to interpret these reports.
Assembly alone proves none of these outcomes. The arms share a package name;
source applicability does not authorize an install, replacement or input grant.

## Current paused-transfer case

The current Kotlin-UI source also includes a standalone paused-transfer case;
it requires no historical patch. Build `:app:assembleLayoutFixture` with
`-PcenteralPhysicalLayoutFixture=true` and select `arm=candidate`,
`page=send-paused`, `scale=2`, and `theme=dark`. It renders immutable synthetic
rows with no transfer worker. The assertions cover full colliding references,
native scrolling, disclosure and Tab focus, and one accessible Resume callback.

This case requires the same unique `input_case` and elapsed-time deadline.
`PhysicalFixtureInputGate` writes numbered requests in the fixture's private
`files/input-<case>` directory. A controller must verify current phone ownership
and the focused fixture window immediately before writing each corresponding
grant. Grants repeat the exact request and append `|<elapsed-expiry-ms>`; they
expire within three seconds and before the supplied turn deadline. Keep device
coordination, captures and host-specific run data outside the source checkout.
Successful assembly and package verification do not establish a physical pass.
