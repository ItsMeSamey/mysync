#!/usr/bin/env python3
"""No-build regressions for SDK paths passed to the three Android helpers."""

from contextlib import ExitStack, contextmanager, redirect_stdout
import importlib.util
import io
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch


FAMILY = Path(__file__).resolve().parents[2]
APP_NAMES = ("centeral", "centeralssh", "centeralsync")


@contextmanager
def working_directory(path):
    previous = Path.cwd()
    try:
        os.chdir(path)
        yield
    finally:
        os.chdir(previous)


def load_helper(name):
    spec = importlib.util.spec_from_file_location(
        f"build_debug_{name}", FAMILY / name / "build-debug.py"
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class AndroidSdkPathTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.helpers = {name: load_helper(name) for name in APP_NAMES}

    def setUp(self):
        temporary_root = FAMILY / "centeral" / ".tmp"
        temporary_root.mkdir(exist_ok=True)
        temporary = tempfile.TemporaryDirectory(
            prefix="android-sdk-path-", dir=temporary_root
        )
        self.addCleanup(temporary.cleanup)
        self.fixture = Path(temporary.name)
        self.caller = self.fixture / "unrelated-caller"
        self.project = self.fixture / "project"
        self.sdk = self.caller / "sdk with spaces"
        self.other_sdk = self.caller / "other-sdk"
        self.home = self.fixture / "user"
        self.default_sdk = self.home / ".android" / "sdk"
        self.java = self.fixture / "jdk"
        for directory in (self.caller, self.project / "android", self.java):
            directory.mkdir(parents=True)
        for sdk in (self.sdk, self.other_sdk, self.default_sdk):
            for helper in self.helpers.values():
                platform = sdk / "platforms" / f"android-{helper.ANDROID_PLATFORM}"
                platform.mkdir(parents=True, exist_ok=True)
                (platform / "android.jar").touch()
                (sdk / "build-tools" / helper.ANDROID_BUILD_TOOLS).mkdir(
                    parents=True, exist_ok=True
                )
                if hasattr(helper, "ANDROID_NDK_VERSION"):
                    (sdk / "ndk" / helper.ANDROID_NDK_VERSION).mkdir(
                        parents=True, exist_ok=True
                    )
            (sdk / "licenses").mkdir()
            (sdk / "licenses" / "android-sdk-license").touch()

    def assert_build_handoff(self, helper, configured, expected_sdk):
        handoffs = []

        def fake_command(command, **kwargs):
            self.assertEqual(command, ["cargo", "ndk", "--version"])
            return subprocess.CompletedProcess(command, 0, "", "")

        def inspect_gradle(command, cwd, env):
            self.assertIn(":app:assembleDebug", command)
            self.assertEqual(cwd, self.project / "android")
            self.assertNotEqual(cwd, self.caller)
            with working_directory(cwd):
                for name in ("ANDROID_SDK_ROOT", "ANDROID_HOME"):
                    sdk = Path(env[name])
                    self.assertTrue(sdk.is_absolute(), (name, str(sdk)))
                    self.assertTrue(sdk.samefile(expected_sdk), name)
                if hasattr(helper, "ANDROID_NDK_VERSION"):
                    expected_ndk = expected_sdk / "ndk" / helper.ANDROID_NDK_VERSION
                    for name in ("ANDROID_NDK_ROOT", "ANDROID_NDK_HOME"):
                        ndk = Path(env[name])
                        self.assertTrue(ndk.is_absolute(), (name, str(ndk)))
                        self.assertTrue(ndk.samefile(expected_ndk), name)
            handoffs.append(command)

        environment = {"ANDROID_SDK_ROOT": "", "ANDROID_HOME": ""}
        environment.update(configured)
        with ExitStack() as stack:
            stack.enter_context(patch.dict(os.environ, environment))
            stack.enter_context(patch.object(Path, "home", return_value=self.home))
            stack.enter_context(patch.object(helper, "ROOT", self.project))
            stack.enter_context(patch.object(helper, "run", side_effect=inspect_gradle))
            stack.enter_context(patch.object(helper, "require", side_effect=lambda name, _: name))
            stack.enter_context(patch.object(helper, "ensure_rust_target"))
            stack.enter_context(patch.object(helper, "compatible_java_home", return_value=self.java))
            stack.enter_context(patch.object(helper, "java_major", return_value=21))
            command = stack.enter_context(patch.object(helper.subprocess, "run", side_effect=fake_command))
            for name in (
                "validate_android_manifest",
                "validate_android_debug_manifest",
                "validate_android_backup_rules",
                "validate_android_apk",
                "validate_android_debug_packaged_manifest",
            ):
                if hasattr(helper, name):
                    stack.enter_context(patch.object(helper, name))
            if hasattr(helper, "require_gradle"):
                stack.enter_context(patch.object(helper, "require_gradle", return_value="fixture-gradle"))
            stack.enter_context(redirect_stdout(io.StringIO()))
            with working_directory(self.caller):
                artifact = helper.build_android()
            self.assertEqual(command.call_count, 0 if helper.APP_NAME == "centeralsync" else 1)
        self.assertEqual(len(handoffs), 1)
        self.assertEqual(
            artifact,
            self.project / "android/app/build/outputs/apk/debug/app-debug.apk",
        )

    def test_relative_environment_survives_gradle_directory_change(self):
        for app, helper in self.helpers.items():
            for configured in (
                {"ANDROID_SDK_ROOT": self.sdk.name},
                {"ANDROID_HOME": self.sdk.name},
            ):
                with self.subTest(app=app, configured=configured):
                    self.assert_build_handoff(helper, configured, self.sdk)

    def test_absolute_environment_and_sdk_root_precedence(self):
        for app, helper in self.helpers.items():
            for configured in (
                {"ANDROID_SDK_ROOT": str(self.sdk)},
                {"ANDROID_HOME": str(self.sdk)},
                {"ANDROID_SDK_ROOT": str(self.sdk), "ANDROID_HOME": str(self.other_sdk)},
            ):
                with self.subTest(app=app, configured=configured):
                    self.assert_build_handoff(helper, configured, self.sdk)

    def test_missing_configured_sdk_keeps_default_fallback(self):
        for app, helper in self.helpers.items():
            with self.subTest(app=app):
                self.assert_build_handoff(
                    helper,
                    {"ANDROID_SDK_ROOT": "missing-sdk", "ANDROID_HOME": str(self.other_sdk)},
                    self.default_sdk,
                )

    def test_environment_home_expansion(self):
        expected = Path.home()
        with patch.dict(os.environ, {"ANDROID_SDK_ROOT": "~", "ANDROID_HOME": ""}):
            with working_directory(self.caller):
                for app, helper in self.helpers.items():
                    with self.subTest(app=app):
                        selected = helper.android_sdk()
                        self.assertTrue(selected.is_absolute())
                        self.assertTrue(selected.samefile(expected))


if __name__ == "__main__":
    unittest.main()
