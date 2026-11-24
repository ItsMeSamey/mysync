#!/usr/bin/env python3
"""Exercise the offline packer with a tiny source tree and a fake Cargo."""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest


FAKE_CARGO = r"""#!/usr/bin/env python3
import json
import os
from pathlib import Path
import sys

args = sys.argv[1:]
stage = args[0]
cwd = Path.cwd()
with Path(os.environ["FAKE_CARGO_LOG"]).open("a") as log:
    log.write(json.dumps({
        "executable": str(Path(sys.argv[0]).resolve()),
        "cwd": str(cwd),
        "args": args,
        "cargo_home": os.environ.get("CARGO_HOME"),
    }) + "\n")
if stage == os.environ.get("FAKE_CARGO_FAIL"):
    print("controlled Cargo failure: " + stage, file=sys.stderr)
    sys.exit(37)

if args == ["generate-lockfile"]:
    assert cwd.name == "project"
    (cwd / "Cargo.lock").write_text("# synthetic lock\n")
elif stage == "vendor":
    assert args[1] == "--manifest-path"
    assert args[3:] == ["--locked", "--versioned-dirs", "vendor"]
    manifest = Path(args[2])
    assert manifest.is_file() and manifest.parent.name == "project"
    assert (manifest.parent / "Cargo.lock").is_file()
    assert cwd.name == "bundle"
    (cwd / "vendor" / "tiny").mkdir(parents=True)
    (cwd / "vendor" / "tiny" / "README").write_text("synthetic dependency\n")
    print('[source.crates-io]\nreplace-with = "vendored-sources"\n'
          '[source.vendored-sources]\ndirectory = "vendor"')
elif args == ["fetch", "--offline", "--locked"]:
    assert cwd.name == "verify"
    home = Path(os.environ["CARGO_HOME"])
    assert home.is_dir() and not list(home.iterdir())
    assert (cwd / "Cargo.lock").read_text() == "# synthetic lock\n"
    assert "vendored-sources" in (cwd / ".cargo" / "config.toml").read_text()
    assert (cwd / "vendor" / "tiny" / "README").read_text() == "synthetic dependency\n"
else:
    raise AssertionError("unexpected Cargo invocation: " + repr(args))
"""


FAKE_TAR = r"""#!/usr/bin/env python3
import os
from pathlib import Path
import sys

args = sys.argv[1:]
for option in ("-czf", "-cJf"):
    if option in args:
        Path(args[args.index(option) + 1]).write_bytes(b"partial archive")
        print("controlled archive publication failure", file=sys.stderr)
        sys.exit(43)
os.execv(os.environ["FAKE_REAL_TAR"], [os.environ["FAKE_REAL_TAR"], *args])
"""


@unittest.skipUnless(
    os.name == "posix" and shutil.which("bash") and shutil.which("tar"),
    "the Bash packer requires Bash and tar on a POSIX host",
)
class OfflinePackerTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.packer = Path(
            os.environ.get(
                "CENTERAL_PACKER_UNDER_TEST",
                str(Path(__file__).with_name("pack-cargo-offline.sh")),
            )
        ).resolve()
        cls.temp_parent = Path(
            os.environ.get(
                "CENTERAL_PACKER_TEST_TMPDIR",
                str(Path(__file__).resolve().parents[1] / ".tmp"),
            )
        ).resolve()
        cls.temp_parent.mkdir(parents=True, exist_ok=True)

    @staticmethod
    def source_state(root: Path) -> dict[str, tuple[str, int]]:
        return {
            str(path.relative_to(root)): (
                hashlib.sha256(path.read_bytes()).hexdigest(),
                path.stat().st_mode,
            )
            for path in root.rglob("*")
            if path.is_file()
        }

    def run_case(
        self, kind: str, *, existing_lock: bool = False, fail_stage: str | None = None,
        fail_pack: bool = False, existing_output: bool = False, output_directory: bool = False,
    ) -> None:
        with tempfile.TemporaryDirectory(prefix="offline-packer-", dir=self.temp_parent) as tmp:
            base = Path(tmp)
            source = base / "source"
            (source / "scripts").mkdir(parents=True)
            script = source / "scripts" / "pack-cargo-offline.sh"
            shutil.copy2(self.packer, script)
            (source / "Cargo.toml").write_text(
                '[package]\nname = "synthetic-packer-fixture"\nversion = "0.0.0"\n'
            )
            if existing_lock:
                (source / "Cargo.lock").write_text("# synthetic lock\n")
            before = self.source_state(source)

            tool_dir = base / "tool directory"
            tool_dir.mkdir()
            tool_name = "custom-cargo" if kind == "path-custom" else "cargo"
            relative_path_kind = kind in {"path-relative", "path-dot", "path-empty"}
            if relative_path_kind:
                tool_name = "fixture-path-cargo"
                self.assertIsNone(shutil.which(tool_name), "fixture executable must be unique")
            tool = tool_dir / tool_name
            tool.write_text(FAKE_CARGO)
            tool.chmod(0o755)
            caller = base / "caller" if kind == "parent-relative" else base
            if kind in {"path-dot", "path-empty"}:
                caller = tool_dir
            caller.mkdir(exist_ok=True)
            scratch = base / "scratch"
            scratch.mkdir()
            archive = base / "out" / "offline.tar.gz"
            archive.parent.mkdir()
            previous_archive = b"previous complete bundle"
            if existing_output:
                archive.write_bytes(previous_archive)
            if output_directory:
                archive.mkdir()
                (archive / "sentinel").write_bytes(previous_archive)
            log = base / "cargo.jsonl"
            env = os.environ.copy()
            for key in ("CARGO", "BASH_ENV", "ENV"):
                env.pop(key, None)
            path_prefix = str(tool_dir)
            if kind == "path-relative":
                path_prefix = str(tool_dir.relative_to(caller))
            elif kind == "path-dot":
                path_prefix = "."
            elif kind == "path-empty":
                path_prefix = ""
            env.update(
                PATH=path_prefix + os.pathsep + os.environ["PATH"],
                TMPDIR=str(scratch),
                FAKE_CARGO_LOG=str(log),
                FAKE_CARGO_FAIL=fail_stage or "",
            )
            if fail_pack:
                tar_wrapper = tool_dir / "tar"
                tar_wrapper.write_text(FAKE_TAR)
                tar_wrapper.chmod(0o755)
                env["FAKE_REAL_TAR"] = shutil.which("tar")
            if kind == "relative":
                env["CARGO"] = "./tool directory/cargo"
            elif kind == "parent-relative":
                env["CARGO"] = "../tool directory/cargo"
            elif kind == "absolute":
                env["CARGO"] = str(tool)
            elif kind == "path-custom" or relative_path_kind:
                env["CARGO"] = tool_name
            elif kind == "function":
                env["CARGO"] = "fixture_cargo_wrapper"
                env["FAKE_CARGO_EXECUTABLE"] = str(tool)
            else:
                self.assertEqual(kind, "path-default")

            command = [shutil.which("bash"), str(script), str(archive)]
            if kind == "function":
                command = [
                    shutil.which("bash"), "-c",
                    'fixture_cargo_wrapper() { "$FAKE_CARGO_EXECUTABLE" "$@"; }; '
                    'export -f fixture_cargo_wrapper; exec "$@"',
                    "packer-function-fixture", *command,
                ]
            result = subprocess.run(
                command,
                cwd=caller,
                env=env,
                text=True,
                capture_output=True,
                timeout=20,
                check=False,
                umask=0o027,
            )
            calls = [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []
            expected_stages = ([] if existing_lock else ["generate-lockfile"]) + ["vendor", "fetch"]
            if output_directory:
                expected_stages = []
            elif fail_stage:
                expected_stages = expected_stages[: expected_stages.index(fail_stage) + 1]
            expected_exit = 1 if output_directory else 43 if fail_pack else 37 if fail_stage else 0
            self.assertEqual(result.returncode, expected_exit, result.stderr)
            self.assertEqual([call["args"][0] for call in calls], expected_stages)
            self.assertTrue(all(call["executable"] == str(tool.resolve()) for call in calls))
            expected_cwds = {"generate-lockfile": "project", "vendor": "bundle", "fetch": "verify"}
            for call in calls:
                self.assertEqual(Path(call["cwd"]).name, expected_cwds[call["args"][0]])
                self.assertTrue(Path(call["cwd"]).is_relative_to(scratch))
            self.assertEqual(self.source_state(source), before)
            self.assertEqual(list(scratch.iterdir()), [], "packer left staging state behind")
            if output_directory:
                self.assertIn("output is a directory", result.stderr)
                self.assertNotIn("Created:", result.stdout)
                self.assertEqual(list(archive.iterdir()), [archive / "sentinel"])
                self.assertEqual((archive / "sentinel").read_bytes(), previous_archive)
            elif fail_stage or fail_pack:
                message = "controlled archive publication failure" if fail_pack else "controlled Cargo failure: " + fail_stage
                self.assertIn(message, result.stderr)
                self.assertNotIn("Created:", result.stdout)
                if existing_output:
                    self.assertEqual(archive.read_bytes(), previous_archive)
                else:
                    self.assertFalse(archive.exists())
            else:
                self.assertIn("Created:", result.stdout)
                self.assertEqual(archive.stat().st_mode & 0o777, 0o640)
                with tarfile.open(archive, "r:gz") as packed:
                    files = {
                        item.name.removeprefix("./"): packed.extractfile(item).read()
                        for item in packed.getmembers()
                        if item.isfile()
                    }
                self.assertEqual(
                    set(files),
                    {"Cargo.lock", ".cargo/config.toml", "vendor/tiny/README", "CARGO_OFFLINE_README.txt"},
                )
                self.assertEqual(files["Cargo.lock"], b"# synthetic lock\n")
                self.assertEqual(files["vendor/tiny/README"], b"synthetic dependency\n")
                self.assertIn(b'vendored-sources', files[".cargo/config.toml"])
            retained_output = not (fail_stage or fail_pack) or existing_output or output_directory
            self.assertEqual(list(archive.parent.iterdir()), [archive] if retained_output else [])

    def test_caller_relative_cargo_with_spaces(self) -> None:
        for existing_lock in (False, True):
            with self.subTest(existing_lock=existing_lock):
                self.run_case("relative", existing_lock=existing_lock)

    def test_parent_relative_cargo_with_spaces(self) -> None:
        for existing_lock in (False, True):
            with self.subTest(existing_lock=existing_lock):
                self.run_case("parent-relative", existing_lock=existing_lock)

    def test_absolute_cargo_with_spaces(self) -> None:
        self.run_case("absolute")

    def test_default_cargo_uses_path(self) -> None:
        self.run_case("path-default")

    def test_named_cargo_uses_path(self) -> None:
        self.run_case("path-custom", existing_lock=True)

    def test_named_cargo_on_caller_relative_path_with_spaces(self) -> None:
        for existing_lock in (False, True):
            with self.subTest(existing_lock=existing_lock):
                self.run_case("path-relative", existing_lock=existing_lock)

    def test_named_cargo_on_dot_path_entry(self) -> None:
        for existing_lock in (False, True):
            with self.subTest(existing_lock=existing_lock):
                self.run_case("path-dot", existing_lock=existing_lock)

    def test_named_cargo_on_empty_path_entry(self) -> None:
        for existing_lock in (False, True):
            with self.subTest(existing_lock=existing_lock):
                self.run_case("path-empty", existing_lock=existing_lock)

    def test_exported_cargo_function_survives_directory_changes(self) -> None:
        for existing_lock in (False, True):
            with self.subTest(existing_lock=existing_lock):
                self.run_case("function", existing_lock=existing_lock)

    def test_cargo_failures_preserve_exit_status(self) -> None:
        for stage in ("generate-lockfile", "vendor", "fetch"):
            with self.subTest(stage=stage):
                self.run_case("relative", fail_stage=stage)

    def test_pack_failure_preserves_existing_output(self) -> None:
        self.run_case("relative", existing_output=True, fail_pack=True)

    def test_pack_failure_leaves_no_output(self) -> None:
        self.run_case("relative", fail_pack=True)

    def test_successful_pack_replaces_existing_output(self) -> None:
        self.run_case("relative", existing_output=True)

    def test_directory_output_is_rejected_without_modification(self) -> None:
        self.run_case("relative", output_directory=True)


if __name__ == "__main__":
    unittest.main()
