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
from fontTools.pens.cu2quPen import Cu2QuPen
from fontTools.pens.ttGlyphPen import TTGlyphPen
from fontTools.ttLib import TTFont, newTable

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


def to_truetype(font: TTFont) -> None:
    """Replace CFF outlines with unhinted quadratic TrueType outlines.

    GDI rasterises CFF with its own aggressive hinting, which made Chinese
    strokes look hard and jagged next to the system's TrueType UI fonts.
    """
    order = font.getGlyphOrder()
    glyph_set = font.getGlyphSet()
    glyphs = {}
    for name in order:
        pen = TTGlyphPen(glyph_set)
        glyph_set[name].draw(Cu2QuPen(pen, max_err=1.0, reverse_direction=True))
        glyphs[name] = pen.glyph()
    font["loca"] = newTable("loca")
    font["glyf"] = glyf = newTable("glyf")
    glyf.glyphOrder = order
    glyf.glyphs = glyphs
    del font["CFF "]
    for tag in ("VORG",):
        if tag in font:
            del font[tag]
    glyf.compile(font)
    hmtx = font["hmtx"]
    for name in order:
        glyph = glyf[name]
        glyph.recalcBounds(glyf)
        advance, _ = hmtx[name]
        hmtx[name] = (advance, getattr(glyph, "xMin", 0))
    font["maxp"] = maxp = newTable("maxp")
    maxp.tableVersion = 0x00010000
    for field in ("maxZones",):
        setattr(maxp, field, 1)
    for field in (
        "maxTwilightPoints", "maxStorage", "maxFunctionDefs", "maxInstructionDefs",
        "maxStackElements", "maxSizeOfInstructions", "maxComponentElements",
    ):
        setattr(maxp, field, 0)
    font["head"].glyphDataFormat = 0
    # Ask for smoothed (ClearType symmetric) rendering at every size; GDI
    # otherwise falls back to bi-level, jagged glyphs at small sizes.
    font["gasp"] = gasp = newTable("gasp")
    gasp.gaspRange = {0xFFFF: 0x000F}
    post = font["post"]
    post.formatType = 3.0
    font.sfntVersion = bytes([0, 1, 0, 0]).decode("latin-1")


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
    to_truetype(font)
    out = ROOT / f"assets/fonts/AirBridgeHanSans-{style}.ttf"
    font.save(out)
    print(out, out.stat().st_size)


if __name__ == "__main__":
    build(sys.argv[1], False)
    build(sys.argv[2], True)
