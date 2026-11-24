# Recovering an uncertain session request

Use `Client::open_session_idempotent` when losing an Open response must not create another local session. Before dispatch, durably save an operation namespace, its next nonzero sequence, the target, protocol, transport and complete metadata. Keep the namespace across ordinary application restarts; use a new sequence for a new admission attempt.

The JSON request discriminator is `operation`. The durable admission identity uses the separate field **`operation_id`**:

```json
{
  "operation": "open_session_idempotent",
  "operation_id": {"namespace": "0123456789abcdef0123456789abcdef", "sequence": 1},
  "target": {"type": "account_device", "public_key": "<account key>", "device_id": "<device key>"},
  "protocol": "centeral.file-transfer.v1",
  "transport": "reliable_stream",
  "metadata": {}
}
```

Query the same identity with:

```json
{
  "operation": "get_session_operation",
  "operation_id": {"namespace": "0123456789abcdef0123456789abcdef", "sequence": 1}
}
```

Rust request fields remain named `operation`; serde maps them to `operation_id`. SDK client methods handle this mapping.

Query returns `{"result":"session_operation","data":null}` for an identity with no recorded or retired receipt. Null does not prove that an earlier request cannot arrive later. Repeat idempotent Open with the same identity and immutable arguments; never replace it with legacy Open after an uncertain response. Existing identities return the same local session ID and current status. Changed arguments return `operation_mismatch`.

Retire a prefix only after locally saving terminal decisions for every relevant operation in it:

```json
{"operation":"retire_session_operations_through","namespace":"0123456789abcdef0123456789abcdef","through":1}
```

Retirement also covers unused sequence holes. Known active sessions or live routes prevent retirement. A retired identity returns `operation_retired` and cannot open a new session. Namespace watermarks survive application unregister/re-register and are bounded: reuse a namespace rather than allocating one per transfer.

These receipts belong to one durable Provider store and application ID. They are not replicated account history. Keep the expected account and Provider binding; a different Provider or cleared store does not establish the outcome of the old operation. Android callers must retain the existing Binder caller-package and Provider/account generation checks.

This API deduplicates local admission, not remote delivery forever. A remote Provider can eventually discard terminal session records. File-transfer receivers must retain their own immutable transfer bindings and terminal receipts, reconcile repeated offers, and avoid rewriting a file already delivered. Local outgoing operations close through CloseSession; RejectSession remains for incoming offers.
