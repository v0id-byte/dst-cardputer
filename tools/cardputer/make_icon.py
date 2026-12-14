"""Render the launcher icon from the splash BREACH frame in src/art.rs.

Usage: python3 tools/cardputer/make_icon.py src/art.rs OUT.png [SIZE]
(SIZE defaults to 100, the launcher icon; the AppStore listing wants 256)
(needs Pillow). The whale is the same cell art as the splash, drawn as
panel-proportioned blocks in the splash cyan on a night-sea tile.
"""
import re, sys
from PIL import Image, ImageDraw

src = open(sys.argv[1], encoding="utf-8").read()
# Frame 7 (U07 BREACH): the 9 string literals after the "// 7 U07 BREACH" marker.
blk = src[src.index("// 7 U07 BREACH"):]
rows = re.findall(r'"([^"]*)",', blk)[:9]
assert len(rows) == 9 and all(len(r) == 53 for r in rows), [len(r) for r in rows]

S = 4                       # supersample
W = H = 100 * S
CW, CH = 10, 22             # cell size at 4x (panel cells are 6x13)
C0, C1 = 6, 44              # column crop
cols = C1 - C0
ox = (W - cols * CW) // 2
oy = 70                     # top of the sky row (centres sky..sea)

CYAN = (64, 214, 232)
SHADE = {"█": 1.0, "▓": 0.62, "▒": 0.45, "░": 0.30}
BG_TOP, BG_BOT = (10, 16, 38), (6, 30, 56)

img = Image.new("RGBA", (W, H), (0, 0, 0, 0))
bg = Image.new("RGBA", (W, H))
bd = ImageDraw.Draw(bg)
for y in range(H):
    t = y / (H - 1)
    c = tuple(int(BG_TOP[i] + (BG_BOT[i] - BG_TOP[i]) * t) for i in range(3))
    bd.line([(0, y), (W, y)], fill=c + (255,))
mask = Image.new("L", (W, H), 0)
ImageDraw.Draw(mask).rounded_rectangle([0, 0, W - 1, H - 1], radius=22 * S, fill=255)
img.paste(bg, (0, 0), mask)
d = ImageDraw.Draw(img)

def mix(c, a, base=(8, 22, 46)):
    return tuple(int(base[i] + (c[i] - base[i]) * a) for i in range(3)) + (255,)

for r, line in enumerate(rows):
    seg = line[C0:C1]
    y0 = oy + r * CH
    whale = [i for i, ch in enumerate(seg) if ch in "█▓"]
    lo, hi = (min(whale), max(whale)) if whale else (0, -1)
    for c, ch in enumerate(seg):
        x0 = ox + c * CW
        if r == 8:          # sea surface: block heights, dim
            h = {"▁": 1, "▂": 2, "▃": 3, "▄": 4, "▅": 5}.get(ch, 0)
            if h:
                d.rectangle([x0, y0 + CH - h * 4 - 6, x0 + CW - 1, y0 + CH + 40], fill=mix(CYAN, 0.32))
            continue
        if ch in SHADE:
            d.rectangle([x0, y0, x0 + CW - 1, y0 + CH - 1], fill=mix(CYAN, SHADE[ch]))
        elif ch == " " and r >= 6 and lo < c < hi and c < 19:
            # The belly gap between the flanks reads as the pale underside.
            d.rectangle([x0, y0, x0 + CW - 1, y0 + CH - 1], fill=mix((215, 235, 255), 0.85))
        elif ch == "o" and r in (4, 5):
            d.ellipse([x0 + 1, y0 + 6, x0 + CW - 1, y0 + 14], outline=mix(CYAN, 0.8), width=S)
        elif ch in "'." and r == 0:
            d.ellipse([x0 + 3, y0 + 8, x0 + 7, y0 + 12], fill=(170, 180, 200, 255))

size = int(sys.argv[3]) if len(sys.argv) > 3 else 100
out = img.resize((size, size), Image.LANCZOS)
out.save(sys.argv[2])
print(out.size, out.mode)
