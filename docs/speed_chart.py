"""Draws docs/speed.gif from the numbers docs/bench.mjs measures.

    python docs/speed_chart.py            # writes docs/speed.gif next to this file

Needs Pillow. Edit ROWS when the benchmark is run again.
"""

import os
import sys
from PIL import Image, ImageDraw, ImageFont

OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "speed.gif")
W, H = 880, 676
BG, FG, MUTED, TRACK = (13, 17, 23), (240, 243, 246), (139, 148, 158), (22, 27, 34)
RUST, RUST_DIM, PY = (224, 90, 58), (150, 70, 52), (88, 138, 238)

# (label, rust ms, other ms, other bar colour, other label, rust label, ratio text)
ROWS = [
    ("Server start to tool list", 19, 1000, PY, "1.0 s", "19 ms", "53x"),
    ("Run a line of Python", 1.25, 53, PY, "53 ms", "1.3 ms", "42x"),
    ("Read the scene", 0.25, 53, PY, "53 ms", "0.25 ms", "212x"),
    ("Viewport screenshot", 50, 424, PY, "424 ms", "50 ms", "8.5x"),
    ("Build 100 objects, one call each (total)", 440, 5500, PY, "5.5 s", "440 ms", "12x"),
    ("Build 100 cubes: one batch, or 100 typed calls", 246, 540, RUST_DIM, "540 ms", "246 ms", "2.2x"),
]
FOOT = [
    "Blender 5.3, Windows 11, both servers on the same Blender; Python server started with uvx.",
    "Rust rows re-measured for this release on a headless Blender (median of 3 runs).",
    "Screenshot and Python rows are from the 0.2.1 run. Script: docs/bench.mjs.",
]


def font(name, size):
    for base in ("C:/Windows/Fonts", "/usr/share/fonts/truetype/dejavu", "/System/Library/Fonts/Supplemental"):
        path = os.path.join(base, name)
        if os.path.exists(path):
            return ImageFont.truetype(path, size)
    return ImageFont.load_default(size)


TITLE = font("segoeuib.ttf", 28) if os.name == "nt" else font("DejaVuSans-Bold.ttf", 26)
SUB = font("segoeui.ttf", 17) if os.name == "nt" else font("DejaVuSans.ttf", 15)
LABEL = font("seguisb.ttf", 18) if os.name == "nt" else font("DejaVuSans-Bold.ttf", 16)
VAL = font("segoeui.ttf", 15) if os.name == "nt" else font("DejaVuSans.ttf", 14)
BIG = font("segoeuib.ttf", 28) if os.name == "nt" else font("DejaVuSans-Bold.ttf", 26)
SMALL = font("segoeui.ttf", 13) if os.name == "nt" else font("DejaVuSans.ttf", 12)

BAR_X, BAR_MAX = 40, 560
ROW0, PITCH = 128, 82


def ease(t):
    return 1 - (1 - t) ** 3


def frame(progress):
    img = Image.new("RGB", (W, H), BG)
    d = ImageDraw.Draw(img)
    d.text((40, 30), "Same Blender, same calls", font=TITLE, fill=FG)
    d.text((40, 70), "Measured over MCP stdio. Shorter is faster.", font=SUB, fill=MUTED)
    for i, (color, name) in enumerate([(RUST, "rust-blender-mcp"), (PY, "mcp-for-blender 2.4.1 (Python)")]):
        y = 34 + i * 28
        d.rounded_rectangle((580, y, 596, y + 16), 4, fill=color)
        d.text((606, y - 3), name, font=VAL, fill=FG)
    for n, (label, rust, other, other_color, other_label, rust_label, ratio) in enumerate(ROWS):
        y = ROW0 + n * PITCH
        d.text((40, y - 8), label, font=LABEL, fill=FG)
        t = ease(min(1.0, max(0.0, progress * 1.25 - n * 0.06)))
        rust_w = max(6, round(BAR_MAX * rust / other)) * t
        d.rounded_rectangle((BAR_X, y + 24, BAR_X + max(2, rust_w), y + 40), 4, fill=RUST)
        if t > 0.6:
            d.text((BAR_X + rust_w + 10, y + 21), rust_label, font=VAL, fill=FG)
        d.rounded_rectangle((BAR_X, y + 46, BAR_X + max(2, BAR_MAX * t), y + 62), 4, fill=other_color)
        if t > 0.9:
            d.text((BAR_X + BAR_MAX + 10, y + 43), other_label, font=VAL, fill=FG)
        if t > 0.95:
            d.text((740, y + 22), ratio, font=BIG, fill=FG)
            d.text((740 + d.textlength(ratio, font=BIG) + 8, y + 33), "faster", font=SMALL, fill=MUTED)
    for i, line in enumerate(FOOT):
        d.text((40, H - 62 + i * 18), line, font=SMALL, fill=MUTED)
    return img


def main():
    steps, frames = 34, []
    for k in range(steps + 1):
        frames.append(frame(k / steps))
    frames.extend([frames[-1]] * 1)
    pal = [f.quantize(colors=48, method=Image.Quantize.MEDIANCUT, dither=Image.Dither.NONE) for f in frames]
    durations = [40] * (len(pal) - 1) + [4000]
    pal[0].save(OUT, save_all=True, append_images=pal[1:], duration=durations, loop=0, optimize=True, disposal=1)
    print(OUT, os.path.getsize(OUT) // 1024, "KiB", len(pal), "frames", file=sys.stderr)


if __name__ == "__main__":
    main()
