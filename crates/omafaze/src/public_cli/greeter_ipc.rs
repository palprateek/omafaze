//! Private `SO_PEERCRED`-verified Unix socket bridge for the greetd greeter
//! (`omafaze _greeter-sock`).
//!
//! Creates `/run/user/<greeter-uid>/omafaze-login.sock` (`0600`). When
//! `omafaze-pam` connects as root (`uid == 0`), this helper bridges commands
//! over stdin/stdout with `greeter.qml`:
//! - stdin `"FACE"` sends `FACE\n` to start scanning for the active PAM attempt.
//! - stdin `"CANCEL"` sends `CANCEL\n` immediately so typing drops straight
//!   into `pam_unix` without waiting for camera timeout.
//! - stdin `"READY <user>"` queries `/run/omafaze.sock` (`READY <user>`) and
//!   emits `READY ok` or `READY no <reason>`.
//! - stdin `"QUIT"` shuts the listener down cleanly.
//! - stdout emits `CONNECTED`, `READY ...`, forwarded `STATUS`/`RESULT` lines, and `CLOSED`.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, TryRecvError};
use std::thread;
use std::time::Duration;

use rustix::net::sockopt::socket_peercred;

const ENGINE_SOCKET: &str = "/run/omafaze.sock";

fn valid_user(user: &str) -> bool {
    !user.is_empty()
        && user.len() <= 64
        && user != "."
        && user != ".."
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn query_ready_at(socket_path: &Path, user: &str) -> String {
    if !valid_user(user) {
        return "READY error".into();
    }
    let Ok(mut stream) = UnixStream::connect(socket_path) else {
        return "READY error".into();
    };
    let timeout = Some(Duration::from_millis(400));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    if stream.write_all(format!("READY {user}\n").as_bytes()).is_err()
        || stream.flush().is_err()
    {
        return "READY error".into();
    }
    let mut line = String::new();
    let mut reader = BufReader::new(stream).take(256);
    if reader.read_line(&mut line).is_err() {
        return "READY error".into();
    }
    match line.trim().strip_prefix("RESULT ") {
        Some(rest) if !rest.is_empty() => format!("READY {rest}"),
        _ => "READY error".into(),
    }
}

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
                line if line.starts_with("READY ") => {
                    let user = line[6..].trim();
                    let reply = query_ready_at(Path::new(ENGINE_SOCKET), user);
                    let _ = writeln!(stdout, "{reply}");
                    let _ = stdout.flush();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_ready_forwards_reason_and_rejects_invalid_users() {
        assert_eq!(query_ready_at(Path::new("/nonexistent"), "a b"), "READY error");
        assert_eq!(query_ready_at(Path::new("/nonexistent"), ".."), "READY error");

        let dir = std::env::temp_dir().join(format!("omafaze-greeter-ipc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("omafaze.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            assert_eq!(line, "READY alice\n");
            stream.write_all(b"RESULT no password-due\n").unwrap();
        });

        assert_eq!(query_ready_at(&sock, "alice"), "READY no password-due");
        server.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
