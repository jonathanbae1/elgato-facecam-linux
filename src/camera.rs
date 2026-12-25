use crate::config::Video;
use anyhow::{Context, Result, bail, ensure};
use std::fs;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Camera {
    pub path: PathBuf,
    pub name: String,
    pub format: &'static str,
}

pub(crate) fn query(path: &Path, option: &str) -> Result<String> {
    let output = Command::new("v4l2-ctl")
        .env("LC_ALL", "C")
        .arg("--device")
        .arg(path)
        .arg(option)
        .output()
        .context("cannot run v4l2-ctl; install v4l-utils")?;
    ensure!(
        output.status.success(),
        "v4l2-ctl {option} on {}: {} {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr).trim(),
        String::from_utf8_lossy(&output.stdout).trim()
    );
    Ok(String::from_utf8(output.stdout)?)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

impl Mode {
    pub fn matches(self, video: &Video) -> bool {
        self.fps == video.framerate && self.size() == video.video_size
    }

    pub fn size(self) -> String {
        format!("{}x{}", self.width, self.height)
    }
}

impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} × {} · {} fps", self.width, self.height, self.fps)
    }
}

// UVC advertises discrete intervals for each size within each FOURCC block.
fn modes(list: &str, input: &str) -> std::collections::BTreeMap<Mode, &'static str> {
    const FORMATS: [(&str, &str); 5] = [
        ("NV12", "nv12"),
        ("YU12", "yuv420p"),
        ("YUYV", "yuyv422"),
        ("UYVY", "uyvy422"),
        ("MJPG", "mjpeg"),
    ];
    let mut supported = std::collections::BTreeMap::new();
    let mut format = None;
    let mut size = None;
    for line in list.lines().map(str::trim) {
        if line.starts_with('[') {
            format = line.split('\'').nth(1).and_then(|code| {
                FORMATS.iter().position(|(fourcc, name)| {
                    *fourcc == code && (input == "auto" || input == *name)
                })
            });
            size = None;
        } else if line.starts_with("Size:") {
            size = line
                .strip_prefix("Size: Discrete ")
                .and_then(|s| s.split_once('x'))
                .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
        } else if line.starts_with("Interval: Discrete ")
            && let (Some(index), Some((width, height))) = (format, size)
        {
            let fps = line
                .split_once('(')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .and_then(|s| s.parse::<f64>().ok());
            if let Some(rate) = fps.filter(|fps| *fps >= 1.0 && (fps - fps.round()).abs() < 0.1) {
                let mode = Mode {
                    width,
                    height,
                    fps: rate.round() as u32,
                };
                let best = supported.entry(mode).or_insert(index);
                *best = (*best).min(index);
            }
        }
    }
    supported
        .into_iter()
        .map(|(mode, index)| (mode, FORMATS[index].1))
        .collect()
}

fn choose_format(list: &str, video: &Video) -> Result<&'static str> {
    if let Some((_, name)) = modes(list, &video.input_format)
        .into_iter()
        .find(|(m, _)| m.matches(video))
    {
        return Ok(name);
    }
    bail!(
        "no {} input at {} @ {} fps; set ffmpeg_params.input_format to auto or choose a mode from v4l2-ctl --list-formats-ext",
        video.input_format,
        video.video_size,
        video.framerate
    )
}

fn is_facecam(device: &Path) -> bool {
    fs::read_to_string(device.join("idVendor")).is_ok_and(|v| v.trim() == "0fd9")
        && fs::read_to_string(device.join("product"))
            .is_ok_and(|s| s.to_ascii_lowercase().contains("facecam"))
}

pub fn detect(video: &Video) -> Result<Camera> {
    inspect(|path, list| {
        Ok(Camera {
            path: path.to_owned(),
            format: choose_format(list, video)?,
            name: fs::read_to_string(
                Path::new("/sys/class/video4linux")
                    .join(path.file_name().unwrap())
                    .join("name"),
            )?
            .trim()
            .into(),
        })
    })
}

pub fn choices(video: &Video) -> Result<Vec<Mode>> {
    inspect(|_, list| {
        let choices = modes(list, &video.input_format);
        ensure!(
            !choices.is_empty(),
            "no supported modes for {}",
            video.input_format
        );
        Ok(choices.into_keys().rev().collect())
    })
}

fn inspect<T>(mut select: impl FnMut(&Path, &str) -> Result<T>) -> Result<T> {
    let mut nodes = match fs::read_dir("/sys/class/video4linux") {
        Ok(entries) => entries.collect::<std::io::Result<Vec<_>>>()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    nodes.sort_by_key(|entry| entry.file_name());
    let mut last_error = None;
    for node in nodes {
        let sys = node.path();
        // Skip the companion metadata node and any virtual cameras, even if labelled Facecam.
        if !fs::read_to_string(sys.join("index")).is_ok_and(|v| v.trim() == "0")
            || !sys
                .join("device")
                .canonicalize()
                .is_ok_and(|dev| dev.ancestors().any(is_facecam))
        {
            continue;
        }
        let path = Path::new("/dev").join(node.file_name());
        match query(&path, "--list-formats-ext").and_then(|list| select(&path, &list)) {
            Ok(value) => return Ok(value),
            Err(error) => last_error = Some(error.context(path.display().to_string())),
        }
    }
    if let Some(error) = last_error {
        return Err(error);
    }
    if fs::read_dir("/sys/bus/usb/devices")?
        .flatten()
        .any(|e| is_facecam(&e.path()))
    {
        bail!(
            "Facecam connected over USB but no UVC capture node. Check uvcvideo and matching modules for the running kernel (uname -r)."
        )
    }
    bail!("No Elgato Facecam connected. Check the USB connection.")
}

pub fn prepare_output(path: &Path, fps: u32) -> Result<()> {
    check_output(path)?;
    // FFmpeg writes frames at the input cadence, but loopback advertises its own rate.
    query(path, &format!("--set-output-parm={fps}"))?;
    Ok(())
}

pub fn check_output(path: &Path) -> Result<()> {
    let meta = fs::metadata(path).with_context(|| {
        format!(
            "{} unavailable; check v4l2loopback and video_nr",
            path.display()
        )
    })?;
    ensure!(
        meta.file_type().is_char_device(),
        "{} is not a video device",
        path.display()
    );
    let info = query(path, "--info")?;
    let driver = info.lines().find_map(|line| {
        line.trim()
            .strip_prefix("Driver name")?
            .split_once(':')
            .map(|(_, value)| value.trim())
    });
    ensure!(
        matches!(driver, Some("v4l2 loopback" | "v4l2loopback")),
        "{} is not a v4l2loopback device",
        path.display()
    );
    ensure!(
        info.lines().any(|line| line.trim() == "Video Output"),
        "{} is not available for output; another writer may be using it",
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const MODES: &str = "[0]: 'MJPG' (Motion-JPEG, compressed)
        Size: Discrete 1920x1080
            Interval: Discrete 0.017s (60.000 fps)
            Interval: Discrete 0.033s (30.000 fps)
        [1]: 'YUYV' (YUYV 4:2:2)
        Size: Discrete 1280x720
            Interval: Discrete 0.033s (30.000 fps)
        [2]: 'NV12' (Y/UV 4:2:0)
        Size: Discrete 1920x1080
            Interval: Discrete 0.033s (29.970 fps)";

    #[test]
    fn picks_raw_only_when_it_matches_size_and_rate() {
        let mut video = Video::default();
        assert_eq!(choose_format(MODES, &video).unwrap(), "nv12");
        video.framerate = 60;
        assert_eq!(choose_format(MODES, &video).unwrap(), "mjpeg");
        video.video_size = "1280x720".into();
        assert!(choose_format(MODES, &video).is_err());
    }

    #[test]
    fn explicit_format_is_not_silently_substituted() {
        let mut video = Video {
            input_format: "uyvy422".into(),
            ..Video::default()
        };
        assert!(choose_format(MODES, &video).is_err());
        video.input_format = "mjpeg".into();
        assert_eq!(choose_format(MODES, &video).unwrap(), "mjpeg");
    }
}
