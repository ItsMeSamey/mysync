# Native unprivileged Centeral desktop package

Separate from the legacy Iced/TUI and privileged VPN release. The native package
includes the independent Provider executable, the read-only SDK stdio adapter,
the private read-only Qt adapter using the pinned shared CentralPanel, their actual source/license notices and one inert user unit.
It does not auto-create an account, pair devices, turn on synchronization, or
start/enable/reload a service. A desktop click launches only the Qt application.
The adapter may attach to an explicitly running Provider but cannot start one.
Neither the package nor its recipe contains a privileged helper, polkit policy,
installer hook, VPN, Iced frontend or Android artifact.

The root-authorized isolated actual build owns the source/projection/lock,
public vendor, shared-UI source and target toolchain proofs. It builds the
three named executables exactly once as needed using the approved
`desktop-provider-owner,desktop-stdio-host` root features with defaults off.
No package source should infer product qualification from the earlier libtest
harness. Setup/pairing feature remains off; app-specific synthetic typed framing
is separate from live app integration.

Run the assembler only after independent review of the actual product
artifacts and the shared UI license selection. It consumes the real target-
filtered **production-only** Cargo metadata receipt (root dev-dependencies
excluded from the isolated production projection, no owned-relay-fixture
feature; the separate warm libtest projection retains its dev dependencies)
within its original private physical
`/work/source` and vendor namespace, with the notice collector and actual
upstream license supplement files projected read-only. The packager does not
call Cargo, compile, invoke an executable, mutate an account, install anything
or access the network. Its qualified JSON input (exact SHA passed externally)
contains:

* format `centeral.native-desktop-prebuilt.v1`, exact final private source
  commit/tree, target `x86_64-unknown-linux-gnu`, integer pkgrel;
* `cargo_lock_sha256`, `metadata_sha256`, `selected_graph_sha256` from the
  reviewed exact native graph (canonical sorted selected package identity,
  name, version, source and sorted features; hash the compact JSON plus LF,
  see selected_graph());
* `binaries` mapping exactly centeral-provider, centeral-ui-host and
  centeral-qt to `{"sha256": "...", "bytes": ...}`;
* exact `unit_sha256` for the reviewed `packaging/centeral-provider.service`;
* `ui` with the exact public shared source commit/tree and `notice_files`
  mapping actual source-relative root/module license and notice paths to their
  actual SHA-256. Verbatim grants must be selected from the checked source,
  never guessed from a package name.

The package is `smallthingz.centeral` 0.1.0, one x86_64 Pacman source recipe
generated with the exact immutable payload archive digest and no build step.
The runtime dependencies are glibc, libgcc, libstdc++ and qt6-base>=6.12.1.
The target Qt 6.12.1 package owns the Wayland platform plugin; do not add the
absent historical qt6-wayland package or the broad gcc-libs runtime meta-package.
Verify actual direct/transitive ELF relocation and Qt Wayland plugin ownership
against the target before package acceptance. Any missing/extra dependency
requires review, not an automatic install. The package carries actual licenses
under /usr/share/licenses/smallthingz.centeral/share (the collector index keeps
its original relative share/ prefix). The independent user unit is
installed only as a regular file at /usr/lib/systemd/user; there are no
unit-enabling symlinks, hooks, privileged paths or account/configuration files.
Confirm source/output identities and reciprocal package member/MTREE hashes,
exact linked binaries, native ABI, synthetic explicit owner/adapter lifecycle
and Qt read-only status behavior before any user install. A failed stage keeps
INCOMPLETE, never success. An installed package by itself does not claim
paired devices or real BetterMail sync.
