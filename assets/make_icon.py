"""Draws the RustDB Studio icon: a stack of database discs with an amber bolt.

Run:  python assets/make_icon.py   (needs Pillow) -> assets/icon.png and assets/icon.ico
"""
from pathlib import Path
from PIL import Image, ImageDraw

S = 1024  # draw big, scale down smoothly
here = Path(__file__).parent

img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
d = ImageDraw.Draw(img)

# Rounded square with a top-to-bottom navy gradient.
grad = Image.new("RGBA", (S, S))
gd = ImageDraw.Draw(grad)
for y in range(S):
    t = y / S
    gd.line([(0, y), (S, y)], fill=(int(24 + 14 * t), int(40 + 10 * t), int(78 - 22 * t), 255))
mask = Image.new("L", (S, S), 0)
ImageDraw.Draw(mask).rounded_rectangle([40, 40, S - 40, S - 40], radius=210, fill=255)
img.paste(grad, (0, 0), mask)

# Three database discs (cylinder slices), bottom first so upper ones overlap.
cx, w, h, gap = S // 2 - 40, 540, 150, 150
top0 = 250
for i in reversed(range(3)):
    y = top0 + i * gap
    side = (34, 150, 200, 255) if i % 2 == 0 else (28, 120, 175, 255)
    d.rectangle([cx - w // 2, y + h // 2, cx + w // 2, y + h // 2 + 95], fill=side)
    d.ellipse([cx - w // 2, y + 95, cx + w // 2, y + 95 + h], fill=side)
    d.ellipse([cx - w // 2, y, cx + w // 2, y + h], fill=(120, 205, 235, 255), outline=(20, 70, 120, 255), width=10)

# Amber lightning bolt, lower right.
bolt = [(700, 470), (560, 720), (665, 720), (610, 930), (830, 640), (715, 640), (800, 470)]
d.polygon([(x + 8, y + 10) for x, y in bolt], fill=(0, 0, 0, 90))  # soft shadow
d.polygon(bolt, fill=(245, 176, 50, 255), outline=(150, 90, 10, 255))

icon = img.resize((256, 256), Image.LANCZOS)
icon.save(here / "icon.png")
icon.save(here / "icon.ico", sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)])
print("wrote", here / "icon.png", "and", here / "icon.ico")
