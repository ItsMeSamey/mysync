# CenteralSSH

Alpha SSH client and service directory built on Centeral. Keep SSH end-to-end:
Centeral provides authenticated TCP forwarding, while OpenSSH/JSch performs SSH
host authentication, user authentication, encryption, and terminal transport.

- `crates/centeralssh-core` owns service publication, discovery, ACL sharing, and
  single-use forward creation.
- `src/ui.rs` is the Iced desktop UI and launches the platform OpenSSH client.
- `android/` is a Material You client using Centeral's ContentProvider and JSch.
- The stable application ID on every platform is `com.smallthingz.centeralssh`.
- The protocol is alpha and intentionally has no compatibility negotiation.

Validate with `cargo test --workspace --all-targets`, strict clippy, and Android
`assembleDebug lintDebug`.

