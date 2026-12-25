use crate::{camera, config::Config};
use anyhow::{Context, Result, ensure};
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

const KNOWN: [&str; 14] = [
    "zoom_absolute",
    "pan_absolute",
    "tilt_absolute",
    "brightness",
    "contrast",
    "saturation",
    "sharpness",
    "white_balance_automatic",
    "white_balance_temperature",
    "auto_exposure",
    "exposure_time_absolute",
    "gain",
    "backlight_compensation",
    "power_line_frequency",
];
const FRAME: [&str; 3] = ["zoom_absolute", "pan_absolute", "tilt_absolute"];

#[derive(Debug, PartialEq)]
struct Control {
    name: &'static str,
    min: i64,
    max: i64,
    step: i64,
    default: i64,
    value: i64,
    active: bool,
}

impl Control {
    fn check(&self, value: i64) -> Result<()> {
        let name = self.name;
        ensure!(
            self.active,
            "{name} is inactive; turn off its automatic mode first"
        );
        ensure!(
            (self.min..=self.max).contains(&value),
            "{name} must be between {} and {}, not {value}",
            self.min,
            self.max
        );
        ensure!(
            (value - self.min) % self.step == 0,
            "{name} must be {} plus a multiple of {}, not {value}",
            self.min,
            self.step
        );
        // The menu range is 0..=3, but Facecam implements only these two entries.
        ensure!(
            name != "auto_exposure" || matches!(value, 1 | 3),
            "auto_exposure must be 1 (manual) or 3 (automatic), not {value}"
        );
        Ok(())
    }
}

pub fn panel_state(dir: &Path) -> Result<()> {
    let (path, header) = open(dir)?;
    print(header, &read(&path)?)
}

pub fn adjust(dir: &Path, name: &str, value: &str) -> Result<()> {
    let (path, header) = open(dir)?;
    let changes = plan(&read(&path)?, name, value)?;
    if let [("white_balance_automatic", mode)] = changes.as_slice() {
        set_white_balance_mode(&path, *mode as i32)?;
    } else {
        let assignments = changes
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join(",");
        camera::query(&path, &format!("--set-ctrl={assignments}"))?;
    }

    let controls = read(&path)?;
    for (name, wanted) in changes {
        let actual = find(&controls, name)?.value;
        ensure!(
            actual == wanted,
            "camera reports {name}={actual} after setting {wanted}"
        );
    }
    print(header, &controls)
}

#[repr(C)]
struct V4l2Control {
    id: u32,
    value: i32,
}

nix::ioctl_readwrite!(set_control, b'V', 28, V4l2Control);

fn set_white_balance_mode(path: &Path, mode: i32) -> Result<()> {
    let device = OpenOptions::new().read(true).write(true).open(path)?;
    let write = || {
        // V4L2_CID_AUTO_WHITE_BALANCE from linux/v4l2-controls.h.
        let mut control = V4l2Control {
            id: 0x0098_090c,
            value: mode,
        };
        // SAFETY: the descriptor stays open and the struct matches VIDIOC_S_CTRL.
        unsafe { set_control(device.as_raw_fd(), &mut control) }
    };
    // Facecam 4K firmware 2.49 can apply the mode but report EIO, leaving
    // the UVC driver on the old value. Reassert the same absolute mode once.
    // adjust() still requires an independent readback before reporting success.
    let result = match write() {
        Err(nix::errno::Errno::EIO) => write(),
        other => other,
    };
    result.context("setting automatic white balance")?;
    Ok(())
}

/// Finds the camera and formats the mode and choice records.
fn open(dir: &Path) -> Result<(PathBuf, String)> {
    let config = Config::load(dir)?;
    let mut video = config.ffmpeg_params;
    let mut header = format!(
        "mode {} {}\nmirror {}\n",
        video.video_size,
        video.framerate,
        u8::from(config.mirror)
    );
    let choices = camera::choices(&video)?;
    for mode in &choices {
        writeln!(header, "choice {} {}", mode.size(), mode.fps)?;
    }
    // Detect with a supported mode so an unsupported saved mode can still be changed in the panel.
    video.video_size = choices[0].size();
    video.framerate = choices[0].fps;
    Ok((camera::detect(&video)?.path, header))
}

fn read(path: &Path) -> Result<Vec<Control>> {
    let controls = parse(&camera::query(path, "--list-ctrls")?)?;
    ensure!(
        !controls.is_empty(),
        "{} has no supported camera controls",
        path.display()
    );
    Ok(controls)
}

fn parse(list: &str) -> Result<Vec<Control>> {
    list.lines()
        .filter_map(|line| {
            let (head, fields) = line.split_once(':')?;
            let name = head.split_whitespace().next()?;
            let name = KNOWN.into_iter().find(|known| *known == name)?;
            Some(
                parse_control(name, head.contains("(bool)"), fields)
                    .with_context(|| format!("unexpected v4l2-ctl control: {}", line.trim())),
            )
        })
        .collect()
}

fn parse_control(name: &'static str, boolean: bool, fields: &str) -> Result<Control> {
    let (fields, flags) = fields.split_once("flags=").unwrap_or((fields, ""));
    let field = |key: &str| {
        fields
            .split_whitespace()
            .filter_map(|field| field.split_once('='))
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value.parse::<i64>())
            .transpose()
    };
    // v4l2-ctl omits the range for booleans and the step for menus.
    let (min, max) = if boolean {
        (0, 1)
    } else {
        (
            field("min")?.context("missing min")?,
            field("max")?.context("missing max")?,
        )
    };
    let step = field("step")?.unwrap_or(1);
    ensure!(step > 0, "invalid step");
    Ok(Control {
        name,
        min,
        max,
        step,
        default: field("default")?.context("missing default")?,
        value: field("value")?.context("missing value")?,
        active: !flags.split(',').any(|flag| flag.trim() == "inactive"),
    })
}

fn find<'a>(controls: &'a [Control], name: &str) -> Result<&'a Control> {
    controls
        .iter()
        .find(|control| control.name == name)
        .with_context(|| format!("camera has no supported control named {name}"))
}

fn plan(controls: &[Control], name: &str, value: &str) -> Result<Vec<(&'static str, i64)>> {
    let changes = if name == "frame" {
        ensure!(value == "reset", "frame accepts only reset, not {value}");
        FRAME
            .into_iter()
            .map(|name| find(controls, name).map(|control| (control, control.default)))
            .collect::<Result<Vec<_>>>()?
    } else {
        let value = value
            .parse::<i64>()
            .with_context(|| format!("{name} needs an integer, not {value}"))?;
        vec![(find(controls, name)?, value)]
    };
    changes
        .into_iter()
        .map(|(control, value)| {
            control.check(value)?;
            Ok((control.name, value))
        })
        .collect()
}

fn records(mut out: String, controls: &[Control]) -> Result<String> {
    for c in controls {
        writeln!(
            out,
            "ctrl {} {} {} {} {} {} {}",
            c.name,
            c.min,
            c.max,
            c.step,
            c.default,
            c.value,
            u8::from(c.active)
        )?;
    }
    Ok(out)
}

fn print(header: String, controls: &[Control]) -> Result<()> {
    std::io::stdout().write_all(records(header, controls)?.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Facecam output from v4l2-ctl 1.32, with zoom and pan moved off their defaults.
    const LIST: &str = "
User Controls

                     brightness 0x00980900 (int)    : min=-9 max=9 step=1 default=2 value=2 flags=has-min-max
        white_balance_automatic 0x0098090c (bool)   : default=1 value=0
           power_line_frequency 0x00980918 (menu)   : min=0 max=2 default=2 value=2 (60 Hz)
      white_balance_temperature 0x0098091a (int)    : min=2400 max=10000 step=100 default=4500 value=4500 flags=has-min-max

Camera Controls

                  auto_exposure 0x009a0901 (menu)   : min=0 max=3 default=3 value=3 (Aperture Priority Mode)
         exposure_time_absolute 0x009a0902 (int)    : min=1 max=1000 step=1 default=156 value=156 flags=inactive, has-min-max
                   pan_absolute 0x009a0908 (int)    : min=-5184000 max=5184000 step=3600 default=0 value=-7200 flags=has-min-max
                  tilt_absolute 0x009a0909 (int)    : min=-2916000 max=2916000 step=3600 default=0 value=0 flags=has-min-max
                  zoom_absolute 0x009a090d (int)    : min=100 max=400 step=1 default=100 value=250 flags=has-min-max
                 focus_absolute 0x009a090a (int)    : min=0 max=255 step=1 default=0 value=0
";

    #[test]
    fn prints_known_controls_as_records() {
        assert_eq!(
            records(String::new(), &parse(LIST).unwrap()).unwrap(),
            "ctrl brightness -9 9 1 2 2 1
ctrl white_balance_automatic 0 1 1 1 0 1
ctrl power_line_frequency 0 2 1 2 2 1
ctrl white_balance_temperature 2400 10000 100 4500 4500 1
ctrl auto_exposure 0 3 1 3 3 1
ctrl exposure_time_absolute 1 1000 1 156 156 0
ctrl pan_absolute -5184000 5184000 3600 0 -7200 1
ctrl tilt_absolute -2916000 2916000 3600 0 0 1
ctrl zoom_absolute 100 400 1 100 250 1
"
        );
    }

    #[test]
    fn rejects_values_the_camera_does_not_offer() {
        let controls = parse(LIST).unwrap();
        for (name, value) in [
            ("zoom_absolute", "401"),
            ("pan_absolute", "100"),
            ("white_balance_temperature", "4550"),
            ("white_balance_automatic", "2"),
            ("auto_exposure", "2"),
            ("exposure_time_absolute", "200"),
            ("focus_absolute", "1"),
            ("gain", "1"),
            ("brightness", "1,contrast=0"),
            ("frame", "1"),
        ] {
            assert!(plan(&controls, name, value).is_err(), "{name}={value}");
        }
        for (name, value) in [
            ("pan_absolute", -3600),
            ("auto_exposure", 1),
            ("white_balance_temperature", 4600),
        ] {
            assert_eq!(
                plan(&controls, name, &value.to_string()).unwrap(),
                [(name, value)]
            );
        }
    }

    #[test]
    fn frame_reset_restores_only_framing_defaults() {
        assert_eq!(
            plan(&parse(LIST).unwrap(), "frame", "reset").unwrap(),
            [
                ("zoom_absolute", 100),
                ("pan_absolute", 0),
                ("tilt_absolute", 0)
            ]
        );
    }
}
