#!/bin/sh
# Renders the icon SVGs (make.py) to PNG with headless Chrome and regenerates
# the app icons: macOS from the padded squircle, everything else from the
# full tile, Android's adaptive icon from the two layers.
#
#   app/icons/src/build.sh
set -e
cd "$(dirname "$0")"
CH="${CHROME:-/Applications/Google Chrome.app/Contents/MacOS/Google Chrome}"
python3 make.py
OUT=png; mkdir -p "$OUT"
render() { # svg size out.png
  "$CH" --headless=new --disable-gpu --hide-scrollbars --default-background-color=00000000 \
    --window-size="$2,$2" --force-device-scale-factor=1 --screenshot="$PWD/$3" "file://$PWD/$1" 2>/dev/null
}
# `build.sh tray` redoes only the menu bar images; `build.sh pwa` only the web/PWA icons
if [ "$1" = pwa ] || [ -z "$1" ]; then
  PWA=../../../web/icons; mkdir -p "$PWA"
  render pwa-192.svg 192 "$OUT/pwa-192.png"
  render pwa-512.svg 512 "$OUT/pwa-512.png"
  render pwa-apple.svg 180 "$OUT/pwa-apple.png"
  render pwa-maskable.svg 512 "$OUT/pwa-maskable.png"
  # Re-encode PNGs at max zlib compression (and drop alpha on opaque icons) to keep the module binary small.
  python3 - "$OUT" "$PWA" <<'PY'
import os, struct, sys, zlib
src, dst = sys.argv[1], sys.argv[2]
def opt_png(inp, outp, opaque=False):
    raw = open(inp, "rb").read()
    assert raw[:8] == b"\x89PNG\r\n\x1a\n"
    pos, idat = 8, bytearray()
    w = h = bd = ct = 0
    while pos < len(raw):
        n, ty = struct.unpack(">I4s", raw[pos:pos+8])
        data = raw[pos+8:pos+8+n]
        pos += 12 + n
        if ty == b"IHDR":
            w, h, bd, ct = struct.unpack(">IIBB", data[:10])
        elif ty == b"IDAT":
            idat.extend(data)
    if bd != 8 or ct not in (2, 6):
        open(outp, "wb").write(raw); return
    bpp = 4 if ct == 6 else 3
    stride = w * bpp
    dec = zlib.decompress(bytes(idat))
    # Unfilter scanlines
    rows = []
    prev = bytes(stride)
    for y in range(h):
        off = y * (stride + 1)
        ft = dec[off]
        line = bytearray(dec[off+1:off+1+stride])
        if ft == 1:
            for i in range(bpp, stride): line[i] = (line[i] + line[i-bpp]) & 0xff
        elif ft == 2:
            for i in range(stride): line[i] = (line[i] + prev[i]) & 0xff
        elif ft == 3:
            for i in range(stride):
                a = line[i-bpp] if i >= bpp else 0
                line[i] = (line[i] + ((a + prev[i]) >> 1)) & 0xff
        elif ft == 4:
            for i in range(stride):
                a = line[i-bpp] if i >= bpp else 0
                b = prev[i]
                c = prev[i-bpp] if i >= bpp else 0
                p = a + b - c
                pa, pb, pc = abs(p-a), abs(p-b), abs(p-c)
                pr = a if pa <= pb and pa <= pc else (b if pb <= pc else c)
                line[i] = (line[i] + pr) & 0xff
        rows.append(bytes(line))
        prev = rows[-1]
    out_ct = 2 if (opaque and ct == 6) else ct
    out_bpp = 3 if out_ct == 2 else 4
    if out_ct == 2 and ct == 6:
        rows = [b"".join(r[i:i+3] for i in range(0, len(r), 4)) for r in rows]
    # Re-filter with Up (2) or Sub (1) — pick whichever compresses smaller per row? Paeth/Up works great for vertical gradients.
    def encode(mode):
        buf = bytearray()
        pr = bytes(w * out_bpp)
        for r in rows:
            buf.append(mode)
            if mode == 1:
                buf.extend((r[i] - (r[i-out_bpp] if i >= out_bpp else 0)) & 0xff for i in range(len(r)))
            elif mode == 2:
                buf.extend((r[i] - pr[i]) & 0xff for i in range(len(r)))
            else:
                buf.extend(r)
            pr = r
        return zlib.compress(bytes(buf), 9)
    comp = min((encode(m) for m in (0, 1, 2)), key=len)
    def chunk(ty, data):
        return struct.pack(">I", len(data)) + ty + data + struct.pack(">I", zlib.crc32(ty + data) & 0xffffffff)
    ihdr = struct.pack(">IIBBBBB", w, h, 8, out_ct, 0, 0, 0)
    out = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", comp) + chunk(b"IEND", b"")
    open(outp, "wb").write(out if len(out) < len(raw) else raw)
opt_png(f"{src}/pwa-192.png", f"{dst}/icon-192.png", opaque=False)
opt_png(f"{src}/pwa-512.png", f"{dst}/icon-512.png", opaque=False)
opt_png(f"{src}/pwa-apple.png", f"{dst}/apple-touch-icon.png", opaque=True)
opt_png(f"{src}/pwa-maskable.png", f"{dst}/icon-maskable-512.png", opaque=True)
PY
  [ "$1" = pwa ] && { echo "pwa icons done"; exit 0; }
fi
[ "$1" = tray ] || for s in modemist-macos modemist-full android-bg android-fg; do render $s.svg 1024 $OUT/$s.png; done
for n in 0 1 2; do
  # the 24-unit tray art drawn at 36 px (18 pt @2x)
  sed 's/width="24" height="24"/width="36" height="36"/' tray-$n.svg > $OUT/tray-$n.svg
  render $OUT/tray-$n.svg 36 $OUT/tray-$n.png
done
cp $OUT/tray-0.png $OUT/tray-1.png $OUT/tray-2.png ../
[ "$1" = tray ] && { echo "tray icons done"; exit 0; }
# all platforms from the full tile, then macOS from the squircle
cat > $OUT/manifest.json <<J
{ "default": "modemist-full.png", "android_bg": "android-bg.png", "android_fg": "android-fg.png", "android_fg_scale": 100 }
J
( cd ../.. && cargo tauri icon icons/src/$OUT/manifest.json )
( cd ../.. && cargo tauri icon icons/src/$OUT/modemist-macos.png -o icons/src/$OUT/mac >/dev/null && cp icons/src/$OUT/mac/icon.icns icons/icon.icns )
rm -rf $OUT/mac
echo "icons done"
