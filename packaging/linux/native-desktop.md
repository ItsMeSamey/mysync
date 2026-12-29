# Native unprivileged MySync Linux release

The installed product has exactly one executable, `/usr/bin/mysync`. Provider
and wake are service roles. Previous account/folder/resource/control and
UI-host subcommands are rejected by the installed dispatcher; synthetic
standalone test targets are not product executables or app interfaces. Consumers must use the shared typed client
library. A desktop click (or `mysync gui`) loads the separate non-executable Qt library through
the private versioned launcher/GUI C ABI. Headless roles never load Qt.
The launcher passes a bounded same-process typed account callback to that
GUI. Each Qt worker retains its original cancellation pipe; cancellation
or exit retires that request and joins its runtime before the DSO owner
can be destroyed. There is no production account helper subprocess.
The standalone read-only status fixture remains a test-only source, not
another packaged GUI. Actual native account lifecycle/owner/cancellation
qualification is required before installing this candidate.

The stable installed app package `smallthingz.centeral` owns `/usr/bin/mysync`,
the two unchanged user unit filenames, mode-0644 `/usr/lib/mysync/libmysync-ui.so`,
launcher/icon and all actual native/shared UI notices. The separate
`libmysync` package owns only the public versioned DSO, header,
pkg-config and its notices. The app retains its current package name rather
than introducing an additional runtime package; historic separate runtime/status
packages conflict and are replaced. No helper executable, symlink alias, wake
shell script, privileged VPN helper, install hook or account data ships.
The headless launcher does not load or link Qt unless the GUI is requested.
The units are inert regular mode-0644 files: their names, dependencies,
runtime markers and XDG/account directories have not changed. The package
itself never starts, reloads or enables a service.

## Qualification and assembly

Use the isolated, reviewed native source/projection/lock, actual public
vendor, pinned shared UI and matching target toolchain. Build exactly one
normal optimized product executable using defaults off and the tested opt-in
`desktop-native-folder,desktop-native-control-file,desktop-native-mail,reviewed-read-wake` (which include `desktop-native-control`, `desktop-owned-data` and `desktop-provider-owner`):

```sh
cargo rustc --release --locked --offline --target x86_64-unknown-linux-gnu \
  -p centeral --no-default-features --features desktop-native-folder,desktop-native-control-file,desktop-native-mail,reviewed-read-wake \
  --bin mysync --message-format json -- -C link-arg=-Wl,-z,pack-relative-relocs
```

The Arch release uses standard ELF RELR and requires glibc >= 2.36.
The additional flag applies to the final native executable only (not
all dependency compilations). Verify DT_RELR/DT_RELRSZ and
GLIBC_ABI_DT_RELR on the actual artifact before qualification.

Build the client library with `make -C clients/desktop PACK_RELR=1`
for this same Arch release, then run its actual ABI and consumer tests.
For a general non-Arch build, omit the opt-in final-link flag and target
the loader actually supported by that distribution.

Record the complete actual compiler artifact stream. Collect the unmodified
locked workspace metadata without unused dependency resolution (`cargo metadata --locked --offline --no-deps --format-version 1`) and actual selected normal/build tree:

```sh
cargo tree --locked --offline --target x86_64-unknown-linux-gnu -p centeral \
  --no-default-features --features desktop-native-folder,desktop-native-control-file,desktop-native-mail,reviewed-read-wake --edges normal,build \
  --prefix none --format "{p}|{f}"
```

Build `libmysync-ui.so` from the exact shared UI source pin using
[desktop-native instructions](../../desktop-native/README.md). Retain the
actual source and license inputs; do not infer their identity from the
previous installed package. The qualified receipt format is
`centeral.native-desktop-prebuilt.v9`; its exact JSON fields are:

- `format`, `source_commit`, `source_tree`, `target` (x86_64-unknown-linux-gnu),
  `pkgrel` (at least 11, advancing the installed v10 app), and optional sorted
  `selected_features` containing the exact actual resolved root features.
- `cargo_lock_sha256`, `metadata_sha256`, `selected_graph_sha256`,
  `production_tree_sha256`, `release_artifacts_sha256`. The graph fingerprint
  is the compact JSON plus LF of the actual selected package IDs, names,
  versions, sources and sorted feature variants (see `selected_product_graph`, which checks the actual compiler-artifact manifests and Cargo.lock instead of resolving unused workspace dependencies).
- `binaries` exactly `mysync` and `libmysync-ui.so`, each
  `{"sha256":"...", "bytes":n}`. Both are freshly qualified outputs; no older
  installed executable or mixed-version retained receipt is accepted.
- `unit_sha256`, `wake_unit_sha256` from the two current reviewed unit sources.
- Optional `provider_api_proof_sha256`: SHA-256 of the separate real runtime API
  qualification receipt, tied to this exact source commit/tree, executable
  hash, client hash, SONAME and ORE1 capability. It must record actual kernel
  peer identity, own resource, roster, cancellation without replay and
  refusal of stale provider generation. Synthetic packager fixtures alone
  do not establish these checks; do not fabricate this receipt. For specialized
  modes use `mysync.native-provider-api-proof.v2`, with exact selected feature
  list, client header SHA-256, sorted versioned export list, real listener startup
  and single executable check, and per-mode actual checks matching MODE_POLICY. Ordinary builds need no external provider proof; production deployment requires actual qualification.
- `ui`: exact pinned `commit`, `tree` and `notice_files` mapping the reviewed
  source-relative license/grant paths to their SHA-256. Never guess notices
  from dependency/package names.

Call `scripts/package-native-linux.py` with the absolute physical paths
`--input`, `--input-sha256`, `--metadata`, `--production-tree`,
`--release-artifacts`, `--vendor`, `--artifacts` (contains only the two
qualified inputs), `--ui-root`, `--provider-api-proof`, `--provider-client-library`,
`--consumer-readiness`, `--consumer-artifacts` (optional paired release evidence) and new `--output`. For distinct packaging-only policy changes, pass `--source-root` with the exact compiled source and both packaging source commit/tree fields separately. The script checks
the actual single release Cargo artifact with optimized profile, exact
selected graph, both ELF roles, no Qt DT_NEEDED in the launcher and exported
`mysync_ui_main_v2` in the Qt library. The runtime recipe records first-party MIT and the actual selected dependency
license declarations, with exact notice files; identical notice bytes are stored once
under their SHA-256 and each per-dependency index entry preserves its original
filename/path, source and license attribution; it does not relabel historical
companion artifacts or imported code. The same app package retains the exact MIT and
Apache shared UI grants alongside selected Rust notices. The runtime virtual capability `mysync-ore1-resource=1` describes the exact compiled feature-enabled provider, not a deployment readiness claim. Optional runtime proof binds the actual separate client DSO. The DSO
is read-only verified for its exact SHA-256, SONAME and versioned ABI 1 exports;
it is owned solely by the separate client package, never copied here. The
`consumer_readiness_sha256` receipt binds provider source/tree, actual dispatcher
and client SHA-256 to each affected deployed consumer’s source commit, exact
package/test artifact hashes, direct API, retired CLI absence, actual native
qualification and coherent transaction. It must account for MyFM, MyKB, MyPass, Control, WikiDict and MyMail at minimum.
The v2 readiness receipt explicitly records deferred owners/reasons; it cannot
claim complete deployment qualification while any owner is deferred.
A private product build/ABI test alone never qualifies deployment; ordinary package output without coordinated consumer proof is explicitly labeled DEPLOYMENT_NOT_QUALIFIED. It never compiles, runs product code,
modifies an account, installs anything or accesses a network. Its one immutable
prebuilt archive and PKGBUILD generate one regular `smallthingz.centeral` app
package. The separate `libmysync` ABI package contains only its
versioned DSO, headers, pkg-config and license notices. The historic split
runtime package is explicitly replaced/conflicted, not advertised as another
provider. A remaining
`INCOMPLETE` marker means failure; do not install.

Assemble the verified separate library with `scripts/package-native-client.py`
passing the actual v2 provider input/proof and hashes, physical client stage,
new output and pkgrel at least 3. The package owns only its versioned DSO,
symlinks, header, pkg-config and required notice record; no helper or second
application package.

Check actual target loader dependencies and the Qt Wayland platform plugin
ownership. Qt 6.12.1 owns the plugin; do not add the absent historical
qt6-wayland package or broad gcc-libs metadata. Verify the resulting app and separate ABI package member/MTREE identities
against their qualified archives and exact sources.

## Atomic deployment and compatibility acceptance

The old account/folders/password/control/provider/UI-host executable paths
will disappear as part of a successful upgrade. Desktop consumers must use
the separately packaged shared typed client library, not spawn dispatcher
subcommands. The client package `libmysync` requires the
provider capability `mysync-ore1-resource=1` and provides
`libmysync.so=1-64` / `mysync-client-abi=1`. A v2 actual qualification adds
only the proven paired capabilities: provider `mysync-ore1-keyboard=1`,
`mysync-ore1-control-portable=1`, `mysync-ore1-folder=1`; client
`mysync-client-keyboard=1`, `mysync-client-control-portable=1`,
`mysync-client-folder=1`. These are modes 4, 5 and 8/9/10 respectively, not
Control file exchange modes 6/7 or cold wake v2. Missing proof means no such
specialized capability. Consumers declare their exact ABI
and provider capability dependencies; they must also reject a stale live
daemon/connection before any operation. The same library name on disk does
not prove the running service speaks the matching protocol.

Install the one app, shared library and corresponding qualified migrated
consumers in one transaction. Explicitly deferred owners remain separate
readiness blockers; a partial transaction must not be represented as suite-wide
qualification. Historical consumers' optional helper dependencies may not
express this requirement, so an old package-manager graph alone is not an
activation gate. Do not silently install over an unaccounted consumer. A separately coordinated
partial deployment needs an explicit owner decision and rollback artifact.
Gracefully retire original users of the replaced helper paths only while
their actual operations are idle. Do not interrupt a vault, active transfer
or running provider and never force a lock or cleanup. Retire the original
service generation, reload the unit definitions and verify exact newly
started provider identity before attempting a real operation.

Run `scripts/test-mysync-package-transition.py` for the mocked atomic
ownership move and incompatible partial-upgrade refusals (private isolated
Pacman database, inert synthetic payloads). This validates package metadata,
not daemon/runtime compatibility.
Run `scripts/test-mysync-dispatcher.py` against the actual release executable
and DSO for no-Qt headless dispatch, missing-library failure, actual ABI load
and singleton GUI. Qualify real paired synthetic account/folder/copy,
Control transfer and opaque MyPass v1 and v2 writer round trips separately;
v2 readiness must include exact roster and actual positive own-writer receipt.
No source-only test, installed package or successful mock transaction
establishes actual cross-device operation or real-vault synchronization.

For the owner's private local build only, `MY_LOCAL_PACKAGE=1` omits the
project's own MIT license copy from packaged notices. Source LICENSE and
license metadata remain, as do all attribution, imported/third-party MIT and
other grants, and exact shared UI notices. The package manifest records
`local_package: true`; the default remains the complete distributable notice
set. Do not redistribute the private-profile package.

If the owner also explicitly supplies an absolute durable `MY_LOCAL_NOTICE_DIR`
outside the package output (`/tmp`, `/run` and `/dev/shm` are not durable),
the remaining staged notices are written to a shared content-addressed gzip
store with immutable per-package path/hash records. Every original byte is
verified before the owned staged license directory is retired. The package
manifest keeps the relative record reference. If the external directory is
not supplied, all remaining required notices stay in the package.
