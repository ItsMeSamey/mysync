# Owned-device mailbox policy

This crate checks local BetterMail decisions and exact receive retries. It
does not connect to an account or activate the provider. It has no People,
folders, shared contacts, secret storage or general file transfer interface.

The local app must implement LocalPolicy using a single locked account and
mailbox transaction. Google and Microsoft consent revisions are local to
each device. They refer to successful provider-specific approvals, never
access tokens or refresh tokens. Advance the revision on revocation, account
replacement or a new grant. The other device cannot establish local consent.

Display a complete, immutable typed proposal and consume the displayed
review once. Check the original direction, mailbox row, UIDVALIDITY and all
policy revisions before committing. The provider must independently validate
the owned device, epoch, registration, package policy and transport at the
actual operation. A confirmed local review alone cannot authorize data.

Use receive only inside an authenticated BetterMail receive transaction
after the existing record checks. Scope the cursor to the full current grant
and mailbox incarnation. Store the exact immutable record and sequence with
the cache mutation in one durable transaction. ACK only after commit.
Unknown historical sequences, gaps and changed retries are rejected.
Never use this crate to open an unguarded session or mint an app key.

## Changed-scope checks

From this directory, with Cargo and Rust 1.85 or later, run

    cargo test --offline --locked --all-targets
    cargo build --offline --locked --release --example mail_test

The example is a synthetic fixture for a private Linux namespace. Its fixed
JSON and single-record file are test inputs only. Neither is the BetterMail
wire format or cache. It exits after a durable record commit, before ACK.
A separate receiver process checks the exact duplicate.

The optional dual-provider test takes the qualified root libtest executable,
the driver and the synthetic example. Use private Linux namespaces with
bubblewrap, a clean temporary filesystem and enough available memory.
No production application, account or credentials are needed.

    bash qa/dual.sh /path/to/qualified-root-test qa/dual.py target/release/examples/mail_test

The test verifies two independent synthetic owners of the same account,
exact device rosters, current SDK contexts, reliable delivery, crash and
replay, rejection after close, and joined shutdown of both peers and the
private bootstrap worker. It runs as com.centeral.qa on a dedicated test
protocol. This does not exercise BetterMail's own enrollment, encryption,
OAuth flow or production account storage. No live enrollment capability
is enabled. A provider control receipt cannot substitute for a data grant.

## Native integration under qualification

The native Bridge uses a pinned SDK client. A displayed enrollment decision
must be reserved by the local Journal before submitting it. Resolve a lost
reply by querying the original decision. Dormant recovery only permits
inspection and retirement. It cannot grant a new live session.

Register both centeral.enrollment-control.v1 and centeral.owned-record.v1
for the exact owned device and role. Review the separate record operation
on each device. Bind both review revisions, the independent operation and
the current mailbox authority in MailActor. Use establish on explicit
approval, committed to inspect progress, send to queue a sealed cache
record, and receive_next to authenticate, transact and acknowledge it.
Initialize a durable Confirmed(0) sender cursor only on the first channel
claim. Key it by the full local grant, generation and exact channel. A send
must durably advance to Claimed(sequence) before IPC. After every enqueue
or lost reply, call reconcile_send for that exact sequence. Only a matching
ACK advances the cursor. Pending, missing or ambiguous receipts never
authorize another send. Retire unresolved authority and review a fresh
operation if the provider cannot reconcile it. On a disconnect retire stale
authority and require a new review. No lane is restored from disk.

The provider advertises these capabilities only in the explicit private
test fixture. The platform must still supply the real serialized account
actor, provider consent checks, record codec and durable journal. The
bridge does not perform OAuth or distribute credentials. Do not enable it
on user accounts before linked transport and platform qualification.
