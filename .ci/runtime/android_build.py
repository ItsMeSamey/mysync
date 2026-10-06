#!/usr/bin/env python3
"""Android qualification inside the caller's validated ephemeral CI cgroup.

No work starts on import. This helper never patches source or creates dependency
locks. Failed commands retain their logs and cannot certify a successful build.
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import stat
import sys
import time
import xml.etree.ElementTree as ET
import zipfile

from runtime_common import CommandExitError, artifact, run_command, sha_file, write_json
from cgroup_run import bad_events, counters, read_limits

PROJECTS = ("centeral", "centeralssh", "centeralsync")
NDK_VERSION = "29.0.14206865"
RUST_TARGET = "aarch64-linux-android"
SDK_PACKAGES = ("platforms;android-37.2", "platforms;android-37.1",
                "build-tools;37.0.0", "build-tools;36.0.0", "ndk;" + NDK_VERSION)
FOCUSED = {
    "centeral": ("AccountOperationOwnerTest",),
    "centeralssh": ("TerminalConnectionOwnerTest", "TerminalOutputGateTest",
                    "ShellPublicationControllerTest"),
    "centeralsync": ("DocumentSafetyTest", "ManifestRangeTest", "SyncProtocolTest"),
}
CFG_PACKAGES = {
    "centeral": "centeral-android-bridge",
    "centeralssh": "centeralssh-core",
    "centeralsync": "centeralsync-core",
}
SIGNING_ALIAS = "androiddebugkey"
SIGNING_STORE_TYPE = "PKCS12"


def lint_report_paths(android: Path) -> list[Path]:
    reports = android / "app/build/reports"
    return [reports / ("lint-results-debug." + suffix) for suffix in ("xml", "html", "sarif")] + [
        android / "app/build/intermediates/lint_intermediate_text_report/debug/lintReportDebug/lint-results-debug.txt"]


def check_lint_resources(evidence: Path) -> dict:
    start = json.loads((evidence / "cgroup-start.json").read_text())
    cgroup = Path(start["cgroup"])
    limits = read_limits(cgroup)
    if limits != start["limits"]:
        raise RuntimeError("Cgroup limits changed before lint continuation")
    after = counters(cgroup)
    for section, keys in (("memory.events", ("oom", "oom_kill", "oom_group_kill")),
                          ("pids.events", ("max",))):
        for key in keys:
            before_value, after_value = start["before"][section][key], after[section][key]
            if (not isinstance(before_value, int) or not isinstance(after_value, int)
                    or before_value < 0 or after_value < before_value):
                raise RuntimeError("Malformed cgroup counters before lint continuation")
    failures = bad_events(start["before"], after)
    if failures:
        raise RuntimeError("Cgroup resource failure before lint continuation: " + str(failures))
    return {"limits": limits, "after": after, "resource_failures": failures}


def collect_lint_reports(root: Path, evidence: Path, android: Path, project: str,
                         record: dict) -> dict:
    output = evidence / "lint" / project
    output.mkdir(parents=True, exist_ok=False)
    retained = []
    for source in lint_report_paths(android):
        if source.is_symlink():
            raise RuntimeError("lintDebug report must not be a symlink")
        if source.is_file():
            destination = output / source.name
            shutil.copyfile(source, destination)
            retained.append(artifact(root, destination, kind="lint-report", project=project))
    # XML is explicitly enabled by the qualification init script. Absence, stale
    # reports, malformed reports and inconsistent exits are never accepted.
    xml = output / "lint-results-debug.xml"
    tree = ET.parse(xml).getroot()
    if tree.tag != "issues":
        raise RuntimeError("lintDebug XML has an unexpected root")
    issues = tree.findall("issue")
    errors = [issue for issue in issues if issue.attrib.get("severity") in ("Fatal", "Error")]
    result = {"project": project, "reports": retained, "issues": len(issues),
              "error_count": len(errors), "command_exit_code": record["exit_code"],
              "status": "failed" if errors else "success"}
    if record["exit_code"] == 0 and not errors:
        return result
    if record["exit_code"] != 1 or not errors:
        raise RuntimeError("lintDebug exit/report disagreement")
    if record.get("timed_out") or any(key in record for key in
            ("error", "child_cleanup_error", "log_hash_error", "filesystem_after_error")):
        raise RuntimeError("Incomplete failed lint command evidence")
    result["continuation_resources"] = check_lint_resources(evidence)
    return result


def contained(root: Path, path: Path) -> Path:
    resolved = (path if path.is_absolute() else root / path).resolve()
    resolved.relative_to(root)
    return resolved


def signing_input(root: Path, env: dict) -> tuple[Path, str]:
    expected_path = root / "build/android-signing/debug.keystore"
    value = env.get("QUALIFICATION_ANDROID_KEYSTORE", "")
    fingerprint = env.get("QUALIFICATION_ANDROID_CERT_SHA256", "")
    if value != str(expected_path) or not re.fullmatch(r"[0-9a-fA-F]{64}", fingerprint):
        raise RuntimeError("Pinned QA debug keystore and certificate SHA-256 are required; no signer generation fallback")
    if any(path.is_symlink() for path in (expected_path, *expected_path.parents)):
        raise RuntimeError("QA debug keystore path contains a symlink")
    info = expected_path.stat()
    if (not stat.S_ISREG(info.st_mode) or stat.S_IMODE(info.st_mode) != 0o600
            or info.st_uid != os.getuid() or not 0 < info.st_size <= 128 * 1024):
        raise RuntimeError("QA debug keystore must be a bounded owner-only regular file")
    return expected_path, fingerprint.lower()


def apk_signer_sha256(log: str) -> str:
    counts = re.findall(r"(?m)^Number of signers:[ \t]*(\d+)[ \t]*\r?$", log)
    certificates = [line.strip() for line in log.splitlines()
                    if "certificate SHA-256 digest:" in line]
    if counts != ["1"] or len(certificates) != 1:
        raise RuntimeError("Debug APK must have exactly one verified signing certificate")
    # Build-tools 36 labels the signer by number; 37 labels this debug V2 signer
    # by scheme. Never substitute a public-key digest or ignore extra certificates.
    match = re.fullmatch(
        r"(?:Signer #1 certificate|V2 Signer: certificate) SHA-256 digest:[ \t]*([0-9a-fA-F]{64})",
        certificates[0])
    if match is None:
        raise RuntimeError("Unsupported debug APK signing certificate report")
    return match[1].lower()


def cargo_proxy(real_cargo: str) -> str:
    # cargo-ndk executes cargo again. Both entry and nested build/check invocations
    # pass this proxy; repeated --locked is avoided. No Cargo.toml/lock is changed.
    return ("#!/usr/bin/env python3\n"
            "import os, sys\n"
            "args = sys.argv[1:]\n"
            "if any(x in ('build', 'check', 'test', 'clippy', 'rustc') for x in args):\n"
            "    if '--locked' not in args and '--frozen' not in args:\n"
            "        args.append('--locked')\n"
            "os.execv(" + repr(real_cargo) + ", [" + repr(real_cargo) + "] + args)\n")


def test_summary(paths: list[Path]) -> dict:
    if not paths:
        raise RuntimeError("JVM test task emitted no XML test results")
    summary = dict(tests=0, failures=0, errors=0, skipped=0, suites=0)
    for path in paths:
        document = ET.parse(path).getroot()
        suites = [document] if document.tag == "testsuite" else document.findall("testsuite")
        for suite in suites:
            summary["suites"] += 1
            for key in ("tests", "failures", "errors", "skipped"):
                summary[key] += int(suite.attrib.get(key, "0"))
    if summary["tests"] <= summary["skipped"] or summary["failures"] or summary["errors"]:
        raise RuntimeError("JVM tests did not succeed: " + json.dumps(summary, sort_keys=True))
    return summary


def dependency_summary(path: Path) -> dict:
    records = [json.loads(line) for line in path.read_text().splitlines() if line]
    policies = [x for x in records if x.get("type") == "policy"]
    components = [x for x in records if x.get("type") == "component"]
    artifacts = [x for x in records if x.get("type") == "artifact"]
    if not policies or not components or not artifacts:
        raise RuntimeError("Missing resolved Gradle dependency evidence")
    if any(x.get("dynamicVersions") != "rejected" or x.get("changingModules") != "rejected"
           for x in policies):
        raise RuntimeError("Gradle dependency policy was not applied")
    for item in artifacts:
        if not re.fullmatch(r"[0-9a-f]{64}", item.get("sha256", "")) or item.get("bytes", 0) <= 0:
            raise RuntimeError("Invalid resolved Gradle artifact hash")
    return {"records": len(records), "components": len(components), "artifacts": len(artifacts),
            "sha256": sha_file(path), "lockfiles": "not-generated"}


def validate_apk(path: Path, project: str) -> None:
    with zipfile.ZipFile(path) as archive:
        if archive.testzip() is not None or "AndroidManifest.xml" not in archive.namelist():
            raise RuntimeError("Invalid APK: " + str(path))
        if project == "centeral":
            bridges = [name for name in archive.namelist()
                       if name.startswith("lib/") and name.endswith("/libcenteral_android_bridge.so")]
            if bridges != ["lib/arm64-v8a/libcenteral_android_bridge.so"]:
                raise RuntimeError("Provider APK does not contain exactly the requested arm64 bridge")


def run(root: Path, evidence: Path) -> dict:
    root = Path(root).resolve()
    evidence = contained(root, Path(evidence))
    evidence.relative_to(root / "build")
    evidence.mkdir(parents=True, exist_ok=True)
    receipt_path = evidence / "android-build.json"
    if receipt_path.exists():
        raise RuntimeError("Android build evidence already exists")
    manifest = root / "source-snapshot.json"
    receipt = {
        "schema": 1, "status": "running", "started_unix": time.time(),
        "source_manifest_sha256": sha_file(manifest), "artifacts": [], "commands": [],
        "tests": [], "dependencies": [],
        "configuration": {
            "projects": list(PROJECTS), "abi": "arm64-v8a", "rust_target": RUST_TARGET,
            "sdk_packages": list(SDK_PACKAGES), "ndk": NDK_VERSION, "jdk": 21,
            "gradle": "9.7.1", "cargo_ndk": "4.1.2", "gradle_workers": 2,
            "gradle_heap_mib": 2048, "kotlin_compiler": "in-process",
            "cargo_locked_proxy": True, "gradle_lockfiles": "not-generated",
            "release_jvm_test_opt_in": "android.onlyEnableUnitTestForTheTestedBuildType=false",
        },
    }
    write_json(receipt_path, receipt)

    def command(name: str, argv: list[str], env: dict, timeout: int = 2400,
                input_data: bytes | None = None, cwd: Path | None = None) -> dict:
        name = "android-" + name
        record_path = Path(os.environ["QUALIFICATION_EVIDENCE"]) / (name + ".json")
        try:
            options = {} if input_data is None else {"input_data": input_data}
            record = run_command(name, argv, cwd=cwd or root, env=env, timeout=timeout, **options)
        finally:
            if record_path.is_file():
                receipt["commands"].append(artifact(root, record_path, kind="command-receipt"))
                write_json(receipt_path, receipt)
        return record

    try:
        env = os.environ.copy()
        if Path(env["QUALIFICATION_ROOT"]).resolve() != root:
            raise RuntimeError("Shared command root differs from Android snapshot root")
        for key, suffix in (("CARGO_HOME", "cargo-home"), ("CARGO_TARGET_DIR", "target"),
                            ("GRADLE_USER_HOME", "gradle-home"), ("TMPDIR", "tmp"),
                            ("ANDROID_USER_HOME", "android-user-home")):
            expected = root / "build" / suffix
            expected.mkdir(parents=True, exist_ok=True)
            if key in env and Path(env[key]).resolve() != expected:
                raise RuntimeError(key + " must resolve from snapshot root")
            env[key] = str(expected)
        env.update(CARGO_BUILD_JOBS="2", PYTHONDONTWRITEBYTECODE="1")
        sdk = Path(env.get("ANDROID_SDK_ROOT") or env.get("ANDROID_HOME") or "").resolve()
        if not sdk.is_dir() or sdk == root:
            raise RuntimeError("Runner Android SDK must be explicitly configured")
        sdkmanager = sdk / "cmdline-tools/latest/bin/sdkmanager"
        if not sdkmanager.is_file():
            raise RuntimeError("Runner SDK command-line tools are missing")
        env.update(ANDROID_HOME=str(sdk), ANDROID_SDK_ROOT=str(sdk),
                   ANDROID_NDK_HOME=str(sdk / "ndk" / NDK_VERSION),
                   ANDROID_NDK_ROOT=str(sdk / "ndk" / NDK_VERSION))
        real_cargo = shutil.which("cargo", path=env["PATH"])
        gradle = shutil.which("gradle", path=env["PATH"])
        if not real_cargo or not gradle:
            raise RuntimeError("Pinned Cargo and Gradle must be installed by the workflow")
        java_home = Path(env["JAVA_HOME"])
        java_release = (java_home / "release").read_text()
        if not re.search(r'^JAVA_VERSION="21(?:\.|")', java_release, flags=re.MULTILINE):
            raise RuntimeError("Hosted Android build requires JDK 21")
        keystore, cert_sha256 = signing_input(root, env)
        env["QUALIFICATION_ANDROID_KEYSTORE"] = str(keystore)
        env["QUALIFICATION_ANDROID_CERT_SHA256"] = cert_sha256
        certificate = evidence / "signing/qa-debug-certificate.der"
        certificate.parent.mkdir(parents=True, exist_ok=True)
        command("debug-signing-certificate", [str(java_home / "bin/keytool"),
                "-J-Xmx128m", "-J-XX:ActiveProcessorCount=1", "-exportcert",
                "-keystore", str(keystore), "-storetype", SIGNING_STORE_TYPE,
                "-alias", SIGNING_ALIAS, "-storepass", "android", "-file", str(certificate)], env)
        if sha_file(certificate) != cert_sha256:
            raise RuntimeError("QA debug signing certificate does not match the pinned session identity")
        receipt["debug_signing"] = {
            "certificate_sha256": cert_sha256, "alias": SIGNING_ALIAS,
            "store_type": SIGNING_STORE_TYPE, "debug_only": True,
            "certificate": artifact(root, certificate, kind="public-signing-certificate"),
            "key_source": "private-actions-session-secret", "generation_fallback": False,
        }
        write_json(receipt_path, receipt)
        versions = command("gradle-version", [gradle, "--version", "--no-daemon"], env)
        version_log = (root / versions["log"]).read_text(errors="replace")
        if not re.search(r"(?m)^Gradle 9\.7\.1\s*$", version_log):
            raise RuntimeError("Unexpected Gradle version")
        command("java-version", [str(java_home / "bin/java"), "-version"], env)
        command("cargo-version", [real_cargo, "--version"], env)
        command("sdk-licenses", [str(sdkmanager), "--sdk_root=" + str(sdk), "--licenses"],
                env, timeout=120, input_data=b"y\n" * 256)
        command("sdk-packages", [str(sdkmanager), "--sdk_root=" + str(sdk),
                                 "--install", *SDK_PACKAGES], env)
        for relative in ("platforms/android-37.2/android.jar", "platforms/android-37.1/android.jar",
                         "build-tools/37.0.0/aapt2", "build-tools/36.0.0/aapt2",
                         "ndk/" + NDK_VERSION + "/source.properties"):
            if not (sdk / relative).is_file():
                raise RuntimeError("SDK install omitted " + relative)
        ndk_properties = (sdk / "ndk" / NDK_VERSION / "source.properties").read_text()
        if not re.search(r"Pkg\.Revision\s*=\s*" + re.escape(NDK_VERSION) + r"\s*$",
                         ndk_properties, re.MULTILINE):
            raise RuntimeError("Installed NDK revision does not match requested revision")
        tools = root / "build/android-tools"
        tools.mkdir(parents=True, exist_ok=True)
        command("cargo-ndk-install", [real_cargo, "install", "cargo-ndk", "--version", "4.1.2",
                                    "--locked", "--root", str(tools)], env)
        proxy_bin = tools / "bin"
        proxy = proxy_bin / "cargo"
        proxy.write_text(cargo_proxy(real_cargo))
        proxy.chmod(0o755)
        env["PATH"] = str(proxy_bin) + os.pathsep + env["PATH"]
        env["CARGO"] = str(proxy)
        receipt["cargo_proxy"] = artifact(root, proxy, kind="build-policy")
        ndk_version = command("cargo-ndk-version", [str(proxy_bin / "cargo-ndk"), "--version"], env)
        if not re.search(r"(?m)^cargo-ndk 4\.1\.2\s*$",
                         (root / ndk_version["log"]).read_text(errors="replace")):
            raise RuntimeError("Unexpected cargo-ndk version")
        receipt["cargo_ndk_tool"] = artifact(root, proxy_bin / "cargo-ndk", kind="build-tool")
        command("rust-target", ["rustup", "target", "add", RUST_TARGET], env)
        init = Path(__file__).resolve().with_name("android_dependency_receipts.init.gradle")
        if not init.is_file():
            raise RuntimeError("Android dependency receipt init script is missing")
        receipt["dependency_policy_sha256"] = sha_file(init)
        for project in PROJECTS:
            project_dir = root / project
            # cargo-ndk resolves its own metadata from cwd before forwarding
            # the check arguments; --manifest-path alone does not select it.
            command(project + "-rust-android-cfg",
                    [str(proxy), "ndk", "-t", "arm64-v8a", "check",
                     "--manifest-path", str(project_dir / "Cargo.toml"),
                     "-p", CFG_PACKAGES[project], "--locked"], env, cwd=project_dir)
            android = project_dir / "android"
            common = [
                gradle, "--project-dir", str(android), "--no-daemon", "--max-workers=2",
                "--no-configuration-cache", "--no-build-cache", "--console=plain", "--stacktrace",
                "-Dorg.gradle.jvmargs=-Xmx2048m -XX:MaxMetaspaceSize=512m -XX:ActiveProcessorCount=2 -Dfile.encoding=UTF-8",
                "-Dorg.gradle.parallel=false", "-Pkotlin.compiler.execution.strategy=in-process",
                "-Pkotlin.incremental=false", "-PcenteralAndroidAbi=arm64-v8a",
                "--init-script", str(init),
            ]

            def gradle_command(phase: str, args: list[str], allow_lint_failure: bool = False) -> dict:
                dependencies = evidence / "dependencies" / (project + "-" + phase + ".ndjson")
                dependencies.parent.mkdir(parents=True, exist_ok=True)
                if dependencies.exists():
                    raise RuntimeError("Dependency evidence already exists")
                gradle_env = dict(env, QUALIFICATION_ANDROID_DEPENDENCIES=str(dependencies))
                try:
                    record = command(project + "-" + phase, common + args, gradle_env)
                except CommandExitError as failure:
                    if not allow_lint_failure or phase != "lint-debug" or failure.record["exit_code"] != 1:
                        raise
                    record = failure.record
                summary = dependency_summary(dependencies)
                receipt["dependencies"].append(
                    artifact(root, dependencies, kind="gradle-dependencies", project=project,
                             phase=phase, summary=summary))
                write_json(receipt_path, receipt)
                return record

            def tests(phase: str, variant: str, focused: bool = False) -> None:
                task = ":app:test" + variant.capitalize() + "UnitTest"
                args = [task, "--rerun"]
                if variant == "release":
                    # AGP 9 defaults host tests to the tested (debug) build type.
                    # Opt in for this test invocation only; APK assembly and the
                    # checked-in build DSL retain their normal variant settings.
                    args.insert(0, "-Pandroid.onlyEnableUnitTestForTheTestedBuildType=false")
                if focused:
                    for class_name in FOCUSED[project]:
                        args.extend(("--tests", "com.smallthingz." + project + "." + class_name))
                gradle_command(phase, args)
                xmls = sorted((android / "app/build/test-results" / task.split(":")[-1]).glob("TEST-*.xml"))
                summary = test_summary(xmls)
                output = evidence / "test-results" / project / phase
                output.mkdir(parents=True, exist_ok=True)
                reports = []
                for source in xmls:
                    destination = output / source.name
                    shutil.copyfile(source, destination)
                    reports.append(artifact(root, destination, kind="jvm-test-report"))
                receipt["tests"].append(dict(project=project, phase=phase, variant=variant,
                                             focused=focused, summary=summary, reports=reports))
                write_json(receipt_path, receipt)

            for variant in ("debug", "release"):
                output = android / "app/build/outputs/apk" / variant
                if list(output.glob("*.apk")):
                    raise RuntimeError("Stale APK output before " + project + " " + variant)
                gradle_command("assemble-" + variant, [":app:assemble" + variant.capitalize()])
                apks = sorted(output.glob("*.apk"))
                if len(apks) != 1:
                    raise RuntimeError("Expected exactly one " + project + " " + variant + " APK")
                validate_apk(apks[0], project)
                signing_metadata = {}
                if variant == "debug":
                    build_tools = "37.0.0" if project == "centeral" else "36.0.0"
                    verified = command(project + "-debug-apk-signer", [
                        str(sdk / "build-tools" / build_tools / "apksigner"),
                        "verify", "--verbose", "--print-certs", str(apks[0])], env)
                    actual_cert_sha256 = apk_signer_sha256(
                        (root / verified["log"]).read_text(errors="replace"))
                    if actual_cert_sha256 != cert_sha256:
                        raise RuntimeError("Debug APK signer differs from pinned QA session identity")
                    signing_metadata["signer_certificate_sha256"] = actual_cert_sha256
                destination = evidence / "artifacts" / project / variant / apks[0].name
                destination.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(apks[0], destination)
                receipt["artifacts"].append(
                    artifact(root, destination, project=project, kind="apk", variant=variant,
                             **signing_metadata))
                write_json(receipt_path, receipt)
                if variant == "debug":
                    tests("jvm-focused", variant, focused=True)
                tests("jvm-all-" + variant, variant)
            if any(path.exists() or path.is_symlink() for path in lint_report_paths(android)):
                raise RuntimeError("Stale lint reports before " + project)
            lint_record = gradle_command("lint-debug", [":app:lintDebug"], allow_lint_failure=True)
            lint = collect_lint_reports(root, evidence, android, project, lint_record)
            receipt.setdefault("lint", []).append(lint)
            write_json(receipt_path, receipt)
        if len(receipt["artifacts"]) != 6 or len(receipt["tests"]) != 9:
            raise RuntimeError("Android qualification matrix is incomplete")
        if len(receipt.get("lint", [])) != 3:
            raise RuntimeError("Android lint matrix is incomplete")
        lint_failed = [item["project"] for item in receipt["lint"] if item["status"] == "failed"]
        if lint_failed:
            raise RuntimeError("Android lint findings in: " + ", ".join(lint_failed))
        receipt["status"] = "success"
    except BaseException as error:
        receipt["status"] = "failed"
        receipt["error"] = type(error).__name__ + ": " + str(error)
        raise
    finally:
        receipt["finished_unix"] = time.time()
        write_json(receipt_path, receipt)
    return receipt


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", type=Path, default=Path.cwd())
    parser.add_argument("--evidence", type=Path)
    args = parser.parse_args()
    root = args.root.resolve()
    run(root, args.evidence or root / "build/evidence/android")
    return 0


if __name__ == "__main__":
    sys.exit(main())
