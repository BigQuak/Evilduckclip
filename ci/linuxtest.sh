#!/bin/bash
# End-to-end test of the built-in Linux engine on a virtual X11 screen with a virtual sound card.
# The daemon runs with a PATH that has no ffmpeg, so every step proves the ffmpeg-free code. ffprobe/ffmpeg are only used to check results.
BIN="$1"; FAIL=0
ok() { echo "PASS: $1"; }
bad() { echo "FAIL: $1"; FAIL=$((FAIL+1)); }
T=$(mktemp -d); export HOME=$T XDG_CONFIG_HOME=$T/c XDG_DATA_HOME=$T/d XDG_RUNTIME_DIR=$T/run DISPLAY=:77 XDG_SESSION_TYPE=x11 EDC_SW_ENCODE=1
mkdir -p $XDG_RUNTIME_DIR $T/d/evilduckclip $T/emptybin; ln -s "$(which pactl)" $T/emptybin/pactl; chmod 700 $XDG_RUNTIME_DIR
unset WAYLAND_DISPLAY
(Xvfb :77 -screen 0 1280x720x24 >/dev/null 2>&1 &); sleep 2
(xclock -digital -update 1 -geometry 400x120+100+100 >/dev/null 2>&1 &)
(xeyes -geometry 300x200+600+300 >/dev/null 2>&1 &)
pulseaudio --start --exit-idle-time=-1 --load="module-null-sink sink_name=virt" 2>/dev/null; sleep 2
pactl set-default-sink virt
pactl load-module module-null-source source_name=fakemic >/dev/null
ffmpeg -v error -y -f lavfi -i "sine=frequency=440:duration=120" $T/tone.wav; (paplay $T/tone.wav >/dev/null 2>&1 &)
cat > $T/d/evilduckclip/settings.json <<J
{"nativeEngine":true,"fps":15,"bitrate":6,"replaySeconds":20,"audioDevice":"Desktop sound (what you hear)","outputDir":"$T/Videos","replayAuto":false}
J
(env PATH=$T/emptybin "$BIN" >$T/daemon.log 2>&1 &); sleep 3
B=http://127.0.0.1:47831; H='X-GSR: 1'
post() { curl -s -X POST -H "$H" -H 'Content-Type: application/json' -d "${2:-{\}}" $B$1; }
TOK=$(curl -s -H "$H" $B/api/boot | python3 -c "import sys,json;print(json.load(sys.stdin)['token'])")
curl -s -H "$H" "$B/api/devices?refresh=1" | grep -q "Microphone: fakemic" && ok "microphone is listed by name" || bad "microphone list"
post /api/replay/start >/dev/null; sleep 14; post /api/replay/save >/dev/null; sleep 3
R=$(find $T/Videos -name 'Replay_*.mp4' | head -1)
if [ -n "$R" ]; then ok "replay saved"; else bad "replay saved"; fi
V=$(ffprobe -v error -count_frames -select_streams v -show_entries stream=codec_name,nb_read_frames -of csv=p=0 "$R" 2>&1)
case "$V" in h264,*) ok "video decodes ($V)";; *) bad "video ($V)";; esac
A=$(ffprobe -v error -select_streams a -show_entries stream=codec_name -of csv=p=0 "$R" 2>&1)
[ "$A" = "aac" ] && ok "sound track is AAC" || bad "sound track ($A)"
VOL=$(ffmpeg -v info -i "$R" -vn -af volumedetect -f null - 2>&1 | grep mean_volume | sed 's/.*mean_volume: //')
case "$VOL" in -[0-9]*) ok "sound is not silent ($VOL)";; *) bad "sound level ($VOL)";; esac
ffmpeg -v error -i "$R" -f null - 2>$T/dec.err; [ ! -s $T/dec.err ] && ok "clip decodes without errors" || { bad "decode errors"; head -3 $T/dec.err; }
REL=${R#$T/Videos/}
J=$(curl -s -o $T/f.jpg -w "%{http_code} %{size_download}" -H "$H" "$B/api/frame?path=$REL&at=3&w=480&t=$TOK&nof=1")
set -- $J; [ "$1" = 200 ] && [ "$2" -gt 2000 ] && ok "preview frame without ffmpeg ($2 bytes)" || bad "preview frame ($J)"
post /api/trim "{\"path\":\"$REL\",\"start\":2,\"end\":5,\"precise\":true,\"replace\":false}" | grep -q '"ok":true' && ok "precise trim without ffmpeg" || bad "precise trim"
post /api/trim "{\"path\":\"$REL\",\"start\":2,\"end\":5,\"precise\":false,\"replace\":false}" | grep -q '"ok":true' && ok "lossless trim" || bad "lossless trim"
post /api/screenshot >/dev/null; sleep 2; [ -n "$(find $T/Videos -name '*.png')" ] && ok "screenshot without ffmpeg" || bad "screenshot"
mkdir -p $T/Videos/Desktop; ffmpeg -v error -y -f lavfi -i testsrc2=size=1280x720:rate=30 -t 3 -c:v libx265 -preset ultrafast -tag:v hvc1 -x265-params log-level=error -pix_fmt yuv420p $T/Videos/Desktop/hevc_made.mp4
J=$(curl -s -o $T/h.jpg -w "%{http_code} %{size_download}" -H "$H" "$B/api/frame?path=Desktop/hevc_made.mp4&at=1.5&w=480&t=$TOK&nof=1")
set -- $J; [ "$1" = 200 ] && [ "$2" -gt 2000 ] && ok "HEVC clip preview without ffmpeg ($2 bytes)" || bad "HEVC preview ($J)"
post /api/replay/stop >/dev/null; sleep 2
python3 - $T/d/evilduckclip/settings.json <<'PY'
import json,sys
p=sys.argv[1]; s=json.load(open(p)); s["audioDevice"]="Desktop sound + microphone: fakemic"; json.dump(s,open(p,"w"))
PY
curl -s -X POST -H "$H" -H 'Content-Type: application/json' -d "$(cat $T/d/evilduckclip/settings.json)" $B/api/settings >/dev/null
post /api/record/start >/dev/null; sleep 8; post /api/record/stop >/dev/null; sleep 3
C=$(find $T/Videos -name 'Video_*.mp4' | head -1)
if [ -n "$C" ]; then ok "recording saved"; ffprobe -v error -show_entries stream=codec_name -of csv=p=0 "$C" | tr '\n' ' ' | grep -q "h264 aac" && ok "recording has video and sound" || bad "recording streams"; else bad "recording saved"; fi
echo "--- capture.log"; cat $T/d/evilduckclip/capture.log 2>/dev/null | tail -5; echo "--- daemon.log"; tail -5 $T/daemon.log
post /api/quit >/dev/null
echo "TOTAL FAILURES: $FAIL"; exit $FAIL
