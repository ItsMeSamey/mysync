#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
set -eu
# Inputs are retained build artifacts. No installed service or real account.
qt=$(realpath "${1:?exact Qt executable}")
h=$(realpath "${2:?exact Rust host}")
t=$(realpath "${3:?exact Rust test binary}")
test "$(awk '/MemAvailable/{print $2}' /proc/meminfo)" -gt 4194304
test "$(df -k --output=avail /dev/shm | tail -1)" -gt 2097152
echo "eff6df41296ad86b98dc30461242ae442d7992cf3787cee6a4011b6e20eb1b53  $t" | sha256sum -c -
echo "b2c40a333b80d41e006810583fab02a687cef5b0cf193bba8e1f9fe8bc92979a  $h" | sha256sum -c -
echo "957dc1976302cd4d8fbda83355c1b638b32007874470fdd520ab4b763ae6a769  $qt" | sha256sum -c -
ulimit -v 2097152
timeout 35 nice -n 19 bwrap --unshare-all --die-with-parent --new-session --clearenv --cap-drop ALL --uid 0 --gid 0 --ro-bind /usr/lib /usr/lib --symlink usr/lib /lib --symlink usr/lib /lib64 --symlink usr/bin /bin --ro-bind /usr/share /usr/share --ro-bind /etc/fonts /etc/fonts --ro-bind /usr/bin/sh /usr/bin/sh --ro-bind /usr/bin/python3 /usr/bin/python3 --ro-bind "$t" /test --ro-bind "$h" /usr/bin/centeral-ui-host --ro-bind "$qt" /usr/bin/centeral-qt --dev /dev --proc /proc --tmpfs /tmp --dir /tmp/home --perms 0700 --dir /tmp/fixture --setenv HOME /tmp/home --setenv PATH /usr/bin --chdir /tmp -- /usr/bin/python3 -I -B - <<'PY'
import os,subprocess,pathlib
p=pathlib.Path('/tmp/product')
p.mkdir(mode=0o700)
barrier=p/'centeral-ui-host'
barrier.write_text("""#!/usr/bin/sh
set -eu
test "$1" = "--desktop-stdio-v1"
QT_QPA_PLATFORM=offscreen QT_SCALE_FACTOR=1 /usr/bin/centeral-qt --check-status </dev/null >>/tmp/status.log 2>/dev/null
QT_QPA_PLATFORM=offscreen QT_SCALE_FACTOR=2 /usr/bin/centeral-qt --check-status </dev/null >>/tmp/status.log 2>/dev/null
exec /usr/bin/centeral-ui-host "$@"
""")
barrier.chmod(0o700)
selector='service::desktop_status_host_fixture::actual_readonly_host_observes_owned_provider_without_registration_or_owner_aba'
cfg=dict(os.environ,CENTERAL_PRIVATE_DESKTOP_HOST_FIXTURE='1',CENTERAL_PRIVATE_DESKTOP_HOST_BINARY=str(barrier),CENTERAL_PRIVATE_DESKTOP_PRODUCT_ROOT=str(p),CENTERAL_PRIVATE_DESKTOP_FIXTURE_ROOT='/tmp/fixture')
r=subprocess.run(['/test','--ignored','--exact',selector,'--nocapture','--test-threads=1'],env=cfg,stdin=subprocess.DEVNULL,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,timeout=24)
status=pathlib.Path('/tmp/status.log')
print('fixture exit',r.returncode,'verified Qt checks',status.read_bytes().count(b'provider-verified-read-only') if status.exists() else 0)
if r.returncode:
    print([line[:140] for line in r.stdout.decode(errors='replace').splitlines() if 'panicked at' in line or 'assertion' in line])
assert r.returncode==0 and r.stdout.count(b'CENTERAL_NATIVE_READONLY_HOST_ACTUAL_OWNER_ABA_AND_RETIREMENT_PASS')==1
assert status.read_text().splitlines()==['provider-verified-read-only']*4
assert not list(pathlib.Path('/tmp/fixture').iterdir())
print('PASS synthetic owned provider, Qt status at both scales on first and successor, Rust owner ABA, retirement and no registration')
PY
