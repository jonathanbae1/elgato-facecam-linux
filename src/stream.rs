use crate::{
    camera,
    config::Config,
    preview::{Scaler, Tap},
};
use anyhow::{Context, Result, bail, ensure};
use nix::sys::{
    prctl,
    signal::{SigSet, Signal},
};
use nix::unistd::{getpid, getppid};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const FRAME_TIMEOUT: Duration = Duration::from_secs(6);

pub struct Stream {
    child: Child,
    frames: Receiver<Result<u64>>,
    pump: Option<thread::JoinHandle<()>>,
    tap: Arc<Tap>,
    mirror: Arc<AtomicBool>,
    last_frame: Instant,
    pub count: u64,
    pub description: String,
}

impl Stream {
    pub fn set_mirror(&self, enabled: bool) {
        self.mirror.store(enabled, Ordering::Relaxed);
    }

    pub fn start(
        config: &Config,
        dir: &Path,
        debug: bool,
        published: Option<&crate::loopback::Output>,
        tap: &Arc<Tap>,
    ) -> Result<Self> {
        let video = &config.ffmpeg_params;
        let scaler = Scaler::new(video)?;
        let camera = camera::detect(video)?;
        let output = &config.virtual_device;
        let log = dir.join("virtualcam.err.log");
        let (mut writer, frame_size) = match published {
            Some(output) => output.writer()?,
            None => crate::loopback::Output::open(config)?.writer()?,
        };
        let (mut reader, sender) = UnixStream::pair()?;
        let mut command = Command::new("ffmpeg");
        command
            .args([
                "-nostdin",
                "-hide_banner",
                "-nostats",
                "-loglevel",
                if debug { "info" } else { "error" },
                "-f",
                "v4l2",
                "-input_format",
                camera.format,
                "-video_size",
                &video.video_size,
                "-framerate",
                &video.framerate.to_string(),
                "-i",
            ])
            .arg(&camera.path)
            .args([
                "-an",
                "-c:v",
                "rawvideo",
                "-pix_fmt",
                &video.output_format,
                "-threads:v",
                "1",
                "-fps_mode",
                "passthrough",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(OwnedFd::from(sender))
            .stderr(File::create(&log)?);
        let parent = getpid();
        // SAFETY: only async-signal-safe mask and Linux process syscalls between fork and exec.
        // Check getppid after prctl to cover a parent exit during fork.
        unsafe {
            command.pre_exec(move || {
                SigSet::empty().thread_set_mask()?;
                prctl::set_pdeathsig(Signal::SIGKILL)?;
                if getppid() != parent {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(())
            });
        }
        let child = command.spawn().context("cannot start ffmpeg")?;
        drop(command);
        let (tx, frames) = mpsc::channel();
        let mut stream = Self {
            child,
            frames,
            pump: None,
            tap: Arc::clone(tap),
            mirror: Arc::new(AtomicBool::new(config.mirror)),
            count: 0,
            last_frame: Instant::now(),
            description: format!(
                "{} ({}, {}) → {} ({} @ {} fps, {})",
                camera.name,
                camera.path.display(),
                camera.format,
                output.display(),
                video.video_size,
                video.framerate,
                video.output_format
            ),
        };
        // FFmpeg splits raw frames into chunks. Loopback treats each write as
        // a whole image, so reassemble into one reusable buffer before writing.
        let tap = Arc::clone(tap);
        let mirror = Arc::clone(&stream.mirror);
        stream.pump = Some(thread::Builder::new().spawn(move || {
            let mut frame = vec![0; frame_size];
            for count in 1.. {
                if let Err(e) = reader.read_exact(&mut frame) {
                    if e.kind() != io::ErrorKind::UnexpectedEof {
                        let _ = tx.send(Err(e.into()));
                    }
                    break;
                }
                if mirror.load(Ordering::Relaxed) {
                    scaler.mirror(&mut frame);
                }
                let result = writer
                    .write(&frame)
                    .context("writing VirtualCam")
                    .and_then(|n| {
                        ensure!(n == frame_size, "short VirtualCam frame: {n}/{frame_size}");
                        Ok(count)
                    });
                let failed = result.is_err();
                if tx.send(result).is_err() || failed {
                    break;
                }
                tap.offer(&frame, &scaler);
            }
        })?);
        // A live PID is not evidence that FFmpeg wrote even one frame.
        stream.count = stream
            .frames
            .recv_timeout(FRAME_TIMEOUT)
            .with_context(|| format!("no frames from FFmpeg; see {}", log.display()))??;
        stream.last_frame = Instant::now();
        stream.check()?;
        Ok(stream)
    }

    pub fn check(&mut self) -> Result<()> {
        if let Some(status) = self.child.try_wait()? {
            bail!("FFmpeg exited ({status}); see virtualcam.err.log");
        }
        if let Some(count) = self.frames.try_iter().last() {
            self.count = count?;
            self.last_frame = Instant::now();
        }
        ensure!(
            self.last_frame.elapsed() < FRAME_TIMEOUT,
            "FFmpeg stopped delivering frames"
        );
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // This is a raw device writer; there is no container or file to finalize.
        if let Err(error) = self.child.kill() {
            eprintln!("Failed to stop FFmpeg: {error}");
        }
        if let Err(error) = self.child.wait() {
            eprintln!("Failed to reap FFmpeg: {error}");
        }
        // No in-flight image may overwrite the black frames after stop.
        if let Some(pump) = self.pump.take()
            && pump.join().is_err()
        {
            eprintln!("VirtualCam frame pump panicked");
        }
        self.tap.clear();
    }
}
