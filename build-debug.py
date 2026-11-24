#!/usr/bin/env python3
"""Build a debug CenteralSSH artifact for Linux, Windows, macOS, or Android.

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
import zipfile


ROOT = Path(__file__).resolve().parent
APP_NAME = "centeralssh"
ANDROID_PLATFORM = "37.1"
ANDROID_BUILD_TOOLS = "36.0.0"
ANDROID_NDK_VERSION = "29.0.14206865"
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


def cargo_target_directory(env: dict[str, str]) -> Path:
    result = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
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
        "Gradle 9.5 requires JDK 17 through 26; install one or set "
        "CENTERAL_BUILD_JAVA_HOME to its directory"
    )


def validate_android_apk(artifact: Path, expected_abi: str) -> None:
    if not artifact.is_file():
        fail(f"Android build completed without expected APK: {artifact}")
    with zipfile.ZipFile(artifact) as apk:
        native_libraries = [
            name for name in apk.namelist()
            if name.startswith("lib/") and name.endswith(".so")
        ]
    packaged_abis = {name.split("/", 2)[1] for name in native_libraries}
    if packaged_abis != {expected_abi}:
        fail(
            f"Android APK ABI mismatch: expected only {expected_abi}, "
            f"found {', '.join(sorted(packaged_abis)) or 'no native libraries'}"
        )
    host_library = f"lib/{expected_abi}/libcenteralssh_host_jni.so"
    if host_library not in native_libraries:
        fail(f"Android APK is missing {host_library}")


def build_android() -> Path:
    sdk = android_sdk()
    validate_android_packages(sdk)
    java_home = compatible_java_home()
    require("cargo", "Install Rust from https://rustup.rs")
    result = subprocess.run(
        ["cargo", "ndk", "--version"], capture_output=True, text=True
    )
    if result.returncode != 0:
        fail("cargo-ndk is required; run: cargo install cargo-ndk")
    android_target = {"aarch64": "aarch64-linux-android", "x86_64": "x86_64-linux-android"}[BUILD_ARCH]
    ensure_rust_target(android_target)
    wrapper = (
        str(ROOT / "android" / "gradlew.bat")
        if platform.system() == "Windows" else "./gradlew"
    )
    gradle_env = os.environ.copy()
    gradle_env["ANDROID_HOME"] = str(sdk)
    gradle_env["ANDROID_SDK_ROOT"] = str(sdk)
    ndk_home = sdk / "ndk" / ANDROID_NDK_VERSION
    gradle_env["ANDROID_NDK_HOME"] = str(ndk_home)
    gradle_env["ANDROID_NDK_ROOT"] = str(ndk_home)
    gradle_env["JAVA_HOME"] = str(java_home)
    gradle_env["PATH"] = str(java_home / "bin") + os.pathsep + gradle_env.get("PATH", "")
    print(f"Using Java {java_major(java_home / 'bin' / ('java.exe' if platform.system() == 'Windows' else 'java'))}: {java_home}")
    artifact = ROOT / "android" / "app" / "build" / "outputs" / "apk" / "debug" / "app-debug.apk"
    artifact.unlink(missing_ok=True)
    android_abi = {"aarch64": "arm64-v8a", "x86_64": "x86_64"}[BUILD_ARCH]
    run(
        [wrapper, ":app:assembleDebug", "--no-daemon", f"-PcenteralAndroidAbi={android_abi}"],
        ROOT / "android",
        gradle_env,
    )
    validate_android_apk(artifact, android_abi)
    return artifact


def build_desktop(os_name: str, arch: str) -> Path:
    target = rust_target(os_name, arch)
    ensure_rust_target(target)
    validate_cross_linker(os_name, arch)
    build_env = os.environ.copy()
    if os_name == "windows" and platform.system() != "Windows":
        build_env.setdefault("CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER", "x86_64-w64-mingw32-gcc")
    host_arch = "aarch64" if platform.machine().lower() in {"aarch64", "arm64"} else "x86_64"
    if os_name == "linux" and arch != host_arch:
        build_env[f"CARGO_TARGET_{arch.upper()}_UNKNOWN_LINUX_GNU_LINKER"] = f"{arch}-linux-gnu-gcc"
    run(["cargo", "build", "--target", target], env=build_env)
    suffix = ".exe" if os_name == "windows" else ""
    return cargo_target_directory(build_env) / target / "debug" / f"{APP_NAME}{suffix}"


def distribution_notice_helper():
    path = ROOT.parent / "centeral" / "distribution_notices.py"
    spec = importlib.util.spec_from_file_location("centeralssh_distribution_notices", path)
    if spec is None or spec.loader is None:
        fail(f"Could not load distribution notice helper: {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=("linux", "windows", "macos", "android"))
    parser.add_argument(
        "--arch",
        choices=("x86_64", "aarch64"),
        default=None,
        help="desktop or Android CPU architecture (Android defaults to aarch64)",
    )
    args = parser.parse_args()
    arch = args.arch or (
        "aarch64" if args.target == "android" or platform.machine().lower() in {"aarch64", "arm64"}
        else "x86_64"
    )
    global BUILD_ARCH
    BUILD_ARCH = arch
    artifact = build_android() if args.target == "android" else build_desktop(args.target, arch)
    if not artifact.exists():
        fail(f"build completed but artifact was not found at {artifact}")
    if args.target != "android":
        try:
            distribution_notice_helper().copy_ssh_desktop_notices(artifact)
        except (OSError, ValueError) as error:
            fail(f"Third-party notice packaging failed: {error}")
    print(f"\nBuilt: {artifact}")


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
