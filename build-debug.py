#!/usr/bin/env python3
"""Build a debug Centeral artifact for Linux, Windows, macOS, or Android.

On non-macOS hosts, macOS builds require SDKROOT and executable target-specific
CARGO_TARGET_<TARGET>_LINKER, CC_<target>, and CXX_<target> wrapper variables.
Use underscores in <target> for shell exports and uppercase for Cargo's variable.
Wrappers must select the Apple target/SDK; flags belong in separate flag variables.
Use an absolute SDK path and absolute wrapper paths or executable names on PATH.
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
from pathlib import Path
import platform
import shlex
import shutil
import subprocess
import sys
import re
import xml.etree.ElementTree as ET
import zipfile


ROOT = Path(__file__).resolve().parent
APP_NAME = "centeral"
TUI_APP_NAME = "centeral-tui"
LEGACY_MANIFEST = ROOT / "legacy-iced/Cargo.toml"
ANDROID_PLATFORM = "37.2"
ANDROID_BUILD_TOOLS = "37.0.0"
ANDROID_NDK_VERSION = "29.0.14206865"
ANDROID_RELEASE_APPLICATION_ID = "com.smallthingz.centeral"
ANDROID_PROVIDER_PERMISSION = "com.smallthingz.centeral.permission.USE_PROVIDER"
ANDROID_DEBUG_COMMAND_PERMISSION = "android.permission.DUMP"
ANDROID_XML_NAMESPACE = "http://schemas.android.com/apk/res/android"
ANDROID_BACKUP_DOMAINS = frozenset({
    "root", "file", "database", "sharedpref", "external",
    "device_root", "device_file", "device_database", "device_sharedpref",
})
BUILD_ARCH = "aarch64"


def fail(message: str) -> "None":
    raise SystemExit(f"error: {message}")


def require(command: str, help_text: str) -> str:
    path = shutil.which(command)
    if path is None:
        fail(f"{command!r} is required. {help_text}")
    return path


def validate_source_checkout(os_name: str) -> None:
    required = [
        "../centeralsync/crates/centeralsync-core/Cargo.toml",
        "../centeralssh/crates/centeralssh-core/Cargo.toml",
        "../centeralssh/crates/centeralssh-host/Cargo.toml",
        "../centeralssh/crates/process-wrap/Cargo.toml",
    ]
    if os_name == "android":
        required.append("../centeralsync/android/feature/build.gradle.kts")
    missing = [relative for relative in required if not (ROOT / relative).is_file()]
    if missing:
        fail("Missing sibling sources. See source-pins.json for the pinned checkouts:\n  "
             + "\n  ".join(missing))
    if os_name != "android" and not (ROOT / "assets/SpaceGrotesk.ttf").is_file():
        fail("Missing assets/SpaceGrotesk.ttf. See README.md and run "
             "scripts/prepare-source.py font with the FontTools environment.")


def run(command: list[str], cwd: Path = ROOT, env: dict[str, str] | None = None) -> None:
    print("+", " ".join(command), flush=True)
    subprocess.run(command, cwd=cwd, check=True, env=env)


def cargo_target_directory(env: dict[str, str], manifest: Path | None = None) -> Path:
    arguments = ["cargo", "metadata", "--no-deps", "--format-version", "1"]
    if manifest is not None:
        arguments.extend(["--manifest-path", str(manifest)])
    result = subprocess.run(
        arguments,
        cwd=ROOT,
        env=env,
        check=True,
        stdout=subprocess.PIPE,
        text=True,
    )
    try:
        metadata = json.loads(result.stdout)
    except (json.JSONDecodeError, TypeError):
        fail("Cargo metadata did not return valid JSON")
    directory = metadata.get("target_directory") if isinstance(metadata, dict) else None
    if not isinstance(directory, str) or not Path(directory).is_absolute():
        fail("Cargo metadata did not return an absolute target_directory")
    return Path(directory)


def rust_target(os_name: str, arch: str) -> str:
    cpu = {"x86_64": "x86_64", "aarch64": "aarch64"}[arch]
    if os_name == "linux":
        return f"{cpu}-unknown-linux-gnu"
    if os_name == "macos":
        return f"{cpu}-apple-darwin"
    if platform.system() == "Windows":
        return f"{cpu}-pc-windows-msvc"
    if arch == "aarch64":
        fail("Windows ARM64 cross-compilation currently requires a Windows MSVC host")
    return "x86_64-pc-windows-gnu"


def ensure_rust_target(target: str) -> None:
    require("cargo", "Install Rust from https://rustup.rs")
    rustup = require("rustup", "Install the rustup-managed Rust toolchain")
    installed = subprocess.run(
        [rustup, "target", "list", "--installed"],
        cwd=ROOT,
        check=True,
        capture_output=True,
        text=True,
    ).stdout.splitlines()
    if target not in installed:
        fail(f"Rust target {target} is missing; run: rustup target add {target}")


def validate_cross_linker(os_name: str, arch: str) -> None:
    host = platform.system()
    host_arch = "aarch64" if platform.machine().lower() in {"aarch64", "arm64"} else "x86_64"
    if os_name == "windows" and host != "Windows":
        variable = "CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER"
        executable = os.environ.get(variable, "x86_64-w64-mingw32-gcc")
        if not executable:
            fail(f"{variable} must name an executable MinGW-w64 cross compiler or wrapper")
        if os.path.dirname(executable) and not Path(executable).is_absolute():
            fail(f"{variable} must be an absolute wrapper path or an executable name on PATH")
        require(executable, f"Set {variable} to an executable MinGW-w64 cross compiler or wrapper")
    if os_name == "linux" and host != "Linux":
        fail("Linux cross-linking is supported from Linux hosts for now")
    if os_name == "linux" and arch != host_arch:
        require(f"{arch}-linux-gnu-gcc", f"Install the {arch} GNU cross compiler")
    if os_name == "macos" and host != "Darwin":
        sdk = os.environ.get("SDKROOT")
        if not sdk or not Path(sdk).is_absolute() or not Path(sdk).is_dir():
            fail("Cross-host macOS builds require SDKROOT to name an existing absolute macOS SDK directory")
        target = rust_target(os_name, arch)
        shell_target = target.replace("-", "_")
        linker_variable = f"CARGO_TARGET_{shell_target.upper()}_LINKER"
        variables = [(linker_variable, os.environ.get(linker_variable))]
        for compiler in ("CC", "CXX"):
            # Native build crates prefer the hyphenated target key when present.
            key = next(
                (key for key in (f"{compiler}_{target}", f"{compiler}_{shell_target}") if key in os.environ),
                f"{compiler}_{shell_target}",
            )
            variables.append((key, os.environ.get(key)))
        for variable, executable in variables:
            if not executable:
                fail(f"This helper requires {variable} for cross-host macOS builds")
            if os.path.dirname(executable) and not Path(executable).is_absolute():
                fail(f"{variable} must be an absolute wrapper path or an executable name on PATH")
            require(executable, f"Set {variable} to an executable macOS toolchain wrapper")


def android_sdk() -> Path:
    properties = ROOT / "android" / "local.properties"
    if properties.exists():
        for line in properties.read_text(encoding="utf-8").splitlines():
            if line.startswith("sdk.dir="):
                sdk_dir = line.removeprefix("sdk.dir=")
                if not sdk_dir.strip():
                    continue
                root = Path(sdk_dir.replace("\\:", ":").replace("\\\\", "\\"))
                if not root.is_absolute():
                    root = (properties.parent / root).resolve()
                if root.is_dir():
                    return root
    configured = os.environ.get("ANDROID_SDK_ROOT") or os.environ.get("ANDROID_HOME")
    if configured:
        root = Path(configured).expanduser().absolute()
        if root.is_dir():
            return root
    default_sdk = Path.home() / ".android" / "sdk"
    if default_sdk.is_dir():
        return default_sdk
    fail("Android SDK not found; set ANDROID_SDK_ROOT or android/local.properties")


def validate_android_manifest() -> None:
    manifest = ROOT / "android" / "app" / "src" / "main" / "AndroidManifest.xml"
    root = ET.parse(manifest).getroot()
    android = f"{{{ANDROID_XML_NAMESPACE}}}"

    def resolve_provider_permission(value: str | None) -> str | None:
        if value == "${applicationId}.permission.USE_PROVIDER":
            return ANDROID_PROVIDER_PERMISSION
        return value

    permission = next(
        (
            item
            for item in root.findall("permission")
            if resolve_provider_permission(item.get(android + "name"))
            == ANDROID_PROVIDER_PERMISSION
        ),
        None,
    )
    if permission is None or permission.get(android + "protectionLevel") != "dangerous":
        fail(
            f"{ANDROID_PROVIDER_PERMISSION} must remain a user-granted dangerous permission"
        )
    application = root.find("application")
    if application is None:
        fail("Android manifest is missing the application element")
    if application.get(android + "allowBackup") != "false":
        fail("Android backups must remain disabled for Centeral private state")
    if application.get(android + "dataExtractionRules") != "@xml/data_extraction_rules":
        fail("Android dataExtractionRules must reference @xml/data_extraction_rules")
    if application.get(android + "fullBackupContent") != "@xml/backup_rules":
        fail("Android fullBackupContent must reference @xml/backup_rules")
    provider = next(
        (
            item
            for item in application.findall("provider")
            if item.get(android + "name") == ".CenteralProvider"
        ),
        None,
    )
    if (
        provider is None
        or resolve_provider_permission(provider.get(android + "permission"))
        != ANDROID_PROVIDER_PERMISSION
    ):
        fail("CenteralProvider must remain protected by the provider permission")


def validate_android_debug_manifest() -> None:
    manifest = ROOT / "android" / "app" / "src" / "debug" / "AndroidManifest.xml"
    root = ET.parse(manifest).getroot()
    android = f"{{{ANDROID_XML_NAMESPACE}}}"
    application = root.find("application")
    if application is None:
        fail("Android debug manifest is missing the application element")
    debug_command = next(
        (
            item
            for item in application.findall("activity")
            if item.get(android + "name") == ".DebugCommandActivity"
        ),
        None,
    )
    if (
        debug_command is None
        or debug_command.get(android + "exported") != "true"
        or debug_command.get(android + "permission") != ANDROID_DEBUG_COMMAND_PERMISSION
    ):
        fail("Android debug command activity must require android.permission.DUMP")
    scanner = next(
        (
            item
            for item in application.findall("activity")
            if item.get(android + "name") == ".QrScannerActivity"
        ),
        None,
    )
    if scanner is not None and scanner.get(android + "exported") == "true":
        fail("Android debug manifest must not export QrScannerActivity")


def validate_android_backup_rules() -> None:
    resource_dir = ROOT / "android" / "app" / "src" / "main" / "res" / "xml"

    def excluded_domains(node: ET.Element) -> set[str]:
        return {
            item.get("domain", "")
            for item in node.findall("exclude")
            if item.get("path") == "."
        }

    data_rules = ET.parse(resource_dir / "data_extraction_rules.xml").getroot()
    if data_rules.tag != "data-extraction-rules":
        fail("Android data extraction rules must use <data-extraction-rules>")
    for section_name in ("cloud-backup", "device-transfer"):
        section = data_rules.find(section_name)
        if section is None:
            fail(f"Android data extraction rules are missing {section_name}")
        missing = ANDROID_BACKUP_DOMAINS - excluded_domains(section)
        if missing:
            fail(
                f"Android {section_name} must exclude every private-data domain; "
                f"missing: {', '.join(sorted(missing))}"
            )

    legacy_rules = ET.parse(resource_dir / "backup_rules.xml").getroot()
    if legacy_rules.tag != "full-backup-content":
        fail("Android legacy backup rules must use <full-backup-content>")
    missing = ANDROID_BACKUP_DOMAINS - excluded_domains(legacy_rules)
    if missing:
        fail(
            "Android legacy backup rules must exclude every private-data domain; "
            f"missing: {', '.join(sorted(missing))}"
        )


def validate_android_packages(sdk: Path) -> None:
    missing = []
    if not (sdk / "platforms" / f"android-{ANDROID_PLATFORM}" / "android.jar").is_file():
        missing.append(f"platforms;android-{ANDROID_PLATFORM}")
    if not (sdk / "build-tools" / ANDROID_BUILD_TOOLS).is_dir():
        missing.append(f"build-tools;{ANDROID_BUILD_TOOLS}")
    if not (sdk / "ndk" / ANDROID_NDK_VERSION).is_dir():
        missing.append(f"ndk;{ANDROID_NDK_VERSION}")
    license_file = sdk / "licenses" / "android-sdk-license"
    if missing or not license_file.is_file():
        executable = "sdkmanager.bat" if platform.system() == "Windows" else "sdkmanager"
        sdkmanager = next(
            (
                path
                for path in (
                    sdk / "cmdline-tools" / "latest" / "bin" / executable,
                    sdk / "tools" / "bin" / executable,
                )
                if path.is_file()
            ),
            Path(executable),
        )
        def format_command(arguments: list[str]) -> str:
            if platform.system() == "Windows":
                # Command Prompt also needs quotes for paths containing '&', without spaces.
                return f'"{arguments[0]}" ' + subprocess.list2cmdline(arguments[1:])
            return shlex.join(arguments)

        instructions = []
        if missing:
            instructions.append(format_command([str(sdkmanager), *missing]))
        if not license_file.is_file():
            instructions.append(format_command([str(sdkmanager), "--licenses"]))
        heading = "run in Command Prompt" if platform.system() == "Windows" else "run"
        fail(f"Android SDK components or licenses are missing; {heading}:\n  " + "\n  ".join(instructions))


def java_major(java: Path) -> int | None:
    result = subprocess.run(
        [str(java), "-version"], capture_output=True, text=True
    )
    match = re.search(r'version "(\d+)', result.stderr + result.stdout)
    return int(match.group(1)) if result.returncode == 0 and match else None


def gradle_version(gradle: str, env: dict[str, str]) -> tuple[int, int, int] | None:
    result = subprocess.run(
        [gradle, "--version"], capture_output=True, text=True, env=env
    )
    match = re.search(r"^Gradle (\d+)\.(\d+)(?:\.(\d+))?", result.stdout, re.MULTILINE)
    if result.returncode != 0 or match is None:
        return None
    return int(match.group(1)), int(match.group(2)), int(match.group(3) or 0)


def require_gradle(gradle: str, env: dict[str, str]) -> str:
    version = gradle_version(gradle, env)
    if version is None:
        fail(f"Unable to determine Gradle version from {gradle}")
    if version < (9, 7, 1):
        fail(f"Gradle 9.7.1 or newer is required; found {version[0]}.{version[1]}.{version[2]}")
    return gradle


def java_environment(home: Path) -> dict[str, str]:
    env = os.environ.copy()
    env["JAVA_HOME"] = str(home)
    env["PATH"] = str(home / "bin") + os.pathsep + env.get("PATH", "")
    return env


def compatible_java_home(gradle: str) -> Path:
    executable = "java.exe" if platform.system() == "Windows" else "java"
    candidates: list[Path] = []
    for variable in ("CENTERAL_BUILD_JAVA_HOME", "JAVA_HOME"):
        if value := os.environ.get(variable):
            candidates.append(Path(value).expanduser())
    if platform.system() == "Linux":
        for pattern in ("java-27*", "java-26*", "java-25*", "java-24*", "java-23*", "java-22*", "java-21*", "java-17*"):
            candidates.extend(sorted(Path("/usr/lib/jvm").glob(pattern), reverse=True))
    elif platform.system() == "Darwin":
        candidates.extend([
            Path("/Applications/Android Studio.app/Contents/jbr/Contents/Home"),
            Path("/Applications/Android Studio.app/Contents/jre/Contents/Home"),
        ])
    else:
        for variable in ("ProgramFiles", "ProgramFiles(x86)"):
            if root := os.environ.get(variable):
                candidates.extend(Path(root).glob("Eclipse Adoptium/jdk-21*"))
                candidates.extend(Path(root).glob("Java/jdk-21*"))
                candidates.extend(Path(root).glob("Android/Android Studio/jbr"))
    if current := shutil.which("java"):
        candidates.append(Path(current).resolve().parent.parent)
    seen: set[Path] = set()
    for home in candidates:
        home = home.resolve()
        if home in seen:
            continue
        seen.add(home)
        java = home / "bin" / executable
        major = java_major(java) if java.is_file() else None
        if major is not None and 17 <= major <= 26:
            return home
        if major == 27:
            version = gradle_version(gradle, java_environment(home))
            if version is not None and version >= (9, 8, 0):
                return home
    fail(
        "Use JDK 17 through 26, or JDK 27 with Gradle 9.8.0 or newer; set "
        "CENTERAL_BUILD_JAVA_HOME to its directory"
    )


def validate_android_packaged_manifest(
    artifact: Path, sdk: Path, env: dict[str, str] | None = None
) -> None:
    executable = "apkanalyzer.bat" if platform.system() == "Windows" else "apkanalyzer"
    apkanalyzer = sdk / "cmdline-tools" / "latest" / "bin" / executable
    if not apkanalyzer.is_file():
        fail(f"apkanalyzer not found at {apkanalyzer}")
    result = subprocess.run(
        [str(apkanalyzer), "manifest", "print", str(artifact)],
        check=True,
        capture_output=True,
        text=True,
        env=env,
    )
    root = ET.fromstring(result.stdout)
    if root.get("package") != ANDROID_RELEASE_APPLICATION_ID:
        fail(f"release APK manifest package must be {ANDROID_RELEASE_APPLICATION_ID}")
    android = f"{{{ANDROID_XML_NAMESPACE}}}"
    permission = next(
        (
            item
            for item in root.findall("permission")
            if item.get(android + "name") == ANDROID_PROVIDER_PERMISSION
        ),
        None,
    )
    if permission is None or permission.get(android + "protectionLevel") not in {"0x1", "dangerous"}:
        fail("release APK weakens the Centeral provider permission")
    application = root.find("application")
    if application is None or application.get(android + "allowBackup") != "false":
        fail("release APK must keep Android backup disabled")
    if not application.get(android + "dataExtractionRules"):
        fail("release APK is missing Android data extraction rules")
    if not application.get(android + "fullBackupContent"):
        fail("release APK is missing legacy Android backup rules")
    if application.get(android + "debuggable") == "true":
        fail("release APK must not be debuggable")
    provider = next(
        (
            item
            for item in application.findall("provider")
            if item.get(android + "name") == "com.smallthingz.centeral.CenteralProvider"
        ),
        None,
    )
    if provider is None or provider.get(android + "permission") != ANDROID_PROVIDER_PERMISSION:
        fail("release APK does not protect CenteralProvider with USE_PROVIDER")


def validate_android_debug_packaged_manifest(
    artifact: Path, sdk: Path, env: dict[str, str]
) -> None:
    executable = "apkanalyzer.bat" if platform.system() == "Windows" else "apkanalyzer"
    apkanalyzer = sdk / "cmdline-tools" / "latest" / "bin" / executable
    if not apkanalyzer.is_file():
        fail(f"apkanalyzer not found at {apkanalyzer}")
    result = subprocess.run(
        [str(apkanalyzer), "manifest", "print", str(artifact)],
        check=True,
        capture_output=True,
        text=True,
        env=env,
    )
    root = ET.fromstring(result.stdout)
    android = f"{{{ANDROID_XML_NAMESPACE}}}"
    application = root.find("application")
    if application is None:
        fail("debug APK is missing the application element")
    activities = {
        item.get(android + "name"): item
        for item in application.findall("activity")
    }
    debug_command = activities.get("com.smallthingz.centeral.DebugCommandActivity")
    if (
        debug_command is None
        or debug_command.get(android + "exported") != "true"
        or debug_command.get(android + "permission") != ANDROID_DEBUG_COMMAND_PERMISSION
    ):
        fail("debug APK exposes DebugCommandActivity without android.permission.DUMP")
    scanner = activities.get("com.smallthingz.centeral.QrScannerActivity")
    if scanner is None or scanner.get(android + "exported") != "false":
        fail("debug APK must keep QrScannerActivity private")


def validate_android_apk(artifact: Path, expected_abi: str) -> None:
    if not artifact.is_file():
        fail(f"Android build completed without expected APK: {artifact}")
    with zipfile.ZipFile(artifact) as apk:
        try:
            distribution_notice_helper().validate_android_notices(apk)
            kotlin_ui = _load_notice_helper("centeral_kotlin_ui", ROOT / "scripts/check_kotlin_ui.py")
            kotlin_ui.verify_packaged_notices(apk)
        except (OSError, ValueError) as error:
            fail(f"Android APK notice verification failed: {error}")
        native_libraries = [
            name for name in apk.namelist()
            if name.startswith("lib/") and name.endswith(".so")
        ]
    if not native_libraries:
        fail(f"Android APK contains no native libraries: {artifact}")
    packaged_abis = {name.split("/", 2)[1] for name in native_libraries}
    if packaged_abis != {expected_abi}:
        fail(
            f"Android APK ABI mismatch: expected only {expected_abi}, "
            f"found {', '.join(sorted(packaged_abis))}"
        )
    bridge = f"lib/{expected_abi}/libcenteral_android_bridge.so"
    if bridge not in native_libraries:
        fail(f"Android APK is missing {bridge}")


def build_android() -> Path:
    validate_android_manifest()
    validate_android_debug_manifest()
    validate_android_backup_rules()
    sdk = android_sdk()
    validate_android_packages(sdk)
    gradle = require("gradle", "Install Gradle 9.7.1 or newer")
    java_home = compatible_java_home(gradle)
    ndk_home = sdk / "ndk" / ANDROID_NDK_VERSION
    require("cargo", "Install Rust from https://rustup.rs")
    result = subprocess.run(
        ["cargo", "ndk", "--version"], capture_output=True, text=True
    )
    if result.returncode != 0:
        fail("cargo-ndk is required; run: cargo install cargo-ndk")
    android_target = {"aarch64": "aarch64-linux-android", "x86_64": "x86_64-linux-android"}[BUILD_ARCH]
    ensure_rust_target(android_target)
    gradle_env = java_environment(java_home)
    gradle_env["ANDROID_HOME"] = str(sdk)
    gradle_env["ANDROID_SDK_ROOT"] = str(sdk)
    gradle_env["ANDROID_NDK_HOME"] = str(ndk_home)
    gradle_env["ANDROID_NDK_ROOT"] = str(ndk_home)
    require_gradle(gradle, gradle_env)
    artifact = ROOT / "android" / "app" / "build" / "outputs" / "apk" / "debug" / "app-debug.apk"
    artifact.unlink(missing_ok=True)
    print(f"Using Java {java_major(java_home / 'bin' / ('java.exe' if platform.system() == 'Windows' else 'java'))}: {java_home}")
    android_abi = {"aarch64": "arm64-v8a", "x86_64": "x86_64"}[BUILD_ARCH]
    run(
        [gradle, ":app:assembleDebug", "--no-daemon", f"-PcenteralAndroidAbi={android_abi}"],
        ROOT / "android",
        gradle_env,
    )
    validate_android_apk(artifact, android_abi)
    validate_android_debug_packaged_manifest(artifact, sdk, gradle_env)
    return artifact


def distribution_notice_helper():
    return _load_notice_helper("centeral_distribution_notices", ROOT / "distribution_notices.py")


def _load_notice_helper(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    if spec is None or spec.loader is None:
        fail(f"Could not load distribution notice helper: {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def macos_binary_environment(base: dict[str, str], binary: str) -> dict[str, str]:
    env = dict(base)
    minimum = (12, 3, 0) if binary == APP_NAME else (11, 0, 0)
    requested = env.get("MACOSX_DEPLOYMENT_TARGET", ".".join(map(str, minimum[:2])))
    if not re.fullmatch(r"[0-9]+\.[0-9]+(?:\.[0-9]+)?", requested):
        fail("MACOSX_DEPLOYMENT_TARGET must be major.minor or major.minor.patch")
    version = tuple(map(int, requested.split(".")))
    version += (0,) * (3 - len(version))
    if version < minimum:
        fail(f"{binary} requires macOS {minimum[0]}.{minimum[1]} or newer")
    env["MACOSX_DEPLOYMENT_TARGET"] = requested
    return env


def build_desktop(os_name: str, arch: str) -> list[Path]:
    target = rust_target(os_name, arch)
    ensure_rust_target(target)
    validate_cross_linker(os_name, arch)
    build_env = os.environ.copy()
    if os_name == "windows" and platform.system() != "Windows":
        build_env.setdefault("CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER", "x86_64-w64-mingw32-gcc")
    host_arch = "aarch64" if platform.machine().lower() in {"aarch64", "arm64"} else "x86_64"
    if os_name == "linux" and arch != host_arch:
        build_env[f"CARGO_TARGET_{arch.upper()}_UNKNOWN_LINUX_GNU_LINKER"] = f"{arch}-linux-gnu-gcc"
    # Build each frontend with only its own feature graph. Keeping desktop and
    # TUI in one Cargo invocation causes Iced/WGPU and Ratatui/Crossterm to be
    # enabled for both binaries through package-level feature unification.
    artifacts = []
    for binary, feature in ((APP_NAME, "desktop"), (TUI_APP_NAME, "tui")):
        manifest = LEGACY_MANIFEST if binary == APP_NAME else None
        binary_env = macos_binary_environment(build_env, binary) if os_name == "macos" else build_env
        run(
            [
                "cargo",
                "build",
                "--locked",
                *(["--manifest-path", str(manifest)] if manifest else []),
                "--target",
                target,
                "--no-default-features",
                "--features",
                feature,
                "--bin",
                binary,
            ],
            env=binary_env,
        )
        suffix = ".exe" if os_name == "windows" else ""
        output = cargo_target_directory(binary_env, manifest) / target / "debug"
        artifacts.append(output / f"{binary}{suffix}")
    return artifacts


def package_windows_notices(artifacts: list[Path], arch: str) -> None:
    """Use each built frontend's Windows graph; no compilation or license inference."""
    if len(artifacts) != 2:
        fail("Expected the built Windows desktop and TUI artifacts")
    target = rust_target("windows", arch)
    for artifact, feature in zip(artifacts, ("desktop", "tui"), strict=True):
        result = subprocess.run(
            ["cargo", "metadata", "--locked", "--format-version", "1",
             "--filter-platform", target, "--no-default-features", "--features", feature,
             *(["--manifest-path", str(LEGACY_MANIFEST)] if feature == "desktop" else [])],
            cwd=ROOT, check=True, stdout=subprocess.PIPE, text=True,
        )
        distribution_notice_helper().copy_resolved_desktop_notices(
            artifact, json.loads(result.stdout))


def install_native_linux_debug(artifacts: list[Path], target: str, arch: str) -> list[Path]:
    host_arch = "aarch64" if platform.machine().lower() in {"aarch64", "arm64"} else "x86_64"
    if target != "linux" or platform.system() != "Linux" or arch != host_arch:
        return []
    destination = Path.home() / ".local" / "bin"
    destination.mkdir(parents=True, exist_ok=True)
    installed = []
    for artifact in artifacts:
        output = destination / f"{artifact.name}-debug"
        temporary = destination / f".{output.name}.{os.getpid()}.tmp"
        shutil.copy2(artifact, temporary)
        temporary.chmod(temporary.stat().st_mode | 0o111)
        os.replace(temporary, output)
        if artifact.name == APP_NAME:
            distribution_notice_helper().copy_desktop_notices(output)
        installed.append(output)
    return installed


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=("linux", "windows", "macos", "android"))
    parser.add_argument(
        "--arch",
        choices=("x86_64", "aarch64"),
        default=None,
        help="desktop or Android CPU architecture",
    )
    parser.add_argument("--legacy-iced", action="store_true", help="Explicitly request the historical Iced frontend on Linux")
    args = parser.parse_args()
    if args.target == "linux" and not args.legacy_iced:
        fail("Linux now uses the Qt account manager; see desktop-native/README.md for the native build. Use --legacy-iced only for the older frontend.")
    if args.target != "android" and not LEGACY_MANIFEST.with_name("Cargo.lock").is_file():
        fail("Historical Iced frontend is not currently qualified: its exact upstream Git dependencies are unavailable. See legacy-iced/README.md. The native Qt, provider, TUI and Android graphs do not require those dependencies.")
    arch = args.arch or (
        "aarch64" if args.target == "android" or platform.machine().lower() in {"aarch64", "arm64"}
        else "x86_64"
    )
    global BUILD_ARCH
    BUILD_ARCH = arch
    validate_source_checkout(args.target)
    artifacts = [build_android()] if args.target == "android" else build_desktop(args.target, arch)
    for artifact in artifacts:
        if not artifact.exists():
            fail(f"build completed but artifact was not found at {artifact}")
    try:
        if args.target == "windows":
            package_windows_notices(artifacts, arch)
        elif args.target != "android":
            distribution_notice_helper().copy_desktop_notices(artifacts[0])
        installed = install_native_linux_debug(artifacts, args.target, arch)
    except (OSError, ValueError) as error:
        fail(f"Third-party notice packaging failed: {error}")
    print("\nBuilt:")
    for artifact in artifacts:
        print(f"  {artifact}")
    if installed:
        print("Installed:")
        for artifact in installed:
            print(f"  {artifact}")


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as error:
        if error.stderr is not None or error.stdout is not None:
            print(
                f"error: command {error.cmd!r} failed with exit code {error.returncode}",
                file=sys.stderr,
            )
            diagnostic = (error.stderr or "").strip() or (error.stdout or "").strip()
            if diagnostic:
                print(diagnostic, file=sys.stderr)
        sys.exit(error.returncode)
