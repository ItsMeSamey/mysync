# Canonical sibling paths

The two pinned companion revisions in `source-pins.json` still refer to the historical sibling directory `centeral`. The repository's current canonical directory is `mysync`. These two small path-only patches make the source graph reproducible without a directory alias, changing API/features, selecting another version or downloading dependencies. They modify only the two Cargo manifests in each exact detached companion checkout. The UI checkout is unmodified.

From the root of this `mysync` checkout, first verify the exact companion HEAD/tree pairs in `source-pins.json`, and ensure each companion has no unrelated tracked modifications. Apply once to the original unmodified pinned revisions (if already applied, the reverse check and postimage hashes below verify them; do not reapply or reset an existing checkout):

```sh
root=$(pwd -P)
git -C ../centeralsync apply --check "$root/docs/companion-paths/centeralsync-mysync-paths.patch"
git -C ../centeralssh apply --check "$root/docs/companion-paths/centeralssh-mysync-paths.patch"
git -C ../centeralsync apply "$root/docs/companion-paths/centeralsync-mysync-paths.patch"
git -C ../centeralssh apply "$root/docs/companion-paths/centeralssh-mysync-paths.patch"
```

Verify exact SHA-256 before and after (each file's Git mode remains `100644`):

| Companion manifest | Original SHA-256 | Path-reanchored SHA-256 |
| --- | --- | --- |
| `centeralsync/Cargo.toml` | `4676f50eef5b0b20d136b87bc18645a3ec7a0e3fd611890fbe8c2fd43951ded9` | `fe206d9fafca2b67f8385708240236a1412ba16bb9f7d45530bb6c112a2aec02` |
| `centeralsync/crates/centeralsync-core/Cargo.toml` | `d29105e3945ae5b1f644101a9224f7e099cb6499b8896a72f68c05216413832d` | `c6c3726b1c5b4c34109c5595a48931a808e2dd5131cfc3db34d6eaa9b4c3d806` |
| `centeralssh/Cargo.toml` | `840718ca05e80549582845725cc3fa443be661001b9567f773957bac3e66e466` | `2275c191e029725f5f6a2a8168a3b0a97f7455d523184733972f5814f276451d` |
| `centeralssh/crates/centeralssh-core/Cargo.toml` | `85543df71f75b48623d520dca1cd90ee378a9bbb8b5168a3116097c0f0e1f330` | `1b9d1c98bc1e06a335be741945bf2a187fd1168af4d0c9009ffc04464ce9313d` |

The pinned checkout commit/tree remains unchanged; `git status --porcelain --untracked-files=no` in each companion should list exactly these two modified manifests. Verify the current `mysync` lock and use the normal locked Cargo/Gradle build. If original or reanchored hashes differ, stop rather than substituting a dependency or applying a fuzzy modification. These are source-path repairs, not runtime compatibility or app-data migration.
