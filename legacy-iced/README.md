# Historical Iced frontend

This standalone workspace preserves the original Iced Linux/Windows/macOS
application and its explicit native QA fixture, reusing the original source.
It is deliberately outside the active Centeral workspace: Cargo resolves
optional dependencies before selecting a target, and the original exact
Git dependencies are no longer available. They must be recovered as real
source commits before generating an independently qualified Cargo.lock.

The pinned stop-review source remains
SmallThingz/native-ui-components commit 7ca2c7e2e4533c0b08be17f519d866753c8a1ecd
with its original native-ui dependency. The renamed shared UI repository
provides Qt/Kotlin, not a compatible Iced replacement. Do not repin to
unrelated source, fabricate a lock or silently build a reduced frontend.

After recovery, the original frontend and fixture are selected via
`cargo ... --manifest-path legacy-iced/Cargo.toml --locked`.
The native Linux account manager, Rust provider/helper/TUI and Android
builds remain separate in the active workspace.

The old Linux full-bundle and Windows/macOS package flows require separate
requalification with the recovered independent graph and notice provenance.
They are not claimed as available until that work succeeds.
