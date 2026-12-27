#!/usr/bin/env python3
"""Rebuild the coverage maps of the panic screen (Pillow, Lato, JetBrains Mono).

phrases.a4: for each entry of PHRASES (the order of `Phrase` in
src/panic/screen.rs) width:u16, height:u16, then rows of 4-bit coverage, two
pixels a byte, the left one in the low half. mono.a4: ASCII 32..126, each a
12x26 cell in the same packing.
"""
import argparse
import struct
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

DEST = Path(__file__).resolve().parents[1] / 'src/panic/assets'
CELL = (12, 26)
PHRASES = [
    ('Light', 230, ':('),
    ('Light', 58, 'SpaceOS ran into a problem'),
    ('Light', 58, 'and has to restart.'),
    ('Regular', 28, 'This is a bug in the system, not something you did.'),
    ('Regular', 28, 'Scan to report it.'),
    ('Regular', 24, 'The details are filled in for you.'),
    ('Regular', 24, 'Hold the power button to restart.'),
    ('Regular', 21, 'Where'),
    ('Regular', 21, 'Call trace'),
    ('Regular', 21, 'Registers'),
]


def pack(image):
    width, height = image.size
    data = bytearray()
    for y in range(height):
        row = [(image.getpixel((x, y)) + 8) // 17 for x in range(width)] + [0]
        data += bytes(row[x] | row[x + 1] << 4 for x in range(0, width, 2))
    return bytes(data)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--lato', type=Path, default=Path('/usr/share/fonts/truetype/lato'))
    parser.add_argument('--mono', type=Path, default=Path('/usr/share/fonts/truetype/jetbrains-mono'))
    args = parser.parse_args()
    DEST.mkdir(parents=True, exist_ok=True)
    with (DEST / 'phrases.a4').open('wb') as out:
        for weight, size, text in PHRASES:
            font = ImageFont.truetype(str(args.lato / f'Lato-{weight}.ttf'), size)
            box = font.getbbox(text)
            image = Image.new('L', (box[2] - box[0], box[3] - box[1]))
            ImageDraw.Draw(image).text((-box[0], -box[1]), text, fill=255, font=font)
            out.write(struct.pack('<HH', *image.size) + pack(image))
    font = ImageFont.truetype(str(args.mono / 'JetBrainsMono-Regular.ttf'), 20)
    with (DEST / 'mono.a4').open('wb') as out:
        for code in range(32, 127):
            cell = Image.new('L', CELL)
            ImageDraw.Draw(cell).text((CELL[0] // 2, 20), chr(code), fill=255, font=font, anchor='ms')
            out.write(pack(cell))


if __name__ == '__main__':
    main()
