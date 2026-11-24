# Centeral one-shot owned-surface diagnostic

Base: crates.io iced_wgpu 0.14.0, package checksum
ff144a999b0ca0f8a10257934500060240825c42e950ec0ebee9c8ae30561c13.
The source is copied from the installed package, including Cargo.toml.orig,
Cargo.lock and .cargo_vcs_info.json. Only the local .cargo-ok cache sentinel is
omitted. The package declares MIT but does not contain the license text; the
included LICENSE is copied byte-for-byte from the existing local Iced 0.14 fork
at ../iced_tiny_skia/LICENSE, with the Iced authors' copyright preserved.

The narrow source delta adds owned_surface.rs, exports that module, and inserts
optional hooks at compositor surface configuration and presentation. Existing
renderer/shaders, adapter/backend selection, format, alpha and present mode are
unchanged. A small Surface wrapper carries the owned raw-window-handle key;
the original public free present function remains available.

The main application's exact Linux --diagnose-own-welcome-surface argument plus
its private marker/output validation arms one process-local request only after
checking there is no account or active application work. Its normal live-window
callback requests the exact ready Welcome window, then one redraw. Only that
surface can consume the request. In this explicit diagnostic mode account and
other application transitions remain blocked until normal close, including
after readback finishes. Ordinary invocations never arm the hook.

If supported, the diagnostic adds COPY_SRC to that surface configuration and
copies the same acquired frame after rendering and before presentation. This
can change allocation and timing and does not prove baseline equivalence.
The staging buffer stays within 16 MiB and the device limit; per-axis bounds
allow the observed 1920x2160 geometry. Only four-byte RGBA/BGRA linear/sRGB
formats are accepted. Mapping waits for the exact copy submission for at most
two seconds using wgpu's public timeout. Timeout cancels mapping but does not
establish completion of the GPU copy; normal device/process teardown still
owns that work. No extra worker thread or forced graphics backend is added.

If wgpu never configures a surface (for example, an ordinary tiny-skia fallback),
the first requested Welcome window returns an explicit missing-callback failure;
no offscreen substitute is captured. If readiness/window callbacks never occur,
normal close cancels the pending request and writes an incomplete receipt.
A complete readback records pixels and the same-frame presentation call, not
scanout or compositor success. No foreign surface or account content is read.
