"""Builds assets/fonts/crowbar-icons.ttf: the Fluent UI System Icons Crowbar
uses (MIT, Microsoft), moved to the code points of Windows' Segoe Fluent
Icons, so the app's glyph constants draw the same icons where Segoe is
missing (Linux).

    pip install fonttools
    python tools/make_icon_font.py FluentSystemIcons-Regular.ttf FluentSystemIcons-Regular.json

The two inputs are in https://github.com/microsoft/fluentui-system-icons/tree/main/fonts
"""
import json
import sys
from pathlib import Path

from fontTools import subset
from fontTools.ttLib import TTFont

# Segoe Fluent Icons code point -> Fluent UI System Icons name (20 px, regular).
# Two are ordinary text (the menus' small triangles): the font is also the
# last fallback for text, for systems whose fonts lack them.
GLYPHS = {
    0x25B4: "caret_up",
    0x25BE: "caret_down",
    0xE710: "add",
    0xE711: "dismiss",
    0xE712: "more_horizontal",
    0xE714: "video",
    0xE721: "search",
    0xE72A: "arrow_right",
    0xE72B: "arrow_left",
    0xE74A: "arrow_up",
    0xE74D: "delete",
    0xE756: "window_console",
    0xE768: "play",
    0xE769: "pause",
    0xE7F4: "desktop",
    0xE80F: "home",
    0xE81C: "history",
    0xE88E: "usb_stick",
    0xE896: "arrow_download",
    0xE89A: "split_vertical",
    0xE8A5: "document",
    0xE8B7: "folder",
    0xE8B9: "image",
    0xE8BB: "dismiss",
    0xE8C6: "cut",
    0xE8C8: "copy",
    0xE8CE: "map_drive",
    0xE8D6: "music_note_2",
    0xE921: "subtract",
    0xE922: "maximize",
    0xE923: "square_multiple",
    0xE958: "record",
    0xEDA2: "hard_drive",
}


def main(ttf: str, names: str) -> None:
    codes = json.loads(Path(names).read_text(encoding="utf-8"))
    font = TTFont(ttf)
    by_code = font.getBestCmap()
    mapping = {}
    for segoe, name in GLYPHS.items():
        code = codes[f"ic_fluent_{name}_20_regular"]
        mapping[segoe] = by_code[code]
    for table in font["cmap"].tables:
        if table.isUnicode():
            table.cmap = dict(mapping)
    options = subset.Options()
    options.name_IDs = ["*"]
    options.notdef_outline = True
    options.layout_features = []
    sub = subset.Subsetter(options)
    sub.populate(unicodes=mapping.keys())
    sub.subset(font)
    for record in font["name"].names:
        if record.nameID in (1, 4, 16):
            record.string = "Crowbar Icons"
        elif record.nameID == 6:
            record.string = "CrowbarIcons"
    out = Path(__file__).resolve().parent.parent / "assets" / "fonts" / "crowbar-icons.ttf"
    out.parent.mkdir(parents=True, exist_ok=True)
    font.save(out)
    print(f"{out}: {len(mapping)} glyphs, {out.stat().st_size} bytes")


if __name__ == "__main__":
    main(*sys.argv[1:3])
