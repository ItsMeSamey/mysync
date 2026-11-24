# Browser reference settings

This owned reference extension synchronizes its own theme, spacing and note through Centeral. It does not inspect browser profiles, read other extensions' settings, or expose arbitrary Provider requests.

The native adapter is the SDK example [reference_settings_host.rs](../../crates/centeral-sdk/examples/reference_settings_host.rs). It uses the SDK's existing dependencies. The extension uses Chromium Manifest V3 with only `storage` and `nativeMessaging` permissions: no content scripts, website permissions or external message listeners.

## Build and provision

Build the two SDK examples from the Centeral workspace:

```
cargo build -p centeral-sdk --example reference_settings_host --example extension_settings
```

The host and Provider must both support the typed conditional KV read/write APIs. There is no fallback to an older Provider's unbound reads or legacy writes.

**First device:** provision the dedicated app and settings resource once with the [extension_settings example](../../crates/centeral-sdk/examples/extension_settings.rs), using your intended running Provider:

```
extension_settings com.smallthingz.centeral.settings-reference PUBLIC_ACCOUNT_ID reference --setup-only
```

Replace `PUBLIC_ACCOUNT_ID` with your lowercase 64-hex public account ID. Setup registers the dedicated app if needed, creates or discovers `extension/reference/settings`, checks its version-one Configuration descriptor, and prints the resource public key. It preserves existing settings and grants. The explicit `SETTING JSON_VALUE [GROUP_ID]` form still writes that setting; passing `note null` replaces the current note with JSON null.

**Another browser or linked device:** go directly to **Connect the extension** below. Connect reads the existing settings. If the intended registration or resource is missing on a linked device, check that the device is linked to the same account and that the original resource has synchronized before retrying Connect. Provision only where you intend to create the original resource.

Use this dedicated namespace only. Inspect any preexisting registration instead of overwriting another app's identity, and keep the intended account/registration lifecycle stable during setup. This legacy provisioning example checks the account before acting but is **not atomic enrollment** against concurrent account or registration replacement. It does not replace existing resource metadata. The browser extension itself cannot register an app/resource or change a sharing grant.

## Connect the extension

1. Load `extension/` as an unpacked extension in a Chromium browser and retain its actual extension ID.
2. Prepare native-host registration files with the qualified host executable:

   ```
   python3 prepare-host-manifest.py --extension-id EXACT_ID --binary /absolute/path/to/reference_settings_host --output /absolute/path/to/new-private-directory
   ```

   The script creates a launcher and JSON manifest in a new directory. It does not install them. Register that manifest in your selected browser's documented user-level native-messaging-host location, retaining the launcher at its absolute path. The generated allowlist permits only the supplied extension ID, and the launcher/host check the exact calling origin again. The script currently supports Linux Chromium-style registration; Windows packaging and Firefox integration are not provided.
3. Open the extension's settings page, enter the provisioned public account ID, and select **Connect**. Connection only reads an existing matching app/resource. Later connections also require the retained resource public key.
4. Choose Theme, Spacing or Note and save that setting explicitly. **Use default** removes the appearance key; **Remove** deletes the note key. **No note (null)** stores a distinct explicit value. Current remote values are checked every five seconds while connected. The page uses the synchronized theme and spacing and renders the note as plain text.

Initial connection never uploads local defaults. Remote refresh preserves unsaved form choices while showing the latest saved values; closing the page discards those unsaved choices. Updates originate only from explicit per-key Save/Remove actions, so applying a remote value does not echo it back as a new write.

**Disconnect** stops this adapter without revoking grants or deleting data. Browser startup does not automatically reconnect. After a Provider/native-host failure, reconnect explicitly to the same account and resource. Changing that identity requires a separate migration; the extension retains the original saved state rather than silently adopting another account or resource.

## Unconfirmed edits

The extension saves pending intent locally before sending a mutation. Only an acknowledged mutation and valid readback clear it. A lost reply, timeout, host failure or worker restart leaves it unconfirmed; a crash before dispatch may also leave a conservative pending intent.

Reconnecting reads current values without resending the edit. After that read, **Keep current value without resending** clears the pending slot while retaining the last discarded unconfirmed intent in local state. Matching values do not prove whether the original write completed. There is no durable retry/idempotency promise, and no automatic replay when snapshots match again.

An acknowledged write can subsequently lose to another authorized writer. The page displays the current readback instead of forcing its earlier local intention back onto the resource.

## Settings and permission contract

The fixed app ID is `com.smallthingz.centeral.settings-reference`; the only resource is `extension/reference/settings`. Its Configuration descriptor matches the provisioning example.

| Key | Allowed value |
| --- | --- |
| `theme` | `"system"`, `"light"`, `"dark"` |
| `density` | `"comfortable"`, `"compact"` |
| `note` | JSON null or a string of at most 256 Unicode scalar values |

A cell is either `{"kind":"absent"}` or `{"kind":"value","value":...}`. Null is never interpreted as deletion. Reads require a complete bounded value, not a truncated JSON prefix. Invalid remote values stop reconciliation without overwriting the saved local view. Additional resource keys are not exposed.

The SDK client pins one Provider endpoint generation. Each conditional read and mutation carries the original app-registration binding and full resource record; admission compares them with current state. Name, metadata, registration revision or identity drift may therefore reject stale work even when the display looks similar. The read is bound to the actual target that supplied the bytes. Accepted backend work retains its original ownership until storage completion even if the waiting handler disappears; a caller timeout does not prove that work stopped.

This is **current-snapshot CAS**, not historical account-epoch detection. The existing binding has no account epoch: an unobserved A-to-B-to-A transition restoring every compared field may compare equal. No comparison is silently normalized or rebased. Actual observed connection failures require explicit reconnect, and uncertain edits are never automatically resent.

Applied means local backend acknowledgement, not remote replication acknowledgement. Reads across keys are not a multi-key transaction. Existing per-key LWW/tombstones, linked-device access and additive group roles remain unchanged. Share this resource through Centeral's existing reviewed group controls when needed. The adapter cannot administer groups, access files or open network services.

Desktop app IDs are workflow scope within the current OS-user trust boundary, not hostile local-process isolation. The native allowlist narrows this extension entry point but does not strengthen that OS-user boundary. Android Binder permissions and other extensions' private settings are separate concerns.

## Protocol and tests

Native messages are length-prefixed UTF-8 JSON with a native-endian uint32 header and an 8 KiB limit in both directions. Input accepts strictly increasing IDs and only `attach`, `snapshot` and `change`, with unknown fields rejected. stdout is reserved for framed replies. stderr uses fixed error codes, never endpoint credentials or setting values.

Run the isolated JavaScript tests from this directory:

```
node --test tests/*.test.mjs
```

They exercise the actual model/background/options modules with mocked browser, DOM and native transport. They cover reconciliation, no-echo, null/delete, durable unknown writes, replacement refusal, storage failures, stale disconnects, invalid idle frames and native control behavior. They do not establish rendered layout, keyboard focus or real browser/Provider behavior.

The SDK example contains focused framing/schema tests:

```
cargo test -p centeral-sdk --example reference_settings_host
```

Provider conditional-operation tests separately cover exact admission, replacement and queued-work ownership. End-to-end browser/native-host qualification, responsive rendering and keyboard use remain necessary before claiming those behaviors work in a real installed browser.

Official contracts: [Chrome native messaging](https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging) and [extension service-worker lifecycle](https://developer.chrome.com/docs/extensions/develop/concepts/service-workers/lifecycle). Worker state must survive termination; a native port is not durable storage.
