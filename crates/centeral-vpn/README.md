# Centeral VPN backends

This crate implements the Linux Internet-routing client and exit-host backends, their bounded packet transport, and retained cleanup. The main application exposes these through Network → Internet. Native routing, DNS, leak prevention and performance still require platform qualification; source integration alone is not a working-VPN acceptance result.

## Current code

- `centeral-sdk::vpn`: IP datagram framing, exact authenticated session/peer admission, expiring explicit exit-node grants, internet-only versus private-network access, MTU/address/DNS validation and revocation.
- `negotiation`: bounded Hello / Configured / Ready / Established messages with a fresh attempt nonce. No platform default route may be established from unverified session metadata. Both directions use the Provider's exact session peer.
- `linux-backend`: the unprivileged main-app controller, ordinary polkit helper, client route/DNS ownership, and explicit exit-host approval. The Linux desktop feature selects this backend. Opening Network does not start hosting or change routes.
- `linux-exit-node`: the lower-level IPv4 exit backend with a nonpersistent kernel-allocated TUN, one dedicated client /30, and a uniquely named nftables table. Packet work belongs to one admitted lease and one pinned Provider generation. Setup and cleanup retain an owned journal.
- Packet data uses the existing bounded SDK binary lane for the desktop client, helper host and direct Linux host. Handshake and control messages remain separate. An entered exchange is retained through its result; an uncertain batch is never replayed on another connection. Active outgoing batches do not wait for unrelated return traffic; idle exchanges remain bounded.

Network → Internet requests access through an exact device and awaits its explicit host approval. A connected device is not proof that it currently hosts an exit. Host approval binds peer identity, scope, expiry and the reviewed exit DNS capability. The selected Android client uses the ordinary VpnService consent flow and bounded JNI packet bridge; Android exit hosting is not implemented.

## Linux requirements and ownership

The normal Linux desktop selects `linux-vpn`; `scripts/package-linux.py` also packages the constrained helper, polkit policies and installer. Building the application does not install the helper or authorize routing. The GUI remains unprivileged. The helper requires the existing `/dev/net/tun` character device and ordinary system authorization; exit hosting additionally requires installed `ip`/`nft` and administrator-enabled IPv4 forwarding. Client DNS uses the supported systemd-resolved backend and actual configured upstream policy, without a public-DNS fallback. Missing prerequisites remain visible setup errors.

For the lower-level direct host API, select `linux-exit-node`; the full helper/client backend uses `linux-backend`. The safe `tun-rs` API is pinned to 2.8.18 and unsafe code is forbidden in this crate. The implementation does not create the system TUN node, enable global forwarding, flush shared firewall state, or edit global resolv.conf. Client routing and DNS changes belong to the exact owned lease/link and are removed through that retained owner.

The supplied private/shared /30 must not overlap an existing specific route. An unnamed allocation asks the kernel for a fresh TUN. Rules bind its interface index, not its reusable interface name. Input from that interface to the exit host itself is denied. Forwarding is limited to the allocated client address; returned traffic must be established/related. The SDK admission separately enforces internet-only versus explicitly approved private-network access before packets reach the TUN.

Existing system firewall policy remains effective. IPv4-only exit clients must block IPv6 traffic to prevent bypass. The Linux helper can reserve an IPv6 lease when explicitly requested with a configured IPv6 pool and system IPv6 forwarding enabled. The desktop hosting controls request IPv4 only and require IPv4 DNS.

Call `prepare` only after explicit hosting consent and exact peer grant admission. It consumes the admission so `run` cannot substitute another session. Pin the Provider before creating that admission and retain the same client for cleanup. Do not cancel setup and discard its owner: finish setup or its cleanup, retaining any reported error/journal.

Explicit Stop ends packet admission, settles the original entered I/O, closes the exact session through its retained Provider, and removes only owned routes, DNS/link state and firewall objects. Binary lane Close ACK/EOF is a separate fact from worker completion or network cleanup. Failed cleanup remains a retained obligation with retry; a timeout, missing reply or absent process is not a successful cleanup receipt. Recovery uses the original binding and journal and cannot adopt another owner's resources.

A client connection lost while its intent remains enabled can stay suspended with traffic blocked. Retry cleanup is not reconnect. Explicit Disconnect, logout or account replacement must settle that original owner before a replacement can become active.

## Android contract

Ordinary `VpnService.prepare` consent is required. Establish only after the authenticated exit peer supplies a validated address/MTU/DNS configuration and the exit backend has been admitted. The initial transport strategy excludes Centeral's own package from VPN routing so its existing Rust sockets cannot loop into their own TUN. This excludes all Centeral transport, not merely an individual socket.

That strategy does not support Android lockdown: excluded applications can be blocked by "Block connections without VPN". The service must declare `android.net.VpnService.SUPPORTS_ALWAYS_ON=false` until native socket-protection support exists. Do not advertise always-on/lockdown support.

Always provide explicit DNS. Route each supported address family through the VPN; for IPv4-only mode do not add any IPv6 address, route or DNS and do not call `allowFamily(AF_INET6)` or `allowBypass`. Peer or transport loss can retain a blocked TUN while the enabled client intent is suspended; explicit reconnect must obtain fresh authority. Explicit Stop, account replacement and provider retirement settle the original TUN, packet workers and session before reporting cleanup complete.

## Verification still required

On Linux, the desktop provides exit client and host controls. The Provider can report whether a connected peer is accepting exit requests. Each session still requires its own grant. Android provides device connections, an exit client and an approved subnet client. Exit and subnet hosting on Android and native VPN client and host backends on Windows and macOS remain unimplemented. Application TCP/UDP tunnels use their own controls. See [Using Centeral](../../docs/using-centeral.md#ip-connections-between-your-linked-devices) for device IP connections and optional Linux device-name DNS.

Verify NAT, DNS, leak prevention, Internet reachability, throughput and route restoration on the authorized native platform using actual packets and cleanup evidence. The helper’s IPv6 lease support still needs end-to-end exit routing verification. Android always-on and lockdown remain unsupported.

Official API references used:

- https://developer.android.com/develop/connectivity/vpn
- https://developer.android.com/reference/android/net/VpnService.Builder
- https://developer.android.com/develop/background-work/services/fgs/service-types
- https://docs.kernel.org/networking/tuntap.html
- https://docs.rs/tun-rs/latest/tun_rs/struct.DeviceBuilder.html
- https://docs.rs/tun-rs/latest/tun_rs/struct.AsyncDevice.html
- https://github.com/tun-rs/tun-rs
