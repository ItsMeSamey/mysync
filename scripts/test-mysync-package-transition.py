#!/usr/bin/env python3
"""Mock the actual Pacman package ownership transfer, with no real installed data.

Usage: python3 test-mysync-package-transition.py /absolute/private-project-directory
The fixture's package names and files match the production split recipe;
all payload contents are inert synthetic bytes, never executable real apps.
Initial state matches actual DC v10 unified app and libmysync 1.0.0-2, no separate runtime.
"""
import io
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile

RUNTIME = "smallthingz.central-runtime"
GUI = "smallthingz.centeral"
LIB = "libmysync"
CLIENT_ABI = "mysync-client-abi"
RESOURCE_WIRE = "mysync-ore1-resource"
UNITS = ["usr/lib/systemd/user/centeral-provider.service", "usr/lib/systemd/user/centeral-wake.service"]
OLD_GUI = ["usr/bin/mysync", *UNITS, "usr/share/applications/centeral.desktop"]
NEW_RUNTIME = ["usr/bin/mysync", *UNITS]
NEW_GUI = ["usr/lib/mysync/libmysync-ui.so", "usr/share/applications/centeral.desktop"]
CLIENTS = [("mysync-fixture-consumer", "usr/bin/mysync-fixture-consumer")]
LIB_FILES = ["usr/lib/libmysync.so.1", "usr/include/mysync.h", "usr/lib/pkgconfig/mysync.pc"]

def package(root, name, version, files, depends=(), optdepends=(), provides=()):
    archive = root / (name + "-" + version + "-x86_64.pkg.tar")
    info = (f"pkgname = {name}\npkgver = {version}\npkgdesc = synthetic owned test\narch = x86_64\n"
            f"size = 100\nbuilddate = 1\npackager = Synthetic\nlicense = MIT\n"
            + "".join(f"depend = {x}\n" for x in depends)
            + "".join(f"optdepend = {x}\n" for x in optdepends)
            + "".join(f"provides = {x}\n" for x in provides)).encode()
    with tarfile.open(archive, "w") as stream:
        directories = sorted({p.as_posix() for f in files for p in Path(f).parents if p != Path(".")})
        for dirname in directories:
            row = tarfile.TarInfo(dirname)
            row.type = tarfile.DIRTYPE
            row.mode = 0o755
            stream.addfile(row)
        for filename, data in [(".PKGINFO", info), *[(f, b"synthetic " + version.encode()) for f in files]]:
            row = tarfile.TarInfo(filename)
            row.mode = 0o755 if filename.startswith("usr/bin/") or filename.endswith("/wake") else 0o644
            row.size = len(data)
            stream.addfile(row, io.BytesIO(data))
    return archive.name

def main(parent):
    root_parent=Path(parent).resolve(strict=True)
    assert root_parent.is_dir() and root_parent.stat().st_uid==os.getuid()
    with tempfile.TemporaryDirectory(prefix="package-transition-",dir=root_parent) as folder:
        root=Path(folder)
        for d in ["installed", "db", "cache", "hooks"]:
            (root/d).mkdir(mode=0o700)
        (root/"pacman.conf").write_text("[options]\nArchitecture = x86_64\nSigLevel = Never\nLocalFileSigLevel = Never\n")
        old=[package(root,GUI,"0.1.0-10",OLD_GUI),package(root,LIB,"1.0.0-2",LIB_FILES)]
        def generation(number, release, library_version):
            soname = f"libmysync.so={number}-64"
            wire = f"{RESOURCE_WIRE}={number}"
            abi = f"{CLIENT_ABI}={number}"
            files = [f"usr/lib/libmysync.so.{number}", *LIB_FILES[1:]]
            modes=("keyboard","control-portable","folder")
            provider_caps=[f"mysync-ore{number}-{mode}=1" for mode in modes]
            client_caps=[f"mysync-client-{mode}={number}" for mode in modes]
            return [
                package(root,GUI,release,NEW_RUNTIME+NEW_GUI,provides=[wire,*provider_caps]),
                package(root,LIB,library_version,files,depends=[wire,*provider_caps],provides=[abi,soname,*client_caps]),
                *[package(root,name,library_version,[path],depends=[wire,abi,soname,*provider_caps,*client_caps])
                  for (name,path) in CLIENTS],
            ]
        for client,path in CLIENTS:
            old.append(package(root,client,"0.1.0-1",[path],optdepends=[GUI]))
        new=generation(1,"0.1.0-11","1.0.0-3")
        next_generation=generation(2,"0.1.0-12","2.0.0-1")
        namespace=["bwrap","--unshare-all","--uid","0","--gid","0","--die-with-parent","--new-session",
                   "--ro-bind","/usr","/usr","--symlink","usr/bin","/bin","--symlink","usr/lib","/lib",
                   "--symlink","usr/lib","/lib64","--proc","/proc","--dev","/dev","--tmpfs","/run",
                   "--dir","/etc","--bind",str(root),"/fixture","--chdir","/fixture",
                   "--clearenv","--setenv","PATH","/usr/bin","--setenv","LC_ALL","C",
                   "/usr/bin/pacman","--root","/fixture/installed","--dbpath","/fixture/db",
                   "--cachedir","/fixture/cache","--logfile","/fixture/pacman.log","--hookdir","/fixture/hooks",
                   "--config","/fixture/pacman.conf","--noconfirm"]
        def pacman(*args, accepted=True):
            result=subprocess.run([*namespace,*args],capture_output=True,text=True,timeout=30)
            assert (result.returncode==0)==accepted,(args,result.stdout,result.stderr)
            return result.stdout
        def versions(expected):
            actual = dict(row.split() for row in pacman("-Q").splitlines())
            assert actual==expected,(actual,expected)
        old_versions={GUI:"0.1.0-10",LIB:"1.0.0-2",CLIENTS[0][0]:"0.1.0-1"}
        current_versions={GUI:"0.1.0-11",LIB:"1.0.0-3",CLIENTS[0][0]:"1.0.0-3"}
        pacman("-U","--noscriptlet",*old)
        versions(old_versions)
        assert "owned by "+GUI in pacman("-Qo","/fixture/installed/usr/bin/mysync")
        # Installing the library alone cannot make a stale provider capable.
        pacman("-U","--noscriptlet",new[1],accepted=False)
        versions(old_versions)
        pacman("-U","--noscriptlet",new[2],accepted=False)
        versions(old_versions)
        pacman("-U","--noscriptlet",*new)
        versions(current_versions)
        assert "owned by "+GUI in pacman("-Qo","/fixture/installed/usr/bin/mysync")
        for unit in UNITS:
            assert "owned by "+GUI in pacman("-Qo","/fixture/installed/"+unit)
        assert "owned by "+GUI in pacman("-Qo","/fixture/installed/"+NEW_GUI[0])
        assert "owned by "+LIB in pacman("-Qo","/fixture/installed/"+LIB_FILES[0])
        for path in set(OLD_GUI)-set(NEW_RUNTIME+NEW_GUI):
            assert not (root/"installed"/path).exists(),path
        programs = {p.name for p in (root/"installed/usr/bin").iterdir()}
        assert programs=={"mysync","mysync-fixture-consumer"},programs
        assert not (root/"installed"/NEW_GUI[0]).stat().st_mode&0o111
        # Alpha has no compatibility ABI: each incoherent upgrade must fail
        # before changing either packages, files or the previously selected ABI.
        for subset in [[1],[0],[0,1],[2]]:
            pacman("-U","--noscriptlet",*(next_generation[i] for i in subset),accepted=False)
            versions(current_versions)
            assert (root/"installed"/LIB_FILES[0]).is_file()
        pacman("-U","--noscriptlet",*next_generation)
        versions({GUI:"0.1.0-12",LIB:"2.0.0-1",CLIENTS[0][0]:"2.0.0-1"})
        assert not (root/"installed"/LIB_FILES[0]).exists()
        assert "owned by "+LIB in pacman("-Qo","/fixture/installed/usr/lib/libmysync.so.2")
        assert programs=={p.name for p in (root/"installed/usr/bin").iterdir()}
        print("MOCK_ACTUAL_V10_MONOLITHIC_TO_SINGLE_APP_PLUS_ABI_PASS")

if __name__=="__main__":
    main(sys.argv[1])
