# Linux release and optional VPN setup

The full release bundle contains the normal unprivileged Centeral desktop and TUI plus an optional administrator-owned VPN helper. The separate helper component described below omits the desktop and TUI. Installing the helper does not connect a device, approve another user, publish a service, enable forwarding or change routes or DNS. Account and application data remain with the original unprivileged user.

## Build the release bundle

The historical full Iced bundle is currently unavailable pending recovery and qualification of its separate pinned source/lock and notice graph (see [legacy Iced](../../legacy-iced/README.md)). Its prior command was `python3 scripts/package-linux.py --output <new-output-directory> --archive`. The active Linux account manager uses [Qt](../../desktop-native/README.md); the independent VPN-helper command below remains available. The desktop uses `desktop,linux-vpn`, the TUI uses `tui,linux-vpn`, and the helper uses `linux-backend`. Cargo builds are locked, sequential and default to one job. `--arch` selects x86_64 or aarch64; cross builds require the corresponding existing linker/toolchain. The script installs nothing and never runs the helper.

The output contains `bin/centeral`, `bin/centeral-tui`, `libexec/centeral-vpn-helper`, both polkit action files, this setup program, a configuration example, existing desktop notices and actual source license/notice files for the locked dependency graph. `manifest.json` records package file identities, the target and Cargo.lock hash. A remaining `INCOMPLETE` marker means packaging failed; do not install it. Missing dependency notice files, including any newly selected resolver dependencies, must be supplied from their actual upstream sources before packaging can complete. The source lock and copied license files determine the bundle; this document does not invent license texts or claim a static notice list covers future dependencies.

## Package only the VPN helper

Use `python3 scripts/package-linux.py --component vpn-helper --output <new-output-directory> --archive` for a separately complete VPN helper component. This builds only `centeral-vpn` with `linux-backend`, and includes its actual dependency licenses/notices, the two unchanged polkit policies, installer and configuration example. It contains no GUI or TUI. Its manifest format is `centeral.linux-vpn-helper.v1`, with explicit component and build-feature identity; it never marks an incomplete full release as complete.

Both package types must complete all their notice collection and remove `INCOMPLETE` before installation. A missing license anywhere in the helper's selected dependency graph still fails component packaging. Helper-component success does not settle license metadata for other application components or establish native routing, consent, DNS restoration or throughput. The default command above still produces the full application bundle.

## Install the optional helper

Review the complete full bundle or VPN helper component and use your normal administrator workflow to run:

```
python3 install-vpn-helper.py install --package <bundle-directory>
```

This setup program requires an already administrative process; it never invokes sudo, pkexec or an authentication agent itself. It installs only these fixed paths:

- `/usr/libexec/centeral-vpn-helper`, root-owned mode 0755, never setuid.
- `/usr/share/polkit-1/actions/com.smallthingz.centeral.vpn.policy`, mode 0644.
- `/usr/share/polkit-1/actions/com.smallthingz.centeral.vpn-client.policy`, mode 0644.

The root-owned install receipt is `/var/lib/centeral/vpn-helper-install.json`. Existing unrecorded or changed destination files are preserved and reported; they are not adopted or overwritten. Updates record the exact old/new identities before replacing files. A partial update must be reconciled with the same package before a different update or removal.

The setup takes the same nonblocking allocator lock as the helper. An active lease or unresolved journal prevents an update/removal; setup never stops an owner or repairs its routes. Runtime journals are retained, including unknown records. No process, service or policy daemon is restarted.

## Configuration and system prerequisites

`install` preserves `/etc/centeral/vpn-helper.json` byte for byte and does not create it automatically. Review `vpn-helper.example.json` and choose an aligned private or carrier-grade NAT pool suitable for this host. The example is illustrative; it is not a claim that its address range is free on your network. The helper checks actual route/address conflicts during setup.

For an absent configuration only, an administrator can run:

```
python3 install-vpn-helper.py init-config --config <reviewed-json-file>
```

The required fields are `pool_base` (IPv4 string), `pool_prefix` (24 through 30), and `max_lease_seconds` (1 through 86400). An optional `ipv6_pool` contains only `base` (an aligned unique-local IPv6 address) and `prefix` (120 through 126). Omitting it keeps IPv6 exit allocation disabled. The normal helper API must also explicitly request IPv6; a configured pool does not change IPv4-only requests. Each dual-stack lease uses one /126 and masquerades its exact client address through the host’s IPv6 egress in the same owned firewall table. This requires existing IPv6 forwarding and usable IPv6 egress; setup does not enable them. It does not assume a globally routed prefix or promise inbound reachability. In the Linux desktop hosting UI, choose **Offer IPv4 and IPv6** before **Start accepting requests** to opt in through the helper for that hosting session. The separate direct `linux.rs` backend still rejects IPv6. The updated client can consume an explicitly negotiated dual-stack configuration, but desktop client runtime acceptance remains unqualified. IPv6 carriage is limited to direct TCP, UDP, and validated ICMPv6; extension headers and fragments are rejected. Source and unit qualification do not establish native forwarding or full IPv6 parity. The file is created exclusively with mode 0600; an existing file is never overwritten, even if its contents match. This command changes no sysctl, DNS setting or route. Existing invalid configuration is reported by the application/helper and requires an ordinary explicit administrator edit; setup does not silently repair it.

Ordinary host prerequisites include the installed TUN device, polkit and its existing graphical-session authentication agent. Network tools are selected only from trusted fixed `/usr/bin/ip` and `/usr/bin/nft`, then `/usr/sbin/ip` and `/usr/sbin/nft`; each selected file and ancestor must pass the existing ownership, mode and no-symlink checks. Subnet Consumers require a conflict-free selected prefix and overlay/underlay routes. Subnet Routers additionally require existing administrator-enabled IPv4 forwarding, an exact connected egress and supported routing/firewall capabilities; the helper does not enable forwarding. Subnet roles do not use the exit-host pool configuration above or change DNS. Internet-exit hosting separately requires that configuration and existing forwarding; Internet/private-network VPN clients require the supported systemd-resolved interface and compatible routing/DNS policy. Missing capabilities are reported, without a privilege or alternate-backend fallback.

Each approved VPN operation uses its normal polkit prompt. Internet-only and private-network client/host roles have separate exact helper arguments and require `auth_admin`; no retained `_keep` authorization or automatic allow rule is installed. The application separately enforces the chosen peer/session permissions. See the [official polkit action-file documentation](https://polkit.pages.freedesktop.org/polkit/polkit.8.html) and [pkexec action/argument documentation](https://polkit.pages.freedesktop.org/polkit/pkexec.1.html).

The same two policy files include separate subnet actions for the fixed helper. `com.smallthingz.centeral.vpn.client.device-subnet` matches only `--device-subnet-consumer-stdio-v1` and requests a temporary interface and route to one selected IPv4 subnet. `com.smallthingz.centeral.vpn.device-subnet-router` matches only `--device-subnet-router-stdio-v1` and requests scoped forwarding/address translation for one linked device and one approved connected IPv4 subnet. Both deny inactive/other sessions and require fresh administrator authentication for an active session. Neither changes global forwarding or DNS, and neither is Internet exit authorization. The application must separately review the exact linked device, prefix and current session authority.

Packaging these actions does not qualify native routing or make subnet access production-ready. The Linux application supports explicit review and confirmation of the selected Consumer connection and incoming Router request, followed by their separate ordinary administrator consent. Both roles remain experimental and require actual host capability, packet-flow and original-resource cleanup qualification. The installer recognizes completed subnet allocations only through their existing private root-owned terminal records, with exact allocation and session bindings. It retains all subnet journals and refuses active, incomplete, malformed, foreign-owned, symlinked or unknown state. A missing process is not closure evidence.

## Remove the helper

The helper supports cleaning up an earlier exit-host connection through an ordinary administrator prompt. Its exact role is `--recover-exit-stdio-v1`, using action `com.smallthingz.centeral.vpn.recover-exit`. It accepts only the original invoking user's saved lease identity and request nonce. It does not accept paths or commands, open a listener, allocate a new lease or start forwarding. A new recovery receipt does not invent the old helper's missing exit/wait result. Package this consent policy together with the matching helper implementation.

First end owned VPN connections through the application and wait for their normal cleanup. Then run, through your normal administrator workflow:

```
python3 install-vpn-helper.py uninstall
```

Removal requires the original install receipt, matching current content/modes, a free allocator and completed journals. It removes only the recorded helper and policy files, with a durable partial-removal receipt for retry. It preserves configuration, runtime journals, accounts, peers, folders, saved sessions and other application data. It issues no route/firewall flush, sysctl change, DNS reset, signal or forced stop.

The separate VPN-helper component has passed package validation. That check covers the helper payload and installer file checks. Installation, VPN routing, consent, cleanup and throughput require separate qualification.
