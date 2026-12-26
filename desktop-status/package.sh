#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail
umask 022
here=$(dirname "$(realpath "$0")")
build=$(realpath "${1:?CMake build directory}")
out=$(realpath "${2:?empty output directory}")
test -d "$out" && test -z "$(ls -A "$out")" || exit 1
stage="$out/stage"
mkdir "$stage"
DESTDIR="$stage" cmake --install "$build" --prefix /usr
cd "$stage"
find usr -type d -exec chmod 755 {} +
test "$(find usr -type f | wc -l)" -eq 6
test "$(find usr -type l | wc -l)" -eq 0
test -x usr/bin/centeral-qt
test "$(uname -m)" = x86_64
size=$(find usr -type f -printf '%s\n' | awk '{sum+=$1} END {print sum}')
cat >.PKGINFO <<META
pkgname = smallthingz.central-status
pkgbase = smallthingz.central-status
pkgver = 0.1.0-1
pkgdesc = Central Device Status (read-only Qt preview, separate local runtime required)
url = https://github.com/SmallThingz/ui
builddate = ${SOURCE_DATE_EPOCH:-$(date +%s)}
packager = Local preview
size = $size
arch = x86_64
license = Apache-2.0
license = MIT
depend = glibc
depend = libgcc
depend = libstdc++
depend = qt6-base>=6.12.1
conflict = smallthingz.centeral
META
pkg="$out/smallthingz.central-status-0.1.0-1-x86_64.pkg.tar.zst"
opts=(--uid 0 --gid 0 --uname root --gname root)
bsdtar -cf - "${opts[@]}" --format=mtree --options='!all,type,uid,gid,mode,time,size,sha256' .PKGINFO usr | gzip -n > .MTREE
bsdtar -cf - "${opts[@]}" .PKGINFO .MTREE usr | zstd -q -T1 -12 -o "$pkg"
python3 "$here/verify.py" "$pkg"
