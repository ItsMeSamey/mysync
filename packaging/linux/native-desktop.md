# Native unprivileged Centeral desktop package

Separate from the legacy Iced/TUI and privileged VPN release. The native package
includes the account, password and folder helpers,
the Qt account manager using the pinned shared UI, their actual source/license notices,
two inert user units and the wake script.
It does not auto-create an account, pair devices, turn on synchronization, or
start/enable/reload a service. A desktop click launches only the Qt application.
Users can start the independent provider, owned by the separate required
smallthingz.central-runtime package, and its wake consumer from the account window.
The desktop package must not include or replace that runtime binary.
Neither the package nor its recipe contains a privileged helper, polkit policy,
installer hook, VPN, Iced frontend or Android artifact.

The root-authorized isolated actual build owns the source/projection/lock,
public vendor, shared-UI source and target toolchain proofs. It builds the
account-owned helpers exactly once as needed using the approved
`desktop-provider-owner` root features with defaults off.
No package source should infer product qualification from the earlier libtest
harness. Verify pairing and login sync with synthetic data before release.

Run the assembler only after independent review of the actual product
artifacts and the shared UI license selection. The v2/v3 receipt consumes the
real target-filtered **production-only** Cargo metadata graph. New retained v4
receipts instead use the unmodified locked workspace metadata (which may unify
other workspace and dev features), the actual selected normal/build `cargo
tree`, and the complete actual release compiler-artifact JSON stream. Verify
all evidence in the original private physical source, target and vendor
namespace, with the notice collector and actual
upstream license supplement files projected read-only. The packager does not
call Cargo, compile, invoke an executable, mutate an account, install anything
or access the network. Its qualified JSON input (exact SHA passed externally)
contains:

* format `centeral.native-desktop-prebuilt.v2`, exact final private source
  commit/tree, target `x86_64-unknown-linux-gnu`, integer pkgrel;
* `cargo_lock_sha256`, `metadata_sha256`, `selected_graph_sha256` from the
  reviewed exact native graph (canonical sorted selected package identity,
  name, version, source and sorted features; hash the compact JSON plus LF,
  see selected_graph());
* `binaries` mapping exactly centeral-folders, centeral-account, centeral-passwords and
  centeral-qt to `{"sha256": "...", "bytes": ...}`;
* for a narrowly scoped folder-helper update preserving the user's actual other
  installed desktop executables, format `centeral.native-desktop-prebuilt.v3`
  additionally takes `retained_package` (name, version, exact old Pacman desc
  and MTREE hashes) and `--retained-package-metadata` pointing at their backed
  up copies. The new folder helper must identify the current compiled source
  commit/tree. The three unchanged account, passwords and Qt rows must declare
  retained installed provenance with `source_commit: null` and match the
  old MTREE SHA-256 and size. A package source commit does not imply these
  retained executables were built from it. The qualified input and payload
  manifest retain the per-binary provenance; v2 homogeneous receipts remain
  supported and cannot supply retained metadata.
* for the coordinated typed-folder runtime/helper update, format
  `centeral.native-desktop-prebuilt.v4` keeps the v3 retained-binary contract
  and adds `production_tree_sha256`, `release_artifacts_sha256`, and
  `release_provider` (exact SHA-256 and bytes of the independently packaged
  provider). Supply `--production-tree` from the exact selected package
  `cargo tree --locked --offline --target x86_64-unknown-linux-gnu -p centeral
  --no-default-features --features desktop-provider-owner --edges normal,build
  --prefix none --format "{p}|{f}"` and `--release-artifacts` from the actual
  normal release build of `centeral-provider` and `centeral-folders` together,
  using `--message-format json`. Map each selected name/version/source
  uniquely to the raw metadata, require the exact actual feature variant set
  equals the successful Cargo artifact stream (including separate build-host
  variants), and verify both optimized release executable identities. Do not
  edit metadata, treat dev-only artifacts as product, or suppress genuine
  dependency notices. Older v2/v3 graph and receipt validation is unchanged.
* exact `unit_sha256`, `wake_unit_sha256` and `wake_script_sha256` for the
  reviewed `packaging/centeral-provider.service`,
  `packaging/linux/centeral-wake.service` and `packaging/linux/centeral-wake`
  respectively; old v1 receipts intentionally cannot qualify v2 payloads;
* `ui` with the exact public shared source commit/tree and `notice_files`
  mapping actual source-relative root/module license and notice paths to their
  actual SHA-256. Verbatim grants must be selected from the checked source,
  never guessed from a package name.

The package is `smallthingz.centeral` 0.1.0, one x86_64 Pacman source recipe
generated with the exact immutable payload archive digest and no build step.
The runtime dependencies are glibc, libgcc, libstdc++, qt6-base>=6.12.1,
qt6-svg>=6.12.1, bash, coreutils and systemd for the wake consumer,
and smallthingz.central-runtime>=0.1.0-2 for v2/v3 receipts. The v4 typed-folder
helper requires smallthingz.central-runtime>=0.1.0-5 for its matching native
read-guard endpoint; installation still does not start or reload it.
The target Qt 6.12.1 package owns the Wayland platform plugin; do not add the
absent historical qt6-wayland package or the broad gcc-libs runtime meta-package.
Verify actual direct/transitive ELF relocation and Qt Wayland plugin ownership
against the target before package acceptance. Any missing/extra dependency
requires review, not an automatic install. The package carries actual licenses
under /usr/share/licenses/smallthingz.centeral/share (the collector index keeps
its original relative share/ prefix). The user units are installed only as
regular files with mode 0644 at /usr/lib/systemd/user; the wake script is a
regular file with mode 0755 at /usr/lib/centeral/wake. There are no unit-enabling
symlinks, hooks, privileged paths or account/configuration files.
Confirm source/output identities and reciprocal package member/MTREE hashes,
exact linked binaries, native ABI, synthetic explicit owner/adapter lifecycle
and Qt account and device management before any user install. A failed stage keeps
INCOMPLETE, never success. An installed package by itself does not claim
paired devices or real BetterMail sync.

For a native account/Qt-only update, `centeral.native-desktop-prebuilt.v5`
requires the actual selected root graph and **only** the normal optimized
`centeral-account` Cargo executable stream. The new Qt and account executable
receipts identify the new exact source, while the folder and password helpers
retain the prior installed package MTREE identities. No provider build or
payload is involved; the installed runtime dependency remains >=0.1.0-5.
The retained-package input directory includes the prior exact `desc`, `mtree`,
`payload-manifest.json`, and `dependency-notices.json` from the installed
package. The manifest digest joins `desc_sha256` and `mtree_sha256` in the
retained pin. The manifest and every dependency/project notice identity must
match the exact installed MTREE, the Cargo lock must be unchanged, and the
actual new account graph's semantic notice closure must match the retained
binary closure. Cargo path label changes alone do not invalidate actual grant
bytes. A difference requires separate review, not omission of retained grants.
