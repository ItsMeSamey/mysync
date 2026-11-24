# CenteralSync

Alpha cross-platform folder-sync client for Centeral.

- `crates/centeralsync-core` owns manifest reconciliation, filesystem safety,
  Centeral resource registration, and group grants.
- `src/ui.rs` is the Iced desktop UI and must follow Mundy system appearance.
- `android/` is a pure Kotlin/Compose Centeral client using document-tree URIs.
- Desktop and Android share app ID `com.smallthingz.centeralsync`, resource IDs,
  manifest JSON, SHA-256 hashes, and deterministic conflict ordering.
- Own devices are implicit recipients; groups must be explicitly selected.
- Do not follow symlinks or accept absolute/parent-traversing remote paths.
- Alpha formats may break without migration or version negotiation.

