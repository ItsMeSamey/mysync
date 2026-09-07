# Isolated connectivity qualification

Run from an isolated checkout with its frozen Cargo lockfile and installed,
pinned Node interoperability fixtures. This runner does not install dependencies.
It requires Linux network/mount namespace privileges, iproute2, nftables, Python,
Rust, and real Node. It never changes the host network.

```sh
export HOLEPUNCH_NODE=/path/to/real/node
scripts/qualify-network.sh cone
scripts/qualify-network.sh nat
scripts/qualify-network.sh relay
```

The runner builds an optimized, test-only worker and freezes its executable,
source/lock hashes, logs and return codes under project `.tmp/`. Every worker
must return its completion record, the Rust test summary, and exit zero.
An incomplete worker or failed case fails the run; later cases are not run
against an already-broken fixture.

```text
peer A 10.70.1.2                         peer B 10.70.2.2
       |                                       |
router A 198.18.0.1 -- private WAN -- router B 198.18.0.2
                        |
               four DHT bootstrap nodes
               optional Node blind relay
```

There is no external default route. LAN shortcut discovery is disabled.
`routed` uses separate routed namespaces; `cone` emulates endpoint-independent
UDP mapping/filtering; `nat` uses Linux masquerade plus stateful filtering;
`relay` additionally blocks direct peer public-address traffic. The latter
configures a real blind relay and defaults to automatic fallback, not forced
relay selection. `CENTERAL_QA_FORCE_RELAY=1` explicitly forces that policy.

The peers start the actual provider, use authenticated SDK requests for account
approval, grant resources/tunnels, and replicate durable state. They do not call
internal connected/disconnected handlers or supply reconnect address hints.
Cases cover file integrity, simultaneous 8 MiB TCP tunnels in both directions,
loss during active traffic, offline writes and resume, repeated recovery with
bounded peer/task/file-descriptor counts, individual/both-provider restart,
idle outages, and automatic network handover. For translated topologies the
handover changes both the peer LAN address and its upstream public NAT identity,
so stale conntrack state cannot masquerade as the new network. Session
requested/open/closed events and exact payload hashes are checked, not only
connection counts.

`CENTERAL_QA_CASES` accepts comma-separated case names from the Python runner.
The initial account-connection gate always runs. Set `CENTERAL_QA_UPGRADE=1`
with relay mode to test opportunistic relay-to-direct upgrade after removing
the direct-traffic block. Set `CENTERAL_QA_RELAY_CONE=1` to use endpoint-independent mapping under that block, the topology in which direct upgrade was observed. The explicit cone topology forces a stable, port-preserving public UDP mapping so the admitted endpoint is the one actually exposed on the WAN. The default stateful masquerade topology can change source ports across destinations and must not be mislabeled as cone NAT. A retained relay is not an upgrade pass.

Idle crash detection follows native UDX's retransmission schedule: the first
RTO is about one second, later RTOs cap at two seconds, and the stream closes
when the RTO counter reaches seven, about 13 seconds after an unacknowledged
reliable write. An idle connection can additionally wait for its next encrypted
keepalive before that clock starts. The observed detection interval is recorded
separately. File visibility timing is also recorded; the 120-second file bound
remains deliberately larger than the expected reconnect/replay window so slow
recovery stays visible as timing evidence instead of being mislabeled as loss.

These are functional checks, not benchmarks. Optimized builds avoid making
large JSON-encoded debug transfers an accidental throughput gate. Debug
failures/timeouts remain in the evidence rather than being erased.

Private namespaces are emulated networks on one Linux host, not separate
physical networks. Wine execution is not native Windows qualification;
Darling compilation or an exit code without a full test-completion marker is
not a runtime pass. Physical Android handover and native Windows/macOS need
actual authorized hardware/runners and must be reported separately.
