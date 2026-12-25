use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::{env, fs, io};

#[derive(Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub virtual_device: PathBuf,
    pub mirror: bool,
    pub ffmpeg_params: Video,
    pub ui: Ui,
}

#[derive(Deserialize, Serialize)]
#[serde(default)]
pub struct Video {
    pub video_size: String,
    pub framerate: u32,
    pub input_format: String,
    pub output_format: String,
}

#[derive(Deserialize, Serialize)]
#[serde(default)]
pub struct Ui {
    pub show_notifications: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            virtual_device: "/dev/video10".into(),
            mirror: false,
            ffmpeg_params: Video::default(),
            ui: Ui::default(),
        }
    }
}

impl Default for Video {
    fn default() -> Self {
        Self {
            video_size: "1920x1080".into(),
            framerate: 30,
            input_format: "auto".into(),
            output_format: "yuv420p".into(),
        }
    }
}

impl Default for Ui {
    fn default() -> Self {
        Self {
            show_notifications: true,
        }
    }
}

pub fn root() -> Result<PathBuf> {
    if let Some(dir) = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Ok(dir);
    }
    Ok(PathBuf::from(env::var_os("HOME").context("HOME is not set")?).join(".config"))
}

impl Config {
    pub fn save_mode(&self, dir: &Path, mode: crate::camera::Mode) -> Result<()> {
        Self::update(dir, |json| {
            let params = &mut json["ffmpeg_params"];
            ensure!(
                params.is_object() || params.is_null(),
                "invalid ffmpeg_params in config.json"
            );
            params["video_size"] = mode.size().into();
            params["framerate"] = mode.fps.into();
            Ok(())
        })
    }

    pub fn save_mirror(&mut self, dir: &Path, enabled: bool) -> Result<()> {
        Self::update(dir, |json| {
            json["mirror"] = enabled.into();
            Ok(())
        })?;
        self.mirror = enabled;
        Ok(())
    }

    fn update(dir: &Path, edit: impl FnOnce(&mut serde_json::Value) -> Result<()>) -> Result<()> {
        let path = dir.join("config.json");
        let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
        ensure!(json.is_object(), "expected an object in config.json");
        edit(&mut json)?;
        let temporary = dir.join("config.json.new");
        fs::write(&temporary, serde_json::to_vec_pretty(&json)?)?;
        fs::rename(temporary, path)?;
        Ok(())
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join("config.json");
        let config: Self = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("invalid {}", path.display()))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let config = Self::default();
                fs::create_dir_all(dir)?;
                fs::write(&path, serde_json::to_vec_pretty(&config)?)?;
                config
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        ensure!(
            config
                .virtual_device
                .to_str()
                .and_then(|s| s.strip_prefix("/dev/video"))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
            "virtual_device must be /dev/videoN in {}",
            path.display()
        );
        ensure!(
            config.ffmpeg_params.framerate > 0,
            "framerate must be positive"
        );
        Ok(config)
    }
}

pub fn install_autostart() -> Result<()> {
    let dir = root()?.join("autostart");
    fs::create_dir_all(&dir)?;
    let path = dir.join("elgato-virtualcam.desktop");
    let exe = env::current_exe()?;
    let exe = exe.to_str().context("executable path must be UTF-8")?;
    ensure!(
        !exe.contains(['\n', '\r']),
        "invalid desktop executable path"
    );
    // Desktop entries unescape the string before parsing Exec's quoted arguments.
    let escaped = exe
        .replace('\\', "\\\\\\\\")
        .replace('"', "\\\\\"")
        .replace('$', "\\\\$")
        .replace('`', "\\\\`")
        .replace('%', "%%");
    fs::write(
        &path,
        format!(
            "[Desktop Entry]\nType=Application\nName=Elgato VirtualCam\nExec=\"{escaped}\"\nIcon=elgato-facecam\nTerminal=false\n"
        ),
    )?;
    println!("Installed {} (camera off at login)", path.display());
    if env::current_exe()?
        .with_file_name("elgato-facecam")
        .is_file()
    {
        let data = match env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            Some(path) => path,
            None => {
                PathBuf::from(env::var_os("HOME").context("HOME not set")?).join(".local/share")
            }
        };
        let apps = data.join("applications");
        fs::create_dir_all(&apps)?;
        fs::write(
            apps.join("elgato-facecam.desktop"),
            format!(
                "[Desktop Entry]\nType=Application\nName=Elgato Facecam\nComment=Preview and adjust your camera\nExec=\"{escaped}\" --open\nIcon=elgato-facecam\nTerminal=false\nCategories=AudioVideo;Video;\nKeywords=Webcam;VirtualCam;Zoom;Camera;\n"
            ),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_settings_keep_user_choices() {
        let config: Config = serde_json::from_str(r#"{"virtual_device":"/dev/video20","ffmpeg_params":{"video_size":"1280x720"},"ui":{"show_notifications":false}}"#).unwrap();
        assert_eq!(config.virtual_device, Path::new("/dev/video20"));
        assert_eq!(config.ffmpeg_params.video_size, "1280x720");
        assert_eq!(config.ffmpeg_params.input_format, "auto");
        assert!(!config.ui.show_notifications);
    }
}
