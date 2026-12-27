# Native Centeral desktop

This directory is only the private, read-only stdio adapter and build recipe.
The desktop chrome, connection summary, and refresh action use the shared
Qt DesktopUi system palette, semantic surfaces and controls, with the exact
Centeral launcher artwork.
Device/status/review widgets come from the shared UI CentralPanel component,
not the historical desktop-status preview. The independently built
Rust provider and UI host remain separate executables. The desktop starts only
its own `/usr/bin/centeral-ui-host --desktop-stdio-v1` child. It never opens the
provider endpoint, starts a provider, creates an account, or sends pairing,
unlink, mail-sync, credential, or app-key operations. An explicit Refresh sends
only the bounded read-only snapshot command. Provider state changes are
event-driven; no recurring GUI polling is added. Missing, stale, malformed or
capability-bearing frames retire the UI view. Production enrollment and record
gates remain disabled.

For a reviewed private build, supply the exact verified public root from
shared-ui.pin as CENTRAL_SHARED_UI. Build only centeral-qt and, if qualification
is requested, central-native-frame-test. The source pin is checked by the
separate guarded build admission, not a download script or credential access.
Do not package old preview binaries. Use the prebuilt native package recipe
only after real current Rust and Qt artifact, lifecycle, ABI and notice proofs.
