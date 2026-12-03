#!/bin/sh
# Builds modemist-voice for the QDC507 (ARMv7, soft-float, glibc 2.22, the
# module's own dynamic loader). Needs zig. The vendor audio library is
# loaded at run time (dlopen); -rdynamic exports main, which the module's
# liblog.so.0 looks up when the vendor library loads.
set -e
cd "$(dirname "$0")"
zig cc -target arm-linux-gnueabi.2.22 -mcpu=cortex_a7 -Os -rdynamic \
  -o modemist-voice.armv7 modemist_voice.c -lpthread -lm -ldl
ls -l modemist-voice.armv7
