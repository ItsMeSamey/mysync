#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail
umask 077
elf=$(realpath "${1:?root libtest}")
driver=$(realpath "${2:?dual.py}")
extra=()
if [[ $# == 3 ]]; then
    test -x "$3"
    extra=(--ro-bind "$(realpath "$3")" /app/mail-test)
else
    test $# == 2
fi
test "$(id -u)" != 0
test "$(awk '/MemAvailable/{print $2}' /proc/meminfo)" -gt 4194304
test "$(df -k --output=avail /dev/shm | tail -1)" -gt 2097152
echo "eff6df41296ad86b98dc30461242ae442d7992cf3787cee6a4011b6e20eb1b53  $elf" | sha256sum -c -
ulimit -c 0
ulimit -v 2097152
exec timeout --kill-after=8 200 nice -n 19 bwrap --unshare-all --die-with-parent --new-session \
  --clearenv --cap-drop ALL --tmpfs / --ro-bind /usr/lib /usr/lib --symlink usr/lib /lib \
  --symlink usr/lib /lib64 --ro-bind /usr/bin/python3 /usr/bin/python3 --ro-bind "$elf" /worker \
  --ro-bind "$driver" /dual.py "${extra[@]}" --dev /dev --proc /proc --size 134217728 --tmpfs /tmp \
  --setenv PATH /usr/bin --setenv HOME /tmp --setenv TMPDIR /tmp --setenv LC_ALL C \
  --chdir /tmp -- /usr/bin/python3 -I -B /dual.py
