# Centeral source handoff

This is a source-only snapshot of accumulated work, not a production-readiness
or release claim. The next thread can resume from these Git branches without
access to the previous PC. No build outputs, APKs, fonts, wrapper JARs, dependency
caches, credentials, saved accounts, generated test data, logs or recordings are
included. Required project source, locally modified library source, lockfiles,
licenses and small regression-test source are retained.

## Obtain the matching sources

All three snapshots are branches of https://github.com/SmallThingz/centeral.
Clone them into sibling directories with these exact names:

```sh
git clone --single-branch --branch handoff-20261124-centeral https://github.com/SmallThingz/centeral.git centeral
git clone --single-branch --branch handoff-20261124-centeralssh https://github.com/SmallThingz/centeral.git centeralssh
git clone --single-branch --branch handoff-20261124-centeralsync https://github.com/SmallThingz/centeral.git centeralsync
```

`handoff-sources.json` pins the companion commits. The main checkout's HEAD is
its snapshot revision. These are parentless snapshots so obsolete binary
history is not part of the handoff branches. The original local main branches
were preserved; their base revisions are recorded in the manifest.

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

## Prior qualification and remaining work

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

Whole-product readiness remains open. Continue concrete work against the latest
product direction; do not repeat completed tests just to advance counters.
Known unqualified prerequisites include authoritative first-party Sync license
terms; normal authorized installation/testing/removal of the Linux VPN helper;
an eligible owned on-link Router sink and actual IPv6 host offer; a usable macOS
SDK/linker; and an ordinary enabled semantic accessibility session with the
app's own tree. Previous browser and process-access refusals are unresolved;
do not retry or route around those denied operations. These are separate from
ordinary source development and permitted checks.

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
