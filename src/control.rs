use crate::Action;
use anyhow::{Context, Result, bail, ensure};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::time::Duration;
use std::{env, thread};

pub struct Server {
    _lock: File,
    path: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_file(&self.path) {
            eprintln!("Removing control socket: {e}");
        }
    }
}

pub fn socket_path(dir: &Path) -> Result<PathBuf> {
    let runtime = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.to_owned());
    let private = runtime.join("elgato-virtualcam");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&private)?;
    ensure!(
        private.metadata()?.permissions().mode() & 0o077 == 0,
        "{} must be private (mode 0700)",
        private.display()
    );
    Ok(private.join("control.sock"))
}

pub fn listen(path: PathBuf, tx: Sender<Action>) -> Result<Server> {
    let lock = File::create(path.with_extension("lock"))?;
    lock.try_lock()
        .context("VirtualCam is already running; use --status or --start")?;
    if let Err(e) = fs::remove_file(&path)
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(e.into());
    }
    let listener = UnixListener::bind(&path)?;
    thread::Builder::new().spawn(move || {
        for connection in listener.incoming() {
            let mut client = match connection {
                Ok(client) => client,
                Err(e) => {
                    eprintln!("Control socket: {e}");
                    break;
                }
            };
            let mut op = [0];
            if client
                .set_read_timeout(Some(Duration::from_secs(1)))
                .is_ok()
                && client.read_exact(&mut op).is_ok()
                && tx.send(Action::Remote(op[0], client)).is_err()
            {
                break;
            }
        }
    })?;
    Ok(Server { _lock: lock, path })
}

pub fn request(path: &Path, op: u8, debug: bool) -> Result<()> {
    let mut client = match UnixStream::connect(path) {
        Ok(client) => client,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            match op {
                b's' => launch(path, debug)?,
                b'q' | b'x' => {
                    println!("VirtualCam is stopped");
                    return Ok(());
                }
                _ => bail!("VirtualCam is stopped"),
            }
        }
        Err(e) => return Err(e.into()),
    };
    client.set_read_timeout(Some(Duration::from_secs(12)))?;
    client.write_all(&[op])?;
    let mut line = String::new();
    BufReader::new(client).read_line(&mut line)?;
    let line = line.trim_end();
    if let Some(message) = line.strip_prefix("OK ") {
        println!("{message}");
        Ok(())
    } else {
        bail!(
            "{}",
            line.strip_prefix("ERR ")
                .context("no reply from VirtualCam")?
        )
    }
}

fn launch(path: &Path, debug: bool) -> Result<UnixStream> {
    let mut command = Command::new(env::current_exe()?);
    command.arg("--background");
    if debug {
        command.arg("--debug");
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line)?;
    if line.trim() != "ready" {
        let status = child.wait()?;
        bail!("VirtualCam startup failed ({status}): {}", line.trim());
    }
    Ok(UnixStream::connect(path)?)
}
