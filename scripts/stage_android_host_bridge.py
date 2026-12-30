"""Stage only Main's host bridge; the separate notice collector is the authority for its origin."""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys

from android_bridge_recipe import ANDROID_API, PACKAGE, VARIANTS, build_recipe, cargo_args


ROOT = Path(__file__).resolve().parents[1]
COLLECT = [sys.executable, "-B", str(ROOT / "scripts/android_rust_jni_notices.py")]
LIB = "libcenteral_android_bridge.so"
TAGS = {"arm64-v8a": "Arm64V8a", "armeabi-v7a": "ArmeabiV7a", "x86": "X86", "x86_64": "X86_64"}
ARGS = {variant: cargo_args(variant) for variant in VARIANTS}


def require(ok, message):
    if not ok:
        raise ValueError(message)


def direct(p):
    require(p.is_absolute() and p.resolve() == p, f"not a direct path: {p}")
    return p


def regular(p):
    direct(p)
    require(stat.S_ISREG(p.lstat().st_mode), f"not a regular file: {p}")
    return p


def digest(p):
    with regular(p).open("rb") as stream:
        h = hashlib.sha256()
        for block in iter(lambda: stream.read(1 << 20), b""):
            h.update(block)
        return h.hexdigest()


def inventory(d):
    direct(d)
    if not d.exists():
        return {}
    require(d.is_dir(), f"not a source directory: {d}")
    result = {}
    for child in d.iterdir():
        direct(child)
        if child.is_dir():
            result.update(inventory(child))
        else:
            require(regular(child).stat().st_nlink == 1, f"aliased output: {child}")
            result[child] = digest(child)
    return result


def write_json(p, obj):
    p.write_text(json.dumps(obj, sort_keys=True) + "\n", encoding="utf-8")


def load(p):
    return json.loads(regular(p).read_bytes())


def ident(p):
    st = regular(p).stat()
    return [st.st_dev, st.st_ino]


class Incomplete(RuntimeError):
    """Keep the one transaction and its rollback links. Never collect on a new invocation."""


def publish(work, build, changes):
    """Stage links before the first replacement. Restore exactly the completed prefix on refusal."""
    undo = work / "undo"
    new = work / "install"
    undo.mkdir()
    new.mkdir()
    rows = []
    for i, (dst, src) in enumerate(changes.items()):
        direct(dst)
        require(dst.is_relative_to(build) and not dst.is_relative_to(work), str(dst))
        dst.parent.mkdir(parents=True, exist_ok=True)
        if os.path.lexists(dst):
            regular(dst)
            if src is not None and dst.samefile(src):
                continue
        saved, staged = undo / str(i), new / str(i)
        old_id = None
        if dst.exists():
            old_id = ident(dst)
            os.link(dst, saved)
        new_id = None
        if src is not None:
            new_id = ident(src)
            os.link(src, staged)
        rows.append((dst, i, old_id, new_id))
    # Exclusive build/variant/ABI custody. Even if the process stops mid-switch, the
    # previous files and intended postimages remain named in this one bounded slot.
    write_json(work / "switch.json", [[str(d.relative_to(build)), i, a, b] for d, i, a, b in rows])
    restore = work / "restore"
    restore.mkdir()
    def current(dst):
        return ident(dst) if os.path.lexists(dst) else None
    try:
        for dst, i, old_id, new_id in rows:
            require(current(dst) == old_id, f"destination changed: {dst}")
            if new_id is None:
                dst.unlink()
            else:
                os.replace(new / str(i), dst)
        for dst, _, _, new_id in rows:
            require(current(dst) == new_id, f"incomplete publication: {dst}")
    except BaseException:
        try:
            # A syscall can take effect before the Python frame sees its return.
            for dst, i, old_id, new_id in reversed(rows):
                observed = current(dst)
                if observed == old_id:
                    continue
                require(observed == new_id, f"rollback collision: {dst}")
                if old_id is None:
                    dst.unlink()
                else:
                    temp = restore / str(i)
                    os.link(undo / str(i), temp)
                    os.replace(temp, dst)
                require(current(dst) == old_id, f"rollback identity: {dst}")
            (work / "rolled-back").touch(exist_ok=False)
        except BaseException as fault:
            raise Incomplete(f"partial edition: keep {work}, stop before any packaging") from fault
        raise


def package_copy(source, destination, library):
    # Qualification reads the original, but the AGP merge/strip pipeline must
    # never have a mutable alias of the producer or qualified historical input.
    source = regular(source)
    with source.open("rb") as inp, destination.open("xb") as out:
        shutil.copyfileobj(inp, out, 1 << 20)
    require(not destination.samefile(source) and destination.stat().st_nlink == 1 and
            destination.stat().st_size == library["bytes"] and digest(destination) == library["sha256"],
            "JNI packaging copy differs from qualified producer")



class Edition:
    def __init__(self, build, v, abi, token):
        self.build = direct(build)
        require(v in ARGS and abi in TAGS and re.fullmatch("[0-9a-f-]{36}", token), "invalid bridge scope")
        self.v, self.abi, self.token = v, abi, token
        self.slot = direct(build / ".main-host-bridge" / v / abi)
        self.work = self.slot / "pending"
        self.retained = build / "generated/rustJni" / v / abi / LIB

    def begin(self):
        self.slot.mkdir(parents=True, exist_ok=True)
        self.work.mkdir()  # never adopt, overwrite or remove an unresolved invocation
        try:
            write_json(self.work / "owner.json", self.token)
        except BaseException:
            shutil.rmtree(self.work)
            raise

    def compile(self):
        self.begin()
        try:
            before = subprocess.check_output(COLLECT + ["source-fingerprint", "--variant", self.v, "--abi", self.abi], cwd=ROOT)
            captured = json.loads(before)
            require(set(captured) == {"source", "recipe"} and
                    captured["recipe"] == build_recipe(self.abi, self.v),
                    "fresh JNI build recipe differs from collector")
            (self.work / "source-before.json").write_bytes(before)
            out = self.work / "cargo"
            out.mkdir()
            subprocess.run(["cargo", "ndk", "-t", self.abi, "--platform", str(ANDROID_API), "-o", str(out), "build", "--locked",
                            "-p", PACKAGE, *ARGS[self.v]], cwd=ROOT, check=True)
            lib = out / self.abi / LIB
            require(list(out.iterdir()) == [lib.parent] and list(direct(lib.parent).iterdir()) == [lib]
                    and regular(lib).stat().st_nlink == 1, "unexpected cargo-ndk output")
            write_json(self.work / "built.json", [ident(lib), digest(lib)])
        except BaseException:
            shutil.rmtree(self.work)
            raise

    def source_dir(self, d, kind):
        direct(d)
        generated = self.build / "generated"
        gate = "admit" + self.v.capitalize() + "RustJni" + TAGS[self.abi]
        # The AGP API can assign a task-specific directory instead of the requested default.
        require(d == generated / "hostBridge" / self.v / self.abi / kind or
                (d.is_relative_to(generated) and gate in d.relative_to(generated).parts
                 and d.relative_to(generated).parts[0] not in ("rustJni", "rustJniProvenance", "rustJniNotices", "hostBridge")), f"unscoped generated directory: {d}")
        return d

    def admit(self, jni, assets, receipt):
        if receipt is not None:
            self.begin()
        else:
            require(load(self.work / "owner.json") == self.token, "no current build ticket")
        try:
            self._admit(jni, assets, receipt)
        except BaseException:
            if not (self.work / "switch.json").exists() or (self.work / "rolled-back").is_file():
                shutil.rmtree(self.work)
            # An interrupted or ambiguous switch keeps its journal and original
            # anchors. No old output is eligible for an ordinary surrogate run.
            raise
        # Publication is now complete. A housekeeping failure is not a failed
        # compilation/qualification. Leave the residue fenced at its original name.
        try:
            shutil.rmtree(self.work)
        except OSError as error:
            print(f"Committed bridge; retain and reconcile {self.work}: {error}", file=sys.stderr)

    def _admit(self, jni, assets, receipt):
        self.source_dir(jni, "jni")
        self.source_dir(assets, "assets")
        require(not jni.is_relative_to(assets) and not assets.is_relative_to(jni), "overlapping source roots")
        state = direct(self.slot / "edition.json")
        prior = inventory(jni) | inventory(assets)
        # Reject unowned extras, including another ABI/lib. No recursive removal of
        # previous source roots, the retained variant directory, or sibling evidence.
        roots = [str(p.relative_to(self.build)) for p in (jni, assets)]
        proof = direct(self.slot / "source-before.json")
        proof_hash = digest(proof) if proof.exists() else None
        previous_files = {str(p.relative_to(self.build)): h for p, h in prior.items()}
        expected = {"version": 1, "roots": roots, "files": previous_files, "last_fresh": proof_hash}
        if state.exists():
            require(load(state) == expected and previous_files, "changed edition inputs or paths")
        else:
            require(not previous_files and proof_hash is None, "foreign generated inputs or source proof")
        canonical = direct(self.retained)
        before = self.work / "source-before.json"
        if receipt is not None:
            # Preserve the literal receipt argument for the original collector.
            # It must not itself be an output or disposable scratch operand.
            where = receipt.resolve()
            require(where not in (state, proof) and not any(where.is_relative_to(d) for d in (assets, jni, self.work)),
                    "reuse receipt overlaps this edition")
            lib = regular(canonical)
            origin = ["--reuse-receipt", str(receipt)]
        else:
            lib = self.work / "cargo" / self.abi / LIB
            require(load(self.work / "built.json") == [ident(lib), digest(lib)], "fresh candidate changed")
            if canonical.exists():
                require(regular(canonical).stat().st_nlink == 1, "aliased prior canonical: cannot replace")
            origin = ["--fresh-source", str(regular(before))]
        staged = self.work / "assets"
        subprocess.run(COLLECT + ["collect", "--variant", self.v, "--abi", self.abi, "--jni", str(lib),
                                  "--assets", str(staged), *origin], cwd=ROOT, check=True)
        manifest = load(staged / "legal/rust-jni/manifest.json")
        require(manifest["recipe"] == build_recipe(self.abi, self.v), "admitted JNI recipe differs")
        library = manifest["producer_jni"]
        require(library["filename"] == LIB and library["sha256"] == digest(lib), "different admitted JNI")
        pkg = self.work / "packaging.so"
        package_copy(lib, pkg, library)
        target = jni / self.abi / LIB
        output = {target: pkg}
        hashes = {str(target.relative_to(self.build)): library["sha256"]}
        for p, h in inventory(staged).items():
            require(p.is_relative_to(staged / "legal/rust-jni"), "unexpected collector output")
            dst = assets / p.relative_to(staged)
            output[dst] = p
            hashes[str(dst.relative_to(self.build))] = h
        state_src = self.work / "edition.json"
        write_json(state_src, dict(expected, files=hashes,
                                   last_fresh=(digest(before) if receipt is None else proof_hash)))
        changes = dict.fromkeys(prior.keys() - output.keys()) | output
        changes[state] = state_src
        if receipt is None:
            # Keep the historical per-variant proof and all sibling ABIs/names.
            changes[proof] = before
            changes[canonical] = lib  # original fresh compiled inode; switch last
        publish(self.work, self.build, changes)


def main(args):
    build, v, abi, action, *rest = args
    if action == "build":
        token, = rest
        Edition(Path(build), v, abi, token).compile()
    elif action == "admit":
        jni, assets, origin, token, *extra = rest
        require((origin == "fresh" and not extra) or (origin == "reuse" and len(extra) == 1), "JNI origin")
        Edition(Path(build), v, abi, token).admit(Path(jni), Path(assets), Path(extra[0]) if extra else None)
    else:
        raise ValueError(action)


if __name__ == "__main__":
    main(sys.argv[1:])
