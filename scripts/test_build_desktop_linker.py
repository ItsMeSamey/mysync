#!/usr/bin/env python3
"""No-build regressions for desktop linker selection and Cargo environment handoff."""
from contextlib import ExitStack
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

FAMILY = Path(__file__).resolve().parents[2]
APPS = ("centeral", "centeralssh", "centeralsync")
GNU_LINKER = "CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER"
DEFAULT_LINKER = "x86_64-w64-mingw32-gcc"


def load_helper(app):
    spec = importlib.util.spec_from_file_location(
        f"desktop_linker_{app}", FAMILY / app / "build-debug.py"
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class DesktopLinkerTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.helpers = {app: load_helper(app) for app in APPS}

    def setUp(self):
        fixture_root = FAMILY / "build-cache" / "helper-regressions"
        fixture_root.mkdir(parents=True, exist_ok=True)
        temporary = tempfile.TemporaryDirectory(prefix="desktop-linker-", dir=fixture_root)
        self.addCleanup(temporary.cleanup)
        self.fixture = Path(temporary.name)
        self.output = self.fixture / "shared target"

    def executable(self, name, mode=0o755):
        path = self.fixture / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("#!/bin/sh\nexit 99\n", encoding="utf-8")
        path.chmod(mode)
        return path

    def build_handoff(self, app, environment, host="Linux", target="windows", arch="x86_64", rejected=False):
        helper = self.helpers[app]
        original = dict(os.environ)
        with ExitStack() as stack:
            stack.enter_context(patch.dict(os.environ, environment, clear=True))
            stack.enter_context(patch.object(helper.platform, "system", return_value=host))
            stack.enter_context(patch.object(helper.platform, "machine", return_value="x86_64"))
            targets = stack.enter_context(patch.object(helper, "ensure_rust_target"))
            builds = stack.enter_context(patch.object(helper, "run"))
            metadata = stack.enter_context(patch.object(helper, "cargo_target_directory", return_value=self.output))
            external = stack.enter_context(patch.object(
                helper.subprocess, "run", side_effect=AssertionError("No external command may run in this regression")
            ))
            if rejected:
                with self.assertRaises(SystemExit) as error:
                    helper.build_desktop(target, arch)
                self.assertIn(GNU_LINKER, str(error.exception))
                builds.assert_not_called()
                metadata.assert_not_called()
            else:
                result = helper.build_desktop(target, arch)
                triple = helper.rust_target(target, arch)
                targets.assert_called_once_with(triple)
                expected = [
                    ("mysync", "desktop"), ("centeral-tui", "tui")
                ] if app == "centeral" else [(app, None)]
                self.assertEqual(builds.call_count, len(expected))
                for call, (binary, feature) in zip(builds.call_args_list, expected):
                    command = ["cargo", "build"]
                    if app == "centeral":
                        command.append("--locked")
                        if feature == "desktop":
                            command += ["--manifest-path", str(helper.LEGACY_MANIFEST)]
                    command.extend(["--target", triple])
                    if feature:
                        command += ["--no-default-features", "--features", feature, "--bin", binary]
                    self.assertEqual(call.args, (command,))
                    handed = call.kwargs["env"]
                    for key, value in environment.items():
                        self.assertEqual(handed[key], value, key)
                    if target == "windows" and host != "Windows":
                        self.assertEqual(handed[GNU_LINKER], environment.get(GNU_LINKER, DEFAULT_LINKER))
                    elif GNU_LINKER not in environment:
                        self.assertNotIn(GNU_LINKER, handed)
                metadata_env = builds.call_args_list[-1].kwargs["env"].copy()
                if app == "centeral" and target == "macos" and "MACOSX_DEPLOYMENT_TARGET" not in environment:
                    del metadata_env["MACOSX_DEPLOYMENT_TARGET"]
                if app == "centeral":
                    self.assertEqual([call.args for call in metadata.call_args_list], [
                        (builds.call_args_list[0].kwargs["env"], helper.LEGACY_MANIFEST),
                        (builds.call_args_list[1].kwargs["env"], None),
                    ])
                else:
                    metadata.assert_called_once_with(metadata_env)
                suffix = ".exe" if target == "windows" else ""
                artifacts = result if isinstance(result, list) else [result]
                self.assertEqual(artifacts, [self.output / triple / "debug" / (binary + suffix) for binary, _ in expected])
            external.assert_not_called()
            self.assertEqual(dict(os.environ), environment)
        self.assertEqual(dict(os.environ), original)

    def test_absolute_wrapper_with_spaces_reaches_cargo_unchanged(self):
        wrapper = self.executable("compiler tools/linker with spaces")
        for app in APPS:
            for host in ("Linux", "Darwin"):
                with self.subTest(app=app, host=host):
                    self.build_handoff(app, {
                        "PATH": str(self.fixture), GNU_LINKER: str(wrapper),
                        "CC_x86_64_pc_windows_gnu": "selected-cc",
                        "CXX_x86_64_pc_windows_gnu": "selected-cxx",
                        "UNRELATED_SETTING": "preserved",
                    }, host=host)

    def test_named_wrapper_reaches_cargo_unchanged(self):
        self.executable("project-mingw-wrapper")
        for app in APPS:
            with self.subTest(app=app):
                self.build_handoff(app, {"PATH": str(self.fixture), GNU_LINKER: "project-mingw-wrapper"})

    def test_unset_linker_retains_conventional_default(self):
        self.executable(DEFAULT_LINKER)
        for app in APPS:
            with self.subTest(app=app):
                self.build_handoff(app, {"PATH": str(self.fixture)})

    def test_invalid_configured_linker_fails_before_cargo(self):
        self.executable(DEFAULT_LINKER)  # A default must not hide a bad explicit selection.
        non_executable = self.executable("not executable", mode=0o644)
        relative_executable = os.path.relpath(self.executable("relative/path"))
        for app in APPS:
            for value in ("", relative_executable, str(self.fixture / "missing"), str(non_executable)):
                with self.subTest(app=app, value=value):
                    self.build_handoff(app, {"PATH": str(self.fixture), GNU_LINKER: value}, rejected=True)

    def test_missing_default_fails_before_cargo(self):
        for app in APPS:
            with self.subTest(app=app):
                self.build_handoff(app, {"PATH": str(self.fixture)}, rejected=True)

    def test_native_windows_retains_msvc_selection(self):
        for app in APPS:
            for gnu_settings in ({}, {GNU_LINKER: ""}):
                with self.subTest(app=app, gnu_settings=gnu_settings):
                    self.build_handoff(app, {
                        "PATH": str(self.fixture), **gnu_settings,
                        "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER": "native-msvc-linker",
                    }, host="Windows")

    def test_mac_target_wrapper_handoff_is_unchanged(self):
        wrapper = self.executable("mac tools/wrapper")
        sdk = self.fixture / "Mac SDK"
        sdk.mkdir()
        for app in APPS:
            for arch in ("aarch64", "x86_64"):
                with self.subTest(app=app, arch=arch):
                    key = f"{arch}_apple_darwin"
                    self.build_handoff(app, {
                        "PATH": str(self.fixture), "SDKROOT": str(sdk),
                        f"CARGO_TARGET_{key.upper()}_LINKER": str(wrapper),
                        f"CC_{key}": str(wrapper), f"CXX_{key}": str(wrapper),
                    }, target="macos", arch=arch)

    def test_native_linux_handoff_is_unchanged(self):
        for app in APPS:
            with self.subTest(app=app):
                self.build_handoff(app, {"PATH": str(self.fixture)}, target="linux")


    def windows_cli_handoff(self, app, machine, arguments, expected_arch):
        helper = self.helpers[app]
        names = ("mysync", "centeral-tui") if app == "centeral" else (app,)
        for arch in ("aarch64", "x86_64"):
            directory = self.output / f"{arch}-pc-windows-msvc" / "debug"
            directory.mkdir(parents=True, exist_ok=True)
            for name in names:
                (directory / f"{name}.exe").write_text("fixture", encoding="utf-8")
        build_targets = []

        def command(argv, **kwargs):
            if argv == ["rustup", "target", "list", "--installed"]:
                stdout = "aarch64-pc-windows-msvc\nx86_64-pc-windows-msvc\n"
            elif argv[:2] == ["cargo", "build"]:
                build_targets.append(argv[argv.index("--target") + 1])
                stdout = ""
            elif argv[:5] == ["cargo", "metadata", "--no-deps", "--format-version", "1"]:
                stdout = json.dumps({"target_directory": str(self.output)})
            else:
                self.fail(f"Unexpected external command: {argv}")
            return helper.subprocess.CompletedProcess(argv, 0, stdout=stdout)

        with ExitStack() as stack:
            stack.enter_context(patch.object(helper.platform, "system", return_value="Windows"))
            stack.enter_context(patch.object(helper.platform, "machine", return_value=machine))
            stack.enter_context(patch.object(helper.sys, "argv", [
                str(FAMILY / app / "build-debug.py"), "windows", *arguments,
            ]))
            stack.enter_context(patch.object(helper, "require", side_effect=lambda name, _: name))
            if app == "centeral":
                # Model the separately locked legacy workspace without a real build.
                (self.fixture / "Cargo.lock").touch()
                stack.enter_context(patch.object(helper, "LEGACY_MANIFEST", self.fixture / "Cargo.toml"))
                stack.enter_context(patch.object(helper, "validate_source_checkout"))
                # Notice packaging is covered in test_distribution_notices.py.
                stack.enter_context(patch.object(helper, "package_windows_notices"))
            stack.enter_context(patch.object(helper.subprocess, "run", side_effect=command))
            stack.enter_context(patch("builtins.print"))
            helper.main()
        self.assertEqual(build_targets, [f"{expected_arch}-pc-windows-msvc"] * len(names))

    def test_windows_cli_defaults_to_native_machine_spelling(self):
        for app in APPS:
            for machine, expected in (
                ("ARM64", "aarch64"), ("arm64", "aarch64"),
                ("aarch64", "aarch64"), ("AMD64", "x86_64"),
            ):
                with self.subTest(app=app, machine=machine):
                    self.windows_cli_handoff(app, machine, [], expected)

    def test_windows_cli_explicit_arch_overrides_host(self):
        for app in APPS:
            for machine, selected in (("ARM64", "x86_64"), ("AMD64", "aarch64")):
                with self.subTest(app=app, machine=machine, selected=selected):
                    self.windows_cli_handoff(app, machine, ["--arch", selected], selected)

    def rustup_project_context(self, app, project_has_target):
        helper = self.helpers[app]
        target = "x86_64-pc-windows-msvc"
        caller = self.fixture / "different toolchain caller"
        caller.mkdir(exist_ok=True)
        calls = []

        def command(argv, **kwargs):
            effective_cwd = Path(kwargs.get("cwd", Path.cwd())).resolve()
            calls.append((argv, effective_cwd))
            if argv == ["rustup", "target", "list", "--installed"]:
                installed = project_has_target if effective_cwd == helper.ROOT else not project_has_target
                stdout = target + "\n" if installed else ""
            elif argv[:2] == ["cargo", "build"]:
                stdout = ""
            elif argv[:5] == ["cargo", "metadata", "--no-deps", "--format-version", "1"]:
                stdout = json.dumps({"target_directory": str(self.output)})
            else:
                self.fail(f"Unexpected external command: {argv}")
            return helper.subprocess.CompletedProcess(argv, 0, stdout=stdout)

        original_cwd = Path.cwd()
        try:
            os.chdir(caller)
            with ExitStack() as stack:
                stack.enter_context(patch.object(helper.platform, "system", return_value="Windows"))
                stack.enter_context(patch.object(helper.platform, "machine", return_value="AMD64"))
                stack.enter_context(patch.object(helper, "require", side_effect=lambda name, _: name))
                stack.enter_context(patch.object(helper.subprocess, "run", side_effect=command))
                stack.enter_context(patch("builtins.print"))
                if project_has_target:
                    helper.build_desktop("windows", "x86_64")
                else:
                    with self.assertRaises(SystemExit) as error:
                        helper.build_desktop("windows", "x86_64")
                    self.assertIn(target, str(error.exception))
                self.assertEqual(Path.cwd(), caller)
        finally:
            os.chdir(original_cwd)
        self.assertTrue(calls)
        self.assertTrue(all(cwd == helper.ROOT for _, cwd in calls))
        builds = [argv for argv, _ in calls if argv[:2] == ["cargo", "build"]]
        expected = (2 if app == "centeral" else 1) if project_has_target else 0
        self.assertEqual(len(builds), expected)

    def test_rustup_and_cargo_use_project_context_from_another_directory(self):
        for app in APPS:
            with self.subTest(app=app):
                self.rustup_project_context(app, project_has_target=True)

    def test_caller_target_cannot_hide_missing_project_target(self):
        for app in APPS:
            with self.subTest(app=app):
                self.rustup_project_context(app, project_has_target=False)


if __name__ == "__main__":
    unittest.main()
