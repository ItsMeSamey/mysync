# Centeral native Quit patch

This is Winit 0.30.13, copied from the crates.io archive without a dependency or
feature change. Archive SHA-256:
`a6755fa58a9f8350bd1e472d4c3fcc25f824ec358933bba33306d0b63df5978d`.
The packaged `.cargo_vcs_info.json` records the upstream commit. The packaged
Apache-2.0 `LICENSE`, normalized `Cargo.toml`, and all other upstream metadata
are retained. Use this patch with the paired Centeral `iced_winit` patch.

Only `src/platform/macos.rs` and
`src/platform_impl/macos/{app_state,event_loop,mod}.rs` differ from upstream.
`src/platform_impl/macos/termination.rs` is the added pure request policy;
`centeral/tests/macos_termination_policy.rs` exercises it without AppKit.

Native menu, Cmd-Q, Dock, and ordinary system termination requests defer with
NSTerminateLater. The ready-gated common-mode observer asks each managed window
to follow its existing CloseRequested path. Shared event slots let it adopt earlier default-mode events and carry new
native events through the modal loop without duplicate delivery. Ordinary
callbacks keep their original scheduling order; consumed slots are pruned. Normal Provider shutdown
still waits for startup/retirement and compare-before-clear clipboard cleanup.
An explicit failed Provider logout cancels the native request, preserving the
visible error and allowing a fresh Quit attempt. Ordinary deferred window
events survive this veto.

The actual event-loop exit sends LoopExiting once. The paired Iced callback
releases its owned instance/runtime before the native YES reply. Startup with
no managed window waits for the first window or a real application error exit;
empty native windows are not a cleanup-completion signal. Error exits retain
Iced's prior abnormal Drop semantics, not an observed Provider async barrier.
Cleanup panics reply NO before the original panic propagates.

A request made reentrantly inside an active Winit handler cannot safely enter
another modal termination loop. That exceptional request returns Cancel and
queues ordinary close requests after the handler unwinds; this can cancel an
OS logout/restart/shutdown. No current Centeral app opens a blocking native
modal from a handler. The patch does not promise termination of arbitrary
windowless Winit daemons, forced process kills, or OS timeout termination.

Only the macOS platform implementation changes termination behavior. Windows,
Linux and Android retain their prior platform code. Pure policy tests are not
native runtime evidence: actual Cocoa menu/Dock/logout behavior requires a
macOS host. The requested macOS route is build-only.
