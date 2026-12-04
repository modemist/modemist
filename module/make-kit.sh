#!/bin/sh
# Assembles the app's module kit (app/resources/kit): the files module
# profiles name in install.files, and the notices and licenses for what it
# carries. Run before building the app; `modemist serve --module-kit
# app/resources/kit` uses the same directory.
#
#   module/make-kit.sh [--mavo DIR]
#
# The QDC507's two kernel modules (MaVo's, GPL-2.0) come from
# third_party/mavo; --mavo DIR takes them from another directory instead
# (MaVo's Resources/ModuleVoice). The QDC507 profile pins their SHA-256, so
# a different build is refused at install until the profile says so.
set -e
cd "$(dirname "$0")/.."
KIT=app/resources/kit
MAVO=third_party/mavo
[ "$1" = --mavo ] && MAVO=$2
for f in qdc507_aprv3.ko qdc507_voice.ko; do
  [ -f "$MAVO/$f" ] || { echo "make-kit: $MAVO/$f is missing" >&2; exit 1; }
done
mkdir -p "$KIT/modemist-voice" "$KIT/qdc507" "$KIT/licenses"

# the call-sound helper, one build per module C library
sh module/voice/build.sh
cp module/voice/modemist-voice.armv7 "$KIT/modemist-voice/armv7-gnueabi-glibc2.22"

# DJI QDC507: the kernel modules travel with their license
cp module/qdc507/prepare.sh "$KIT/qdc507/prepare.sh"
cp "$MAVO/qdc507_aprv3.ko" "$MAVO/qdc507_voice.ko" "$KIT/qdc507/"
cp third_party/licenses/GPL-2.0.txt "$KIT/qdc507/COPYING-GPL-2.0"

# Modemist's own license, then notices and license texts for everything
# above (and the app)
cp LICENSE "$KIT/LICENSE"
cp THIRD_PARTY_NOTICES.md "$KIT/THIRD_PARTY_NOTICES.md"
cp third_party/licenses/* "$KIT/licenses/"
find "$KIT" -type f | sort
