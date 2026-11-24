# Centeral rendering correction

This is iced_tiny_skia 0.14.0 from the crates.io package, retaining its MIT
license and dependency versions. Centeral uses this local patch for all three
desktop applications.

Partial repainting previously drew complete shadows outside the cleared damage
region. Repeated updates darkened unchanged card pixels. Shadow extents were
also missing from damage tracking and visibility checks, leaving stale shadows
when cards moved or disappeared.

The patch shares the visual bounds calculation between damage tracking and
visibility checks, clips shadow drawing to the current damage/layer mask, and
keeps absolute pixel coordinates when shadows cross the surface boundary.

The two test modules compare actual incremental rendering against complete
frames, including independent layer-clip and translated-crop pixel oracles.
They cover 17 cases without a window, display server, network or font fixtures.
