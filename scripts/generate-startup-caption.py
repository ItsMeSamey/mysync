#!/usr/bin/env python3
"""Regenerate the font-free startup caption. Requires FontTools and libharfbuzz."""
from pathlib import Path
import argparse
import ctypes
import ctypes.util
import hashlib
import math

from fontTools.pens.basePen import BasePen
from fontTools.pens.transformPen import TransformPen
from fontTools.ttLib import TTFont

CAPTION = "Starting Centeral\u2026"
FONT_SHA256 = "cd2f8455099d37a7962b71dac82e9af434b7095f18c28d507c6f951eae25470a"
SIZE = 24.0
HEIGHT = 32.0
BASELINE = 24.0

class GlyphInfo(ctypes.Structure):
    _fields_ = [(name, ctypes.c_uint32) for name in
                ("codepoint", "mask", "cluster", "var1", "var2")]

class GlyphPosition(ctypes.Structure):
    _fields_ = [(name, ctypes.c_int32) for name in
                ("x_advance", "y_advance", "x_offset", "y_offset")] + [
                    ("var", ctypes.c_uint32)]

def shape(raw, text):
    library = ctypes.util.find_library("harfbuzz")
    if library is None:
        raise RuntimeError("libharfbuzz is required to regenerate the caption")
    hb = ctypes.CDLL(library)
    ptr = ctypes.c_void_p
    signatures = {
        "hb_blob_create": (ptr, [ctypes.c_char_p, ctypes.c_uint, ctypes.c_int, ptr, ptr]),
        "hb_face_create": (ptr, [ptr, ctypes.c_uint]),
        "hb_font_create": (ptr, [ptr]),
        "hb_ot_font_set_funcs": (None, [ptr]),
        "hb_buffer_create": (ptr, []),
        "hb_buffer_add_utf8": (None, [ptr, ctypes.c_char_p, ctypes.c_int, ctypes.c_uint, ctypes.c_int]),
        "hb_buffer_guess_segment_properties": (None, [ptr]),
        "hb_shape": (None, [ptr, ptr, ptr, ctypes.c_uint]),
        "hb_buffer_get_glyph_infos": (ctypes.POINTER(GlyphInfo), [ptr, ctypes.POINTER(ctypes.c_uint)]),
        "hb_buffer_get_glyph_positions": (ctypes.POINTER(GlyphPosition), [ptr, ctypes.POINTER(ctypes.c_uint)]),
    }
    for name in ("hb_buffer_destroy", "hb_font_destroy", "hb_face_destroy", "hb_blob_destroy"):
        signatures[name] = (None, [ptr])
    for name, (result, arguments) in signatures.items():
        function = getattr(hb, name)
        function.restype = result
        function.argtypes = arguments
    # DUPLICATE makes the blob own its bytes independently of the Python buffer.
    blob = hb.hb_blob_create(raw, len(raw), 0, None, None)
    face = hb.hb_face_create(blob, 0)
    font = hb.hb_font_create(face)
    buffer = hb.hb_buffer_create()
    try:
        hb.hb_ot_font_set_funcs(font)
        encoded = text.encode("utf-8")
        hb.hb_buffer_add_utf8(buffer, encoded, len(encoded), 0, len(encoded))
        hb.hb_buffer_guess_segment_properties(buffer)
        hb.hb_shape(font, buffer, None, 0)
        count = ctypes.c_uint()
        infos = hb.hb_buffer_get_glyph_infos(buffer, ctypes.byref(count))
        positions = hb.hb_buffer_get_glyph_positions(buffer, ctypes.byref(count))
        return [(infos[i].codepoint, positions[i].x_advance,
                 positions[i].y_advance, positions[i].x_offset,
                 positions[i].y_offset) for i in range(count.value)]
    finally:
        hb.hb_buffer_destroy(buffer)
        hb.hb_font_destroy(font)
        hb.hb_face_destroy(face)
        hb.hb_blob_destroy(blob)

def number(value):
    value = round(value, 3)
    return f"{0.0 if value == 0 else value:.3f}"

class OutlinePen(BasePen):
    def __init__(self, glyphs):
        super().__init__(glyphs)
        self.svg = []
        self.points = []

    def _moveTo(self, p):
        self.points.append(p)
        self.svg.append(f"M{number(p[0])},{number(p[1])}")

    def _lineTo(self, p):
        self.points.append(p)
        self.svg.append(f"L{number(p[0])},{number(p[1])}")

    def _qCurveToOne(self, a, p):
        self.points.extend((a, p))
        self.svg.append(f"Q{number(a[0])},{number(a[1])} {number(p[0])},{number(p[1])}")

    def _curveToOne(self, a, b, p):
        self.points.extend((a, b, p))
        self.svg.append(f"C{number(a[0])},{number(a[1])} {number(b[0])},{number(b[1])} {number(p[0])},{number(p[1])}")

    def _closePath(self):
        self.svg.append("Z")

    def _endPath(self):
        raise ValueError("Font contours must be closed")

def main():
    root = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--font", type=Path, default=root / "assets/SpaceGrotesk.ttf")
    parser.add_argument("--output-dir", type=Path, default=root / "assets")
    args = parser.parse_args()
    raw = args.font.read_bytes()
    if hashlib.sha256(raw).hexdigest() != FONT_SHA256:
        raise ValueError("Review the changed bundled font before regenerating outlines")
    font = TTFont(args.font)
    if "fvar" in font:
        raise ValueError("The caption requires the bundled static Regular face")
    scale = SIZE / font["head"].unitsPerEm
    glyphs = font.getGlyphSet()
    order = font.getGlyphOrder()
    pen = OutlinePen(glyphs)
    x = y = 0
    for glyph, dx, dy, ox, oy in shape(raw, CAPTION):
        if glyph == 0:
            raise ValueError("Caption contains a missing glyph")
        glyphs[order[glyph]].draw(TransformPen(
            pen, (scale, 0, 0, -scale, 1 + (x + ox) * scale,
                  BASELINE - (y + oy) * scale)))
        x += dx
        y += dy
    width = math.ceil(x * scale + 2)
    if not all(0 <= px <= width and 0 <= py <= HEIGHT for px, py in pen.points):
        raise ValueError("Caption outline exceeds its logical layout bounds")
    header = (
        "<!-- Generated by scripts/generate-startup-caption.py. Do not edit by hand.\n"
        "Visible caption: Starting Centeral... (the final glyph is U+2026).\n"
        "Space Grotesk Regular; Copyright 2020 The Space Grotesk Project Authors.\n"
        "Source license: assets/OFL-SpaceGrotesk.txt (SIL OFL 1.1).\n"
        f"Font SHA256: {FONT_SHA256} -->\n"
    )
    args.output_dir.mkdir(parents=True, exist_ok=True)
    (args.output_dir / "startup-caption.svg").write_text(
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{HEIGHT}" viewBox="0 0 {width} {HEIGHT}">\n'
        f'{header}<path d="{" ".join(pen.svg)}" fill="#000"/>\n</svg>\n',
        encoding="utf-8", newline="\n")
    print(f"Generated {width} x {HEIGHT:g} caption; {len(pen.svg)} path operations.")

if __name__ == "__main__":
    main()
