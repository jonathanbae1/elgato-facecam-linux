#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "$0")"
if (( EUID == 0 )); then echo 'Run as your desktop user, not root.' >&2; exit 1; fi
case ${1:-} in
    --user-only) ;;
    '')
        if command -v pacman >/dev/null; then
            deps=(v4l-utils ffmpeg libnotify)
            if ! modinfo v4l2loopback >/dev/null 2>&1 && [[ $(uname -r) != *-cachyos ]]; then
                deps+=(v4l2loopback-dkms)
            fi
            sudo pacman -S --needed "${deps[@]}"
        elif command -v apt-get >/dev/null; then
            sudo apt-get update
            sudo apt-get install -y v4l-utils ffmpeg libnotify-bin v4l2loopback-dkms "linux-headers-$(uname -r)"
        fi
        sudo ./setup-camera.sh
        ;;
    *) echo 'Usage: ./install-desktop-app.sh [--user-only]' >&2; exit 2 ;;
esac
cargo build --locked --release
./build-panel.sh
mkdir -p "$HOME/.local/bin"
for name in elgato-virtualcam elgato-facecam; do
    bin="$HOME/.local/bin/$name"
    install -m755 "${CARGO_TARGET_DIR:-target}/release/$name" "$bin.new"
    mv -f -- "$bin.new" "$bin"
done
install -Dm644 assets/elgato-facecam.svg \
    "${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/scalable/apps/elgato-facecam.svg"
"$HOME/.local/bin/elgato-virtualcam" --install-autostart
echo 'Open Elgato Facecam from the application menu or run elgato-virtualcam --open.'
