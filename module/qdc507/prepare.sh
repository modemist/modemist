#!/bin/sh
# QDC507 only. Prepares its call sound once per boot, the way SimHolder does it
# on the same module: load MaVo's voice runtime (two kernel modules built for
# its 3.18.44 kernel, APR first) and send the VoLTE calibration through the
# vendor's alsaucm_test, which stays running. Idempotent.
#
# Do not reset the modem (AT+CFUN=1,1) while these are loaded: on the real
# module the modem restart then hangs and AT stops answering until Linux
# itself reboots (2026-12-03). Restart with `reboot` instead.
D=${1:-$(dirname "$0")}
LOG=/run/modemist-alsaucm.log
FIFO=/run/alsaucm_test
loaded() { grep -q "^$1 " /proc/modules; }

loaded qdc507_aprv3 || /sbin/insmod "$D/qdc507_aprv3.ko" || { echo "voice: insmod qdc507_aprv3 failed"; exit 1; }
loaded qdc507_voice || /sbin/insmod "$D/qdc507_voice.ko" || { echo "voice: insmod qdc507_voice failed"; exit 1; }
grep -q mdm9607-tomtom-i2s-snd-card /proc/asound/cards || { echo "voice: no sound card after loading"; exit 1; }

if pidof alsaucm_test >/dev/null; then
  if grep -q "Sent VocProc Cal" "$LOG" 2>/dev/null; then
    echo "voice: ready (calibrated before)"
    exit 0
  fi
  # running but not calibrated (stopped half way, or an earlier failure):
  # start it over rather than run a second one
  kill $(pidof alsaucm_test) 2>/dev/null
  sleep 1
fi
# A FIFO left by a stopped alsaucm_test would take the commands below
# before the new one reads it, and lose them when closed.
rm -f "$FIFO"
: > "$LOG"
# from /, so that nothing stopping the capability's own directory stops it
setsid sh -c "cd /; trap '' HUP; exec /usr/bin/alsaucm_test </dev/null >> $LOG 2>&1" &
i=0; while [ ! -p "$FIFO" ] && [ $i -lt 10 ]; do sleep 1; i=$((i+1)); done
[ -p "$FIFO" ] || { echo "voice: alsaucm_test did not open $FIFO"; exit 1; }
exec 3<> "$FIFO"
printf '%s\n' 'open snd_soc_msm_9x07_Tomtom_I2S' 'set _verb VoLTE' 'set _enadev Auxpcm Rx' 'set _enadev Auxpcm Tx' >&3
exec 3>&-
i=0; while ! grep -q "Sent VocProc Cal" "$LOG" && [ $i -lt 10 ]; do sleep 1; i=$((i+1)); done
grep -q "Sent VocProc Cal" "$LOG" || { echo "voice: calibration not confirmed (see $LOG)"; exit 1; }
echo "voice: ready"
