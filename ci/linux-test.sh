#!/bin/bash
# Headless X11 checks for the Linux build: Xvfb + openbox + a couple of windows,
# record region/window/screen from the CLI, stop a --hud recording with --stop,
# and render the picker and pill to PNGs. Everything lands in ci-out/.
set -u
BIN=${1:-target/release/ScreenRec}
OUT=ci-out
rm -rf "$OUT" && mkdir -p "$OUT"
export DISPLAY=:99
unset WAYLAND_DISPLAY
Xvfb :99 -screen 0 1920x1080x24 >/dev/null 2>&1 &
sleep 1
openbox >/dev/null 2>&1 &
xsetroot -solid '#3a5f8a'
xlogo -geometry 500x400+150+120 >/dev/null 2>&1 &
xclock -update 1 -geometry 300x300+900+200 >/dev/null 2>&1 &
xeyes -geometry 300x200+1300+600 >/dev/null 2>&1 &
sleep 2
import -window root "$OUT/desktop.png" 2>/dev/null || true

fail=0
run() { echo "+ $*"; "$@" 2>&1 | tee -a "$OUT/log.txt"; return "${PIPESTATUS[0]}"; }

run "$BIN" --region 100,100,800,450 --seconds 3 --out "$OUT/region.mp4" || fail=1
run "$BIN" --window xclock --seconds 3 --out "$OUT/window.mp4" || fail=1
run "$BIN" --screen --seconds 2 --fps 30 --out "$OUT/screen.mp4" || fail=1

# Pill + stop from another process.
"$BIN" --region 200,200,600,400 --hud --out "$OUT/hud.mp4" > "$OUT/hud-run.txt" 2>&1 &
HUD_PID=$!
sleep 3
import -window root "$OUT/hud-on-screen.png" 2>/dev/null || true
run "$BIN" --stop || fail=1
wait $HUD_PID || fail=1
cat "$OUT/hud-run.txt" | tee -a "$OUT/log.txt"

run "$BIN" --picker-shot "$OUT/picker-hover.png" 1000 300 || fail=1
run "$BIN" --picker-shot "$OUT/picker-drag.png" 1100 700 300 250 || fail=1
run "$BIN" --picker-shot "$OUT/picker-desktop.png" 100 950 || fail=1
run "$BIN" --hud-shot "$OUT/hud.png" || fail=1

for f in region window screen hud; do
  if [ -s "$OUT/$f.mp4" ]; then
    n=$(ffprobe -v error -count_frames -select_streams v:0 -show_entries stream=nb_read_frames,width,height,avg_frame_rate -show_entries format=duration -of compact "$OUT/$f.mp4")
    echo "$f: $n" | tee -a "$OUT/log.txt"
    ffmpeg -v error -y -sseof -1 -i "$OUT/$f.mp4" -frames:v 1 "$OUT/$f-last.png" || fail=1
  else
    echo "$f: MISSING" | tee -a "$OUT/log.txt"
    fail=1
  fi
done
exit $fail
