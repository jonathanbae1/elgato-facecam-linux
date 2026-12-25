//! Live preview for the control panel, tapped from the frames sent to VirtualCam.
use crate::{Action, config::Video};
use anyhow::{Context, Result, bail, ensure};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use std::{mem, thread};

const WIDTH: usize = 640;
const HEIGHT: usize = 360;
const BYTES: usize = WIDTH * HEIGHT * 4;
const INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 15);
/// How often to look for a hang-up while the camera delivers nothing.
const IDLE_CHECK: Duration = Duration::from_millis(500);
/// A viewer that stops reading for this long loses its hold on the camera.
const STALL: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Slot {
    /// Changes on every attach and detach, so a superseded viewer thread exits.
    id: u64,
    client: Option<UnixStream>,
    frame: Vec<u8>,
    fresh: bool,
    due: Option<Instant>,
}

/// Hands the newest scaled frame from the camera pump to at most one viewer.
#[derive(Default)]
pub struct Tap {
    active: AtomicBool,
    slot: Mutex<Slot>,
    ready: Condvar,
}

impl Tap {
    fn lock(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Replace any current viewer. `Action::Unwatch` with the returned ID follows a hang-up.
    pub fn attach(self: &Arc<Self>, client: UnixStream, tx: Sender<Action>) -> Result<u64> {
        client.set_read_timeout(Some(Duration::from_millis(1)))?;
        client.set_write_timeout(Some(STALL))?;
        let handle = client.try_clone()?;
        self.detach();
        let id = {
            let mut slot = self.lock();
            slot.client = Some(handle);
            slot.id
        };
        self.active.store(true, Ordering::Relaxed);
        let tap = Arc::clone(self);
        thread::Builder::new()
            .name("preview".into())
            .spawn(move || {
                if tap.serve(id, client) {
                    let _ = tx.send(Action::Unwatch(id));
                }
            })?;
        Ok(id)
    }

    /// Hang up on the viewer, interrupting a write in progress.
    pub fn detach(&self) {
        self.active.store(false, Ordering::Relaxed);
        let mut slot = self.lock();
        if let Some(client) = slot.client.take() {
            // Fails only if the viewer has already disconnected.
            let _ = client.shutdown(Shutdown::Both);
        }
        *slot = Slot {
            id: slot.id + 1,
            ..Slot::default()
        };
        self.ready.notify_all();
    }

    /// Forget an undelivered frame once its stream has ended.
    pub fn clear(&self) {
        self.lock().fresh = false;
    }

    /// Called for every camera frame; never waits for the viewer.
    pub fn offer(&self, raw: &[u8], scaler: &Scaler) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        let Ok(mut slot) = self.slot.try_lock() else {
            return;
        };
        let now = Instant::now();
        let due = slot.due.unwrap_or(now);
        if slot.client.is_none() || now < due {
            return;
        }
        // Advance from the schedule, not from now, to average 15 fps at any camera rate.
        slot.due = Some((due + INTERVAL).max(now));
        slot.frame.resize(BYTES, 0);
        scaler.render(raw, &mut slot.frame);
        slot.fresh = true;
        self.ready.notify_all();
    }

    /// Returns true if the viewer went away, false if it was detached.
    fn serve(&self, id: u64, mut client: UnixStream) -> bool {
        let mut frame = Vec::new();
        loop {
            let fresh = {
                let (mut slot, _) = self
                    .ready
                    .wait_timeout_while(self.lock(), IDLE_CHECK, |slot| {
                        slot.id == id && !slot.fresh
                    })
                    .unwrap_or_else(PoisonError::into_inner);
                if slot.id != id {
                    return false;
                }
                let fresh = mem::take(&mut slot.fresh);
                if fresh {
                    mem::swap(&mut slot.frame, &mut frame);
                }
                fresh
            };
            let connected = if fresh {
                // A partial write loses frame alignment, so any error ends the connection.
                client.write_all(&frame).is_ok()
            } else {
                match client.read(&mut [0; 16]) {
                    Ok(n) => n > 0,
                    Err(e) => matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ),
                }
            };
            if !connected {
                return true;
            }
        }
    }
}

/// Byte offsets of the samples for one output column.
struct Column {
    luma: [usize; 2],
    chroma: usize,
}

/// Scales one raw video mode to letterboxed RGBA.
pub struct Scaler {
    height: usize,
    columns: Vec<Column>,
    rows: usize,
    luma: usize,
    luma_stride: usize,
    u: usize,
    v: usize,
    chroma_stride: usize,
    /// Luma rows per chroma row.
    subsampling: usize,
}

impl Scaler {
    pub fn new(video: &Video) -> Result<Self> {
        let (w, h) = video
            .video_size
            .split_once('x')
            .context("expected WIDTHxHEIGHT")?;
        let (w, h) = (w.parse::<usize>()?, h.parse::<usize>()?);
        ensure!(
            w >= 2 && h >= 2 && w % 2 == 0 && h % 2 == 0,
            "video dimensions must be even"
        );
        let pixels = w * h;
        // (first luma, luma step, U, V, chroma stride, chroma step, luma rows per chroma row)
        let (luma, step, u, v, chroma_stride, chroma_step, subsampling) =
            match video.output_format.as_str() {
                "yuv420p" => (0, 1, pixels, pixels + pixels / 4, w / 2, 1, 2),
                "nv12" => (0, 1, pixels, pixels + 1, w, 2, 2),
                "yuyv422" => (0, 2, 1, 3, w * 2, 4, 1),
                "uyvy422" => (1, 2, 0, 2, w * 2, 4, 1),
                other => bail!("unsupported preview format {other}"),
            };
        let (columns, rows) = if w * HEIGHT >= h * WIDTH {
            (WIDTH, (h * WIDTH / w).max(1))
        } else {
            ((w * HEIGHT / h).max(1), HEIGHT)
        };
        Ok(Self {
            height: h,
            columns: (0..columns)
                .map(|x| Column {
                    luma: taps(x, columns, w).map(|x| x * step),
                    chroma: centre(x, columns, w) / 2 * chroma_step,
                })
                .collect(),
            rows,
            luma,
            luma_stride: w * step,
            u,
            v,
            chroma_stride,
            subsampling,
        })
    }

    /// Reverse each image row in place, preserving chroma order and row boundaries.
    pub fn mirror(&self, raw: &mut [u8]) {
        if self.subsampling == 1 {
            // Packed 4:2:2: reverse macropixels, then swap their two luma samples.
            for row in raw.chunks_exact_mut(self.luma_stride) {
                let (pairs, _) = row.as_chunks_mut::<4>();
                pairs.reverse();
                for pair in pairs {
                    pair.swap(self.luma, self.luma + 2);
                }
            }
        } else {
            let (luma, chroma) = raw.split_at_mut(self.height * self.luma_stride);
            for row in luma.chunks_exact_mut(self.luma_stride) {
                row.reverse();
            }
            for row in chroma.chunks_exact_mut(self.chroma_stride) {
                if self.chroma_stride == self.luma_stride {
                    row.as_chunks_mut::<2>().0.reverse(); // NV12 interleaved UV
                } else {
                    row.reverse(); // separate U and V planes
                }
            }
        }
    }

    fn render(&self, raw: &[u8], rgba: &mut [u8]) {
        let left = (WIDTH - self.columns.len()) / 2;
        let top = (HEIGHT - self.rows) / 2;
        if left > 0 || top > 0 {
            rgba.as_chunks_mut().0.fill([0, 0, 0, 255]);
        }
        let (lines, _) = rgba.as_chunks_mut::<{ WIDTH * 4 }>();
        for (y, line) in lines[top..top + self.rows].iter_mut().enumerate() {
            let [a, b] =
                taps(y, self.rows, self.height).map(|y| &raw[self.luma + y * self.luma_stride..]);
            let chroma = centre(y, self.rows, self.height) / self.subsampling * self.chroma_stride;
            let (u, v) = (&raw[self.u + chroma..], &raw[self.v + chroma..]);
            let (pixels, _) = line[left * 4..].as_chunks_mut::<4>();
            for (pixel, column) in pixels.iter_mut().zip(&self.columns) {
                let [l, r] = column.luma;
                let sum = i32::from(a[l]) + i32::from(a[r]) + i32::from(b[l]) + i32::from(b[r]);
                pixel.copy_from_slice(&rgba_from_yuv(
                    (sum + 2) / 4,
                    u[column.chroma].into(),
                    v[column.chroma].into(),
                ));
            }
        }
    }
}

/// Source positions a quarter and three quarters into the span of output index `i`.
fn taps(i: usize, output: usize, source: usize) -> [usize; 2] {
    [4 * i + 1, 4 * i + 3].map(|quarter| quarter * source / (4 * output))
}

fn centre(i: usize, output: usize, source: usize) -> usize {
    (2 * i + 1) * source / (2 * output)
}

// BT.601 limited range in 8-bit fixed point.
fn rgba_from_yuv(y: i32, u: i32, v: i32) -> [u8; 4] {
    let (y, u, v) = (298 * (y - 16) + 128, u - 128, v - 128);
    let byte = |value: i32| (value >> 8).clamp(0, 255) as u8;
    [
        byte(y + 409 * v),
        byte(y - 100 * u - 208 * v),
        byte(y + 516 * u),
        255,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn scaler(size: &str, format: &str) -> Scaler {
        Scaler::new(&Video {
            video_size: size.into(),
            output_format: format.into(),
            ..Video::default()
        })
        .unwrap()
    }

    #[test]
    fn mirror_preserves_rows_and_chroma_in_all_output_formats() {
        for (format, mut bytes, expected) in [
            (
                "yuv420p",
                vec![1, 2, 3, 4, 5, 6, 7, 8, 10, 20, 30, 40],
                vec![4, 3, 2, 1, 8, 7, 6, 5, 20, 10, 40, 30],
            ),
            (
                "nv12",
                vec![1, 2, 3, 4, 5, 6, 7, 8, 10, 30, 20, 40],
                vec![4, 3, 2, 1, 8, 7, 6, 5, 20, 40, 10, 30],
            ),
            (
                "yuyv422",
                [1, 10, 2, 30, 3, 20, 4, 40].repeat(2),
                [4, 20, 3, 40, 2, 10, 1, 30].repeat(2),
            ),
            (
                "uyvy422",
                [10, 1, 30, 2, 20, 3, 40, 4].repeat(2),
                [20, 4, 40, 3, 10, 2, 30, 1].repeat(2),
            ),
        ] {
            scaler("4x2", format).mirror(&mut bytes);
            assert_eq!(bytes, expected, "{format}");
        }
    }

    #[test]
    fn every_output_format_keeps_red_red() {
        let pixels = 1280 * 720;
        let planar = |chroma: Vec<u8>| [vec![81; pixels], chroma].concat();
        let frames = [
            (
                "yuv420p",
                planar([vec![90; pixels / 4], vec![240; pixels / 4]].concat()),
            ),
            ("nv12", planar([90, 240].repeat(pixels / 4))),
            ("yuyv422", [81, 90, 81, 240].repeat(pixels / 2)),
            ("uyvy422", [90, 81, 240, 81].repeat(pixels / 2)),
        ];
        for (format, raw) in frames {
            let mut rgba = vec![0; BYTES];
            scaler("1280x720", format).render(&raw, &mut rgba);
            assert!(
                rgba.as_chunks::<4>()
                    .0
                    .iter()
                    .all(|p| p[0] > 250 && p[1] < 5 && p[2] < 5 && p[3] == 255),
                "{format}"
            );
        }
    }

    #[test]
    fn four_by_three_is_pillarboxed() {
        let raw = [vec![235; 640 * 480], vec![128; 640 * 240]].concat();
        let mut rgba = vec![0; BYTES];
        scaler("640x480", "yuv420p").render(&raw, &mut rgba);
        for line in rgba.as_chunks::<{ WIDTH * 4 }>().0 {
            for (x, pixel) in line.as_chunks::<4>().0.iter().enumerate() {
                let level = if (80..560).contains(&x) { 255 } else { 0 };
                assert_eq!(*pixel, [level, level, level, 255], "column {x}");
            }
        }
    }

    #[test]
    fn viewer_gets_frames_and_reports_hanging_up() {
        let tap = Arc::new(Tap::default());
        let (tx, rx) = mpsc::channel();
        let (mut viewer, server) = UnixStream::pair().unwrap();
        viewer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let id = tap.attach(server, tx).unwrap();
        let raw = [vec![235; 640 * 360], vec![128; 640 * 180]].concat();
        tap.offer(&raw, &scaler("640x360", "nv12"));
        let mut frame = vec![0; BYTES];
        viewer.read_exact(&mut frame).unwrap();
        assert!(frame.iter().all(|byte| *byte == 255));
        drop(viewer);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)),
            Ok(Action::Unwatch(closed)) if closed == id
        ));
    }
}
