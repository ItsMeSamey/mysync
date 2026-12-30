"""Structural fixtures for the strict packaging gate (not Android runtime evidence)."""
import io
from pathlib import Path
import struct
import tempfile
import unittest
import zipfile
from android_jni_export_policy import dex_native_exports, elf_jni_exports, verify_release_jni

SYMBOL = "Java_com_smallthingz_centeral_Fixture_call"
EXTRA = "Java_com_smallthingz_centeral_Fixture_unused"


def dex(native=True):
    # Minimal structural tables consumed by the gate. No actual bytecode or APK.
    out = bytearray(112 + 8 + 4 + 8 + 32)
    out[:8] = b"dex\n035\0"
    def put(at, x): struct.pack_into("<I", out, at, x)
    put(40, 0x12345678)
    put(56, 2); put(60, 112); put(64, 1); put(68, 120)
    put(88, 1); put(92, 124); put(96, 1); put(100, 132)
    put(120, 0); struct.pack_into("<HHI", out, 124, 0, 0, 1)
    put(132, 0); put(156, len(out))
    # static/instance fields 0, direct methods 1, virtual 0. delta0,
    # ACC_NATIVE encoded ULEB128 0x80 0x02, code_offset0.
    out.extend(b"\0\0\1\0\0" + (b"\x80\x02" if native else b"\0") + b"\0")
    for i, value in enumerate((b"Lcom/smallthingz/centeral/Fixture;", b"call")):
        put(112+i*4, len(out)); out.extend(bytes([len(value)])+value+b"\0")
    put(32, len(out)); return bytes(out)


def elf(symbols):
    names = b"\0"; table = bytes(24)
    for name in symbols:
        at = len(names); names += name.encode()+b"\0"
        table += struct.pack("<IBBHQQ", at, 0x12, 0, 1, 1, 1)
    name_at = 64; sym_at = name_at+len(names); shoff = sym_at+len(table)
    header = struct.pack("<16sHHIQQQIHHHHHH", b"\x7fELF\x02\x01\x01"+b"\0"*9, 3, 183, 1, 0, 0, shoff, 0, 64, 0, 0, 64, 3, 0)
    section = lambda typ, at, size, link, entsize: struct.pack("<IIQQQQIIQQ", 0,typ,0,0,at,size,link,0,1,entsize)
    return header+names+table+bytes(64)+section(3,name_at,len(names),0,0)+section(11,sym_at,len(table),1,24)


class ExportPolicyTests(unittest.TestCase):
    def verify(self, data, compiled, expected=(SYMBOL,)):
        with tempfile.TemporaryDirectory() as tmp:
            allow = Path(tmp)/"allow.txt"; allow.write_text("\n".join(expected)+"\n")
            b = io.BytesIO()
            with zipfile.ZipFile(b,"w") as z: z.writestr("classes.dex",data)
            with zipfile.ZipFile(b) as z: return verify_release_jni(z,compiled,allow)
    def test_exact_dex_elf_and_allowlist(self):
        self.assertEqual(dex_native_exports(dex()),{SYMBOL})
        self.assertEqual(elf_jni_exports(elf([SYMBOL])),{SYMBOL})
        self.assertEqual(self.verify(dex(),elf([SYMBOL])),1)
    def test_any_removed_or_extra_symbol_fails(self):
        for symbols in ([],[SYMBOL,EXTRA]):
            with self.subTest(symbols=symbols), self.assertRaisesRegex(ValueError,"ELF exports differ"):
                self.verify(dex(),elf(symbols))
        with self.assertRaisesRegex(ValueError,"DEX Main JNI methods differ"):
            self.verify(dex(False),elf([SYMBOL]))
    def test_unexpected_native_method_allowlist_fails(self):
        with self.assertRaisesRegex(ValueError,"DEX Main JNI methods differ"):
            self.verify(dex(),elf([SYMBOL]),(SYMBOL,EXTRA))
    def test_invalid_tables_fail_closed(self):
        with self.assertRaises(ValueError): dex_native_exports(dex()[:-1])
        with self.assertRaises(ValueError): elf_jni_exports(elf([SYMBOL])[:-1])
