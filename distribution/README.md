# CenteralSync distribution notices

Sync's first-party license is GPL-3.0-only. The repository-root `LICENSE`
contains the standard GNU GPLv3 text; `NOTICE` records the project-specific
GPL-3.0-only notice and the third-party carveout. Both files are listed in
`distribution/first-party-notices.txt`, one filename per line in UTF-8.

The packaging tasks read that list rather than hard-coding filenames. Use simple
filenames beginning with an ASCII letter or digit, followed by letters,
digits, dots, underscores or hyphens. Names must be distinct ignoring case.
Commit the list and its files together. There is no fallback when the list or
a listed file is missing, empty, or invalid.

## Android first-party notices

The standalone Android app and the Sync library consumed by Main stage the
listed files as `assets/notices/centeralsync/<filename>` in every built variant.
The generated asset directory is synchronized so removed list entries do not
linger in subsequent builds. Listed files must be nonempty regular files,
not symlinks. Generated sources also carry the staging task dependency into
Android asset merging.

Run the final artifact check separately on each APK to be distributed, from
the same Sync checkout used for its build. It requires exactly one entry with
the approved bytes for each listed file. A successful check exits with status zero.

    python3 scripts/package-sync-notices.py verify-apk /path/to/standalone-sync.apk
    python3 scripts/package-sync-notices.py verify-apk /path/to/main.apk

## Standalone Linux release

Use Python 3.11 or newer and the normal Rust toolchain in this checkout. Keep
the matching sibling `centeral` checkout. It supplies patched crates, the
Space Grotesk startup font and its OFL text, and the shared Linux notice
collector with its reviewed registry supplements. Restore the pinned font as
described in the [Centeral source setup](../../centeral/README.md).
Cargo must have the locked dependency sources and original `.crate` archives
in its cache. The packaging commands run Cargo offline.

From the Sync root, audit the candidate notice sources or build the release ZIP:

    python3 scripts/package-linux.py --check-notices --target x86_64-unknown-linux-gnu
    python3 scripts/package-linux.py --output /path/to/new-centeralsync-linux.zip --target x86_64-unknown-linux-gnu

The audit runs only target filtered Cargo metadata. Its package count can
include dependencies that the compiler does not select. The release command
builds the `centeralsync` binary with `--release --locked --offline
--no-default-features`. It accepts only the selected Linux target and the
standalone production feature set. It visits the root's non-dev dependencies,
filters that graph using Cargo's observed package IDs and feature sets, and
rejects a build whose observations do not connect back to that root. Host build
dependencies observed by Cargo are included. Use `--jobs` to change the
default of one build job. An aarch64 release requires the corresponding Rust
target, linker and cached dependencies.

The ZIP contains the executable, the first-party GPL-3.0-only texts,
dependency licenses and attribution, the embedded font's OFL, and a
`manifest.json` binding the executable digest, target, lockfile, build command
and observed package graph to the notice paths and hashes. Registry notice
files come from archives verified against this checkout's lockfile. Local
imports keep their own notice texts. A package with no license text must have
a reviewed supplement for that exact source, version and checksum. For
example, [the iced_wgpu supplement](iced-wgpu-0.14.0-notice.json) uses the
upstream MIT text tied to the revision identified by the locked archive.
Missing, empty or mismatched required notice files cause the command to fail.
The script verifies every entry before publishing the ZIP to a new path.

The package provides the Sync executable and its notices. Opening the UI
requires a compatible Linux desktop session and session bus. You can open,
edit and cancel a local folder draft while Main is unavailable. Selecting an
actual folder requires an XDG portal or Zenity; connected folder operations
require Main running under the same OS user. See [Desktop setup](../README.md#desktop)
for setup. A successful package check alone does not exercise installation or
runtime workflows.

The qualified x86-64 artifact built from source `acc425f1` requires GLIBC 2.39
symbols (ZIP SHA-256
`139bac106b7c71791dbb7902513a154bd6fa9bbe43e79dd37e7d70ad8e9667ba`).
Its ELF interpreter and direct libraries resolved on the qualification host,
which has GLIBC 2.41. This does not establish compatibility with older GLIBC,
dynamically loaded desktop libraries or another distribution. Runtime
requirements depend on the build toolchain and host; a locally built ZIP is not
a universal Linux binary. Qualify the intended runtime baseline separately.

## First-party-only desktop ZIP

To reproduce the narrower first-party notice check with a previously built
binary, supply `centeralsync` or `centeralsync.exe` and a new output filename:

    python3 scripts/package-sync-notices.py package-desktop /path/to/centeralsync first-party-only.zip

This utility checks only the listed first-party files. Use the Linux release
command above for the standalone Linux distribution. Windows third-party
redistribution requires separate verification.
