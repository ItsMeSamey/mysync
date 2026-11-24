# CenteralSSH source snapshot

This branch preserves the standalone client's accumulated source changes and
small regression tests. It is not a release or a new qualification claim.

Clone the matching main and Sync branches as sibling directories named
`centeral`, `centeralssh` and `centeralsync`. The main branch is
`handoff-20261124-centeral` on https://github.com/SmallThingz/centeral.
Read its HANDOFF.md and handoff-sources.json for exact companion revisions,
current product direction, prior qualification limits and remaining work.

Build outputs, generated data/logs and dependency caches are excluded. The
Gradle wrapper JAR is intentionally absent; its pinned download and checksum
are in the main handoff. Source, text licenses and regression tests are kept.
The decorative process-wrap logo is omitted. CI remains disabled.

This snapshot has no parent, avoiding obsolete binary history. The original
local base was b25b6d0b83d668844ecbc57b1e00345cd951c825. The original local main
branch and working tree were preserved.
