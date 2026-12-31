"""Draws the program's icon (the tray icon's blue-violet screen, all sizes):
crates/app/assets/icon.ico (Windows exe) and icon.png (Linux menu entry).
Needs Pillow:  python tools/make-icon.py"""

from pathlib import Path

from PIL import Image, ImageDraw


def draw(size: int) -> Image.Image:
    n = size * 4  # drawn larger, then smoothed
    u = n / 32
    tile = Image.new("RGBA", (n, n))
    px = tile.load()
    a, b = (0x3D, 0x8B, 0xFD), (0x7C, 0x5C, 0xFF)
    for y in range(n):
        for x in range(n):
            t = (x + y) / (2 * n)
            px[x, y] = tuple(round(p + (q - p) * t) for p, q in zip(a, b)) + (255,)
    mask = Image.new("L", (n, n))
    ImageDraw.Draw(mask).rounded_rectangle((0, 0, n - 1, n - 1), 7 * u, fill=255)
    d = ImageDraw.Draw(tile)
    white = (255, 255, 255, 255)
    d.rounded_rectangle((6 * u, 7.5 * u, 26 * u, 21 * u), 2 * u, outline=white, width=round(2 * u))
    d.polygon([(14 * u, 11 * u), (14 * u, 17.5 * u), (19.5 * u, 14.25 * u)], fill=white)
    d.rounded_rectangle((11 * u, 23 * u, 21 * u, 25 * u), u, fill=white)
    out = Image.new("RGBA", (n, n))
    out.paste(tile, mask=mask)
    return out.resize((size, size), Image.LANCZOS)


here = Path(__file__).resolve().parent.parent / "crates/app/assets"
sizes = [256, 128, 64, 48, 32, 24, 16]
images = [draw(s) for s in sizes]
images[0].save(here / "icon.ico", sizes=[(s, s) for s in sizes], append_images=images[1:])
images[0].save(here / "icon.png")
