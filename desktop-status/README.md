# Central Device Status for Arch Linux x86_64

This is a read-only preview. The Qt process opens only the pinned Rust status
adapter. It never launches the provider, enrolls accounts, initiates pairing,
changes sync settings or transfers mail. The adapter owns authentication of
the local provider. The client trusts only that executable at the fixed
root-owned path and reports a verified provider only on its valid ready event.
There is no daemon unit, automatic activation, launcher hook or privileged helper.
A separate provisioned provider session is required to see devices.
No People or folders appear. Pairing and BetterMail controls stay disabled.

The client uses the shared public panel from SmallThingz/ui at
21ecc517ad50853bbd0009aa60bd7a5f2689e258 (tree cb1c87d3b848fc785d8625f98e752f1c82ba5282).
Pass -DUI=/absolute/path/to/ui at configure time for that exact checkout. Do not substitute the
retired similarly named panel. Build with a C++17 compiler, CMake, Qt 6 Widgets,
Python 3, bsdtar, gzip, zstd and Ninja. Build and stage without system changes.

    cmake -S . -B build -G Ninja -DCMAKE_BUILD_TYPE=Release -DUI=/absolute/path/to/ui
    cmake --build build -j2
    ctest --test-dir build -V
    mkdir out
    ./package.sh build out

The CLI option --check-status uses the real window and bound panel, prints no
device data and exits 0 if verified, 2 offline, 3 missing/incompatible adapter
or 4 on failure. Use QT_QPA_PLATFORM=offscreen for headless checks.
The separate test target starts a synthetic stdio process. No test override is
compiled into the production executable. The UI rejects over 128 linked rows,
unsupported capability changes, invalid epochs and malformed snapshots.
Host loss retires the view. Refresh retries on demand. A 30-second check backs
up change events and a 12-second timeout clears unresponsive status.

## Separate runtime

Private build inputs and the runtime package remain on the target. No private
source or Rust executable is included in this source archive. The product build
projection a6838e3cba75bf46cfcc58aca8cf905be3a3ee25 differs from the later Git
commit 055241a38eadfcc361a913ee3f0072230d1babbb. Both executable entry source
blob IDs match (provider dfacd97eb6fc3204e97e11bf9d212e7690fd7ab0, host
187c5cc51059bc9e308321f8d6f5576680d416da). This is not a complete source
equivalence claim. The separate packaging source was present in the release
projection, absent at the later commit. Its combined recipe expects retired
UI grants and the workspace union graph. Do not certify that recipe as-is.

For the exact prebuilt release, collect-notices.py uses the approved private
collector functions inside a read-only namespace. It checks the 188-package
metadata union and independently checks the production tree of 187 before
collecting. The only metadata-only package is value-bag 1.14.1. Mount the
product source under /work/source, vendor under /work/vendor, metadata as
/work/metadata.json, retained tree as /work/tree.stdout, retained qualifier
as /work/qualify-tree.py and a fresh writable /out. No Cargo invocation.
Run with isolated Python (-I -B) and no network. Then run runtime.py with
the read-only release directory, /out/review/licenses and a fresh target
archive path as its three arguments. Only the two checksum-pinned Rust ELFs
and exact license inventory are admitted. No provider configuration is included.

## Validation scope

The preview was compiled against Debian Qt 6.8.2. The Arch Qt 6.12.1 target
requires PIC with no executable copy relocations. The exact extracted Qt and
host executables reported offline at 1x and 2x in isolation without a provider.

The optional check-synthetic.sh test takes the exact preview Qt executable,
Rust host and retained Rust test binary as positional arguments. It requires
bubblewrap user namespaces. It runs the real Rust IPC server with synthetic
owner state and no network access outside the sandbox. A test-only launcher
runs the pinned Qt status check at 1x and 2x, then replaces itself with the
unmodified Rust adapter for each of the two fixture attachments. All four Qt
checks verified the provider. The Rust fixture verified owner replacement,
retirement and unchanged registration state. The Qt process exits after
each check. It does not itself watch those transitions in this test.

The production provider executable has no automatic start mechanism here.
The fixture uses a real service implementation in a Rust test process. It
does not qualify an enrolled production account, Android or BetterMail sync.
