#!/usr/bin/env python3
"""Rebuild static/fonts/0xProtoNerdFont-subset.woff2.

The full 0xProto Nerd Font weighs 2.4 MB; the site only needs Latin text and the few
icons its templates, CSS and Rust code use. Rerun this after adding an icon:

    pip install fonttools brotli
    python3 scripts/subset_font.py
"""

import hashlib
import io
import pathlib
import re
import urllib.request
import zipfile

from fontTools import subset
from fontTools.ttLib import TTFont

URL = "https://github.com/ryanoasis/nerd-fonts/releases/download/v3.3.0/0xProto.zip"
SHA256 = "e9801a2d1571833cc29b515cb228d03837b0356cca312b280ba15624e0e93c6c"
# ASCII, Latin-1, Latin Extended-A/B (European place names), punctuation, euro, arrows, minus, box drawing.
TEXT = [(0x20, 0x7E), (0xA0, 0x24F), (0x2000, 0x206F), (0x20AC, 0x20AC), (0x2190, 0x2199), (0x2212, 0x2212), (0x2500, 0x257F)]

root = pathlib.Path(__file__).resolve().parent.parent
out = root / "static/fonts/0xProtoNerdFont-subset.woff2"


def is_icon(cp):
    return 0xE000 <= cp <= 0xF8FF or cp >= 0xF0000  # Unicode private use areas, where Nerd Fonts puts its icons


icons = set()
for pattern in ["templates/**/*.html", "static/**/*.css", "static/**/*.js", "src/**/*.rs"]:
    for path in root.glob(pattern):
        text = path.read_text(encoding="utf-8")
        icons |= {int(h, 16) for h in re.findall(r"&#x([0-9A-Fa-f]+);", text)}
        icons |= {ord(c) for c in text}
icons = sorted(cp for cp in icons if is_icon(cp))

data = urllib.request.urlopen(URL).read()
ttf = zipfile.ZipFile(io.BytesIO(data)).read("0xProtoNerdFont-Regular.ttf")
assert hashlib.sha256(ttf).hexdigest() == SHA256, "the downloaded font is not the expected 3.3.0 release"

font = TTFont(io.BytesIO(ttf))
missing = [f"U+{cp:04X}" for cp in icons if cp not in font.getBestCmap()]
assert not missing, f"icons not in the font: {missing}"

options = subset.Options()
options.layout_features = ["*"]
subsetter = subset.Subsetter(options)
subsetter.populate(unicodes=[cp for lo, hi in TEXT for cp in range(lo, hi + 1)] + icons)
subsetter.subset(font)
font.flavor = "woff2"
font.save(out)
print(f"{out.relative_to(root)}: {out.stat().st_size} bytes, {len(icons)} icons")
