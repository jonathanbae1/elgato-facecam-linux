#!/usr/bin/env bash
set -euo pipefail
app=${VIRTUALCAM_BIN:-"$HOME/.local/bin/elgato-virtualcam"}
output=${1:-/dev/video10}
"$app" --test-camera
if ! "$app" --status; then
    "$app" --start
    trap '"$app" --stop' EXIT
fi
# Require actual frames. FFmpeg can exit successfully on an empty input.
timeout 10s ffmpeg -nostdin -v error -f v4l2 -i "$output" -frames:v 30 -c:v copy -f framecrc - \
    | awk -F, '!/^#/ && NF >= 6 && $5 > 0 { frames++ } END { print frames+0, "frames read from virtual camera"; exit frames != 30 }'
"$app" --status
