#!/usr/bin/env python3
"""Prepare verified local build assets."""

from __future__ import annotations

import argparse
from collections.abc import Callable
import hashlib
from io import BytesIO
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from urllib.request import urlopen

ROOT = Path(__file__).resolve().parent.parent
FONT_PATH = Path("assets/SpaceGrotesk.ttf")
FONT_INPUT_PATH = Path("assets/source/SpaceGrotesk[wght].ttf")
FONTTOOLS_VERSION = "4.67.0"
FONT_INPUT_URL = (
    "https://raw.githubusercontent.com/floriankarsten/space-grotesk/"
    "9d2b5fabceb942f139281d5cb2f0b895add8d5f7/fonts/ttf/SpaceGrotesk%5Bwght%5D.ttf"
)
FONT_INPUT_HASH = "acad6de1fc93436f5c0f1f4137751ef04f1aea3063e7036535970ffcfbd79f72"
FONT_HASH = "cd2f8455099d37a7962b71dac82e9af434b7095f18c28d507c6f951eae25470a"
WRAPPER_PATH = Path("android/gradle/wrapper/gradle-wrapper.jar")
WRAPPER_URL = (
    "https://raw.githubusercontent.com/gradle/gradle/"
    "d536ef36a19186ccc596d8817123e5445f30fef8/gradle/wrapper/gradle-wrapper.jar"
)
WRAPPER_HASH = "498495120a03b9a6ab5d155f5de3c8f0d986a449153702fb80fc80e134484f17"
COMPANIONS = ("centeralsync", "centeralssh")
MAX_DOWNLOAD_BYTES = 1024 * 1024


def verify(data: bytes, expected: str, source: str | Path) -> bytes:
    actual = hashlib.sha256(data).hexdigest()
    if actual != expected:
        raise ValueError(f"SHA-256 mismatch for {source}: expected {expected}, got {actual}")
    return data


def download(url: str, expected: str) -> bytes:
    with urlopen(url, timeout=30) as response:
        data = response.read(MAX_DOWNLOAD_BYTES + 1)
    if len(data) > MAX_DOWNLOAD_BYTES:
        raise ValueError(f"Download exceeds {MAX_DOWNLOAD_BYTES} bytes: {url}")
    return verify(data, expected, url)


def regular_font() -> bytes:
    try:
        from fontTools import __version__
        from fontTools.ttLib import TTFont
        from fontTools.varLib.instancer import instantiateVariableFont
    except ImportError:
        __version__ = None
    if __version__ != FONTTOOLS_VERSION:
        raise ValueError(
            f"Font recovery requires FontTools {FONTTOOLS_VERSION}; "
            f"run with an isolated Python environment containing "
            f"fonttools=={FONTTOOLS_VERSION} (see README.md)"
        )

    raw = font_input()
    intermediate = BytesIO()
    with TTFont(BytesIO(raw), recalcTimestamp=False) as variable:
        with instantiateVariableFont(variable, {"wght": 400}, updateFontNames=True) as font:
            font.save(intermediate)
    output = BytesIO()
    with TTFont(intermediate, recalcTimestamp=False) as font:
        glyphs = font["glyf"]
        for name in font.getGlyphOrder():
            glyphs[name].recalcBounds(glyphs)
        font.save(output)
    return output.getvalue()


def read_verified(path: Path, expected: str) -> bytes | None:
    if path.is_symlink() or path.resolve() != path:
        raise ValueError(f"Refusing to use a symlinked asset path: {path}")
    if not path.exists():
        return None
    if not path.is_file():
        raise ValueError(f"Expected a regular file at {path}")
    return verify(path.read_bytes(), expected, path)


def verify_existing(path: Path, expected: str) -> bool:
    return read_verified(path, expected) is not None


def font_input() -> bytes:
    data = read_verified(ROOT / FONT_INPUT_PATH, FONT_INPUT_HASH)
    return download(FONT_INPUT_URL, FONT_INPUT_HASH) if data is None else data


def restore(path: Path, expected: str, produce: Callable[[], bytes]) -> None:
    if not verify_existing(path, expected):
        # Stage verified bytes beside the destination. A hard link publishes the
        # complete file atomically and cannot overwrite a concurrent writer.
        data = verify(produce(), expected, path)
        with TemporaryDirectory(prefix=".prepare-source-", dir=path.parent) as directory:
            staged = Path(directory) / path.name
            staged.write_bytes(data)
            try:
                path.hardlink_to(staged)
            except FileExistsError:
                if not verify_existing(path, expected):
                    raise
    print(f"Verified {path}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("assets", choices=("font", "wrappers", "all"))
    args = parser.parse_args()
    try:
        if args.assets in {"font", "all"}:
            restore(ROOT / FONT_PATH, FONT_HASH, regular_font)
        if args.assets in {"wrappers", "all"}:
            paths = [ROOT.parent / companion / WRAPPER_PATH for companion in COMPANIONS]
            for path in paths:
                properties = path.with_suffix(".properties")
                if not properties.is_file():
                    raise ValueError(f"Missing {properties}; obtain the sibling checkouts listed in source-pins.json")
            # Both companions use exactly the same launcher.
            launcher = None

            def wrapper() -> bytes:
                nonlocal launcher
                if launcher is None:
                    launcher = download(WRAPPER_URL, WRAPPER_HASH)
                return launcher

            for path in paths:
                restore(path, WRAPPER_HASH, wrapper)
    except (OSError, ValueError) as error:
        parser.exit(1, f"error: {error}\n")


if __name__ == "__main__":
    main()
