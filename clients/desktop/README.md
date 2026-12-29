# MySync independent local C client

New MIT implementation authored from a neutral description of the Linux socket protocol only. No daemon, GPL SDK, existing client prototype, prior branches, or prior test source was consulted. Dependencies are system libc/pthreads, OpenSSL libcrypto (Apache-2.0), and json-c (MIT). No GPL daemon code or SDK is linked.

The MIT LICENSE in this directory covers only this independently authored component. The repository's existing service and its licensing are unchanged. Publishing this component does not enable it in any production package or establish compatibility with a deployed daemon.

**Scope:** generic ORE1 mode-2 resources and roster only. This is not a complete MyFM, MyPass, clipboard, auth or other specialized namespace implementation. It cannot create or emulate service authorization. The daemon decides the authentic caller's grants. No subprocess, TCP fallback, replay, or caller identity override.

## C ABI 1

Use /usr/include/mysync.h and pkg-config mysync. Link directly with -lmysync. Runtime SONAME libmysync.so.1, exported MYSYNC_1 symbols only. Runtime ABI version must equal 1 before use. Functions are synchronous; call on worker threads rather than UI threads.

Slices borrow immutable memory for the duration of a call; data must be NULL exactly when len is zero. Returned opaque client, buffer and roster objects are owned by the caller, freed with the corresponding library function, never free()/delete. Buffer contents and roster IDs are binary, not NUL-terminated; buffer len=0 with successful non-NULL object means a real empty result, not ABSENT. Outputs must not alias one another or live caller inputs. Failure initializes output pointers to NULL and output identity/ID to zeros. Immutable clients may be shared by concurrent calls; free only after all uses return. Each call uses its own fresh socket and checks the original generation and account/device identity. Reopen explicitly after generation replacement/account change; never blindly replay a previous operation.

Cancellation tokens are one-use and distinct for concurrent calls, optionally NULL. A valid operation claims its token; a second claim returns BUSY even after completion. Invalid argument calls do not claim it. request is thread-safe and idempotent; free only after all operations and requests using it return. Pre-operation cancellation gives CANCELLED; a partial/uncertain request gives UNKNOWN. UNAVAILABLE means no operation bytes sent; ACCOUNT_CHANGED means identity mismatch before request. REJECTED and ABSENT are definitive server responses. UNKNOWN means the operation may have committed; reconcile by appropriate read or user decision, never automatic retry. INTERNAL denotes local failure and is not a safe-retry promise. Time limits apply without a cancellation token.

## Packaging / acceptance

Build and synthetic socket checks: make -j1 test. No live service needed. The fixture uses a short, private, ephemeral directory to fit AF_UNIX pathname limits and never accesses the user's endpoint.

Package the runtime as libmysync.so.1.0.0 plus .so.1 symlink with matching exact protocol-generation compatibility metadata; development package contains .so linker symlink, header and mysync.pc. Require a compatible libcrypto/json-c runtime, plus a daemon release known to provide ORE1 generic resource mode 2. The ORE1 greeting is a runtime gate; no existing deployed provider is assumed to support this candidate. Existing apps must be rebuilt against the header and depend on the qualified libmysync package major. Verify actual DT_NEEDED libmysync.so.1 on each linked consumer, DT_SONAME libmysync.so.1, MYSYNC_1 symbols and no GPL SDK NEEDED. Validate clean staging installation with pkg-config and real packaged consumer, incompatible package/daemon protocol rejected, and socket/account-generation replacement aborts without effect. A future incompatible change needs a new symbol/SONAME major or explicitly versioned specialized wire mode; do not claim compatibility from a matching library filename alone.

No installation, daemon restart, upstream push or real-account testing is implied by this source candidate.
