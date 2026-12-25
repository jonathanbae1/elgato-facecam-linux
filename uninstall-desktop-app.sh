#!/usr/bin/env bash
set -euo pipefail
bin="$HOME/.local/bin/elgato-virtualcam"
entry="${XDG_CONFIG_HOME:-$HOME/.config}/autostart/elgato-virtualcam.desktop"
if [[ -x $bin ]]; then "$bin" --quit; fi
rm -f -- "$bin" "$entry" "$HOME/.local/bin/elgato-facecam" \
    "${XDG_DATA_HOME:-$HOME/.local/share}/applications/elgato-facecam.desktop" \
    "${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/scalable/apps/elgato-facecam.svg"
echo 'Removed the app and login entry. Settings, logs, packages and kernel modules were kept.'
