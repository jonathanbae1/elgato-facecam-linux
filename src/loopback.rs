//! Keep an exclusive-caps loopback visible without opening the physical camera.
use crate::{camera, config::Config};
use anyhow::{Context, Result, bail, ensure};
use nix::{errno::Errno, libc};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

// Linux videodev2.h: the format union has a 200-byte raw_data member and
// pointer alignment. The event union has 64 bytes including a 64-bit member.
#[repr(C)]
struct Format {
    kind: u32,
    alignment: [usize; 0],
    data: [u32; 50],
}

#[repr(C)]
struct Event {
    kind: u32,
    data: [u64; 8],
    pending: u32,
    sequence: u32,
    timestamp: libc::timespec,
    id: u32,
    reserved: [u32; 8],
}

// v4l2loopback.c: V4L2_EVENT_PRIVATE_START + V4L2LOOPBACK_EVENT_OFFSET + 1.
const CLIENT_USAGE: u32 = 0x0800_0000 + 0x08e0_0000 + 1;
nix::ioctl_readwrite!(set_format, b'V', 5, Format);
nix::ioctl_read!(dequeue, b'V', 89, Event);
nix::ioctl_write_ptr!(subscribe, b'V', 90, [u32; 8]);

pub struct Output {
    writer: File,
    black: Vec<u8>,
    buffers: usize,
}

impl Output {
    pub fn open(config: &Config) -> Result<Self> {
        let path = &config.virtual_device;
        let video = &config.ffmpeg_params;
        let (w, h) = video
            .video_size
            .split_once('x')
            .context("expected WIDTHxHEIGHT")?;
        let (w, h) = (w.parse::<u32>()?, h.parse::<u32>()?);
        let code = match video.output_format.as_str() {
            "yuv420p" => *b"YU12",
            "nv12" => *b"NV12",
            "yuyv422" => *b"YUYV",
            "uyvy422" => *b"UYVY",
            other => bail!("unsupported on-demand output {other}; set output_format to yuv420p"),
        };
        camera::prepare_output(path, video.framerate)?;
        let writer = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        let fd = writer.as_raw_fd();
        let mut format = Format {
            kind: 2,
            alignment: [],
            data: [0; 50],
        }; // VIDEO_OUTPUT
        let requested = [w, h, u32::from_le_bytes(code)];
        format.data[..3].copy_from_slice(&requested);
        let subscription = [CLIENT_USAGE, 0, 0, 0, 0, 0, 0, 0];
        // SAFETY: valid live descriptor and kernel ABI structures for S_FMT and
        // SUBSCRIBE_EVENT. Subscribe before the first write exposes CAPTURE.
        unsafe {
            set_format(fd, &mut format).context("setting VirtualCam output format")?;
            subscribe(fd, &subscription).context("v4l2loopback client events unavailable")?;
        }
        ensure!(
            format.data[..3] == requested,
            "VirtualCam rejected the configured mode"
        );
        let pixels = w as usize * h as usize;
        let planar = matches!(&code, b"YU12" | b"NV12");
        let bytes = if planar {
            pixels + pixels / 2
        } else {
            pixels * 2
        };
        ensure!(
            format.data[5] as usize == bytes,
            "unexpected VirtualCam frame size"
        );
        let mut black = vec![128; bytes];
        if planar {
            black[..pixels].fill(16);
        } else {
            for y in black
                .iter_mut()
                .skip(usize::from(code == *b"UYVY"))
                .step_by(2)
            {
                *y = 16;
            }
        }
        let mut output = Self {
            writer,
            black,
            buffers: 1,
        };
        output.clear()?;
        let sys = Path::new("/sys/class/video4linux")
            .join(path.file_name().context("missing video node")?);
        output.buffers = fs::read_to_string(sys.join("buffers"))?.trim().parse()?;
        ensure!(output.buffers > 0, "no VirtualCam buffers allocated");
        Ok(output)
    }

    pub fn writer(&self) -> Result<(File, usize)> {
        Ok((self.writer.try_clone()?, self.black.len()))
    }

    // Replace every slot so the next reader cannot see the previous call's last image.
    pub fn clear(&mut self) -> Result<()> {
        for _ in 0..self.buffers {
            ensure!(
                self.writer.write(&self.black)? == self.black.len(),
                "short VirtualCam write"
            );
        }
        Ok(())
    }

    pub fn demand_change(&self) -> Result<Option<bool>> {
        let mut latest = None;
        loop {
            let mut event = std::mem::MaybeUninit::<Event>::zeroed();
            // SAFETY: DQEVENT fills one v4l2_event on success. Its private payload
            // starts with a native-endian u32 indicating an active capture stream.
            match unsafe { dequeue(self.writer.as_raw_fd(), event.as_mut_ptr()) } {
                Ok(_) => {
                    let event = unsafe { event.assume_init() };
                    if event.kind == CLIENT_USAGE {
                        latest = Some(event.data[0] != 0);
                    }
                }
                // Unlike DQBUF, nonblocking VIDIOC_DQEVENT uses ENOENT for an empty queue.
                Err(Errno::ENOENT) => return Ok(latest),
                Err(e) => return Err(e).context("reading VirtualCam client events"),
            }
        }
    }
}
