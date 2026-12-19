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
    parser.add_argument('--os-logo', type=Path, default=Path(__file__).resolve().parents[1] / 'docs/SpaceOS9.png')
    parser.add_argument('--splash-only', action='store_true',
                        help='only rebuild the SpaceOS-9 boot splash logo and wordmark')
    args = parser.parse_args()
    DEST.mkdir(exist_ok=True)
    build_os_splash(args)
    if args.splash_only:
        return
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


# Boot splash product logo: SpaceOS-9 "9" mark in its own colors.
OS_LOGO_HEIGHT = 112
OS_WORD_SIZE = (232, 40)


def build_os_splash(args):
    image = Image.open(args.os_logo).convert('RGB')
    background = image.getpixel((8, 8))
    # Pixels that differ clearly from the flat background belong to the mark.
    distance = Image.eval(
        ImageOps.grayscale(Image.eval(
            Image.merge('RGB', [Image.eval(band, lambda v, b=b: abs(v - b))
                                for band, b in zip(image.split(), background)]),
            lambda v: v)),
        lambda v: 255 if v > 40 else 0)
    bounds = distance.getbbox()
    mark = image.crop(bounds)
    width = round(mark.width * OS_LOGO_HEIGHT / mark.height)
    mark = mark.resize((width, OS_LOGO_HEIGHT), Image.Resampling.LANCZOS)
    # RGB888 rows; splash.rs adds (pixel - background) to its own background,
    # so antialiased edges blend without an alpha channel.
    header = bytes([width, OS_LOGO_HEIGHT, *background])
    (DEST / 'splash_os_logo.rgb').write_bytes(header + mark.tobytes())
    face = ImageFont.truetype(str(args.fonts / 'JetBrainsMono-Bold.ttf'), 40)
    word = Image.new('L', OS_WORD_SIZE)
    ImageDraw.Draw(word).text((0, 31), 'SpaceOS-9', font=face, fill=255, anchor='ls')
    (DEST / 'splash_os_word.a8').write_bytes(word.tobytes())


if __name__ == '__main__':
    main()
