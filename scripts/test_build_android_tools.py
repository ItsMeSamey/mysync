#!/usr/bin/env python3
"""No-build regressions for host-specific Android SDK and Gradle dispatch."""

from contextlib import ExitStack, redirect_stderr, redirect_stdout
import ast
import importlib.util
import io
import os
from pathlib import Path, PureWindowsPath
import shlex
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import zipfile


FAMILY = Path(__file__).resolve().parents[2]
APP_NAMES = ("centeral", "centeralssh", "centeralsync")
HOSTS = ("Windows", "Linux", "Darwin")
MANIFESTS = {
    "validate_android_packaged_manifest": """<manifest xmlns:android="http://schemas.android.com/apk/res/android" package="com.smallthingz.centeral">
<permission android:name="com.smallthingz.centeral.permission.USE_PROVIDER" android:protectionLevel="dangerous"/>
<application android:allowBackup="false" android:dataExtractionRules="@xml/data_extraction_rules" android:fullBackupContent="@xml/backup_rules">
<provider android:name="com.smallthingz.centeral.CenteralProvider" android:permission="com.smallthingz.centeral.permission.USE_PROVIDER"/>
</application></manifest>""",
    "validate_android_debug_packaged_manifest": """<manifest xmlns:android="http://schemas.android.com/apk/res/android">
<application>
<activity android:name="com.smallthingz.centeral.DebugCommandActivity" android:exported="true" android:permission="android.permission.DUMP"/>
<activity android:name="com.smallthingz.centeral.QrScannerActivity" android:exported="false"/>
</application></manifest>""",
}


def load_helper(name):
    spec = importlib.util.spec_from_file_location(
        f"build_tools_{name}", FAMILY / name / "build-debug.py"
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def run_cli_boundary(helper):
    """Execute the script's actual entry guard with its controlled main function."""
    source = Path(helper.__file__)
    entrypoint = ast.parse(source.read_text(encoding="utf-8")).body[-1]
    namespace = dict(vars(helper), __name__="__main__")
    exec(compile(ast.Module(body=[entrypoint], type_ignores=[]), str(source), "exec"), namespace)


class AndroidToolLauncherTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.helpers = {name: load_helper(name) for name in APP_NAMES}

    def setUp(self):
        temporary_root = FAMILY / "centeral" / ".tmp"
        temporary_root.mkdir(exist_ok=True)
        temporary = tempfile.TemporaryDirectory(
            prefix="android-tool-launcher-", dir=temporary_root
        )
        self.addCleanup(temporary.cleanup)
        self.fixture = Path(temporary.name)
        self.sdk = self.fixture / "SDK with spaces and 'quote'"
        self.artifact = self.fixture / "APK with spaces.apk"
        self.env = {"JAVA_HOME": "selected-jdk"}

    def launcher(self, name, host, location="cmdline-tools/latest/bin"):
        suffix = ".bat" if host == "Windows" else ""
        path = self.sdk / location / (name + suffix)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.touch()
        self.addCleanup(path.unlink, missing_ok=True)
        return path

    def test_gradle_java_compatibility(self):
        helper = self.helpers["centeral"]
        preferred = self.fixture / "preferred"
        fallback = self.fixture / "fallback"
        for home in (preferred, fallback):
            (home / "bin").mkdir(parents=True)
            (home / "bin/java").touch()
        launcher = str(self.fixture / "gradle")
        for major, version, expected in (
            (26, (9, 7, 1), preferred), (27, (9, 7, 1), fallback),
            (27, None, fallback), (27, (9, 8, 0), preferred),
            (27, (9, 8, 2), preferred), (28, (9, 8, 2), fallback),
        ):
            with self.subTest(major=major, version=version), ExitStack() as stack:
                stack.enter_context(patch.dict(os.environ, {
                    "CENTERAL_BUILD_JAVA_HOME": str(preferred), "JAVA_HOME": str(fallback),
                }, clear=True))
                stack.enter_context(patch.object(helper.platform, "system", return_value="Linux"))
                stack.enter_context(patch.object(Path, "glob", return_value=[]))
                stack.enter_context(patch.object(helper.shutil, "which", return_value=None))
                stack.enter_context(patch.object(helper, "java_major", side_effect=lambda path: major if path.parent.parent == preferred else 21))
                probe = stack.enter_context(patch.object(helper, "gradle_version", return_value=version))
                self.assertEqual(helper.compatible_java_home(launcher), expected)
                if major == 27:
                    probe.assert_called_once()
                    actual_launcher, env = probe.call_args.args
                    self.assertEqual(actual_launcher, launcher)
                    self.assertEqual(env["JAVA_HOME"], str(preferred))
                    self.assertEqual(env["PATH"].split(os.pathsep)[0], str(preferred / "bin"))
                else:
                    probe.assert_not_called()

    def exercise_android_build(self, app, host, arch=None, expected_abi=None, apk_entry=None):
        """Exercise real build/run/ABI validation with only external tools controlled."""
        helper = self.helpers[app]
        project = self.fixture / f"project with spaces {app} {host} {arch}"
        android = project / "android"
        android.mkdir(parents=True, exist_ok=True)
        caller = self.fixture / "unrelated caller"
        caller.mkdir(exist_ok=True)
        java = self.fixture / "selected JDK"
        artifact = android / "app/build/outputs/apk/debug/app-debug.apk"
        artifact.parent.mkdir(parents=True, exist_ok=True)
        artifact.write_bytes(b"stale artifact")
        windows_wrapper = android / "gradlew.bat"
        windows_wrapper.touch()
        (android / "gradlew").touch()
        # A bare launcher must not accidentally select one in the caller directory.
        (caller / "gradlew.bat").touch()
        expected_command = [
            str(windows_wrapper) if host == "Windows" else "./gradlew",
            ":app:assembleDebug", "--no-daemon",
        ]
        environment = {"PATH": "caller-bin", "UNRELATED_SETTING": "preserved"}
        expected_env = dict(
            environment,
            ANDROID_HOME=str(self.sdk), ANDROID_SDK_ROOT=str(self.sdk),
            JAVA_HOME=str(java), PATH=str(java / "bin") + os.pathsep + "caller-bin",
        )
        if app == "centeralssh":
            expected_command.append(f"-PcenteralAndroidAbi={expected_abi}")
            ndk = str(self.sdk / "ndk" / helper.ANDROID_NDK_VERSION)
            expected_env.update(ANDROID_NDK_HOME=ndk, ANDROID_NDK_ROOT=ndk)
        else:
            self.assertFalse(helper.HAS_ANDROID_RUST)

        def fake_process(command, **kwargs):
            self.assertEqual(Path.cwd(), caller)
            if command == ["cargo", "ndk", "--version"]:
                self.assertEqual(app, "centeralssh")
                self.assertEqual(kwargs, {"capture_output": True, "text": True})
                return subprocess.CompletedProcess(command, 0, "fixture cargo-ndk", "")
            self.assertEqual(command, expected_command)
            self.assertEqual(kwargs, {"cwd": android, "check": True, "env": expected_env})
            if app == "centeralssh":
                self.assertFalse(artifact.exists(), "stale APK must be removed before Gradle")
            with zipfile.ZipFile(artifact, "w") as apk:
                entry = apk_entry or (
                    f"lib/{expected_abi}/libcenteralssh_host_jni.so"
                    if app == "centeralssh" else "AndroidManifest.xml"
                )
                apk.writestr(entry, b"controlled fixture")
            return subprocess.CompletedProcess(command, 0)

        previous = Path.cwd()
        try:
            os.chdir(caller)
            with ExitStack() as stack:
                stack.enter_context(patch.dict(os.environ, environment, clear=True))
                stack.enter_context(patch.object(helper, "ROOT", project))
                if arch is not None:
                    stack.enter_context(patch.object(helper, "BUILD_ARCH", arch))
                stack.enter_context(patch.object(helper.platform, "system", return_value=host))
                stack.enter_context(patch.object(helper, "android_sdk", return_value=self.sdk))
                packages = stack.enter_context(patch.object(helper, "validate_android_packages"))
                stack.enter_context(patch.object(helper, "compatible_java_home", return_value=java))
                require = stack.enter_context(patch.object(helper, "require", return_value="cargo"))
                targets = stack.enter_context(patch.object(helper, "ensure_rust_target"))
                java_version = stack.enter_context(patch.object(helper, "java_major", return_value=21))
                command = stack.enter_context(patch.object(helper.subprocess, "run", side_effect=fake_process))
                stack.enter_context(redirect_stdout(io.StringIO()))
                result = helper.build_android()
                packages.assert_called_once_with(self.sdk)
                java_version.assert_called_once_with(java / "bin" / ("java.exe" if host == "Windows" else "java"))
                if app == "centeralssh":
                    require.assert_called_once_with("cargo", "Install Rust from https://rustup.rs")
                    targets.assert_called_once_with(f"{arch}-linux-android")
                    self.assertEqual(command.call_count, 2)
                else:
                    require.assert_not_called()
                    targets.assert_not_called()
                    command.assert_called_once()
        finally:
            os.chdir(previous)
        self.assertEqual(result, artifact)
        self.assertTrue(result.is_file())
        return result

    def test_android_wrapper_dispatch_from_unrelated_cwd(self):
        # Host simulation verifies argv construction, not native Windows execution.
        for host in HOSTS:
            for app, arch, abi in (
                ("centeralssh", "aarch64", "arm64-v8a"),
                ("centeralssh", "x86_64", "x86_64"),
                ("centeralsync", None, None),
            ):
                with self.subTest(app=app, host=host, arch=arch):
                    self.exercise_android_build(app, host, arch, abi)

    def test_ssh_android_build_keeps_real_artifact_validation(self):
        for arch, abi, other_abi in (
            ("aarch64", "arm64-v8a", "x86_64"),
            ("x86_64", "x86_64", "arm64-v8a"),
        ):
            for entry, message in (
                (f"lib/{other_abi}/libcenteralssh_host_jni.so", "Android APK ABI mismatch"),
                (f"lib/{abi}/libunrelated.so", f"Android APK is missing lib/{abi}/libcenteralssh_host_jni.so"),
            ):
                with self.subTest(arch=arch, entry=entry):
                    with self.assertRaises(SystemExit) as error:
                        self.exercise_android_build("centeralssh", "Windows", arch, abi, entry)
                    self.assertIn(message, str(error.exception))

    def test_manifest_dispatch_uses_host_launcher_and_preserves_arguments(self):
        helper = self.helpers["centeral"]
        for host in HOSTS:
            launcher = self.launcher("apkanalyzer", host)
            for name, manifest in MANIFESTS.items():
                with self.subTest(host=host, validator=name):
                    with patch.object(helper.platform, "system", return_value=host), patch.object(
                        helper.subprocess, "run",
                        return_value=subprocess.CompletedProcess([], 0, manifest, ""),
                    ) as command:
                        getattr(helper, name)(self.artifact, self.sdk, self.env)
                    command.assert_called_once_with(
                        [str(launcher), "manifest", "print", str(self.artifact)],
                        check=True, capture_output=True, text=True, env=self.env,
                    )
            launcher.unlink()

    def write_source_manifest(self, declaration, reference):
        project = self.fixture / "source project"
        manifest = project / "android/app/src/main/AndroidManifest.xml"
        manifest.parent.mkdir(parents=True, exist_ok=True)
        permission = self.helpers["centeral"].ANDROID_PROVIDER_PERMISSION
        source = MANIFESTS["validate_android_packaged_manifest"].replace(
            "com.smallthingz.centeral.CenteralProvider", ".CenteralProvider"
        )
        # Source XML need not carry the applicationId injected into the packaged manifest.
        source = source.replace(' package="com.smallthingz.centeral"', "")
        for attribute, value in (("name", declaration), ("permission", reference)):
            source = source.replace(
                f'android:{attribute}="{permission}"',
                "" if value is None else f'android:{attribute}="{value}"',
            )
        manifest.write_text(source, encoding="utf-8")
        return project

    def test_current_source_manifest_accepts_application_id_placeholder(self):
        helper = self.helpers["centeral"]
        with patch.object(helper.subprocess, "run") as command:
            helper.validate_android_manifest()
        command.assert_not_called()

    def test_source_manifest_resolves_supported_permission_forms(self):
        helper = self.helpers["centeral"]
        forms = (helper.ANDROID_PROVIDER_PERMISSION, "${applicationId}.permission.USE_PROVIDER")
        for declaration in forms:
            for reference in forms:
                with self.subTest(declaration=declaration, reference=reference):
                    project = self.write_source_manifest(declaration, reference)
                    with patch.object(helper, "ROOT", project):
                        helper.validate_android_manifest()

    def test_source_manifest_rejects_wrong_or_malformed_permissions(self):
        helper = self.helpers["centeral"]
        valid = "${applicationId}.permission.USE_PROVIDER"
        invalid = (
            None, "", "com.other.permission.USE_PROVIDER",
            "${packageName}.permission.USE_PROVIDER",
            "${applicationId.permission.USE_PROVIDER",
            "${applicationId}.permission.OTHER",
        )
        for bad in invalid:
            for declaration, reference in ((bad, valid), (valid, bad)):
                with self.subTest(declaration=declaration, reference=reference):
                    project = self.write_source_manifest(declaration, reference)
                    with patch.object(helper, "ROOT", project), self.assertRaises(SystemExit):
                        helper.validate_android_manifest()

    def test_source_manifest_keeps_dangerous_permission_and_backup_requirements(self):
        helper = self.helpers["centeral"]
        valid = "${applicationId}.permission.USE_PROVIDER"
        for old, new in (
            ('android:protectionLevel="dangerous"', 'android:protectionLevel="normal"'),
            ('android:allowBackup="false"', 'android:allowBackup="true"'),
            ('android:dataExtractionRules="@xml/data_extraction_rules"', ''),
            ('android:fullBackupContent="@xml/backup_rules"', ''),
        ):
            with self.subTest(change=new):
                project = self.write_source_manifest(valid, valid)
                manifest = project / "android/app/src/main/AndroidManifest.xml"
                manifest.write_text(manifest.read_text(encoding="utf-8").replace(old, new), encoding="utf-8")
                with patch.object(helper, "ROOT", project), self.assertRaises(SystemExit):
                    helper.validate_android_manifest()

    def test_release_manifest_requires_main_package(self):
        helper = self.helpers["centeral"]
        self.launcher("apkanalyzer", "Linux")
        valid = MANIFESTS["validate_android_packaged_manifest"]
        for package in (None, "com.example.other", "com.smallthingz.centeral.qa",
                        "com.smallthingz.centeral.layoutfixture"):
            with self.subTest(package=package):
                manifest = valid.replace(
                    ' package="com.smallthingz.centeral"',
                    "" if package is None else f' package="{package}"',
                )
                with patch.object(helper.platform, "system", return_value="Linux"), patch.object(
                    helper.subprocess, "run",
                    return_value=subprocess.CompletedProcess([], 0, manifest, ""),
                ), self.assertRaisesRegex(SystemExit, "release APK manifest package must be"):
                    helper.validate_android_packaged_manifest(self.artifact, self.sdk, self.env)

    def test_packaged_manifest_requires_concrete_provider_permission(self):
        helper = self.helpers["centeral"]
        self.launcher("apkanalyzer", "Windows")
        permission = helper.ANDROID_PROVIDER_PERMISSION
        for attribute in ("name", "permission"):
            for value in ("${applicationId}.permission.USE_PROVIDER", "com.other.permission.USE_PROVIDER"):
                with self.subTest(attribute=attribute, value=value):
                    manifest = MANIFESTS["validate_android_packaged_manifest"].replace(
                        f'android:{attribute}="{permission}"', f'android:{attribute}="{value}"'
                    )
                    with patch.object(helper.platform, "system", return_value="Windows"), patch.object(
                        helper.subprocess, "run",
                        return_value=subprocess.CompletedProcess([], 0, manifest, ""),
                    ), self.assertRaises(SystemExit):
                        helper.validate_android_packaged_manifest(self.artifact, self.sdk, self.env)

    def test_missing_host_launcher_fails_before_subprocess(self):
        helper = self.helpers["centeral"]
        for host in HOSTS:
            wrong_host = "Linux" if host == "Windows" else "Windows"
            launcher = self.launcher("apkanalyzer", wrong_host)
            expected = self.sdk / "cmdline-tools/latest/bin" / (
                "apkanalyzer.bat" if host == "Windows" else "apkanalyzer"
            )
            for name in MANIFESTS:
                with self.subTest(host=host, validator=name):
                    with patch.object(helper.platform, "system", return_value=host), patch.object(
                        helper.subprocess, "run"
                    ) as command, self.assertRaises(SystemExit) as error:
                        getattr(helper, name)(self.artifact, self.sdk, self.env)
                    self.assertIn(str(expected), str(error.exception))
                    command.assert_not_called()
            launcher.unlink()

    def test_manifest_tool_failure_propagates(self):
        helper = self.helpers["centeral"]
        self.launcher("apkanalyzer", "Windows")
        for name in MANIFESTS:
            with self.subTest(validator=name):
                failure = subprocess.CalledProcessError(17, ["apkanalyzer.bat"])
                with patch.object(helper.platform, "system", return_value="Windows"), patch.object(
                    helper.subprocess, "run", side_effect=failure
                ), self.assertRaises(subprocess.CalledProcessError) as error:
                    getattr(helper, name)(self.artifact, self.sdk, self.env)
                self.assertIs(error.exception, failure)

    def test_manifest_rejection_is_preserved_after_tool_success(self):
        helper = self.helpers["centeral"]
        self.launcher("apkanalyzer", "Windows")
        bad_manifests = {
            "validate_android_packaged_manifest": MANIFESTS[
                "validate_android_packaged_manifest"
            ].replace('android:allowBackup="false"', 'android:allowBackup="true"'),
            "validate_android_debug_packaged_manifest": MANIFESTS[
                "validate_android_debug_packaged_manifest"
            ].replace("android.permission.DUMP", "wrong.permission"),
        }
        for name, manifest in bad_manifests.items():
            with self.subTest(validator=name):
                with patch.object(helper.platform, "system", return_value="Windows"), patch.object(
                    helper.subprocess, "run",
                    return_value=subprocess.CompletedProcess([], 0, manifest, ""),
                ) as command, self.assertRaises(SystemExit):
                    getattr(helper, name)(self.artifact, self.sdk, self.env)
                command.assert_called_once()

    def test_sdk_repair_instructions_select_available_host_launcher(self):
        for app, helper in self.helpers.items():
            for host in HOSTS:
                for location in ("cmdline-tools/latest/bin", "tools/bin"):
                    launcher = self.launcher("sdkmanager", host, location)
                    with self.subTest(app=app, host=host, location=location):
                        with patch.object(helper.platform, "system", return_value=host), patch.object(
                            helper.subprocess, "run"
                        ) as command, self.assertRaises(SystemExit) as error:
                            helper.validate_android_packages(self.sdk)
                        message = str(error.exception)
                        heading = "run in Command Prompt:\n" if host == "Windows" else "run:\n"
                        self.assertIn("; " + heading, message)
                        commands = [
                            line.strip() for line in message.split(heading, 1)[1].splitlines()
                        ]
                        packages = [
                            f"platforms;android-{helper.ANDROID_PLATFORM}",
                            f"build-tools;{helper.ANDROID_BUILD_TOOLS}",
                        ]
                        if hasattr(helper, "ANDROID_NDK_VERSION"):
                            packages.append(f"ndk;{helper.ANDROID_NDK_VERSION}")
                        if host == "Windows":
                            self.assertEqual(commands, [
                                f'"{launcher}" ' + " ".join(packages),
                                f'"{launcher}" --licenses',
                            ])
                        else:
                            self.assertEqual(
                                [shlex.split(command) for command in commands],
                                [[str(launcher), *packages], [str(launcher), "--licenses"]],
                            )
                        command.assert_not_called()
                    launcher.unlink()

    def test_sdk_repair_instructions_keep_path_fallback(self):
        for app, helper in self.helpers.items():
            for host in HOSTS:
                with self.subTest(app=app, host=host):
                    with patch.object(helper.platform, "system", return_value=host), self.assertRaises(
                        SystemExit
                    ) as error:
                        helper.validate_android_packages(self.sdk)
                    command = '"sdkmanager.bat"' if host == "Windows" else "sdkmanager"
                    heading = "run in Command Prompt:\n" if host == "Windows" else "run:\n"
                    self.assertIn("; " + heading, str(error.exception))
                    self.assertIn(f"\n  {command} --licenses", str(error.exception))

    def test_windows_sdk_guidance_quotes_ampersand_without_spaces(self):
        sdk = PureWindowsPath("C:/Users/Sam&Lee/AppData/Local/Android/Sdk")
        for app, helper in self.helpers.items():
            for location in ("cmdline-tools/latest/bin", "tools/bin"):
                launcher = sdk / location / "sdkmanager.bat"
                with self.subTest(app=app, location=location):
                    with patch.object(helper.platform, "system", return_value="Windows"), patch.object(
                        PureWindowsPath, "is_file", lambda path: path == launcher, create=True
                    ), patch.object(
                        PureWindowsPath, "is_dir", return_value=False, create=True
                    ), self.assertRaises(SystemExit) as error:
                        helper.validate_android_packages(sdk)
                    commands = [
                        line.strip() for line in str(error.exception).split(
                            "run in Command Prompt:\n", 1
                        )[1].splitlines()
                    ]
                    packages = [
                        f"platforms;android-{helper.ANDROID_PLATFORM}",
                        f"build-tools;{helper.ANDROID_BUILD_TOOLS}",
                    ]
                    if hasattr(helper, "ANDROID_NDK_VERSION"):
                        packages.append(f"ndk;{helper.ANDROID_NDK_VERSION}")
                    self.assertEqual(commands, [
                        f'"{launcher}" ' + " ".join(packages),
                        f'"{launcher}" --licenses',
                    ])
    def test_cli_reports_captured_manifest_failure_and_preserves_status(self):
        helper = self.helpers["centeral"]
        launcher = self.launcher("apkanalyzer", "Windows")
        cases = (
            ("ANALYZER STDERR", "ANALYZER STDOUT", "ANALYZER STDERR"),
            ("", "ANALYZER STDOUT", "ANALYZER STDOUT"),
            (" \n", "ANALYZER STDOUT", "ANALYZER STDOUT"),
            ("", "", ""),
        )
        for validator in MANIFESTS:
            for tool_stderr, tool_stdout, expected in cases:
                with self.subTest(validator=validator, stderr=tool_stderr, stdout=tool_stdout):
                    output, errors = io.StringIO(), io.StringIO()
                    command = [str(launcher), "manifest", "print", str(self.artifact)]
                    failure = subprocess.CalledProcessError(
                        17, command, output=tool_stdout, stderr=tool_stderr
                    )
                    with patch.object(helper.platform, "system", return_value="Windows"), patch.object(
                        helper, "main",
                        side_effect=lambda: getattr(helper, validator)(
                            self.artifact, self.sdk, self.env
                        ),
                    ), patch.object(helper.subprocess, "run", side_effect=failure) as runner, redirect_stdout(
                        output
                    ), redirect_stderr(errors), self.assertRaises(SystemExit) as error:
                        run_cli_boundary(helper)
                    self.assertEqual(error.exception.code, 17)
                    self.assertEqual(output.getvalue(), "")
                    self.assertIn(str(launcher), errors.getvalue())
                    self.assertIn(str(self.artifact), errors.getvalue())
                    self.assertIn("manifest", errors.getvalue())
                    self.assertIn("17", errors.getvalue())
                    if expected:
                        self.assertEqual(errors.getvalue().count(expected), 1)
                    if expected == "ANALYZER STDERR":
                        self.assertNotIn("ANALYZER STDOUT", errors.getvalue())
                    runner.assert_called_once_with(
                        command, check=True, capture_output=True, text=True, env=self.env
                    )

    def test_cli_reports_captured_preflight_failure_and_preserves_status(self):
        cases = (
            ("RUSTUP STDERR", "RUSTUP STDOUT", "RUSTUP STDERR"),
            ("", "RUSTUP STDOUT", "RUSTUP STDOUT"),
            (" \n", "RUSTUP STDOUT", "RUSTUP STDOUT"),
            (None, "RUSTUP STDOUT", "RUSTUP STDOUT"),
            ("RUSTUP STDERR", None, "RUSTUP STDERR"),
            ("", "", ""),
        )
        command = ["rustup", "target", "list", "--installed"]
        for app, helper in self.helpers.items():
            for tool_stderr, tool_stdout, expected in cases:
                with self.subTest(app=app, stderr=tool_stderr, stdout=tool_stdout):
                    output, errors = io.StringIO(), io.StringIO()
                    failure = subprocess.CalledProcessError(
                        23, command, output=tool_stdout, stderr=tool_stderr
                    )
                    with patch.object(helper, "main", side_effect=lambda: helper.ensure_rust_target(
                        "aarch64-linux-android"
                    )), patch.object(helper, "require", side_effect=lambda name, _: name), patch.object(
                        helper.subprocess, "run", side_effect=failure
                    ) as runner, redirect_stdout(output), redirect_stderr(errors), self.assertRaises(SystemExit) as error:
                        run_cli_boundary(helper)
                    self.assertEqual(error.exception.code, 23)
                    self.assertEqual(output.getvalue(), "")
                    self.assertIn(str(command), errors.getvalue())
                    self.assertIn("23", errors.getvalue())
                    if expected:
                        self.assertEqual(errors.getvalue().count(expected), 1)
                    if expected == "RUSTUP STDERR":
                        self.assertNotIn("RUSTUP STDOUT", errors.getvalue())
                    runner.assert_called_once_with(
                        command, cwd=helper.ROOT, check=True, capture_output=True, text=True,
                    )

    def test_cli_does_not_repeat_streaming_build_failure(self):
        def build_failure(command, **kwargs):
            self.assertNotIn("capture_output", kwargs)
            print("STREAMED COMPILER ERROR", file=sys.stderr)
            raise subprocess.CalledProcessError(19, command)

        for app, helper in self.helpers.items():
            with self.subTest(app=app):
                output, errors = io.StringIO(), io.StringIO()
                with patch.object(helper, "main", side_effect=lambda: helper.run(["cargo", "build"])), patch.object(
                    helper.subprocess, "run", side_effect=build_failure
                ), redirect_stdout(output), redirect_stderr(errors), self.assertRaises(SystemExit) as error:
                    run_cli_boundary(helper)
                self.assertEqual(error.exception.code, 19)
                self.assertEqual(errors.getvalue(), "STREAMED COMPILER ERROR\n")
                self.assertEqual(output.getvalue(), "+ cargo build\n")


class LocalPropertiesSdkTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.helpers = {name: load_helper(name) for name in APP_NAMES}

    def setUp(self):
        temporary_root = FAMILY / "centeral" / ".tmp"
        temporary_root.mkdir(exist_ok=True)
        temporary = tempfile.TemporaryDirectory(
            prefix="android-sdk-properties-", dir=temporary_root
        )
        self.addCleanup(temporary.cleanup)
        self.fixture = Path(temporary.name)
        self.project = self.fixture / "project"
        self.android = self.project / "android"
        self.caller = self.fixture / "unrelated caller"
        self.home = self.fixture / "user"
        self.local_sdk = self.android / "local SDK"
        self.parent_sdk = self.project / "parent SDK"
        self.absolute_sdk = self.fixture / "absolute SDK"
        self.root_sdk = self.caller / "root SDK"
        self.home_sdk = self.caller / "home SDK"
        self.default_sdk = self.home / ".android/sdk"
        self.android.mkdir(parents=True)
        self.caller.mkdir()
        for sdk in (
            self.local_sdk, self.parent_sdk, self.absolute_sdk,
            self.root_sdk, self.home_sdk, self.default_sdk,
        ):
            self.populate_sdk(sdk)

    def populate_sdk(self, sdk):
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
        (sdk / "licenses").mkdir(exist_ok=True)
        (sdk / "licenses/android-sdk-license").touch()

    def write_property(self, value):
        escaped = value.replace("\\", "\\\\").replace(":", "\\:")
        (self.android / "local.properties").write_text(
            f"sdk.dir={escaped}\n", encoding="utf-8"
        )

    def assert_build_handoff(self, helper, expected_sdk, configured=None, use_default=False):
        environment = {"ANDROID_SDK_ROOT": "", "ANDROID_HOME": ""}
        environment.update(configured or {})
        handoffs = []
        java = self.fixture / "selected JDK"

        def fake_process(command, **kwargs):
            self.assertEqual(Path.cwd(), self.caller)
            if command == ["cargo", "ndk", "--version"]:
                self.assertIn(helper.APP_NAME, ("centeral", "centeralssh"))
                return subprocess.CompletedProcess(command, 0, "", "")
            self.assertIn(":app:assembleDebug", command)
            self.assertEqual(kwargs["cwd"], self.android)
            self.assertTrue(kwargs["check"])
            try:
                os.chdir(kwargs["cwd"])
                for name in ("ANDROID_SDK_ROOT", "ANDROID_HOME"):
                    sdk = Path(kwargs["env"][name])
                    self.assertTrue(sdk.is_absolute(), (name, str(sdk)))
                    self.assertTrue(sdk.samefile(expected_sdk), (name, str(sdk)))
                if hasattr(helper, "ANDROID_NDK_VERSION"):
                    expected_ndk = expected_sdk / "ndk" / helper.ANDROID_NDK_VERSION
                    for name in ("ANDROID_NDK_ROOT", "ANDROID_NDK_HOME"):
                        ndk = Path(kwargs["env"][name])
                        self.assertTrue(ndk.is_absolute(), (name, str(ndk)))
                        self.assertTrue(ndk.samefile(expected_ndk), (name, str(ndk)))
            finally:
                os.chdir(self.caller)
            handoffs.append(command)
            return subprocess.CompletedProcess(command, 0)

        previous = Path.cwd()
        try:
            os.chdir(self.caller)
            with ExitStack() as stack:
                stack.enter_context(patch.dict(os.environ, environment))
                stack.enter_context(patch.object(helper, "ROOT", self.project))
                stack.enter_context(patch.object(
                    Path, "home",
                    return_value=self.home if use_default else self.fixture / "no default",
                ))
                stack.enter_context(patch.object(helper, "require", side_effect=lambda name, _: name))
                stack.enter_context(patch.object(helper, "ensure_rust_target"))
                stack.enter_context(patch.object(helper, "compatible_java_home", return_value=java))
                stack.enter_context(patch.object(helper, "java_major", return_value=21))
                runner = stack.enter_context(patch.object(
                    helper.subprocess, "run", side_effect=fake_process
                ))
                for name in (
                    "validate_android_manifest", "validate_android_debug_manifest",
                    "validate_android_backup_rules", "validate_android_apk",
                    "validate_android_debug_packaged_manifest",
                ):
                    if hasattr(helper, name):
                        stack.enter_context(patch.object(helper, name))
                if hasattr(helper, "require_gradle"):
                    stack.enter_context(patch.object(helper, "require_gradle", return_value="fixture-gradle"))
                stack.enter_context(redirect_stdout(io.StringIO()))
                artifact = helper.build_android()
                self.assertEqual(runner.call_count, 1 if helper.APP_NAME == "centeralsync" else 2)
        finally:
            os.chdir(previous)
        self.assertEqual(len(handoffs), 1)
        self.assertEqual(artifact, self.android / "app/build/outputs/apk/debug/app-debug.apk")

    def test_relative_properties_are_anchored_to_android_project(self):
        for value, expected in (("local SDK", self.local_sdk), ("../parent SDK", self.parent_sdk)):
            # Both locations exist: accepting the caller's relative path is still wrong.
            self.populate_sdk((self.caller / value).resolve())
            self.write_property(value)
            for app, helper in self.helpers.items():
                with self.subTest(app=app, value=value):
                    self.assert_build_handoff(helper, expected)

    def test_absolute_properties_survive_gradle_directory_change(self):
        self.write_property(str(self.absolute_sdk))
        for app, helper in self.helpers.items():
            with self.subTest(app=app):
                self.assert_build_handoff(helper, self.absolute_sdk)

    @unittest.skipIf(os.name == "nt", "colon and literal backslash names require a POSIX filesystem")
    def test_existing_property_escapes_survive_path_resolution(self):
        sdk = self.android / "SDK:with\\literal slash"
        self.populate_sdk(sdk)
        for value in (sdk.name, str(sdk)):
            self.write_property(value)
            for app, helper in self.helpers.items():
                with self.subTest(app=app, value=value):
                    self.assert_build_handoff(helper, sdk)

    def test_local_properties_precede_valid_environment_and_default_sdks(self):
        configured = {
            "ANDROID_SDK_ROOT": str(self.root_sdk),
            "ANDROID_HOME": str(self.home_sdk),
        }
        for value in ("local SDK", str(self.local_sdk)):
            self.write_property(value)
            for app, helper in self.helpers.items():
                with self.subTest(app=app, value=value):
                    self.assert_build_handoff(helper, self.local_sdk, configured, use_default=True)

    def test_missing_local_sdk_keeps_environment_then_default_fallback(self):
        for value in ("missing local SDK", "", " \t "):
            self.write_property(value)
            for configured, expected in (
                ({"ANDROID_SDK_ROOT": str(self.root_sdk), "ANDROID_HOME": str(self.home_sdk)}, self.root_sdk),
                ({"ANDROID_HOME": str(self.home_sdk)}, self.home_sdk),
                ({}, self.default_sdk),
            ):
                for app, helper in self.helpers.items():
                    with self.subTest(app=app, value=value, configured=configured):
                        self.assert_build_handoff(helper, expected, configured, use_default=True)


class AndroidBackupRuleTests(unittest.TestCase):
    PRIVATE_DOMAINS = (
        "root", "file", "database", "sharedpref", "external",
        "device_root", "device_file", "device_database", "device_sharedpref",
    )

    @classmethod
    def setUpClass(cls):
        cls.helper = load_helper("centeral")
        resource_dir = cls.helper.ROOT / "android/app/src/main/res/xml"
        cls.source_rules = {
            name: (resource_dir / name).read_bytes()
            for name in ("data_extraction_rules.xml", "backup_rules.xml")
        }

    def setUp(self):
        temporary_root = FAMILY / "centeral" / ".tmp"
        temporary_root.mkdir(exist_ok=True)
        temporary = tempfile.TemporaryDirectory(prefix="backup-rules-", dir=temporary_root)
        self.addCleanup(temporary.cleanup)
        self.project = Path(temporary.name)
        self.resource_dir = self.project / "android/app/src/main/res/xml"
        self.resource_dir.mkdir(parents=True)
        self.write_rules()

    def write_rules(self):
        for name, body in self.source_rules.items():
            (self.resource_dir / name).write_bytes(body)

    def validate_fixture(self):
        with patch.object(self.helper, "ROOT", self.project):
            self.helper.validate_android_backup_rules()

    def test_current_backup_resources_exclude_all_private_domains(self):
        self.assertEqual(set(self.PRIVATE_DOMAINS), self.helper.ANDROID_BACKUP_DOMAINS)
        self.helper.validate_android_backup_rules()

    def test_backup_rules_reject_unrecognized_document_roots(self):
        for name, expected in (
            ("data_extraction_rules.xml", "data-extraction-rules"),
            ("backup_rules.xml", "full-backup-content"),
        ):
            for tag in ("backup-rules", "{urn:wrong-backup-format}" + expected):
                with self.subTest(resource=name, root=tag):
                    self.write_rules()
                    path = self.resource_dir / name
                    document = self.helper.ET.parse(path)
                    document.getroot().tag = tag
                    document.write(path, encoding="utf-8", xml_declaration=True)
                    with self.assertRaisesRegex(SystemExit, "must use <" + expected + ">"):
                        self.validate_fixture()

    def test_backup_rules_require_all_private_domains_at_root(self):
        for name, section, diagnostic in (
            ("data_extraction_rules.xml", "cloud-backup", "Android cloud-backup"),
            ("data_extraction_rules.xml", "device-transfer", "Android device-transfer"),
            ("backup_rules.xml", None, "Android legacy backup rules"),
        ):
            for domain in self.PRIVATE_DOMAINS:
                for mutation in ("remove", "narrow"):
                    with self.subTest(resource=name, section=section, domain=domain, change=mutation):
                        self.write_rules()
                        path = self.resource_dir / name
                        document = self.helper.ET.parse(path)
                        root = document.getroot()
                        parent = root if section is None else root.find(section)
                        self.assertIsNotNone(parent)
                        rule = next(node for node in parent.findall("exclude")
                                    if node.get("domain") == domain and node.get("path") == ".")
                        if mutation == "remove":
                            parent.remove(rule)
                        else:
                            rule.set("path", "only-this-subdirectory")
                        document.write(path, encoding="utf-8", xml_declaration=True)
                        with self.assertRaisesRegex(SystemExit, diagnostic + ".*missing: " + domain):
                            self.validate_fixture()

    def test_backup_rules_require_both_transfer_sections(self):
        for section in ("cloud-backup", "device-transfer"):
            with self.subTest(section=section):
                self.write_rules()
                path = self.resource_dir / "data_extraction_rules.xml"
                document = self.helper.ET.parse(path)
                root = document.getroot()
                node = root.find(section)
                self.assertIsNotNone(node)
                root.remove(node)
                document.write(path, encoding="utf-8", xml_declaration=True)
                with self.assertRaisesRegex(SystemExit, "missing " + section):
                    self.validate_fixture()

    def test_build_preflight_checks_backup_rules_before_sdk_access(self):
        for relative in ("android/app/src/main/AndroidManifest.xml",
                         "android/app/src/debug/AndroidManifest.xml"):
            destination = self.project / relative
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.write_bytes((self.helper.ROOT / relative).read_bytes())

        boundary = RuntimeError("synthetic SDK boundary; no SDK access")
        with patch.object(self.helper, "ROOT", self.project), patch.object(
            self.helper, "android_sdk", side_effect=boundary
        ) as sdk, patch.object(
            self.helper.subprocess, "run", side_effect=AssertionError("external tool invoked")
        ) as command:
            with self.assertRaises(RuntimeError) as reached:
                self.helper.build_android()
            self.assertIs(reached.exception, boundary)
            sdk.assert_called_once_with()
            command.assert_not_called()
            sdk.reset_mock()

            for name, expected in (("data_extraction_rules.xml", "data-extraction-rules"),
                                   ("backup_rules.xml", "full-backup-content")):
                with self.subTest(resource=name):
                    self.write_rules()
                    path = self.resource_dir / name
                    document = self.helper.ET.parse(path)
                    document.getroot().tag = "backup-rules"
                    document.write(path, encoding="utf-8", xml_declaration=True)
                    with self.assertRaisesRegex(SystemExit, "must use <" + expected + ">"):
                        self.helper.build_android()
                    sdk.assert_not_called()
                    command.assert_not_called()


if __name__ == "__main__":
    unittest.main()
