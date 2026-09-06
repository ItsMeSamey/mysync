#!/usr/bin/env bash
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$ROOT"

is_real_node() {
  "$1" -p "process.release?.name === 'node' && !process.versions.bun ? 'node' : ''" 2>/dev/null | grep -qx node
}

NODE=${HOLEPUNCH_NODE:-}
if [[ -z "$NODE" ]]; then
  for candidate in \
    "$HOME/.local/bin/node-real" \
    "$HOME/.local/lib/node-v24.20.0-linux-x64/bin/node" \
    "$(command -v node 2>/dev/null || true)" \
    "$(command -v nodejs 2>/dev/null || true)"; do
    if [[ -n "$candidate" ]] && is_real_node "$candidate"; then
      NODE=$candidate
      break
    fi
  done
fi
if [[ -z "$NODE" ]] || ! is_real_node "$NODE"; then
  echo "error: exhaustive Holepunch compatibility tests require real Node.js, not Bun" >&2
  exit 2
fi

REAL_NODE=$(readlink -f "$NODE")
NODE_BIN=$(dirname "$REAL_NODE")
NPM="$NODE_BIN/npm"
if [[ ! -x "$NPM" ]]; then
  echo "error: npm matching $REAL_NODE was not found at $NPM" >&2
  exit 2
fi

export HOLEPUNCH_NODE=$REAL_NODE
export HYPERCORE_NODE=$REAL_NODE
export HYPERBEE_NODE=$REAL_NODE
export HYPERDRIVE_NODE=$REAL_NODE
export PEEROXIDE_NODE=$REAL_NODE
export PATH="$NODE_BIN:$PATH"

install_oracle() {
  local dir=$1
  echo "==> npm ci: $dir"
  (cd "$dir" && "$NPM" ci --no-audit --no-fund)
}

install_oracle crates/hypercore/tests/js
install_oracle crates/hyperbee/tests/common/js
install_oracle crates/hyperdrive/tests/js
install_oracle crates/peeroxide/tests/node

echo '==> Hypercore storage oracle smoke'
crates/hypercore/tools/oracle-smoke.sh

# `cargo test --all-targets` executes Criterion benches. Compatibility is a
# correctness gate; all-target compilation belongs to CI `cargo check`.
echo '==> Hypercore 11.35.4 + Corestore 7.12.3 + Hyperbee 2.27.3 + Hyperdrive 13.3.3'
cargo test \
  -p hypercore -p hyperbee -p hyperdrive-rs \
  --no-default-features \
  --features 'hypercore/tokio,hypercore/sparse,hypercore/replication,hypercore/shared-core,hypercore/cache,hypercore/js_interop_tests,hypercore/corestore,hyperbee/corestore,hyperdrive-rs/corestore,hyperdrive-rs/js_interop_tests'

echo '==> udx-native 1.21.1'
(cd crates/peeroxide && cargo test -p libudx --locked)

echo '==> HyperDHT 6.34.0'
(cd crates/peeroxide && cargo test -p peeroxide-dht --locked)

echo '==> Hyperswarm 4.17.0'
(cd crates/peeroxide && cargo test -p peeroxide --locked)
