"""Draws the SquirCast icons: squircast.svg, squircast.ico and squircast-off.ico (greys), next to this file.

Run with a throwaway venv:  uv venv <dir> && uv pip install -p <dir> resvg-py pillow
Then:                       <dir>/Scripts/python make_icon.py [preview-dir]
"""
import io
import math
import re
import sys
from pathlib import Path

import resvg_py
from PIL import Image

HERE = Path(__file__).resolve().parent
SIZES = (16, 24, 32, 48, 64, 128, 256)

DARK = "#221c1a"        # 34,28,26
RUST = "#de6428"        # 222,100,40
LIGHT = "#f78c46"       # 247,140,70
DEEP = "#b7410e"        # 183,65,14


def squircle(size, inset, n=5.0, steps=240):
    """A superellipse |x|^n + |y|^n = 1 as an SVG path."""
    c, r = size / 2, size / 2 - inset
    pts = []
    for i in range(steps):
        t = 2 * math.pi * i / steps
        x, y = math.cos(t), math.sin(t)
        pts.append(f"{c + r * math.copysign(abs(x) ** (2 / n), x):.2f},{c + r * math.copysign(abs(y) ** (2 / n), y):.2f}")
    return "M" + " L".join(pts) + " Z"


def svg(size, parts):
    body = "\n".join(parts)
    return f"""<svg xmlns="http://www.w3.org/2000/svg" width="{size}" height="{size}" viewBox="0 0 {size} {size}">
{body}
</svg>
"""


def stroke(d, width, colour):
    return (f'  <path d="{d}" fill="none" stroke="{colour}" stroke-width="{width}" '
            f'stroke-linecap="round" stroke-linejoin="round"/>')


def rect(x, y, w, h, r, colour):
    return f'  <rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{r}" fill="{colour}"/>'


def outline(x, y, w, h, r, width, colour):
    return (f'  <rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{r}" fill="none" '
            f'stroke="{colour}" stroke-width="{width}"/>')


def dot(x, y, r, colour):
    return f'  <circle cx="{x}" cy="{y}" r="{r}" fill="{colour}"/>'


# The full drawing: a phone with the cast sign in its lower corner.
LARGE = svg(256, [
    f'  <path d="{squircle(256, 8)}" fill="{DARK}"/>',
    outline(70, 34, 116, 188, 30, 16, RUST),
    rect(108, 52, 40, 12, 6, RUST),
    dot(94, 198, 10, LIGHT),
    stroke("M92,166 a34,34 0 0 1 34,34", 13, LIGHT),
    stroke("M92,134 a66,66 0 0 1 66,66", 13, LIGHT),
])


def small(size):
    """16 to 32 px: drawn on the pixel grid; a wider phone and fewer, thicker parts."""
    if size == 16:
        parts = [outline(3, 1, 10, 14, 2.5, 1.6, RUST), dot(6, 12, 1.2, LIGHT),
                 stroke("M6,8 a4,4 0 0 1 4,4", 1.6, LIGHT)]
    elif size == 24:
        parts = [outline(5, 2, 14, 20, 4, 2, RUST), dot(9, 18, 1.6, LIGHT),
                 stroke("M9,13 a5,5 0 0 1 5,5", 2, LIGHT), stroke("M9,9 a9,9 0 0 1 7,4", 1.6, LIGHT)]
    else:
        parts = [outline(7, 3, 18, 26, 5, 2.4, RUST), dot(12, 24, 2, LIGHT),
                 stroke("M12,18.5 a5.5,5.5 0 0 1 5.5,5.5", 2.4, LIGHT), stroke("M12,13 a11,11 0 0 1 9,7", 2.2, LIGHT)]
    return svg(size, [f'  <path d="{squircle(size, 0)}" fill="{DARK}"/>', *parts])


def grey(source):
    """The same drawing for "turned off": each colour becomes a grey of its brightness (light enough for a dark taskbar)."""
    def one(m):
        r, g, b = (int(m[1][i:i + 2], 16) for i in (0, 2, 4))
        y = 0.299 * r + 0.587 * g + 0.114 * b
        v = round(y if m[0] == DARK else y * 1.15)
        return f"#{v:02x}{v:02x}{v:02x}"
    return re.sub(r"#([0-9a-f]{6})", one, source)


def render(source, size):
    png = resvg_py.svg_to_bytes(svg_string=source, width=size, height=size)
    return Image.open(io.BytesIO(bytes(png))).convert("RGBA")


def main():
    (HERE / "squircast.svg").write_text(LARGE, encoding="utf-8", newline="\n")
    sets = []
    for name, tint in (("squircast.ico", str), ("squircast-off.ico", grey)):
        images = [render(tint(small(s) if s <= 32 else LARGE), s) for s in SIZES]
        images[-1].save(HERE / name, sizes=[i.size for i in images], append_images=images[:-1])
        # Read back: every size is there and is the hand-drawn one, not a downscale.
        ico = Image.open(HERE / name)
        for im in images:
            assert ico.ico.getimage(im.size).convert("RGBA").tobytes() == im.tobytes(), (name, im.size)
        sets.append(images)
        print(name, sorted(ico.info["sizes"]))
    if len(sys.argv) > 1:
        out = Path(sys.argv[1])
        out.mkdir(parents=True, exist_ok=True)
        # Each size at 1:1 on a light and a dark taskbar, then 16/24/32 enlarged.
        sheet = Image.new("RGBA", (1250, 700), (243, 243, 243, 255))
        sheet.paste((32, 32, 32, 255), (625, 0, 1250, 700))
        for left, images in zip((0, 625), sets):
            x = left + 10
            for im in images[:-1]:
                sheet.alpha_composite(im, (x, 10))
                x += im.width + 12
            sheet.alpha_composite(images[-1], (left + 10, 150))
            for n, im in enumerate(images[:3]):
                sheet.alpha_composite(im.resize((192, 192), Image.NEAREST), (left + 10 + n * 205, 430))
        sheet.save(out / "sheet.png")


if __name__ == "__main__":
    main()
