<div align="center">

<img src="assets/elgato-facecam.svg" alt="" width="96">

# Elgato Facecam for Linux

**A control panel and virtual camera for Elgato Facecam, up to 4K at 60 fps.**

[![CI](https://github.com/jonathanbae1/elgato-facecam-linux/actions/workflows/ci.yml/badge.svg)](https://github.com/jonathanbae1/elgato-facecam-linux/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

<img src="docs/screenshot.png" alt="The control panel: a preview area with resolution and frame rate below it, and framing, image, exposure and white balance controls on the right" width="860">

</div>

Elgato's Camera Hub doesn't run on Linux. This app gives you the same kind of controls, and adds a virtual camera that you can pick in Zoom, Google Meet, OBS or your browser.

## Features

- **Turns on when you need it.** The Facecam starts when an app opens **VirtualCam** and switches off when the app lets go.
- **Framing.** Zoom, pan, tilt and mirror, with a live preview.
- **Picture.** Brightness, contrast, saturation, sharpness, exposure, gain, white balance and anti-flicker.
- **Every mode your camera has.** Pick the resolution and frame rate in the app or from the tray.
- **Recovers by itself.** If the camera stalls or is unplugged mid-stream, the app keeps trying to reconnect.
- **Works from the terminal.** Everything the tray does is also a command.

Tested with a Facecam 4K on CachyOS with KDE Plasma (Wayland).

## Install

### 1. Build tools

You need Rust 1.89 or newer, Clang 19 or newer, a Vulkan driver, and the development packages for Wayland, XCB, xkbcommon, FreeType, HarfBuzz, Fontconfig and D-Bus. On Arch and its relatives:

```sh
sudo pacman -S --needed rust clang git unzip vulkan-icd-loader wayland libxcb libxkbcommon freetype2 harfbuzz fontconfig dbus
```

The window is written in [Blood](https://github.com/anomalyco/blood) and drawn with [wgpu-native](https://github.com/gfx-rs/wgpu-native). Install the versions this project uses:

```sh
curl -fsSL https://raw.githubusercontent.com/anomalyco/blood/v0.0.23/tools/install/install.sh | sh -s -- --version 0.0.23

curl -fLO https://github.com/gfx-rs/wgpu-native/releases/download/v29.0.1.1/wgpu-linux-x86_64-release.zip
unzip wgpu-linux-x86_64-release.zip -d ~/.local/wgpu-native
```

On ARM, use `wgpu-linux-aarch64-release.zip`. The app loads wgpu-native when it runs, so keep that folder. To put it somewhere else, set `WGPU_PREFIX` to its full path when you build.

### 2. The app

```sh
git clone https://github.com/jonathanbae1/elgato-facecam-linux.git
cd elgato-facecam-linux
./install-desktop-app.sh
~/.local/bin/elgato-virtualcam --open
```

The installer uses `pacman` or `apt` to add FFmpeg, v4l-utils and v4l2loopback. It then asks for your password to load the camera modules and create VirtualCam at `/dev/video10`. The app itself never runs as root.

If you already manage v4l2loopback yourself, or use another distribution, install those packages and run `./install-desktop-app.sh --user-only`.

The tray icon starts at login with the camera off. KDE Plasma shows it out of the box; GNOME needs an AppIndicator extension.

## Use

Choose **VirtualCam** once in your meeting app, not the Facecam itself. After that, the camera follows the app: opening a call or a video preview turns it on, and closing it turns it off. Some apps keep the camera open while your video is muted.

Open **Elgato Facecam** from your application menu, or right-click the tray icon.

- The small tick on a slider marks the camera's default. **Reset** appears once you've moved away from it.
- **Mirror** flips the preview and what other people see, including any text.
- Resolution and frame rate changes wait until no app is using the camera.
- **Gain** is the closest control to ISO. It uses the camera's own scale.

The tray icon is gray when waiting, amber when starting, green when streaming and red when something is wrong. **Start Camera** keeps the camera on until you choose **Stop Camera**.

### Commands

| Command | What it does |
|---|---|
| `elgato-virtualcam` | Start the tray |
| `elgato-virtualcam --open` | Open the control panel |
| `elgato-virtualcam --test-camera` | Show the detected camera and its mode |
| `elgato-virtualcam --start` / `--stop` | Turn the camera on or off |
| `elgato-virtualcam --status` | Show what the camera is doing |
| `elgato-virtualcam --set-mode 3840x2160 60` | Change resolution and frame rate |
| `elgato-virtualcam --mirror on` / `off` | Flip the picture |
| `elgato-virtualcam --quit` | Stop everything and close the tray |

Run `elgato-virtualcam --help` for the full list.

### Settings file

The app and tray save resolution, frame rate and mirror for you. Other options live in `~/.config/elgato-virtualcam/config.json`; quit the tray before editing it.

```json
{
  "virtual_device": "/dev/video10",
  "mirror": false,
  "ffmpeg_params": {
    "video_size": "3840x2160",
    "framerate": 60,
    "input_format": "auto",
    "output_format": "yuv420p"
  },
  "ui": { "show_notifications": true }
}
```

## Troubleshooting

**The camera is plugged in but not found.** This usually means the system updated its kernel and hasn't restarted yet. If `uname -r` doesn't match a folder in `/lib/modules`, restart. On CachyOS, `sudo ./setup-camera.sh` can load the matching modules from the package cache without a restart.

**VirtualCam is missing from an app.** Check that the tray is running and that `v4l2-ctl --list-devices` lists VirtualCam, then restart the app.

**The stream won't start.** Close any program using the Facecam directly, since only one can. Details are in `virtualcam.log` and `virtualcam.err.log`, next to the settings file.

## How it works

```mermaid
flowchart LR
    camera[Facecam] --> ffmpeg[FFmpeg]
    ffmpeg --> controller[Rust controller]
    controller --> loopback["VirtualCam (v4l2loopback)"]
    loopback --> apps[Zoom, Meet, OBS]
    controller --> panel[Control panel preview]
```

Linux already supports the Facecam through its standard `uvcvideo` driver, so this project doesn't add a driver. The controller in `src/` watches v4l2loopback for apps that want video, and runs FFmpeg only while one does. The control panel in `panel/` talks to the controller, so its preview never competes with your call for the camera. Video is never saved.

## Development

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
./build-panel.sh          # checks and builds the control panel
./test-desktop-app.sh     # reads 30 frames from an installed app and a real camera
```

## Uninstall

`./uninstall-desktop-app.sh` removes the app and its login entry. Settings, packages and camera modules stay. To stop creating VirtualCam at boot, also remove `/etc/modules-load.d/elgato-virtualcam.conf` and `/etc/modprobe.d/elgato-virtualcam.conf`.

## Credits

This project began as a rewrite of [ubuntu-elgato-facecam](https://github.com/Aaronontheweb/ubuntu-elgato-facecam) by Aaron Stannard. Available under the [MIT license](LICENSE).

This is an independent project, not affiliated with or endorsed by Elgato or Corsair.
