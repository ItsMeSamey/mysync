# Centeral native Quit ownership patch

This is iced_winit 0.14.0 from the crates.io archive, SHA-256
`8b7dbedc47562d1de3b9707d939f678b88c382004b7ab5a18f7a7dd723162d75`.
The normalized manifest, dependency versions/features and packaged upstream
metadata remain unchanged. `.cargo_vcs_info.json` records commit
`3997291f318a8bc06fa522f5579836fb3feb94df`.

The upstream winit subcrate archive omits LICENSE. The added MIT LICENSE is
copied byte-for-byte from the locked iced 0.14.0 archive at that exact same
upstream commit (1073 bytes, SHA-256
`fc9086ba4eba4b77e4c603906362742bc3715ffa2c7810c6074fe7780d3a0398`).
Upstream: https://github.com/iced-rs/iced/blob/3997291f318a8bc06fa522f5579836fb3feb94df/LICENSE

Only src/lib.rs differs: Runner holds its instance in Option; the macOS-only
exiting callback takes it before AppKit can exit the process. The event entry
guard rejects callbacks after the take; each poll iteration also stops when a
nested event handler has requested exit. Normal Event::Exit completion and the
stored error result are preserved. A completed future drops harmlessly; on
abnormal exits, taking a still-pending future matches the original Runner Drop
that happened after run_app returned. The existing ManuallyDrop UI behavior on
abnormal cancellation is not turned into graceful UI cleanup by this patch.
Use together with the paired Centeral Winit native termination patch.
