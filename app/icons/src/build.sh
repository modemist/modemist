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
# `build.sh tray` redoes only the menu bar images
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
