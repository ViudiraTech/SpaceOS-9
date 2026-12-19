#!/usr/bin/env python3
"""Rebuild the checked-in 8-bit coverage maps (Pillow, JetBrains Mono)."""
import argparse
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont, ImageOps

DEST = Path(__file__).resolve().parents[1] / 'src/tty/fbcon/assets'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--fonts', type=Path, default=Path('/usr/share/fonts/truetype/jetbrains-mono'))
    parser.add_argument('--logo', type=Path, default=Path(__file__).resolve().parents[1] / 'Gemini_Generated_Image.jpeg')
    args = parser.parse_args()
    DEST.mkdir(exist_ok=True)
    font = ImageFont.truetype(str(args.fonts / 'JetBrainsMono-Medium.ttf'), 16)
    chars = ''.join(chr(n) for n in range(32, 127)) + '…→←↑↓●○✓✗─│┌┐└┘├┤┬┴┼█░▒▓–—•'
    (DEST / 'glyphs.txt').write_text(chars, encoding='utf-8')
    with (DEST / 'glyphs.a8').open('wb') as out:
        for ch in chars:
            cell = Image.new('L', (10, 20))
            ImageDraw.Draw(cell).text((5, 15), ch, fill=255, font=font, anchor='ms')
            out.write(cell.tobytes())
    face = ImageFont.truetype(str(args.fonts / 'JetBrainsMono-Bold.ttf'), 24)
    wordmark = Image.new('L', (160, 32))
    ImageDraw.Draw(wordmark).text((0, 24), 'SpaceKernel', font=face, fill=255, anchor='ls')
    (DEST / 'wordmark.a8').write_bytes(wordmark.tobytes())
    mask = ImageOps.invert(Image.open(args.logo).convert('L'))
    bounds = mask.point(lambda x: 255 if x > 150 else 0).getbbox()
    if not bounds:
        raise ValueError('The logo must have a dark silhouette on a white background')
    # Remove JPEG paper noise while preserving the original silhouette.
    mark = ImageOps.contain(mask.crop(bounds), (56, 56), Image.Resampling.LANCZOS)
    tile = Image.new('L', (56, 56))
    tile.paste(mark, ((56-mark.width)//2, (56-mark.height)//2))
    (DEST / 'klogo.a8').write_bytes(tile.tobytes())
    # Boot splash (src/tty/fbcon/splash.rs): a larger mark and wordmark.
    big = ImageOps.contain(mask.crop(bounds), (88, 88), Image.Resampling.LANCZOS)
    tile = Image.new('L', (88, 88))
    tile.paste(big, ((88-big.width)//2, (88-big.height)//2))
    (DEST / 'splash_mark.a8').write_bytes(tile.tobytes())
    face = ImageFont.truetype(str(args.fonts / 'JetBrainsMono-Bold.ttf'), 40)
    word = Image.new('L', (264, 40))
    ImageDraw.Draw(word).text((0, 31), 'SpaceKernel', font=face, fill=255, anchor='ls')
    (DEST / 'splash_word.a8').write_bytes(word.tobytes())


if __name__ == '__main__':
    main()
