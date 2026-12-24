//! Private `SO_PEERCRED`-verified Unix socket bridge for the greetd greeter
//! (`omafaze _greeter-sock`).
//!
//! Creates `/run/user/<greeter-uid>/omafaze-login.sock` (`0600`). When
//! `omafaze-pam` connects as root (`uid == 0`), this helper bridges commands
//! over stdin/stdout with `greeter.qml`:
//! - stdin `"FACE"` sends `FACE\n` to start scanning for the active PAM attempt.
//! - stdin `"CANCEL"` sends `CANCEL\n` immediately so typing drops straight
//!   into `pam_unix` without waiting for camera timeout.
//! - stdin `"QUIT"` shuts the listener down cleanly.
//! - stdout emits `CONNECTED`, forwarded `STATUS`/`RESULT` lines, and `CLOSED`.

use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, TryRecvError};
use std::thread;
use std::time::Duration;

use rustix::net::sockopt::socket_peercred;

fn socket_path() -> Result<PathBuf, String> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or("XDG_RUNTIME_DIR not set")?;
    Ok(runtime.join("omafaze-login.sock"))
}

pub(super) fn run() -> Result<bool, String> {
    let path = socket_path()?;
    let _ = fs::remove_file(&path);
    let listener =
        UnixListener::bind(&path).map_err(|e| format!("cannot bind {}: {e}", path.display()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("cannot secure {}: {e}", path.display()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("cannot configure socket: {e}"))?;

    let (tx, rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let mut pending_face = false;
    let mut active: Option<UnixStream> = None;
    let mut read_buf = String::new();
    let mut stdout = io::stdout().lock();

    loop {
        match rx.try_recv() {
            Ok(cmd) => match cmd.trim() {
                "FACE" => {
                    if let Some(ref mut stream) = active {
                        let _ = stream.write_all(b"FACE\n");
                        let _ = stream.flush();
                        pending_face = false;
                    } else {
                        pending_face = true;
                    }
                }
                "CANCEL" => {
                    pending_face = false;
                    if let Some(ref mut stream) = active {
                        let _ = stream.write_all(b"CANCEL\n");
                        let _ = stream.flush();
                    }
                    active = None;
                }
                "QUIT" => break,
                _ => {}
            },
            Err(TryRecvError::Disconnected) => break,
            Err(TryRecvError::Empty) => {}
        }

        if active.is_none()
            && let Ok((stream, _)) = listener.accept()
        {
            let is_root = socket_peercred(&stream).is_ok_and(|c| c.uid.is_root());
            if is_root {
                let _ = stream.set_nonblocking(true);
                let _ = writeln!(stdout, "CONNECTED");
                let _ = stdout.flush();
                let mut s = stream;
                if pending_face {
                    let _ = s.write_all(b"FACE\n");
                    let _ = s.flush();
                    pending_face = false;
                }
                active = Some(s);
            }
        }

        let mut close_active = false;
        if let Some(ref mut stream) = active {
            let mut chunk = [0u8; 512];
            match stream.read(&mut chunk) {
                Ok(0) => close_active = true,
                Ok(n) => {
                    read_buf.push_str(&String::from_utf8_lossy(&chunk[..n]));
                    while let Some(pos) = read_buf.find('\n') {
                        let line = read_buf[..pos].trim_end_matches('\r').to_owned();
                        read_buf.drain(..=pos);
                        if !line.is_empty() {
                            let _ = writeln!(stdout, "{line}");
                            let _ = stdout.flush();
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => close_active = true,
            }
        }
        if close_active {
            active = None;
            read_buf.clear();
            let _ = writeln!(stdout, "CLOSED");
            let _ = stdout.flush();
        }
        thread::sleep(Duration::from_millis(15));
    }

    let _ = fs::remove_file(&path);
    Ok(true)
}
