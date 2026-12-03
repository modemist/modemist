#!/bin/sh
# QDC507, development: a call-sound check to run inside the module during
# an active call (answered by hand or by a script). One voice session, 15 s,
# a 1 kHz tone into the call, the far end recorded; results in /tmp/exp/.
# The helper's options are the ones in profiles/dji/qdc507.yaml
# (install.sound.helper), repeated here; keep the two in step.
cd "$(dirname "$0")"
O=/tmp/exp; rm -rf $O; mkdir -p $O
./modemist-voice record 15 $O/a.raw --verbose \
  --vendor-lib libql_lib_audio.so.1 \
  --capture-device hw:0,6 --playback-device hw:0,5 --period 128 \
  --route-device hw:0,4 \
  --route-mixer 'SEC_AUX_PCM_RX_Voice Mixer VoLTE=0:1' \
  --route-mixer 'VoLTE_Tx Mixer SEC_AUX_PCM_TX_VoLTE=0:1' \
  --route-mixer 'AFE_PCM_RX_Voice Mixer VoLTE=1:0' \
  --route-mixer 'VoLTE_Tx Mixer AFE_PCM_TX_VoLTE=1:0' \
  --reset-fifo /run/voc_svr --reset-line T --reset-line T --reset-line B \
  > $O/a.log 2>&1 &
p=$!; sleep 3
{ echo "-- at 3 s"; for d in 6c 5p 4c; do printf "pcm$d "; grep -E "^state|hw_ptr|appl_ptr" /proc/asound/card0/pcm$d/sub0/status | tr '\n' ' '; echo; done; } >> $O/log 2>&1
i=0; while kill -0 $p 2>/dev/null && [ $i -lt 16 ]; do sleep 1; i=$((i+1)); done
kill $p 2>/dev/null; sleep 1
grep -E "sound on|sound off|pacing|error|reset" $O/a.log >> $O/log
echo DONE >> $O/log
