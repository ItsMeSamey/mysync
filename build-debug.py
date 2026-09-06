#!/usr/bin/env python3
"""Build a debug Centeral artifact for Linux, Windows, or Android."""

from __future__ import annotations

import argparse
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import re
import xml.etree.ElementTree as ET
import zipfile


ROOT = Path(__file__).resolve().parent
APP_NAME = "centeral"
TUI_APP_NAME = "centeral-tui"
ANDROID_PLATFORM = "37.2"
ANDROID_BUILD_TOOLS = "37.0.0"
ANDROID_NDK_VERSION = "29.0.14206865"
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


def run(command: list[str], cwd: Path = ROOT, env: dict[str, str] | None = None) -> None:
    print("+", " ".join(command), flush=True)
    subprocess.run(command, cwd=cwd, check=True, env=env)


def rust_target(os_name: str, arch: str) -> str:
    cpu = {"x86_64": "x86_64", "aarch64": "aarch64"}[arch]
    if os_name == "linux":
        return f"{cpu}-unknown-linux-gnu"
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
        check=True,
        capture_output=True,
        text=True,
    ).stdout.splitlines()
    if target not in installed:
        fail(f"Rust target {target} is missing; run: rustup target add {target}")


def validate_cross_linker(os_name: str, arch: str) -> None:
    host = platform.system()
    host_arch = "aarch64" if platform.machine() in {"aarch64", "arm64"} else "x86_64"
    if os_name == "windows" and host != "Windows":
        require("x86_64-w64-mingw32-gcc", "Install the MinGW-w64 cross compiler")
    if os_name == "linux" and host != "Linux":
        fail("Linux cross-linking is supported from Linux hosts for now")
    if os_name == "linux" and arch != host_arch:
        require(f"{arch}-linux-gnu-gcc", f"Install the {arch} GNU cross compiler")


def android_sdk() -> Path:
    configured = os.environ.get("ANDROID_SDK_ROOT") or os.environ.get("ANDROID_HOME")
    if configured:
        root = Path(configured).expanduser()
        if root.is_dir():
            return root
    default_sdk = Path.home() / ".android" / "sdk"
    if default_sdk.is_dir():
        return default_sdk
    properties = ROOT / "android" / "local.properties"
    if properties.exists():
        for line in properties.read_text(encoding="utf-8").splitlines():
            if line.startswith("sdk.dir="):
                root = Path(line.removeprefix("sdk.dir=").replace("\\:", ":").replace("\\\\", "\\"))
                if root.is_dir():
                    return root
    fail("Android SDK not found; set ANDROID_SDK_ROOT or android/local.properties")


def validate_android_manifest() -> None:
    manifest = ROOT / "android" / "app" / "src" / "main" / "AndroidManifest.xml"
    root = ET.parse(manifest).getroot()
    android = f"{{{ANDROID_XML_NAMESPACE}}}"
    permission = next(
        (
            item
            for item in root.findall("permission")
            if item.get(android + "name") == ANDROID_PROVIDER_PERMISSION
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
    if provider is None or provider.get(android + "permission") != ANDROID_PROVIDER_PERMISSION:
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
        sdkmanager = next(
            (
                path
                for path in (
                    sdk / "cmdline-tools" / "latest" / "bin" / "sdkmanager",
                    sdk / "tools" / "bin" / "sdkmanager",
                )
                if path.is_file()
            ),
            Path("sdkmanager"),
        )
        packages = " ".join(f'"{package}"' for package in missing)
        instructions = []
        if missing:
            instructions.append(f"{sdkmanager} {packages}")
        if not license_file.is_file():
            instructions.append(f"{sdkmanager} --licenses")
        fail("Android SDK components or licenses are missing; run:\n  " + "\n  ".join(instructions))


def java_major(java: Path) -> int | None:
    result = subprocess.run(
        [str(java), "-version"], capture_output=True, text=True
    )
    match = re.search(r'version "(\d+)', result.stderr + result.stdout)
    return int(match.group(1)) if result.returncode == 0 and match else None


def gradle_version(gradle: str) -> tuple[int, int, int] | None:
    result = subprocess.run(
        [gradle, "--version"], capture_output=True, text=True
    )
    match = re.search(r"^Gradle (\d+)\.(\d+)(?:\.(\d+))?", result.stdout, re.MULTILINE)
    if result.returncode != 0 or match is None:
        return None
    return int(match.group(1)), int(match.group(2)), int(match.group(3) or 0)


def require_gradle() -> str:
    gradle = require("gradle", "Install Gradle 9.7.1 or newer")
    version = gradle_version(gradle)
    if version is None:
        fail(f"Unable to determine Gradle version from {gradle}")
    if version < (9, 7, 1):
        fail(f"Gradle 9.7.1 or newer is required; found {version[0]}.{version[1]}.{version[2]}")
    return gradle


def compatible_java_home() -> Path:
    executable = "java.exe" if platform.system() == "Windows" else "java"
    candidates: list[Path] = []
    for variable in ("CENTERAL_BUILD_JAVA_HOME", "JAVA_HOME"):
        if value := os.environ.get(variable):
            candidates.append(Path(value).expanduser())
    if platform.system() == "Linux":
        for pattern in ("java-26*", "java-25*", "java-24*", "java-23*", "java-22*", "java-21*", "java-17*"):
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
    fail(
        "Gradle 9.7.1 requires JDK 17 through 26; install one or set "
        "CENTERAL_BUILD_JAVA_HOME to its directory"
    )


def validate_android_packaged_manifest(artifact: Path, sdk: Path) -> None:
    apkanalyzer = sdk / "cmdline-tools" / "latest" / "bin" / "apkanalyzer"
    if not apkanalyzer.is_file():
        fail(f"apkanalyzer not found at {apkanalyzer}")
    result = subprocess.run(
        [str(apkanalyzer), "manifest", "print", str(artifact)],
        check=True,
        capture_output=True,
        text=True,
    )
    root = ET.fromstring(result.stdout)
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


def validate_android_debug_packaged_manifest(artifact: Path, sdk: Path) -> None:
    apkanalyzer = sdk / "cmdline-tools" / "latest" / "bin" / "apkanalyzer"
    if not apkanalyzer.is_file():
        fail(f"apkanalyzer not found at {apkanalyzer}")
    result = subprocess.run(
        [str(apkanalyzer), "manifest", "print", str(artifact)],
        check=True,
        capture_output=True,
        text=True,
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
    java_home = compatible_java_home()
    ndk_home = sdk / "ndk" / ANDROID_NDK_VERSION
    require("cargo", "Install Rust from https://rustup.rs")
    result = subprocess.run(
        ["cargo", "ndk", "--version"], capture_output=True, text=True
    )
    if result.returncode != 0:
        fail("cargo-ndk is required; run: cargo install cargo-ndk")
    android_target = {"aarch64": "aarch64-linux-android", "x86_64": "x86_64-linux-android"}[BUILD_ARCH]
    ensure_rust_target(android_target)
    gradle = require_gradle()
    gradle_env = os.environ.copy()
    gradle_env["ANDROID_HOME"] = str(sdk)
    gradle_env["ANDROID_SDK_ROOT"] = str(sdk)
    gradle_env["ANDROID_NDK_HOME"] = str(ndk_home)
    gradle_env["ANDROID_NDK_ROOT"] = str(ndk_home)
    gradle_env["JAVA_HOME"] = str(java_home)
    gradle_env["PATH"] = str(java_home / "bin") + os.pathsep + gradle_env.get("PATH", "")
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
    validate_android_debug_packaged_manifest(artifact, sdk)
    return artifact


def build_desktop(os_name: str, arch: str) -> list[Path]:
    target = rust_target(os_name, arch)
    ensure_rust_target(target)
    validate_cross_linker(os_name, arch)
    build_env = os.environ.copy()
    if os_name == "windows" and platform.system() != "Windows":
        build_env["CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER"] = "x86_64-w64-mingw32-gcc"
    host_arch = "aarch64" if platform.machine() in {"aarch64", "arm64"} else "x86_64"
    if os_name == "linux" and arch != host_arch:
        build_env[f"CARGO_TARGET_{arch.upper()}_UNKNOWN_LINUX_GNU_LINKER"] = f"{arch}-linux-gnu-gcc"
    # Build each frontend with only its own feature graph. Keeping desktop and
    # TUI in one Cargo invocation causes Iced/WGPU and Ratatui/Crossterm to be
    # enabled for both binaries through package-level feature unification.
    for binary, feature in ((APP_NAME, "desktop"), (TUI_APP_NAME, "tui")):
        run(
            [
                "cargo",
                "build",
                "--target",
                target,
                "--no-default-features",
                "--features",
                feature,
                "--bin",
                binary,
            ],
            env=build_env,
        )
    suffix = ".exe" if os_name == "windows" else ""
    output = ROOT / "target" / target / "debug"
    return [output / f"{APP_NAME}{suffix}", output / f"{TUI_APP_NAME}{suffix}"]


def install_native_linux_debug(artifacts: list[Path], target: str, arch: str) -> list[Path]:
    host_arch = "aarch64" if platform.machine() in {"aarch64", "arm64"} else "x86_64"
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
        installed.append(output)
    return installed


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=("linux", "windows", "android"))
    parser.add_argument(
        "--arch",
        choices=("x86_64", "aarch64"),
        default="aarch64" if platform.machine() in {"aarch64", "arm64"} else "x86_64",
        help="desktop or Android CPU architecture",
    )
    args = parser.parse_args()
    global BUILD_ARCH
    BUILD_ARCH = args.arch
    artifacts = [build_android()] if args.target == "android" else build_desktop(args.target, args.arch)
    for artifact in artifacts:
        if not artifact.exists():
            fail(f"build completed but artifact was not found at {artifact}")
    installed = install_native_linux_debug(artifacts, args.target, args.arch)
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
        sys.exit(error.returncode)
