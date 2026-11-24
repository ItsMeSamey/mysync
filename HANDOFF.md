# CenteralSync source snapshot

This branch preserves the standalone client's accumulated source changes and
small regression tests. It is not a release or a new qualification claim.

Clone the matching main and SSH branches as sibling directories named
`centeral`, `centeralssh` and `centeralsync`. The main branch is
`handoff-20261124-centeral` on https://github.com/SmallThingz/centeral.
Read its HANDOFF.md and handoff-sources.json for exact companion revisions,
current product direction, prior qualification limits and remaining work.

Build outputs, generated data/logs and dependency caches are excluded. The
Gradle wrapper JAR is intentionally absent; its pinned download and checksum
are in the main handoff. Source and small regression tests are kept. CI remains
disabled. First-party Sync license terms remain unresolved; do not invent a
license or infer distribution readiness from this source backup.

This snapshot has no parent, avoiding obsolete binary history. The original
local base was 7cefe507202f827b2f1e1043b70476360d473b7c. The original local main
branch and working tree were preserved.
