# CenteralSSH

Alpha managed-shell client and service directory built on Centeral. Centeral
authenticates devices and forwards system-shell standard input, output, and error
streams. There is no SSH daemon or additional login prompt.

- `crates/centeralssh-core` owns service publication, discovery, ACL sharing, and
  single-use forward creation.
- `src/ui.rs` is the Iced desktop UI and launches this executable's `connect`
  command in a platform terminal.
- `android/` is a Material You client using Centeral's ContentProvider and an
  embedded xterm.js terminal.
- The stable application ID on every platform is `com.smallthingz.centeralssh`.
- The protocol is alpha and intentionally has no compatibility negotiation.

Validate with `cargo test --workspace --all-targets`, strict clippy, and Android
`assembleDebug lintDebug`.

