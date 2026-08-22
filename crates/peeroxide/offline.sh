#!/usr/bin/env bash
set -euo pipefail

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
cd "$ROOT"

export CARGO_NET_OFFLINE=true

NODE_BIN_DIR=/opt/nvm/versions/node/v22.16.0/bin
if [[ -x "$NODE_BIN_DIR/node" ]]; then
    export PATH="$NODE_BIN_DIR:$PATH"
fi

if ! command -v cargo >/dev/null 2>&1; then
    echo "error: cargo is required but was not found in PATH" >&2
    echo "The supplied rust-minimal archive contains rustc only; install/copy a Cargo binary compatible with Rust 1.85+ before using this bundle." >&2
    exit 1
fi

if ! command -v rustc >/dev/null 2>&1; then
    echo "error: rustc is required but was not found in PATH" >&2
    echo "Extract ~/Downloads/rust-minimal-x86_64-linux.tar.xz and source its env.sh first." >&2
    exit 1
fi

case "${1:-test}" in
    build)
        shift || true
        exec cargo build --workspace --locked --offline "$@"
        ;;
    test)
        shift || true
        exec cargo test --workspace --locked --offline "$@"
        ;;
    clippy)
        shift || true
        exec cargo clippy --workspace --all-targets --locked --offline -- "$@"
        ;;
    cargo)
        shift
        exec cargo --offline "$@"
        ;;
    *)
        echo "usage: ./offline.sh {build|test|clippy|cargo} [arguments...]" >&2
        exit 2
        ;;
esac
