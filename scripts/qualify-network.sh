#!/usr/bin/env bash
set -euo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$ROOT"

if [[ ${1:-} == --inside ]]; then
  [[ $(readlink /proc/self/ns/net) != "${CENTERAL_QA_HOST_NETNS:?}" ]]
  mount -t tmpfs tmpfs /run
  mkdir -p /run/netns "$CENTERAL_QA_DIR/private-proc"
  mount -t proc proc "$CENTERAL_QA_DIR/private-proc"
  exec python3 "$ROOT/scripts/qualify-network.py"
fi

export CENTERAL_QA_MODE=${1:-cone}
case "$CENTERAL_QA_MODE" in routed|cone|nat|relay) ;; *) echo 'mode must be routed, cone, nat or relay' >&2; exit 2 ;; esac
export CENTERAL_QA_RUN=${CENTERAL_QA_RUN:-$CENTERAL_QA_MODE-$(date -u +%Y%m%dT%H%M%SZ)}
export CENTERAL_QA_DIR=${CENTERAL_QA_DIR:-$ROOT/.tmp/network-qualification-$CENTERAL_QA_RUN}
if [[ -e "$CENTERAL_QA_DIR/run.log" || -e "$CENTERAL_QA_DIR/build.jsonl" ]]; then
  echo "Choose a new CENTERAL_QA_DIR; existing evidence is never overwritten" >&2
  exit 2
fi
mkdir -p "$CENTERAL_QA_DIR/tmp"
export TMPDIR=$CENTERAL_QA_DIR/tmp
export HOLEPUNCH_NODE=${HOLEPUNCH_NODE:-$(command -v node)}
"$HOLEPUNCH_NODE" -e 'if (process.release.name !== "node" || process.versions.bun) throw Error("Set HOLEPUNCH_NODE to real Node, not Bun")'
export CENTERAL_QA_FORCE_RELAY=${CENTERAL_QA_FORCE_RELAY:-0}
export CENTERAL_QA_FILE_TIMEOUT=${CENTERAL_QA_FILE_TIMEOUT:-120}
export CENTERAL_QA_HOST_NETNS=$(readlink /proc/self/ns/net)

git rev-parse HEAD > "$CENTERAL_QA_DIR/source-head.txt"
git diff --binary > "$CENTERAL_QA_DIR/source.patch"
sha256sum Cargo.lock scripts/qualify-network.* scripts/qualify_network_process.py src/net/qualification_worker.rs > "$CENTERAL_QA_DIR/source.sha256"
set +e
cargo test -p centeral --no-default-features --lib --release --locked --no-run --message-format=json > "$CENTERAL_QA_DIR/build.jsonl" 2> "$CENTERAL_QA_DIR/build.log"
rc=$?
echo "$rc" > "$CENTERAL_QA_DIR/build.rc"
set -e
[[ $rc == 0 ]] || { cat "$CENTERAL_QA_DIR/build.log" >&2; exit "$rc"; }
python3 - <<'FREEZE'
import hashlib, json, os, shutil
from pathlib import Path
out = Path(os.environ["CENTERAL_QA_DIR"])
for line in (out / "build.jsonl").read_text().splitlines():
    artifact = json.loads(line)
    if (artifact.get("reason") == "compiler-artifact" and artifact["target"]["name"] == "centeral"
            and artifact["profile"]["test"] and artifact.get("executable")):
        worker = out / "worker"
        shutil.copy2(artifact["executable"], worker)
        (out / "worker-path.txt").write_text(str(worker.resolve()) + "\n")
        (out / "worker.sha256").write_text(hashlib.sha256(worker.read_bytes()).hexdigest() + "\n")
        break
else:
    raise SystemExit("test worker artifact missing")
FREEZE
set +e
unshare --mount --net --fork --propagation private bash "$ROOT/scripts/qualify-network.sh" --inside > "$CENTERAL_QA_DIR/run.log" 2>&1
rc=$?
echo "$rc" > "$CENTERAL_QA_DIR/run.rc"
cat "$CENTERAL_QA_DIR/run.log"
exit "$rc"
