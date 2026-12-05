#!/usr/bin/env python3
"""Draws the Modemist icon (Stitch: "Modemist · 多平台图标与 Menu Bar 规范")
as SVG: the orange gradient tile, a white SIM card and three signal arcs.
Geometry was measured on the design's 1024 px render; G() maps it here.

    python3 app/icons/src/make.py        # writes the SVGs next to this file

Then `app/icons/src/build.sh` renders PNGs and runs `cargo tauri icon`.
"""
import math, os
HERE = os.path.dirname(os.path.abspath(__file__))
# design render: tile at (228, 224), 567 px
TX, TY, TS = 228.0, 224.0, 567.0

def superellipse(cx, cy, r, n=4.2, steps=240):
    pts = []
    for i in range(steps):
        t = 2 * math.pi * i / steps
        c, s = math.cos(t), math.sin(t)
        x = cx + r * math.copysign(abs(c) ** (2 / n), c)
        y = cy + r * math.copysign(abs(s) ** (2 / n), s)
        pts.append(f"{x:.2f},{y:.2f}")
    return "M" + " L".join(pts) + " Z"

def glyph(G, k, sw_scale=1.0, waves=3, dim=0.0, shadow=True):
    """White SIM card + arcs; G maps design px -> canvas, k = scale."""
    def P(x, y): X, Y = G(x, y); return f"{X:.2f},{Y:.2f}"
    r = 15
    # SIM body with the cut corner (top right), as a path with rounded corners
    x0, y0, x1, y1, cx = 339, 390, 557, 677, 466
    cy = y0 + (x1 - cx)  # 45 degree cut
    body = (f"M{P(x0 + r, y0)} L{P(cx - 6, y0)} Q{P(cx, y0)} {P(cx + 4, y0 + 4)} L{P(x1 - 4, cy - 4)} Q{P(x1, cy)} {P(x1, cy + 6)} "
            f"L{P(x1, y1 - r)} Q{P(x1, y1)} {P(x1 - r, y1)} L{P(x0 + r, y1)} Q{P(x0, y1)} {P(x0, y1 - r)} L{P(x0, y0 + r)} Q{P(x0, y0)} {P(x0 + r, y0)} Z")
    def rr(xa, ya, xb, yb, rad):
        rad = min(rad, (xb - xa) / 2, (yb - ya) / 2)
        return (f"M{P(xa + rad, ya)} L{P(xb - rad, ya)} Q{P(xb, ya)} {P(xb, ya + rad)} L{P(xb, yb - rad)} Q{P(xb, yb)} {P(xb - rad, yb)} "
                f"L{P(xa + rad, yb)} Q{P(xa, yb)} {P(xa, yb - rad)} L{P(xa, ya + rad)} Q{P(xa, ya)} {P(xa + rad, ya)} Z")
    hole = rr(371, 487, 526, 648, 18)
    feats = [rr(421, 504, 432, 545, 5.5), rr(469, 504, 510, 539, 5), rr(421, 595, 432, 628, 5.5), rr(469, 595, 480, 628, 5.5)]
    sim = f'<path fill-rule="evenodd" d="{body} {hole}"/>' + "".join(f'<path d="{f}"/>' for f in feats)
    # arcs around (530, 490): radius, start cap at x+9, end cap at y-12
    arcs = []
    for i, rad in enumerate((63, 110, 158)):
        a0 = math.asin(9 / rad); a1 = math.asin(12 / rad)
        sx, sy = 530 + rad * math.sin(a0), 490 - rad * math.cos(a0)
        ex, ey = 530 + rad * math.cos(a1), 490 - rad * math.sin(a1)
        lit = i < waves
        op = "" if lit else f' opacity="{dim}"'
        if not lit and dim <= 0: continue
        arcs.append(f'<path d="M{P(sx, sy)} A{rad * k:.2f},{rad * k:.2f} 0 0 1 {P(ex, ey)}" fill="none" stroke="#fff" stroke-width="{24 * k * sw_scale:.2f}" stroke-linecap="round"{op}/>')
    filt = ' filter="url(#gs)"' if shadow else ""
    return f'<g fill="#fff"{filt}>{sim}{"".join(arcs)}</g>'

DEFS = '''<defs>
<linearGradient id="bg" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#fd6c0c"/><stop offset=".5" stop-color="#d04e05"/><stop offset="1" stop-color="#9e2a00"/></linearGradient>
<radialGradient id="hl" cx=".5" cy="0" r=".75"><stop offset="0" stop-color="#ff8a30" stop-opacity=".35"/><stop offset="1" stop-color="#ff8a30" stop-opacity="0"/></radialGradient>
<filter id="gs" x="-20%" y="-20%" width="140%" height="140%"><feDropShadow dx="0" dy="{dy}" stdDeviation="{sd}" flood-color="#5a1800" flood-opacity=".28"/></filter>
<filter id="ts" x="-10%" y="-10%" width="120%" height="125%"><feDropShadow dx="0" dy="10" stdDeviation="14" flood-color="#000" flood-opacity=".22"/></filter>
</defs>'''

def tile_svg(name, size, inset, shape, shadow_tile):
    s = size - 2 * inset
    k = s / TS
    G = lambda x, y: (inset + (x - TX) * k, inset + (y - TY) * k)
    if shape == "squircle":
        p = superellipse(size / 2, size / 2, s / 2)
        tile = f'<path d="{p}"'
    else:  # rounded square (Windows / web)
        rad = s * 0.19
        tile = f'<rect x="{inset}" y="{inset}" width="{s}" height="{s}" rx="{rad:.1f}"'
    body = (f'<g{" filter=\"url(#ts)\"" if shadow_tile else ""}>{tile} fill="url(#bg)"/></g>'
            f'{tile} fill="url(#hl)"/>{tile} fill="none" stroke="#7a2000" stroke-opacity=".35" stroke-width="{max(1, s / 400):.2f}"/>')
    svg = (f'<svg xmlns="http://www.w3.org/2000/svg" width="{size}" height="{size}" viewBox="0 0 {size} {size}">'
           + DEFS.replace("{dy}", f"{max(1, 6 * k):.1f}").replace("{sd}", f"{max(.5, 8 * k):.1f}") + body + glyph(G, k) + "</svg>\n")
    open(os.path.join(HERE, name), "w").write(svg)

# macOS: 824 px squircle in a 1024 canvas, with its shadow (Apple's grid)
tile_svg("modemist-macos.svg", 1024, 100, "squircle", True)
# Windows / Linux / web: rounded square filling the canvas
tile_svg("modemist-full.svg", 1024, 0, "rounded", False)

# PWA: opaque square for iOS apple-touch-icon (no transparent corners that iOS
# would fill black) and maskable icon (glyph inside the Android 66 dp safe zone)
def pwa_square_svg(name, size, safe_zone):
    if safe_zone:
        k = (58 / 108 * size) / 360
        G = lambda x, y: (size / 2 + (x - 518) * k, size / 2 + (y - 500) * k)
    else:
        k = size / TS
        G = lambda x, y: ((x - TX) * k, (y - TY) * k)
    svg = (f'<svg xmlns="http://www.w3.org/2000/svg" width="{size}" height="{size}" viewBox="0 0 {size} {size}">'
           + DEFS.replace("{dy}", f"{max(1, 6 * k):.1f}").replace("{sd}", f"{max(.5, 8 * k):.1f}")
           + f'<rect width="{size}" height="{size}" fill="url(#bg)"/>'
           + f'<rect width="{size}" height="{size}" fill="url(#hl)"/>'
           + glyph(G, k) + "</svg>\n")
    open(os.path.join(HERE, name), "w").write(svg)

tile_svg("pwa-192.svg", 192, 0, "rounded", False)
tile_svg("pwa-512.svg", 512, 0, "rounded", False)
pwa_square_svg("pwa-apple.svg", 180, False)
pwa_square_svg("pwa-maskable.svg", 512, True)

# Android adaptive icon: background (gradient) and foreground (glyph in the
# 66 dp safe zone of 108 dp)
open(os.path.join(HERE, "android-bg.svg"), "w").write(
    '<svg xmlns="http://www.w3.org/2000/svg" width="1024" height="1024" viewBox="0 0 1024 1024">' + DEFS.replace("{dy}", "4").replace("{sd}", "6")
    + '<rect width="1024" height="1024" fill="url(#bg)"/><rect width="1024" height="1024" fill="url(#hl)"/></svg>\n')
gk = (58 / 108 * 1024) / 360  # glyph ~360 design px wide -> 58 dp
GA = lambda x, y: (512 + (x - 518) * gk, 512 + (y - 500) * gk)
open(os.path.join(HERE, "android-fg.svg"), "w").write(
    '<svg xmlns="http://www.w3.org/2000/svg" width="1024" height="1024" viewBox="0 0 1024 1024">'
    + DEFS.replace("{dy}", f"{6 * gk:.1f}").replace("{sd}", f"{8 * gk:.1f}") + glyph(GA, gk) + "</svg>\n")

# Menu bar / tray (template: black + alpha). The design's outline SIM with
# a filled chip and two arcs, on a 24 grid; lit arcs follow the signal.
def tray(name, lit, total=2):
    arcs = ['<path d="M18 14.5C19.2 13.3 19.2 10.7 18 9.5"', '<path d="M20.5 17C22.8 14.4 22.8 9.6 20.5 7"']
    out = []
    for i, a in enumerate(arcs[:total]):
        op = "" if i < lit else ' stroke-opacity=".28"'
        out.append(f'{a} stroke="#000" stroke-width="2" stroke-linecap="round" fill="none"{op}/>')
    # drawn in 28 units around the 24-unit art: macOS sizes the menu bar
    # image to 18 pt, and the full 24 looked big next to the system's icons
    svg = ('<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="-2 -2 28 28">'
           '<path d="M5 4.5C5 3.67 5.67 3 6.5 3H12.2L15.5 6.3V19.5C15.5 20.33 14.83 21 14 21H6.5C5.67 21 5 20.33 5 19.5V4.5Z" stroke="#000" stroke-width="2" stroke-linejoin="round" fill="none"/>'
           '<rect x="7.8" y="11.5" width="4.8" height="5.5" rx="1" fill="#000"/>' + "".join(out) + "</svg>\n")
    open(os.path.join(HERE, name), "w").write(svg)
for n in range(3):
    tray(f"tray-{n}.svg", n)
print("svgs written")
