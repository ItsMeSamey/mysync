# Typed local resource exchange (provider source)

The ordinary desktop provider endpoint is explicitly opt-in via the
desktop-owned-data feature. Existing default product builds do not start the
new socket or reserve historical application identities. The native C ABI and wire contract live in clients/desktop; the desktop
shared library uses the common first-party MIT SDK.
This source is not a deployment receipt; the client and matching provider
must be packaged, restarted, and integration-tested together.

The single local endpoint uses the actual Linux kernel peer credentials,
retained pidfd and executable ownership, not an app ID supplied by the
caller. The ORE1 prelude contains the account and local-device identity;
mode 0 closes without reading data. Mode 2 confirms that account and
carries one bounded ordinary operation: register, get, put, delete,
seal, open, or active same-account roster. No arbitrary app, grant, path,
group, peer or signing identity is accepted. Values remain opaque (3 MiB
maximum), and the existing normal authenticated encrypted peer channel
is unchanged. The generic roster contains only unique active same-account
device IDs, maximum 128, including the current local device exactly once.

A new FD verifies its captured account and original owner. Applied means
the local admitted effect was acknowledged, not that all peers have
durably stored it. An incomplete/malformed response or lost settlement
means unknown and must not automatically replay. Historical unbound
namespaces and different signing identities are not adopted or reset.
Reviewed writer mode 1 and local volatile resume mode 3 retain their
stronger original package/account/FGS/policy semantics. Explicitly
verified legacy WikiDict ownership retains its original learning
resource without inserting a new marker or moving its data.

Mode 4 is restricted to the actual root-installed MyKB desktop executable.
It confirms the account and sends one exact 128 lowercase hexadecimal
application offer proof, then half-closes the request side. Trailing
bytes, wrong identity or account are refused. The provider derives the
active same-account Android recipients and uses the existing typed
keyboard lease/ordinary authenticated peer path; the proof and app-private
TLS semantics are unchanged. Applied means a native offer enqueue was
acknowledged, not a remote clipboard-data receipt. Unknown is never
automatically replayed.

The native generic resource-change pulse is emitted only for a current
exact subscription to an accepted remote new KV winner with changed
opaque content, after the existing durable commit. It is a coalesced,
process-local hint, not a separate network channel or reliable persistent
delivery log. Android platform FD/Binder integration, verified package
install epochs, foreground lifecycle and the generic signed local change
delivery require their separate coordinated product qualification. The
explicit Android opt-in does not activate these by itself.

## Mode allocation

The current checked provider source uses mode 0 for identity-only close,
mode 1 for the reviewed writer exchange, mode 2 for ordinary own data,
mode 3 for original local volatile resume, and mode 4 for the verified
desktop keyboard offer. Each descriptor explicitly admits its own mode;
none of these numbers authorizes an unrelated descriptor. Android platform
activation remains a separately qualified product boundary.

Modes 5–7 are reserved for coordinated future typed portable/file
operations; no wire contract is finalized or supported by that reservation.
Modes 8, 9 and 10 are provisionally reserved for linked-folder broad
requester, retained host, and reviewed browse/copy respectively. These
are distinct operations with different existing ownership and settlement
requirements; reservation does not enable a request or imply broad access.
An unknown or unsupported mode is refused before the account confirmation
and before any data or registration effect. Clients must not silently use
a raw app ID, alternate transport or replay after such refusal.

## Actual local integration fixtures

The ignored tests in service/local_typed_api_integration_tests exercise a
real private provider and an isolated paired encrypted peer, not the
currently running user service. Run them only in a disposable fixture
environment with an isolated HOME/XDG runtime and loopback-only networking.

For the direct ABI test, build the release libmysync shared target first.
Compile tests/fixtures/mysync_client_provider_probe.c against the matching
public mysync.h and link dynamically to libmysync.so.1 (and libdl where
required). Set MYSYNC_ABI_PROBE and MYSYNC_ABI_PROBE_SHA to the exact
regular test executable and its SHA-256; set MYSYNC_ABI_LIBRARY_DIR and
MYSYNC_ABI_LIBRARY_SHA to the retained library directory and exact
libmysync.so.1 target digest. The fixture verifies the actually loaded DSO,
UID/executable admission, original endpoint and same-account replacement.

Build the native test target with Cargo's locked desktop-owned-data feature
and no default features. Run the two exact ignored tests
actual_public_abi_real_provider_uds_generation_and_raw_spoof and
actual_encrypted_remote_new_winner_pulses_only_current_subscription. The
second test uses an actual private enrolled encrypted pair; no production
account, user resource, prior pairing, or phone is used.

## Calendar owner discovery

The service admits the suite-signed Android package `app.itsmesamey.mycal` and the verified root installation at `/usr/bin/MyCal` as the same owner. The only resource for this family is the account-private KeyValue `mycal-v1`, labelled `MyCal`. The desktop application ID is `itsmesamey.mycal`. Names supplied by a client cannot establish this identity.

Operation 8 carries a single length-prefixed resource name. It reads the current owner without creating a registration. Reject other families or scopes, ambiguous registrations and stale callers. An older service can reject this operation. Clients must keep the calendar local in that case.

The Value response is at most 768 bytes. Integers are unsigned and big-endian. Fields in order are

- ASCII `ODR1`, scope byte 1, 32-bit capability mask 1 for verified family
- Family and namespace, each with a 16-bit byte length
- Binding type byte 1 and 32 raw bytes of the verified owner digest
- Resource name with an 8-bit length
- Registration flag 0 or 1. If set, append the 32-byte public key, a 16-bit revision length and the UTF-8 revision (1 to 256 bytes)

The response is valid for the current connection identity. It conveys no grant. Recheck on every sync pass.
