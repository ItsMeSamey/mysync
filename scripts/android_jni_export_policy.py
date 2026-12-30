"""Verify the exact production Android JNI surface from packaged bytes, not R8 guesses."""
from pathlib import Path
import re
import struct

PREFIX = b"Lcom/smallthingz/centeral/"
JNI_PREFIX = "Java_com_smallthingz_centeral_"
ALLOWLIST = Path(__file__).with_name("android_release_jni_exports.txt")


def require(ok, message):
    if not ok:
        raise ValueError(message)


def dex_native_exports(data):
    require(len(data) >= 112 and data[:4] == b"dex\n", "Invalid DEX header")
    def u32(at):
        require(0 <= at <= len(data)-4, "DEX field outside file")
        return struct.unpack_from("<I", data, at)[0]
    require(u32(32) == len(data) and u32(40) == 0x12345678, "Invalid DEX size/order")
    def table(count, offset, stride):
        require(offset <= len(data) and count <= (len(data)-offset)//stride, "DEX table outside file")
        return range(offset, offset+count*stride, stride)
    def leb(at):
        value = 0
        for shift in range(0, 35, 7):
            require(at < len(data), "Truncated DEX class data")
            byte = data[at]; at += 1
            value |= (byte & 127) << shift
            if byte < 128:
                require(value <= 0xffffffff, "Invalid DEX ULEB128")
                return value, at
        raise ValueError("Invalid DEX ULEB128")
    strings = []
    for slot in table(u32(56), u32(60), 4):
        start = u32(slot); _, start = leb(start)
        end = data.find(b"\0", start)
        require(end >= start, "Unterminated DEX string")
        strings.append(data[start:end])
    types = []
    for slot in table(u32(64), u32(68), 4):
        index = u32(slot); require(index < len(strings), "Invalid DEX type")
        types.append(strings[index])
    methods = []
    for slot in table(u32(88), u32(92), 8):
        owner, _, name = struct.unpack_from("<HHI", data, slot)
        require(owner < len(types) and name < len(strings), "Invalid DEX method")
        methods.append((types[owner], strings[name]))
    exports = set()
    for slot in table(u32(96), u32(100), 32):
        owner = u32(slot); require(owner < len(types), "Invalid DEX class")
        descriptor = types[owner]; at = u32(slot+24)
        if not at or not descriptor.startswith(PREFIX):
            continue
        counts = []
        for _ in range(4):
            value, at = leb(at); counts.append(value)
        require(sum(counts) <= len(data)-at, "Invalid DEX class member count")
        for count in counts[:2]:
            for _ in range(count):
                _, at = leb(at); _, at = leb(at)
        for count in counts[2:]:
            index = 0
            for _ in range(count):
                delta, at = leb(at); index += delta
                flags, at = leb(at); _, at = leb(at)
                require(index < len(methods) and methods[index][0] == descriptor, "Invalid DEX method owner")
                if not flags & 0x100:  # ACC_NATIVE
                    continue
                method = methods[index][1]
                # All Main JNI names are a deliberately small ASCII, non-overloaded
                # ABI. Fail closed if a future name needs a long JNI signature.
                require(re.fullmatch(rb"L[A-Za-z0-9_/]+;", descriptor) and re.fullmatch(rb"[A-Za-z0-9_]+", method), "Unexpected Main JNI name")
                cls = descriptor[1:-1].decode().replace("_", "_1").replace("/", "_")
                name = "Java_" + cls + "_" + method.decode().replace("_", "_1")
                require(name not in exports, "Overloaded Main JNI native method")
                exports.add(name)
    return exports


def elf_jni_exports(data):
    require(len(data) >= 52 and data[:4] == b"\x7fELF" and data[5] == 1, "Invalid JNI ELF header/order")
    if data[4] == 2:
        header = struct.unpack_from("<16sHHIQQQIHHHHHH", data)
        fmt, sym, symsize = "<IIQQQQIIQQ", "<IBBHQQ", 24
    elif data[4] == 1:
        header = struct.unpack_from("<16sHHIIIIIHHHHHH", data)
        fmt, sym, symsize = "<IIIIIIIIII", "<IIIBBH", 16
    else:
        raise ValueError("Unexpected JNI ELF class")
    shoff, entsize, count = header[6], header[11], header[12]
    require(entsize == struct.calcsize(fmt) and shoff <= len(data) and count <= (len(data)-shoff)//entsize, "Invalid JNI ELF section table")
    sections = [struct.unpack_from(fmt, data, shoff+i*entsize) for i in range(count)]
    def section(s):
        at, size = s[4:6]
        require(at <= len(data) and size <= len(data)-at, "JNI ELF section outside file")
        return data[at:at+size]
    dyn = [s for s in sections if s[1] == 11]  # SHT_DYNSYM
    require(len(dyn) == 1 and dyn[0][6] < len(sections) and dyn[0][9] == symsize, "Invalid JNI dynamic symbol table")
    symbols = section(dyn[0]); names = section(sections[dyn[0][6]])
    require(len(symbols)%symsize == 0, "Truncated JNI dynamic symbol")
    result = set()
    for at in range(0, len(symbols), symsize):
        s = struct.unpack_from(sym, symbols, at)
        name, info, other, ndx = (s[0], s[1], s[2], s[3]) if data[4] == 2 else (s[0], s[3], s[4], s[5])
        require(name < len(names), "Invalid JNI dynamic symbol name")
        end = names.find(b"\0", name); require(end >= name, "Unterminated JNI dynamic symbol name")
        raw = names[name:end]
        if raw.startswith(JNI_PREFIX.encode()) and ndx and info>>4 in (1, 2) and other&3 in (0, 3):
            result.add(raw.decode("ascii"))
    return result


def verify_release_jni(apk, elf, allowlist=ALLOWLIST):
    expected = allowlist.read_text().splitlines()
    require(expected == sorted(set(expected)) and expected and all(re.fullmatch(JNI_PREFIX+r"[A-Za-z0-9_]+", x) for x in expected), "Invalid release JNI allowlist")
    actual = set()
    dex = sorted(name for name in apk.namelist() if re.fullmatch(r"classes(?:(?:[2-9]|[1-9][0-9]+))?\.dex", name))
    require("classes.dex" in dex and len(dex) == len(set(dex)), "Missing or duplicate packaged DEX")
    for name in dex:
        found = dex_native_exports(apk.read(name))
        require(not actual & found, "Duplicate native method across packaged DEX")
        actual.update(found)
    compiled = elf_jni_exports(elf)
    require(actual == set(expected), "Release DEX Main JNI methods differ from reviewed allowlist")
    require(compiled == actual, "Release JNI ELF exports differ from actual DEX native methods")
    return len(actual)


def main():
    import argparse
    import zipfile
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--apk", type=Path, required=True)
    parser.add_argument("--abi", choices=("arm64-v8a", "armeabi-v7a", "x86", "x86_64"), required=True)
    args = parser.parse_args()
    with zipfile.ZipFile(args.apk) as archive:
        bridges = [name for name in archive.namelist() if re.fullmatch(r"lib/[^/]+/libcenteral_android_bridge\.so", name)]
        require(bridges == [f"lib/{args.abi}/libcenteral_android_bridge.so"], "Expected exact single packaged Main JNI bridge")
        count = verify_release_jni(archive, archive.read(bridges[0]))
        print(f"Exact release DEX and JNI ELF native exports: {count}")


if __name__ == "__main__":
    main()
