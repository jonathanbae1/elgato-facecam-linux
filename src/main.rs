mod camera;
mod config;
mod control;
mod controls;
mod loopback;
mod preview;
mod stream;
mod tray;

use anyhow::{Context, Result, bail, ensure};
use config::Config;
use nix::sys::signal::{SigSet, Signal};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, thread};
use stream::Stream;

const HELP: &str = "Elgato VirtualCam
Usage: elgato-virtualcam [COMMAND] [--debug]
  (no command)         Launch the tray with on-demand capture
  --test-camera        Detect Facecam and report a supported capture mode
  --start              Start streaming in the tray or a background process
  --run                Stream in the foreground until stopped
  --status             Report live state (exit 0 only when streaming)
  --stop               Stop the stream, keeping the desktop tray available
  --quit               Stop streaming and exit the app
  --set-mode WIDTHxHEIGHT FPS
                       Save a supported video mode and apply it when VirtualCam is free
  --open               Open the Facecam control panel and start the tray if needed
  --mirror on|off      Flip preview and VirtualCam horizontally
  --panel-state        Print camera state for the control panel
  --adjust NAME VALUE  Change a camera control
  --install-autostart   Launch the tray at desktop login
  --debug              Log FFmpeg diagnostics and state changes";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ready,
    Starting,
    Streaming,
    Error,
}

enum Action {
    Toggle,
    Select(camera::Mode),
    Refresh,
    Quit,
    Remote(u8, UnixStream),
    Unwatch(u64),
}

struct App {
    config: Config,
    dir: PathBuf,
    log: File,
    debug: bool,
    tray: Option<tray::TrayHandle>,
    stream: Option<Stream>,
    output: Option<loopback::Output>,
    tx: Sender<Action>,
    tap: Arc<preview::Tap>,
    viewer: Option<u64>,
    wanted: bool,
    automatic: bool,
    reading: bool,
    pending: Option<camera::Mode>,
    state: State,
    message: String,
    next_probe: Instant,
}

impl App {
    fn report(&mut self, state: State, message: String) {
        if state == self.state && message == self.message {
            return;
        }
        let notify = self.state == State::Streaming || state == State::Streaming;
        self.state = state;
        self.message = message;
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if let Err(e) = writeln!(self.log, "{seconds} {state:?}: {}", self.message) {
            eprintln!("Writing VirtualCam log: {e}");
        }
        if self.debug || state == State::Error {
            eprintln!("{state:?}: {}", self.message);
        }
        if let Some(tray) = &self.tray {
            tray.update(state, &self.message, self.wanted);
            if notify && self.config.ui.show_notifications {
                let body = self.message.clone();
                thread::spawn(move || {
                    let result = Command::new("notify-send")
                        .args(["-i", "elgato-facecam", "Elgato VirtualCam", &body])
                        .status();
                    if !matches!(result, Ok(status) if status.success()) {
                        eprintln!("Desktop notification failed: {result:?}");
                    }
                });
            }
        }
    }

    fn refresh_modes(&mut self) {
        if let Some(tray) = &self.tray {
            match camera::choices(&self.config.ffmpeg_params) {
                Ok(modes) => tray.modes(modes, &self.config.ffmpeg_params),
                Err(e) => self.report(
                    State::Error,
                    format!("Video modes unavailable: {e:#}. Connect Facecam and refresh."),
                ),
            }
        }
    }

    fn select(&mut self, mode: camera::Mode) -> Result<()> {
        self.config
            .save_mode(&self.dir, mode)
            .context("Failed to save video mode")?;
        if let Some(tray) = &self.tray {
            tray.select(mode);
        }
        self.pending = Some(mode);
        // Headless streams have no reader events, so never risk changing a call in progress.
        if self.reading || self.tray.is_none() {
            self.report(
                self.state,
                format!("Current stream unchanged. Next stream: {mode}"),
            );
        } else {
            self.apply_mode();
        }
        Ok(())
    }

    fn set_mode(&mut self, client: &mut UnixStream) -> Result<String> {
        let mut request = [0; 12];
        client
            .read_exact(&mut request)
            .context("incomplete video mode request")?;
        let field = |i: usize| u32::from_le_bytes(request[i..i + 4].try_into().unwrap());
        let mode = camera::Mode {
            width: field(0),
            height: field(4),
            fps: field(8),
        };
        let choices = camera::choices(&self.config.ffmpeg_params)?;
        if !choices.contains(&mode) {
            let choices: Vec<_> = choices.iter().map(ToString::to_string).collect();
            bail!("{mode} is not supported; choose {}", choices.join(", "));
        }
        if let Some(tray) = &self.tray {
            // The panel may have connected a camera after the tray opened.
            tray.modes(choices, &self.config.ffmpeg_params);
        }
        self.select(mode)?;
        if self.pending.is_some() {
            return Ok(format!(
                "Saved {mode}; the current stream is unchanged until it ends"
            ));
        }
        ensure!(
            self.state != State::Error,
            "Saved {mode}, but {}",
            self.message
        );
        Ok(format!("Video mode: {mode}"))
    }

    fn apply_mode(&mut self) {
        let Some(mode) = self.pending.take() else {
            return;
        };
        if mode.matches(&self.config.ffmpeg_params) {
            return;
        }
        let automatic = self.automatic;
        let resume = self.wanted && (!automatic || self.viewer.is_some());
        if self.wanted {
            self.halt();
        }
        self.output = None;
        self.config.ffmpeg_params.video_size = mode.size();
        self.config.ffmpeg_params.framerate = mode.fps;
        self.arm();
        if resume && self.output.is_some() {
            self.automatic = automatic;
            self.start();
        }
    }

    fn arm(&mut self) {
        if self.output.is_none() {
            match loopback::Output::open(&self.config) {
                Ok(output) => self.output = Some(output),
                Err(e) => {
                    self.next_probe = Instant::now() + Duration::from_secs(5);
                    self.report(State::Error, format!("On-demand setup failed: {e:#}"));
                    return;
                }
            }
        }
        self.report(
            State::Ready,
            "On demand — Facecam off until an app streams VirtualCam".into(),
        );
    }

    fn release(&mut self) -> Result<()> {
        self.stream = None;
        if let Some(output) = &mut self.output {
            output.clear()?;
        }
        Ok(())
    }

    fn disarm(&mut self, error: anyhow::Error) {
        self.stream = None;
        self.output = None;
        self.wanted = false;
        self.automatic = false;
        self.reading = false;
        self.next_probe = Instant::now() + Duration::from_secs(5);
        self.report(State::Error, format!("VirtualCam disconnected: {error:#}"));
    }

    fn demand(&mut self) {
        let Some(output) = &self.output else { return };
        match output.demand_change() {
            Ok(Some(reading)) if reading != self.reading => {
                self.reading = reading;
                if reading && !self.wanted {
                    self.automatic = true;
                    self.start();
                } else if !reading {
                    if self.automatic && self.viewer.is_none() {
                        self.halt();
                    }
                    self.apply_mode();
                }
            }
            Err(e) => self.disarm(e),
            _ => {}
        }
    }

    fn start(&mut self) {
        if self.stream.is_some() {
            return;
        }
        let reconnecting = self.wanted;
        self.wanted = true;
        if !reconnecting {
            self.report(State::Starting, "Waiting for video frames".into());
        }
        match Stream::start(
            &self.config,
            &self.dir,
            self.debug,
            self.output.as_ref(),
            &self.tap,
        ) {
            Ok(stream) => {
                self.report(State::Streaming, stream.description.clone());
                self.stream = Some(stream);
            }
            Err(e) if reconnecting || self.automatic => self.failed(e),
            Err(e) => {
                // A failed Start must not switch the camera on later without consent.
                self.wanted = false;
                self.next_probe = Instant::now() + Duration::from_secs(5);
                self.report(State::Error, format!("{e:#}"));
            }
        }
    }

    fn failed(&mut self, error: anyhow::Error) {
        if let Err(e) = self.release() {
            self.disarm(e);
            return;
        }
        self.next_probe = Instant::now() + Duration::from_secs(5);
        self.report(
            State::Error,
            format!("{error:#}. Retrying in 5s; Stop cancels."),
        );
    }

    /// An explicit stop also hangs up on the preview, which would otherwise keep demanding video.
    fn stop(&mut self) {
        self.viewer = None;
        self.tap.detach();
        self.halt();
    }

    fn watch(&mut self, client: UnixStream) {
        match self.tap.attach(client, self.tx.clone()) {
            Ok(id) => self.viewer = Some(id),
            Err(e) => {
                eprintln!("Preview: {e:#}");
                self.unwatch();
                return;
            }
        }
        if !self.wanted {
            self.next_probe = Instant::now();
            self.tick();
        }
    }

    fn unwatch(&mut self) {
        self.viewer = None;
        self.tap.detach();
        if self.automatic && !self.reading {
            self.halt();
        }
    }

    fn halt(&mut self) {
        self.wanted = false;
        self.automatic = false;
        if let Err(e) = self.release() {
            self.disarm(e);
        } else if self.output.is_some() {
            self.arm();
        } else {
            self.report(State::Ready, "Camera stopped".into());
            self.next_probe = Instant::now();
        }
    }

    fn tick(&mut self) {
        if let Some(stream) = &mut self.stream {
            if let Err(e) = stream.check() {
                self.failed(e);
            }
        } else if Instant::now() >= self.next_probe {
            if !self.wanted && self.output.is_none() {
                self.arm();
            }
            if self.wanted {
                self.start();
            } else if self.viewer.is_some() && self.output.is_some() {
                self.automatic = true;
                self.start();
            }
        }
    }

    fn remote(&mut self, op: u8, mut client: UnixStream) -> bool {
        match op {
            b'p' => {
                self.watch(client);
                return false;
            }
            b'm' | b'0' | b'1' => {
                let setting = if op == b'm' {
                    self.set_mode(&mut client)
                } else {
                    let enabled = op == b'1';
                    self.config.save_mirror(&self.dir, enabled).map(|()| {
                        if let Some(stream) = &self.stream {
                            stream.set_mirror(enabled);
                        }
                        format!("Mirror {}", if enabled { "on" } else { "off" })
                    })
                };
                let reply = match setting {
                    Ok(message) => format!("OK {message}"),
                    Err(e) => format!("ERR {}", format!("{e:#}").replace(['\r', '\n'], " ")),
                };
                if let Err(error) = writeln!(client, "{reply}") {
                    eprintln!("Control reply: {error}");
                }
                return false;
            }
            b's' => {
                // Keep streaming after the app or preview that started the camera leaves.
                self.automatic = false;
                self.start();
            }
            b'x' | b'q' => self.stop(),
            b'?' => {
                if let Some(stream) = &mut self.stream
                    && let Err(e) = stream.check()
                {
                    self.failed(e);
                }
            }
            _ => return false,
        }
        let reply = if let Some(stream) = &self.stream {
            format!("OK Streaming: {} ({} frames)", self.message, stream.count)
        } else if matches!(op, b'x' | b'q') {
            "OK Camera stopped".into()
        } else {
            format!("ERR {}", self.message.replace(['\r', '\n'], " "))
        };
        if let Err(error) = writeln!(client, "{reply}") {
            eprintln!("Control reply: {error}");
        }
        op == b'q'
    }
}

fn serve(dir: PathBuf, path: PathBuf, mode: &str, debug: bool) -> Result<()> {
    let background = mode == "--background";
    if background {
        nix::unistd::setsid()?;
    }
    let config = Config::load(&dir)?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("virtualcam.log"))?;
    let (tx, rx) = mpsc::channel();
    // Block before creating any threads. One waiter handles termination outside signal context.
    let mut signals = SigSet::empty();
    for signal in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP] {
        signals.add(signal);
    }
    signals.thread_block()?;
    let quit = tx.clone();
    thread::Builder::new().spawn(move || {
        if let Err(e) = signals.wait() {
            eprintln!("Signal wait: {e}");
        }
        let _ = quit.send(Action::Quit);
    })?;
    let _server = control::listen(path, tx.clone())?;
    let tray = if mode.is_empty() {
        Some(
            tray::spawn(tx.clone())
                .context("no desktop tray; use --run or --start for headless operation")?,
        )
    } else {
        None
    };
    let mut app = App {
        dir,
        config,
        log,
        tray,
        debug,
        stream: None,
        output: None,
        tx,
        tap: Arc::default(),
        viewer: None,
        wanted: false,
        automatic: false,
        reading: false,
        pending: None,
        state: State::Ready,
        message: String::new(),
        next_probe: Instant::now(),
    };
    if background {
        // Exit if the launching client disappears before sending Start.
        app.next_probe += Duration::from_secs(12);
        println!("ready");
    }
    if mode.is_empty() {
        app.arm();
        app.refresh_modes();
    }
    if mode == "--run" {
        app.start();
        if !app.wanted {
            bail!("{}", app.message);
        }
    }
    loop {
        app.demand();
        let timeout = if app.output.is_some() {
            Duration::from_millis(100)
        } else if app.stream.is_some() {
            Duration::from_millis(250)
        } else {
            app.next_probe.saturating_duration_since(Instant::now())
        };
        match rx.recv_timeout(timeout) {
            Ok(Action::Quit) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(Action::Toggle) => {
                if app.wanted {
                    app.stop();
                } else {
                    app.start();
                }
            }
            Ok(Action::Select(mode)) => {
                if let Err(e) = app.select(mode) {
                    app.report(State::Error, format!("{e:#}"));
                }
            }
            Ok(Action::Unwatch(id)) => {
                // A replaced viewer may report late.
                if app.viewer == Some(id) {
                    app.unwatch();
                    if !mode.is_empty() && !app.wanted {
                        break;
                    }
                }
            }
            Ok(Action::Refresh) => {
                app.refresh_modes();
                if app.wanted {
                    app.start();
                } else {
                    app.arm();
                }
            }
            Ok(Action::Remote(op, client)) => {
                if app.remote(op, client) || (!mode.is_empty() && !app.wanted) {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) if background && !app.wanted => break,
            Err(RecvTimeoutError::Timeout) => app.tick(),
        }
    }
    if app.wanted {
        app.stop();
    }
    Ok(())
}

fn detect(dir: &Path) -> Result<()> {
    let video = Config::load(dir)?.ffmpeg_params;
    let cam = camera::detect(&video)?;
    println!(
        "{} on {}: {} {} @ {} fps",
        cam.name,
        cam.path.display(),
        cam.format,
        video.video_size,
        video.framerate
    );
    Ok(())
}

fn request_mode(dir: &Path, size: &str, fps: &str) -> Result<()> {
    let (width, height) = size.split_once('x').context("expected WIDTHxHEIGHT")?;
    let mut request = vec![b'm'];
    for value in [width, height, fps] {
        let value: u32 = value
            .parse()
            .with_context(|| format!("invalid video mode value {value:?}"))?;
        request.extend(value.to_le_bytes());
    }
    let mut client = UnixStream::connect(control::socket_path(dir)?)
        .context("VirtualCam is not running; launch it first")?;
    // Applying a mode restarts an active stream, which may wait for its first frame.
    client.set_read_timeout(Some(Duration::from_secs(20)))?;
    client.write_all(&request)?;
    let mut line = String::new();
    BufReader::new(client)
        .read_line(&mut line)
        .context("no reply from VirtualCam")?;
    let line = line.trim_end();
    if let Some(message) = line.strip_prefix("OK ") {
        println!("{message}");
        return Ok(());
    }
    bail!(
        "{}",
        line.strip_prefix("ERR ")
            .context("no reply from VirtualCam")?
    )
}

fn config_dir() -> Result<PathBuf> {
    Ok(config::root()?.join("elgato-virtualcam"))
}

fn open_panel(dir: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let exe = env::current_exe()?;
    let panel = exe.with_file_name("elgato-facecam");
    ensure!(
        panel.is_file(),
        "Control panel missing. Run ./install-desktop-app.sh --user-only"
    );
    match UnixStream::connect(control::socket_path(dir)?) {
        Ok(_) => {}
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            Command::new(exe)
                .spawn()
                .context("starting VirtualCam tray")?;
        }
        Err(e) => return Err(e.into()),
    }
    Err(Command::new(panel).exec()).context("launching Facecam")
}

fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--mirror") => {
            let op = match args.get(1).map(String::as_str) {
                Some("on") if args.len() == 2 => b'1',
                Some("off") if args.len() == 2 => b'0',
                _ => bail!("usage: --mirror on|off"),
            };
            return control::request(&control::socket_path(&config_dir()?)?, op, false);
        }
        Some("--panel-state") => {
            ensure!(args.len() == 1, "usage: --panel-state");
            return controls::panel_state(&config_dir()?);
        }
        Some("--adjust") => {
            let [_, name, value] = args.as_slice() else {
                bail!("usage: --adjust NAME VALUE");
            };
            return controls::adjust(&config_dir()?, name, value);
        }
        Some("--set-mode") => {
            let [_, size, fps] = args.as_slice() else {
                bail!("usage: --set-mode WIDTHxHEIGHT FPS");
            };
            return request_mode(&config_dir()?, size, fps);
        }
        _ => {}
    }
    let mut debug = false;
    let mut mode = String::new();
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            "-V" | "--version" => {
                println!("elgato-virtualcam {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--debug" => debug = true,
            _ if mode.is_empty() => mode = arg,
            _ => bail!("expected a single command; use --help"),
        }
    }
    let dir = config_dir()?;
    match mode.as_str() {
        "--install-autostart" => config::install_autostart(),
        "--open" => open_panel(&dir),
        "--test-camera" => detect(&dir),
        "--start" | "--stop" | "--status" | "--quit" => {
            let op = match mode.as_str() {
                "--start" => b's',
                "--stop" => b'x',
                "--quit" => b'q',
                _ => b'?',
            };
            control::request(&control::socket_path(&dir)?, op, debug)
        }
        "" | "--run" | "--background" => {
            let path = control::socket_path(&dir)?;
            let result = serve(dir, path, &mode, debug);
            if mode == "--background"
                && let Err(error) = &result
            {
                println!("{error:#}");
            }
            result
        }
        _ => bail!("unknown command {mode}; use --help"),
    }
}
