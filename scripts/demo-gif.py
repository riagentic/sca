#!/usr/bin/env python3
"""Render a terminal transcript as the README's demo GIF.

usage: demo-gif.py docs/demo.txt docs/demo.gif

Transcript lines starting with "$ " are typed out; every other line is
output and appears at once. The transcript is real `sca` output, pasted.
Needs Pillow and DejaVu Sans Mono.
"""
import sys
from PIL import Image, ImageDraw, ImageFont

COLS, SIZE, PAD = 94, 15, 14
BG, FG, PROMPT, DIM = "#0d1117", "#c9d1d9", "#3fb950", "#8b949e"
font = ImageFont.truetype("DejaVuSansMono.ttf", SIZE)
cw, lh = round(font.getlength("M")), SIZE + 5

lines = open(sys.argv[1], encoding="utf-8").read().rstrip("\n").split("\n")
rows = len(lines) + 1
size = (COLS * cw + 2 * PAD, rows * lh + 2 * PAD)


def frame(shown, typing=None):
    """`shown` are finished lines; `typing` is a command still being typed."""
    img = Image.new("RGB", size, BG)
    d = ImageDraw.Draw(img)
    for y, line in enumerate(shown + ([typing] if typing is not None else [])):
        top = PAD + y * lh
        if line.startswith("$ "):
            d.text((PAD, top), "$", font=font, fill=PROMPT)
            d.text((PAD + 2 * cw, top), line[2:], font=font, fill="#ffffff")
        else:
            d.text((PAD, top), line, font=font, fill=DIM if line.startswith("  ") else FG)
    if typing is not None:
        x = PAD + len(typing) * cw
        d.rectangle((x, PAD + len(shown) * lh + 2, x + cw - 2, PAD + len(shown) * lh + lh - 3), fill=FG)
    return img


frames, times, shown, i = [], [], [], 0
while i < len(lines):
    cmd = lines[i]
    for n in range(2, len(cmd) + 1, 2):  # type the command, two characters a frame
        frames.append(frame(shown, cmd[:n]))
        times.append(70)
    frames.append(frame(shown, cmd))
    times.append(500)
    shown.append(cmd)
    i += 1
    while i < len(lines) and not lines[i].startswith("$ "):  # its output, at once
        shown.append(lines[i])
        i += 1
    frames.append(frame(shown, "$ " if i < len(lines) else None))
    times.append(2600 if i < len(lines) else 6000)

palette = frames[-1].quantize(colors=32)
frames = [f.quantize(palette=palette, dither=Image.Dither.NONE) for f in frames]
frames[0].save(sys.argv[2], save_all=True, append_images=frames[1:], duration=times, loop=0, optimize=True)
print(f"{sys.argv[2]}: {len(frames)} frames, {size[0]}x{size[1]}")
