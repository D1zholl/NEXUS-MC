"""Generate NEXUS MC logo assets from assets/nexus-logo.png.

Requires Pillow:  python -m pip install pillow
Run from the repository root:  python installer/make-icon.py
"""

import os
import sys

from PIL import Image, ImageChops, ImageDraw, ImageFilter

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SRC = os.path.join(ROOT, "assets", "nexus-logo.png")
UI_LOGO = os.path.join(ROOT, "src", "ui", "logo.png")
UI_ICON_RGBA = os.path.join(ROOT, "src", "ui", "window_icon.rgba")
ICO = os.path.join(ROOT, "installer", "nexus-mc.ico")


def cut_out_background(img: Image.Image) -> Image.Image:
    """Remove the connected near-white backdrop, including the area inside the hexagon."""
    w, h = img.size
    work = img.convert("RGB").copy()
    seeds = [
        (1, 1),
        (w - 2, 1),
        (1, h - 2),
        (w - 2, h - 2),
        (w // 2, int(h * 0.12)),
        (int(w * 0.12), h // 2),
        (int(w * 0.88), h // 2),
        (w // 2, int(h * 0.88)),
    ]
    magic = (255, 0, 255)
    for seed in seeds:
        if work.getpixel(seed) == magic:
            continue
        ImageDraw.floodfill(work, seed, magic, thresh=32)

    diff = ImageChops.difference(work, Image.new("RGB", (w, h), magic))
    r, g, b = diff.split()
    background = ImageChops.lighter(ImageChops.lighter(r, g), b).point(
        lambda value: 255 if value == 0 else 0
    )
    foreground = background.point(lambda value: 0 if value == 255 else 255)
    foreground = foreground.filter(ImageFilter.MinFilter(3))
    foreground = foreground.filter(ImageFilter.GaussianBlur(0.8))

    rgba = img.convert("RGBA")
    rgba.putalpha(foreground)

    bbox = foreground.getbbox()
    if bbox:
        pad = int(max(bbox[2] - bbox[0], bbox[3] - bbox[1]) * 0.045)
        box = (
            max(0, bbox[0] - pad),
            max(0, bbox[1] - pad),
            min(w, bbox[2] + pad),
            min(h, bbox[3] + pad),
        )
        rgba = rgba.crop(box)

    side = max(rgba.size)
    square = Image.new("RGBA", (side, side), (0, 0, 0, 0))
    square.alpha_composite(rgba, ((side - rgba.width) // 2, (side - rgba.height) // 2))
    return square.resize((1024, 1024), Image.LANCZOS)


def main() -> int:
    logo = cut_out_background(Image.open(SRC))

    logo.resize((512, 512), Image.LANCZOS).save(UI_LOGO, optimize=True)

    raw = logo.resize((128, 128), Image.LANCZOS)
    with open(UI_ICON_RGBA, "wb") as handle:
        handle.write(raw.tobytes())

    # Windows icons need breathing room at small sizes.
    padded = Image.new("RGBA", (1024, 1024), (0, 0, 0, 0))
    inner = logo.resize((922, 922), Image.LANCZOS)
    padded.alpha_composite(inner, ((1024 - 922) // 2, (1024 - 922) // 2))
    padded.save(
        ICO,
        format="ICO",
        sizes=[
            (16, 16),
            (24, 24),
            (32, 32),
            (48, 48),
            (64, 64),
            (128, 128),
            (256, 256),
        ],
    )

    print("logo:", UI_LOGO)
    print("window icon:", UI_ICON_RGBA)
    print("installer icon:", ICO)
    return 0


if __name__ == "__main__":
    sys.exit(main())
