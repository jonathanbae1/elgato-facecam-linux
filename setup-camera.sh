#!/usr/bin/env bash
# One-time machine setup. The Rust application itself runs unprivileged.
set -euo pipefail
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
export LC_ALL=C
fail() { echo "$*" >&2; exit 1; }
(( EUID == 0 )) || fail 'Run sudo ./setup-camera.sh to load the camera modules.'
release=$(uname -r)
args=()

# A rolling update can remove the running kernel's module tree before the
# next boot. Use only matching, signed media modules, never replace /boot.
if [[ ! -d /lib/modules/$release && $release == *-cachyos && ( ! -d /sys/module/uvcvideo || ! -d /sys/module/v4l2loopback ) ]]; then
    shopt -s nullglob
    packages=(/var/cache/pacman/pkg/linux-cachyos-"${release%-cachyos}"-*.pkg.tar.zst)
    (( ${#packages[@]} == 1 )) || fail "No unique cached linux-cachyos package for $release. Use a kernel with installed modules."
    pkg=${packages[0]}
    pacman-key --verify "$pkg.sig" "$pkg"
    work=$(mktemp -d)
    trap 'rm -rf -- "$work"' EXIT
    base=usr/lib/modules/$release
    bsdtar -xf "$pkg" -C "$work" --strip-components 1 "$base/kernel/drivers/media" \
        "$base/modules.order" "$base/modules.builtin" "$base/modules.builtin.modinfo"
    depmod -b "$work" "$release"
    args=(-d "$work")
fi

options='devices=1 video_nr=10 card_label=VirtualCam exclusive_caps=1'
modconf=/etc/modprobe.d/elgato-virtualcam.conf
bootconf=/etc/modules-load.d/elgato-virtualcam.conf
check_file() {
    if [[ -e $1 && $(cat "$1") != "$2" ]]; then fail "Won't overwrite existing $1; check its settings."; fi
}
check_file "$modconf" "options v4l2loopback $options"
check_file "$bootconf" v4l2loopback
if [[ ! -d /sys/module/uvcvideo ]]; then modprobe "${args[@]}" uvcvideo; fi
if [[ ! -d /sys/module/v4l2loopback ]]; then
    [[ ! -e /dev/video10 ]] || fail '/dev/video10 is already in use; choose another virtual device.'
    # The fixed options above are also used at boot.
    read -ra params <<< "$options"
    modprobe "${args[@]}" v4l2loopback "${params[@]}"
fi
udevadm settle --timeout=5
[[ -c /dev/video10 ]] && v4l2-ctl -d /dev/video10 --info | grep -E 'Driver name[[:space:]]*:[[:space:]]*v4l2 ?loopback$' \
    || fail 'No loopback at /dev/video10. Check v4l2-ctl --list-devices; existing devices were not unloaded.'
mkdir -p /etc/modprobe.d /etc/modules-load.d
set -C
if [[ ! -e $modconf ]]; then echo "options v4l2loopback $options" > "$modconf"; fi
if [[ ! -e $bootconf ]]; then echo v4l2loopback > "$bootconf"; fi
v4l2-ctl --list-devices
