# MySync native client library

The MIT-licensed desktop library uses the same first-party Rust SDK as the
provider. This replaces the earlier independent C transport implementation
while preserving its public C ABI, SONAME, symbol version, and wire tests.
The independent implementation remains in repository history as an original
qualification baseline. The product API is a single native shared library;
no app-to-app subprocess, duplicate IPC encoder, TCP fallback or caller
identity override.

**Scope:** generic ORE1 mode-2 own resources and roster, plus the reviewed
keyboard offer (mode 4) and the typed MyPass vault exchange. Specialized file and other application
interfaces require their explicit matching provider contracts. The daemon
decides authentic caller permissions.

## C ABI 1

Use /usr/include/mysync.h and pkg-config mysync. Link directly with -lmysync. Runtime SONAME libmysync.so.1, exported MYSYNC_1 symbols only. Runtime ABI version must equal 1 before use. Functions are synchronous; call on worker threads rather than UI threads.

Slices borrow immutable memory for the duration of a call; data must be NULL exactly when len is zero. Returned opaque client, buffer and roster objects are owned by the caller, freed with the corresponding library function, never free()/delete. Buffer contents and roster IDs are binary, not NUL-terminated; buffer len=0 with successful non-NULL object means a real empty result, not ABSENT. Outputs must not alias one another or live caller inputs. Failure initializes output pointers to NULL and output identity/ID to zeros. Immutable clients may be shared by concurrent calls; free only after all uses return. Each call uses its own fresh socket and checks the original generation and account/device identity. Reopen explicitly after generation replacement/account change; never blindly replay a previous operation.

Cancellation tokens are one-use and distinct for concurrent calls, optionally NULL. A valid operation claims its token; a second claim returns BUSY even after completion. Invalid argument calls do not claim it. request is thread-safe and idempotent; free only after all operations and requests using it return. Pre-operation cancellation gives CANCELLED; a partial/uncertain request gives UNKNOWN. UNAVAILABLE means no operation bytes sent; ACCOUNT_CHANGED means identity mismatch before request. REJECTED and ABSENT are definitive server responses. UNKNOWN means the operation may have committed; reconcile by appropriate read or user decision, never automatic retry. INTERNAL denotes local failure and is not a safe-retry promise. Time limits apply without a cancellation token.

## Packaging / acceptance

Build and synthetic socket checks: make -j1 test (uses the existing locked Rust workspace build). No live service needed. The fixture uses a short, private, ephemeral directory to fit AF_UNIX pathname limits and never accesses the user's endpoint.

Package the runtime as libmysync.so.1.0.0 plus .so.1 symlink with matching exact protocol-generation compatibility metadata; development package contains .so linker symlink, header and mysync.pc. Require a daemon release known to provide the relevant ORE1 mode and verified application ownership. The ORE1 greeting is a runtime gate; no existing deployed provider is assumed to support this candidate. Existing apps must be rebuilt against the header and depend on the qualified libmysync package major. Verify actual DT_NEEDED libmysync.so.1 on each linked consumer, DT_SONAME libmysync.so.1, MYSYNC_1 symbols and no separate SDK/Qt runtime library NEEDED. Validate clean staging installation with pkg-config and real packaged consumer, incompatible package/daemon protocol rejected, and socket/account-generation replacement aborts without effect. A future incompatible change needs a new symbol/SONAME major or explicitly versioned specialized wire mode; do not claim compatibility from a matching library filename alone.

No installation, daemon restart, upstream push or real-account testing is implied by this source candidate.

The Rust standard-library copyright HTML is included verbatim in deterministic
`COPYRIGHT-library.html.gz` to avoid storing 1.5 MB of repetitive markup.
Use `gzip -dc COPYRIGHT-library.html.gz` to recover the original complete text;
`NOTICE-INDEX.json` records original and stored filenames, byte counts and
SHA-256 identities. MIT, Apache and LLVM exception texts remain uncompressed.
The reversible notice-staging regression can run independently of Cargo with
`python3 clients/desktop/test-package-notices.py` from the repository root.

`MY_LOCAL_PACKAGE=1 make install` is only for the copyright owner's private
local package. It omits this repository's own MIT license copies and
content-addresses identical remaining notice texts while retaining each
original per-package filename/hash/attribution. All third-party licenses and
Rust standard-library notices remain. The default install keeps the complete
distributable notice set, and source LICENSE / metadata are unchanged.

For a private package staged under an explicit `DESTDIR`, the owner can also
set absolute durable `MY_LOCAL_NOTICE_DIR` outside that staging directory.
The exact notices are exported and reread-verified before retiring the staged
notice tree; the small `LOCAL-NOTICES.json` refers to its immutable record.
An unset external directory retains required compressed notices in the package.
This option does not remove installed-system files and is not for redistribution.

The Linux package uses the existing `libmysync` identity (no second alias), and the provider remains `smallthingz.centeral`. For qualified specialized provider/client pairs, require exact matching capabilities: `mysync-ore1-keyboard=1` + `mysync-client-keyboard=1` (mode 4), `mysync-ore1-control-portable=1` + `mysync-client-control-portable=1` (mode 5), or `mysync-ore1-folder=1` + `mysync-client-folder=1` (modes 8/9/10). None of these declares modes 6/7 or wake v2. Generic ABI1 alone does not guarantee specialized symbols or a matching provider. The optional mode-5 head wait requires **both** `mysync-ore1-control-head-watch=1` and `mysync-client-control-head-watch=1`, in addition to its base mode-5 capabilities. Use a separate local retained handle, handle Initial by taking a complete writer-index snapshot, reconcile on Changed or ReconcileTimeout, and cancel/retire the original handle before rebind. No additional peer transport is introduced.

Additional qualified pairs use `mysync-ore1-control-file=1` / `mysync-client-control-file=1`, `mysync-ore1-folder-wake=1` / `mysync-client-folder-wake=1` (plus folder v1), or `mysync-ore1-mail-owned=1` / `mysync-client-mail-owned=1` for ordinary mode11 including atomic seed. Symbols alone do not activate these capabilities; real provider proof is required. Dormant enrollment exports are not an ordinary mode11 capability.

## MyPass vault

Call `mysync_v1_vault_identity` on a worker thread, then pass the bound account
and one end of a dedicated Unix stream pair to `mysync_v1_vault_exchange`.
The library owns the transferred endpoint. The other end must be serviced
concurrently. The exchange uses the SDK's account-only KV registration, writer
lock, provider generation, active roster and conditional publication checks.
It never opens an arbitrary caller-selected resource.

Use fields=1 for MPFLD3. Validate the local writer, active roster and bounded
encrypted snapshots before sending one framed candidate and shutting down
the write side. Wait for both the acknowledgment byte and successful API
return. A read-only check half-closes without sending a candidate and expects
MYSYNC_CANCELLED. Reconcile any unknown write outcome before retrying.
