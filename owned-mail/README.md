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

Use classify only inside an authenticated BetterMail receive transaction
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
