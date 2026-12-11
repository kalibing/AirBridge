"""Build the embedded Simplified Chinese UI font from Source Han Sans SC.

Usage: py -3 scripts/subset-cjk-font.py SourceHanSansCN-Regular.otf SourceHanSansCN-Bold.otf

Source Han Sans (SIL OFL 1.1) reserves the name "Source", so the subset is
renamed "AirBridge Han Sans". The subset keeps ASCII, CJK punctuation, all
GB2312 hanzi (for receiver names typed in Chinese) and every character used
by the zh column of source/rust/locales/ui.tsv. Rerun after editing that column.
"""
import sys
from pathlib import Path
from fontTools import subset
from fontTools.ttLib import TTFont

ROOT = Path(__file__).resolve().parent.parent
FAMILY = "AirBridge Han Sans"


def characters() -> set[int]:
    chars = set(range(0x20, 0x7F)) | set(range(0x3000, 0x3040)) | set(range(0xFF00, 0xFFF0))
    chars |= {0x00D7, 0x2013, 0x2014, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2026, 0x00B7}
    for hi in range(0xB0, 0xF8):
        for lo in range(0xA1, 0xFF):
            try:
                chars.add(ord(bytes([hi, lo]).decode("gb2312")))
            except UnicodeDecodeError:
                pass
    table = (ROOT / "source/rust/locales/ui.tsv").read_text(encoding="utf-8").splitlines()
    column = table[0].split("\t").index("zh")
    for line in table[1:]:
        chars |= {ord(c) for c in line.split("\t")[column]}
    return chars


def build(source: str, bold: bool) -> None:
    style = "Bold" if bold else "Regular"
    options = subset.Options()
    options.layout_features = ["*"]
    options.name_IDs = ["*"]
    options.name_languages = ["*"]
    options.notdef_outline = True
    font = TTFont(source)
    subsetter = subset.Subsetter(options)
    subsetter.populate(unicodes=characters())
    subsetter.subset(font)
    name = font["name"]
    for record in list(name.names):
        if record.nameID in (1, 2, 3, 4, 6, 16, 17):
            name.removeNames(nameID=record.nameID)
    postscript = f"AirBridgeHanSans-{style}"
    for nid, value in {1: FAMILY, 2: style, 3: postscript, 4: f"{FAMILY} {style}", 6: postscript}.items():
        name.setName(value, nid, 3, 1, 0x409)
    font["OS/2"].usWeightClass = 700 if bold else 400
    font["OS/2"].fsSelection = (font["OS/2"].fsSelection & ~0x61) | (0x20 if bold else 0x40)
    font["head"].macStyle = 1 if bold else 0
    if "CFF " in font:
        cff = font["CFF "].cff
        cff.fontNames = [postscript]
        top = cff.topDictIndex[0]
        top.FamilyName, top.FullName = FAMILY, f"{FAMILY} {style}"
    out = ROOT / f"assets/fonts/AirBridgeHanSans-{style}.otf"
    font.save(out)
    print(out, out.stat().st_size)


if __name__ == "__main__":
    build(sys.argv[1], False)
    build(sys.argv[2], True)
