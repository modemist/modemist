#!/bin/sh
# Assembles the app's module kit (app/resources/kit): the files module
# profiles name in install.files. Run before building the app; `modemist
# serve --module-kit app/resources/kit` uses the same directory.
#
#   module/make-kit.sh [--mavo DIR]
#
# --mavo: MaVo's Resources/ModuleVoice directory, for the QDC507's two
# kernel modules (GPL-2.0, not in this repository; without them the QDC507
# gets no call sound, everything else installs).
set -e
cd "$(dirname "$0")/.."
KIT=app/resources/kit
MAVO=
[ "$1" = --mavo ] && MAVO=$2
mkdir -p "$KIT/modemist-voice" "$KIT/qdc507"

# the call-sound helper, one build per module C library
sh module/voice/build.sh
cp module/voice/modemist-voice.armv7 "$KIT/modemist-voice/armv7-gnueabi-glibc2.22"

# DJI QDC507
cp module/qdc507/prepare.sh "$KIT/qdc507/prepare.sh"
if [ -n "$MAVO" ]; then
  cp "$MAVO/qdc507_aprv3.ko" "$MAVO/qdc507_voice.ko" "$KIT/qdc507/"
else
  echo "make-kit: no --mavo: the QDC507 kit has no kernel modules (no call sound)" >&2
fi
find "$KIT" -type f | sort
