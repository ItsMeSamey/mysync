# Imported forks and third-party licenses

Centeral's root `MIT OR Apache-2.0` license applies to Centeral-owned code. It
does not replace the licenses or copyright notices of imported projects.

The repository contains modified source forks:

- `crates/hypercore`: fork of `datrs/hypercore`, licensed `MIT OR Apache-2.0`.
  Its upstream `LICENSE-MIT`, `LICENSE-APACHE`, copyright notices, changelog,
  and compatibility material are retained in that directory.
- `crates/hyperbee`: fork of `cowlicks/hyperbee`, licensed `MIT OR Apache-2.0`
  by its upstream `Cargo.toml`. The fork retains that license expression and
  upstream repository attribution.
- `crates/peeroxide`: fork of `Rightbracket/peeroxide`, licensed
  `MIT OR Apache-2.0`. Its upstream license files are retained, as are
  `THIRD_PARTY_NOTICES` and the per-crate license files.
- `crates/hyperdrive`: licensed `Apache-2.0` as declared by its package
  manifest. This package is not relicensed by the root dual-license choice.
- `crates/lru`: vendored `lru` 0.16.4 (MIT) with the upstream lru-rs#238
  panic-safety fix for `LruCache::pop`; its upstream MIT license is retained.

`assets/SpaceGrotesk.ttf` is distributed under the SIL Open Font License 1.1;
its license is retained as `assets/OFL-SpaceGrotesk.txt`.

When redistributing a fork independently, preserve the license and notice files
inside that fork together with any copyright notices in its source or metadata.
