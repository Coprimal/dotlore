//! A second launch brings back the running copy's window.
//!
//! The running copy, which holds `app.lock`, listens on `<home>/app.sock`; a
//! copy that finds the lock held writes [`MESSAGE`] there and exits. Without
//! this a desktop with no system tray has no way back to a closed window.

use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

const MESSAGE: &[u8] = b"dotlore: show window\n";

/// `sun_path` is 108 bytes on Linux, the closing NUL included.
const PATH_MAX: usize = 107;

/// Neither side waits longer than this for the other's bytes.
const TIMEOUT: Duration = Duration::from_secs(1);

/// The socket this process made, for [`remove`].
static SOCKET: OnceLock<PathBuf> = OnceLock::new();

/// `None` when the home's path is too long for a socket.
fn socket_path(home: &Path) -> Option<PathBuf> {
    let path = home.join("app.sock");
    (path.as_os_str().as_bytes().len() <= PATH_MAX).then_some(path)
}

fn is_show_request(received: &[u8]) -> bool {
    received == MESSAGE
}

/// Ask the running copy to show its window; whether it could be told. It may
/// not listen yet, or be an older version that never does.
pub(crate) fn hand_over(home: &Path) -> bool {
    socket_path(home).is_some_and(|path| send(&path).is_ok())
}

fn send(path: &Path) -> io::Result<()> {
    // `connect` would follow a symlink.
    if !fs::symlink_metadata(path)?.file_type().is_socket() {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut stream = UnixStream::connect(path)?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    stream.write_all(MESSAGE)
}

/// Call `show`, from a thread of its own, each time another copy asks. Only
/// for the copy that holds `app.lock`: a socket already there is then a dead
/// copy's. A failure is logged and only costs the handover.
pub(crate) fn listen(home: &Path, show: impl Fn() + Send + 'static) {
    let Some(path) = socket_path(home) else {
        eprintln!(
            "dotlore: {}: path too long for a socket, a second launch cannot show the window",
            home.display()
        );
        return;
    };
    let started = bind(&path).and_then(|listener| {
        std::thread::Builder::new()
            .name("dotlore-instance".into())
            .spawn(move || serve(&listener, show))
    });
    match started {
        Ok(_) => {
            let _ = SOCKET.set(path);
        }
        Err(e) => eprintln!("dotlore: {}: {e}", path.display()),
    }
}

/// Remove the socket on a clean exit, while `app.lock` is still held. The
/// next start replaces one that is left behind.
pub(crate) fn remove() {
    if let Some(path) = SOCKET.get() {
        let _ = fs::remove_file(path);
    }
}

/// Replaces a socket, and nothing else: `bind` itself refuses any other
/// existing path, a symlink included.
fn bind(path: &Path) -> io::Result<UnixListener> {
    match fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_socket() => fs::remove_file(path)?,
        Ok(_) => return Err(io::Error::other("not a socket, left alone")),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn serve(listener: &UnixListener, show: impl Fn()) {
    for stream in listener.incoming() {
        match stream.and_then(receive) {
            Ok(received) if is_show_request(&received) => show(),
            Ok(_) => eprintln!("dotlore: app.sock: not a message from Dotlore"),
            Err(e) => {
                eprintln!("dotlore: app.sock: {e}");
                // `accept` may keep failing, such as with no descriptors left.
                std::thread::sleep(TIMEOUT);
            }
        }
    }
}

/// What the other side sent, never more than one byte past [`MESSAGE`].
fn receive(stream: UnixStream) -> io::Result<Vec<u8>> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    let mut received = Vec::new();
    stream
        .take(MESSAGE.len() as u64 + 1)
        .read_to_end(&mut received)?;
    Ok(received)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::mpsc;
    use tempfile::TempDir;

    #[test]
    fn only_the_exact_message_is_a_show_request() {
        assert!(is_show_request(MESSAGE));
        assert!(!is_show_request(b""));
        assert!(!is_show_request(&MESSAGE[..MESSAGE.len() - 1]));
        assert!(!is_show_request(&[MESSAGE, b"x"].concat()));
    }

    #[test]
    fn a_home_too_long_for_a_socket_has_no_path() {
        let home = |len: usize| PathBuf::from(format!("/{}", "h".repeat(len - 1)));
        let longest = PATH_MAX - "/app.sock".len();
        let path = socket_path(&home(longest)).unwrap();
        // The limit is the one std enforces, not a guess.
        assert_ne!(
            UnixStream::connect(&path).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(socket_path(&home(longest + 1)), None);
        assert!(!hand_over(&home(longest + 1)));
    }

    #[test]
    fn a_second_copy_reaches_the_first_and_noise_does_not() {
        let td = TempDir::new().unwrap();
        let path = socket_path(td.path()).unwrap();
        assert!(!hand_over(td.path()), "nobody listens yet");
        // Left by a copy that crashed.
        drop(UnixListener::bind(&path).unwrap());
        assert!(!hand_over(td.path()), "a dead socket took the message");

        let (tx, rx) = mpsc::channel();
        listen(td.path(), move || tx.send(()).unwrap());
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "created with {mode:o}");

        let mut noise = UnixStream::connect(&path).unwrap();
        noise.write_all(&[b'x'; 4096]).unwrap();
        drop(noise);
        // Connections are served in order, so one call means the noise was
        // read and ignored.
        assert!(hand_over(td.path()));
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(rx.try_recv().is_err(), "the noise asked for the window");
    }

    #[test]
    fn a_silent_client_does_not_keep_the_next_one_waiting() {
        let td = TempDir::new().unwrap();
        let (tx, rx) = mpsc::channel();
        listen(td.path(), move || tx.send(()).unwrap());
        let _silent = UnixStream::connect(socket_path(td.path()).unwrap()).unwrap();
        assert!(hand_over(td.path()));
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
    }

    #[test]
    fn anything_but_a_socket_is_left_alone() {
        let td = TempDir::new().unwrap();
        let path = socket_path(td.path()).unwrap();
        fs::write(&path, "mine").unwrap();
        assert!(bind(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine");

        fs::remove_file(&path).unwrap();
        let target = td.path().join("target");
        let _listener = UnixListener::bind(&target).unwrap();
        symlink(&target, &path).unwrap();
        assert!(bind(&path).is_err());
        assert!(!hand_over(td.path()), "followed a symlink");
        assert_eq!(fs::read_link(&path).unwrap(), target);
    }
}
