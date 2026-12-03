#!/bin/bash
# Plays files from disk (silently) in the Rust headless player and checks what reaches the output, by numbers:
# each format's pitch in each channel, its length, that nothing clicks or drops inside it, a pause, a seek, and the
# end. Tones are made with ffmpeg (and afconvert on the Mac, for Apple's AAC and HE-AAC); a format ffmpeg can't
# write here is skipped. The capture is DRIFTWAVE_OUTPUT_WAV; scripts/tone-check.py judges it.
# Usage: scripts/file-test.sh
set -uo pipefail
cd "$(dirname "$0")/.."
REPO=$(pwd)
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/ProjectBuilds/shortwave-macos/rust-target}"
PLAYER="${DRIFTWAVE_PLAYER:-$CARGO_TARGET_DIR/release/driftwave-player}"
[ -x "$PLAYER" ] || (cd rust && cargo build --release -p driftwave-audio --bin driftwave-player -q) || { echo "build failed"; exit 1; }
command -v ffmpeg >/dev/null || { echo "ffmpeg is needed to make the test tones"; exit 1; }
W=$(mktemp -d "${TMPDIR:-/tmp}/driftwave-filetest.XXXXXX"); trap 'rm -rf "$W"' EXIT
FAIL=0

# 12 s: 440 Hz on the left, 660 Hz on the right.
ffmpeg -loglevel error -f lavfi -i "sine=frequency=440:sample_rate=44100:duration=12" -f lavfi -i "sine=frequency=660:sample_rate=44100:duration=12" \
  -filter_complex "[0][1]amerge=inputs=2,volume=4" -ac 2 "$W/base.wav" || { echo "ffmpeg couldn't make the tone"; exit 1; }
make() { ffmpeg -loglevel error -y -i "$W/base.wav" "${@:2}" "$W/$1" 2>/dev/null; }
make t.mp3 -codec:a libmp3lame -b:a 192k
make t.m4a -c:a aac -b:a 160k
make alac.m4a -c:a alac
make t.flac -c:a flac
make t96.flac -ar 96000 -c:a flac
make t.ogg -c:a libvorbis || make t.ogg -c:a vorbis -strict -2 -ac 2
make t.aiff -c:a pcm_s16be
make t48.wav -ar 48000 -c:a pcm_s24le
make adpcm.wav -c:a adpcm_ima_wav
make raw.aac -c:a aac -f adts
if command -v afconvert >/dev/null; then
  afconvert -f m4af -d aac -b 256000 "$W/base.wav" "$W/apple.m4a" 2>/dev/null
  afconvert -f m4af -d aach -b 64000 "$W/base.wav" "$W/he.m4a" 2>/dev/null
fi

play() { # file, then the player's own flags
  DRIFTWAVE_OUTPUT_WAV="$W/cap.wav" "$PLAYER" -playFile "$W/$1" -quitAfter 40 "${@:2}" >"$W/out.log" 2>&1
  grep -q "ended at" "$W/out.log" || { echo "never ended: $(grep -E 'failed' "$W/out.log" | head -1)"; return 1; }
}
for f in t.mp3 t.m4a apple.m4a he.m4a alac.m4a t.flac t96.flac t.ogg t.aiff t48.wav adpcm.wav raw.aac; do
  [ -s "$W/$f" ] || { echo "SKIP $f (couldn't be made here)"; continue; }
  # ADPCM's own noise is as rough as a click: its pitch, length and silences are judged, its smoothness isn't.
  NOISY=""; [ "$f" = adpcm.wav ] && NOISY="--noisy"
  # Straight through: 12 s of the two tones. (HE-AAC rings more at the ends: a wider edge.)
  if play "$f" && R=$(python3 "$REPO/scripts/tone-check.py" "$W/cap.wav" --left 440 --right 660 --sound 12 --edge 0.15 $NOISY); then
    echo "PASS $f: $R ($(grep -o 'decoder=[a-z0-9_-]*' "$W/out.log" | head -1))"
  else echo "FAIL $f: ${R:-$(tail -1 "$W/out.log")}"; FAIL=1; fi
  # Paused from 3 s to 5 s, then at 7 s (5 s into the file) back to 2 s: 3 + 2 of silence + 2 + 10 = 17 s.
  if play "$f" -pauseAt 3 -resumeAt 5 -seekAt 7 -seekTo 2 && R=$(python3 "$REPO/scripts/tone-check.py" "$W/cap.wav" --left 440 --right 660 --sound 17 --gap 2 --edge 0.15 $NOISY); then
    echo "PASS $f, paused and moved: $R"
  else echo "FAIL $f, paused and moved: ${R:-$(tail -1 "$W/out.log")}"; FAIL=1; fi
done

# What can't be played says so in words, and quits.
echo "not audio" > "$W/junk.mp3"
OUT=$("$PLAYER" -info "$W/junk.mp3" 2>&1 || true)
[[ "$OUT" == *"info failed"* ]] && echo "PASS a file that isn't audio is refused" || { echo "FAIL junk was read"; FAIL=1; }
OUT=$("$PLAYER" -info "$W/nothere.mp3" 2>&1 || true)
[[ "$OUT" == *"can't be found"* ]] && echo "PASS a missing file says so" || { echo "FAIL a missing file"; FAIL=1; }
# Tags.
ffmpeg -loglevel error -y -i "$W/base.wav" -t 2 -metadata title="Tone Test" -metadata artist="Driftwave Lab" -metadata album="Signals" -metadata track=3 -codec:a libmp3lame "$W/tagged.mp3"
ffmpeg -loglevel error -y -i "$W/base.wav" -t 2 -metadata title="Tone Test" -metadata artist="Driftwave Lab" -metadata album="Signals" "$W/tagged.wav"
for f in tagged.mp3 tagged.wav; do
  OUT=$("$PLAYER" -info "$W/$f" 2>&1 || true)
  [[ "$OUT" == *'title="Tone Test" artist="Driftwave Lab" album="Signals"'* ]] && echo "PASS $f: tags read" || { echo "FAIL $f: tags"; FAIL=1; }
done
[ $FAIL = 0 ] && echo "PASS file test" || echo "FAIL file test"
exit $FAIL
