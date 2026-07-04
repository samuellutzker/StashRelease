#!/usr/bin/env python3
"""Render Stash Play-Store assets from the in-repo launcher-icon vector."""
from PIL import Image, ImageDraw, ImageFont
import os

OUT = os.path.dirname(os.path.abspath(__file__))
NAVY   = (26, 35, 126)    # #1A237E
NAVY_DK= (13, 20, 82)     # #0D1452
OR_TOP = (255, 194, 70)   # #FFC246
OR_BOT = (255, 143, 0)    # #FF8F00
WHITE  = (255, 255, 255)
F_BOLD = "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf"
F_REG  = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"

# Launcher-icon paths (108 viewport)
ARROW = [(47,26),(61,26),(61,46),(69,46),(54,67),(39,46),(47,46)]
TRAY  = [(38,69),(44,81),(64,81),(70,69)]

def lerp(a, b, t): return tuple(int(a[i]+(b[i]-a[i])*t) for i in range(3))

def vgrad(w, h, top, bot):
    strip = Image.new("RGB", (1, h))
    for y in range(h):
        strip.putpixel((0, y), lerp(top, bot, y/(h-1)))
    return strip.resize((w, h))

def render_mark(size, ss=4):
    """Orange drop-arrow + white tray on transparent bg, faithful to the vector."""
    S = size*ss
    sc = S/108.0
    img = Image.new("RGBA", (S, S), (0,0,0,0))
    d = ImageDraw.Draw(img)
    P = lambda pts: [(x*sc, y*sc) for x, y in pts]
    # arrow: vertical orange gradient masked to the polygon
    y0, y1 = 26*sc, 67*sc
    strip = Image.new("RGB", (1, S))
    for y in range(S):
        t = min(1, max(0, (y-y0)/(y1-y0)))
        strip.putpixel((0, y), lerp(OR_TOP, OR_BOT, t))
    grad = strip.resize((S, S))
    mask = Image.new("L", (S, S), 0)
    ImageDraw.Draw(mask).polygon(P(ARROW), fill=255)
    img.paste(grad, (0, 0), mask)
    # tray: white round-jointed stroke
    tray = P(TRAY)
    w = int(6*sc)
    d.line(tray, fill=WHITE, width=w, joint="curve")
    r = w/2
    for (x, y) in (tray[0], tray[-1]):
        d.ellipse([x-r, y-r, x+r, y+r], fill=WHITE)
    return img.resize((size, size), Image.LANCZOS)

# ---- 1. Play Store icon 512x512 (opaque navy square) ----
icon = Image.new("RGB", (512, 512), NAVY)
m = render_mark(512)
icon.paste(m, (0, 0), m)
icon.save(f"{OUT}/icon_512.png")

# ---- Feature graphics 1024x500 ----
W, H = 1024, 500

_D = ImageDraw.Draw(Image.new("RGB", (10, 10)))
def fit(text, path, start, max_w):
    """Largest font size <= start whose rendered width fits max_w."""
    s = start
    while s > 10 and _D.textlength(text, font=ImageFont.truetype(path, s)) > max_w:
        s -= 2
    return ImageFont.truetype(path, s)

def feature_A():
    """Centered horizontal lockup: mark + (wordmark over tagline)."""
    fg = vgrad(W, H, NAVY, NAVY_DK); d = ImageDraw.Draw(fg)
    mh, gap, margin = 240, 60, 70
    mk = render_mark(mh)
    ttl, sub = "Stash", "Sync on your own server"
    avail = W - 2*margin - mh - gap
    tf = fit(ttl, F_BOLD, 150, avail)
    sf = fit(sub, F_REG, 38, avail)
    tw = max(d.textlength(ttl, font=tf), d.textlength(sub, font=sf))
    x0 = (W - (mh + gap + tw)) / 2
    fg.paste(mk, (int(x0), (H-mh)//2), mk)
    tx = x0 + mh + gap
    d.text((tx, 175), ttl, font=tf, fill=WHITE)
    d.text((tx+4, 330), sub, font=sf, fill=OR_TOP)
    fg.save(f"{OUT}/feature_alt_A.png")

def feature_B():
    """Left wordmark; oversized translucent mark bleeding off the right."""
    fg = vgrad(W, H, NAVY, NAVY_DK); d = ImageDraw.Draw(fg)
    big = render_mark(540)
    ghost = big.copy(); ghost.putalpha(big.getchannel("A").point(lambda a: int(a*0.16)))
    fg.paste(ghost, (W-360, (H-540)//2), ghost)
    tf = fit("Stash", F_BOLD, 165, W-560)
    sf = fit("Your private, self-hosted sync", F_REG, 42, W-560)
    d.text((90, 150), "Stash", font=tf, fill=WHITE)
    d.text((96, 335), "Your private, self-hosted sync", font=sf, fill=OR_TOP)
    fg.save(f"{OUT}/feature_graphic.png")  # selected variant

def feature_C():
    """Centered symmetric lockup."""
    fg = vgrad(W, H, NAVY, NAVY_DK); d = ImageDraw.Draw(fg)
    badge = 200
    mk = render_mark(badge)
    fg.paste(mk, ((W-badge)//2, 45), mk)
    sub = "Files · Links · Notes — self-hosted"
    tf = fit("Stash", F_BOLD, 118, W-160)
    sf = fit(sub, F_REG, 38, W-160)
    tw = d.textlength("Stash", font=tf); sw = d.textlength(sub, font=sf)
    d.text(((W-tw)//2, 270), "Stash", font=tf, fill=WHITE)
    d.text(((W-sw)//2, 410), sub, font=sf, fill=OR_TOP)
    fg.save(f"{OUT}/feature_alt_C.png")

feature_A(); feature_B(); feature_C()
for f in ("icon_512.png","feature_graphic.png","feature_alt_A.png","feature_alt_C.png"):
    p = f"{OUT}/{f}"; print(f, Image.open(p).size, os.path.getsize(p), "bytes")
