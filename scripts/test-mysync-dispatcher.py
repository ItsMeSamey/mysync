#!/usr/bin/env python3
"""Qualify the exact release dispatcher without accessing a real account.

Usage: test-mysync-dispatcher.py /absolute/path/to/mysync /absolute/path/to/libmysync-ui.so
The native Qt fixture has its own private home; a fresh synthetic paired
provider test must separately exercise account, resources, folders and wake.
"""
import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

spec = importlib.util.spec_from_file_location("packager", Path(__file__).with_name("package-native-linux.py"))
packager = importlib.util.module_from_spec(spec)
spec.loader.exec_module(packager)

def main():
    binary, library = map(lambda x: Path(x).resolve(strict=True), sys.argv[1:])
    packager.elf_role(binary, library=False)
    packager.elf_role(library, library=True)
    with tempfile.TemporaryDirectory(prefix="mysync-dispatcher-fixture-", dir=binary.parent) as base:
        root = Path(base)
        (root / "bin").mkdir()
        (root / "lib/mysync").mkdir(parents=True)
        for name in ("home", "runtime", "data", "config", "cache"):
            (root / name).mkdir(mode=0o700)
        # A hard link preserves bytes without copying large release artifacts.
        # Private path resolves to the actual dispatcher, not an argv0 alias.
        launcher = root / "bin/mysync"
        assert binary.stat().st_mode & 0o111, "Exact release binary is not executable"
        os.link(binary, launcher)
        import shutil
        env = {"HOME": str(root / "home"), "PATH": "/usr/bin:/bin",
               "XDG_RUNTIME_DIR": str(root / "runtime"), "XDG_DATA_HOME": str(root / "data"),
               "XDG_CONFIG_HOME": str(root / "config"), "XDG_CACHE_HOME": str(root / "cache"),
               "QT_QPA_PLATFORM": "offscreen"}
        def run(args, code, input=b""):
            result = subprocess.run([str(launcher), *args], env=env, input=input,
                                    capture_output=True, timeout=5)
            assert result.returncode == code, (args, result.returncode, result.stderr)
            return result
        assert b"resource-exchange" not in run(["--help"], 0).stdout
        run(["centeral-provider"], 2)
        run(["provider", "invalid"], 2)
        for obsolete in ("account", "control-sync", "folders", "resource-exchange", "ui-host"):
            run([obsolete], 2)
        run(["wake", "invalid"], 2)
        # Without the DSO, headless commands have already worked. GUI failure
        # has to be explicit, not a fallback executable or accidental Qt startup.
        assert b"desktop library" in run([], 1).stderr
        target = root / "lib/mysync/libmysync-ui.so"
        try:
            os.link(library, target)
        except OSError:
            shutil.copyfile(library, target)
        first = subprocess.Popen([str(launcher)], env=env, stdin=subprocess.DEVNULL,
                                 stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        try:
            time.sleep(1.0)
            assert first.poll() is None, ("Qt startup failed", first.stderr.read())
            # Exact executable is the same on repeat startup; single-instance
            # activation must not start another account owner.
            assert run([], 0).returncode == 0
            assert first.poll() is None
            maps = Path(f"/proc/{first.pid}/maps").read_text()
            assert "libmysync-ui.so" in maps and "libQt6Widgets" in maps
        finally:
            if first.poll() is None:
                first.terminate()
                try:
                    first.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    first.kill()
                    first.wait(timeout=5)
        print("ONE_EXECUTABLE_HEADLESS_GUI_ABI_SINGLE_INSTANCE_PASS")

if __name__ == "__main__":
    main()
