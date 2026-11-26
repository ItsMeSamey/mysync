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

Restore the build assets using the main handoff instructions. Create a fresh capture directory for the selected scenario and set `CENTERAL_MINIMUM_LAYOUT_CAPTURE_DIR` to its absolute path. The Linux desktop fixtures are ignored by default. Select the matching command after applying the patch.

```sh
CENTERAL_APPS_GROUP_ARM=candidate cargo test -p centeral --bin centeral app::tests::dashboard_status_tests::app_resource_duplicate_group_identity_and_exact_review -- --ignored --exact
CENTERAL_PEER_OVERVIEW_ARM=candidate cargo test -p centeral --bin centeral app::tests::dashboard_status_tests::files_wide_peer_overview_ab_and_resize_keyboard -- --ignored --exact
```

## Android

Each Android patch wires its scenario into `PhysicalLayoutActivity` and `PhysicalLayoutInstrumentation` in the `layoutFixture` variant. Sharing selects `page=sharing-choices`. Send selects `page=send-lookup` and adds a test seam to the workspace in that checkout. These scenarios require a physical device, the fixture package and an operator controlling that device. The instrumentation expects a fresh `input_case` (32 lowercase hex digits) and an `input_deadline_elapsed_ms` using the device’s elapsed clock. The test source defines its action requests, short-lived grants and focus checks. A future operator must provide a controller that checks current device ownership and the focused fixture window before granting each requested input. The original host-specific controller and its run data are outside this handoff.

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

## Source provenance

The Apps, Sharing and Send patches preserve the final historical test overlays byte for byte. The Files patch combines the original `fixture05` overlay with the selected-device assertions and final accessible-label correction. Its resulting Rust source has SHA-256 `c3b714fa2d8f9e9f8a8f418b79225f10bfefbd4bfa21f2dd8c2920819287deed`. All four patches passed `git apply --check` independently against the handoff source. Runtime qualification during this handoff was limited to historical results recorded in the main handoff document.
