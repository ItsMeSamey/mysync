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
