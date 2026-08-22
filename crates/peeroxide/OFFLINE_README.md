# Peeroxide offline bundle

This directory contains the complete peeroxide source tree, locked Rust crate
sources under `vendor/`, and the locked Node test dependencies under
`tests/node/node_modules/`. Cargo is configured to reject network access.

## Prerequisites

- A Linux x86_64 C toolchain/linker (`cc`)
- Rust 1.85 or newer, including both `rustc` **and `cargo`**
- Node.js 22.16.0 at `/opt/nvm/versions/node/v22.16.0/bin/node`

The separately supplied `~/Downloads/rust-minimal-x86_64-linux.tar.xz`
contains the matching `rustc`, Cargo, `rustdoc`, and Rust test libraries.

Extract and activate the supplied Rust compiler as appropriate. For example:

```bash
cd ~/Downloads
tar -xf rust-minimal-x86_64-linux.tar.xz
source rust-minimal-x86_64-linux/env.sh
```

Then extract this bundle and run:

```bash
tar -xf peeroxide-offline.tar.xz
cd peeroxide-offline
./offline.sh build
./offline.sh test
```

Other supported commands are `./offline.sh clippy` and
`./offline.sh cargo <cargo arguments>`. The default command is `test`.

Do not run `npm install` or `npm ci`: `node_modules` is already included.

The normal workspace tests use only local loopback networking and can run
offline. Tests marked `#[ignore]` that contact public HyperDHT bootstrap nodes
cannot run without network access and are intentionally not enabled by the
default test command.
