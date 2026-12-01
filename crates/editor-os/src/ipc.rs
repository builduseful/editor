//! IPC transport: a per-user Unix domain socket carrying the `editor_platform::ipc` wire
//! protocol between the `editor` CLI and a running GUI.
//!
//! Security: the socket lives in a private per-user directory (`$XDG_RUNTIME_DIR` or the app
//! state directory, both `0700`), is `0600`, and both ends refuse a socket that is not a real
//! socket owned by the current user. `/tmp` is only a last resort for very long home paths.

use editor_platform::ipc::{IpcCommand, IpcInbox, IpcReply, PendingIpc};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};

#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::time::Duration;

const SOCKET_NAME: &str = "editor-ipc.sock";
/// `sockaddr_un.sun_path` is 104 bytes on macOS/BSD and 108 on Linux (including the NUL).
const MAX_SOCKET_PATH_BYTES: usize = 100;
/// Requests waiting for the GUI beyond this get an immediate "busy" reply (bounded memory).
#[cfg(unix)]
const MAX_QUEUED_IPC: usize = 64;
/// Longest accepted request line.
#[cfg(unix)]
const MAX_IPC_LINE_BYTES: u64 = 1024 * 1024;

/// The per-user socket path. `EDITOR_IPC_SOCK` overrides it (isolated tests).
pub fn default_socket_path() -> PathBuf {
    if let Some(p) = std::env::var_os("EDITOR_IPC_SOCK").filter(|v| !v.is_empty()) {
        return PathBuf::from(p);
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let private_dirs = runtime.into_iter().chain(crate::host_info().state_dir);
    for dir in private_dirs {
        let path = dir.join(SOCKET_NAME);
        if path.as_os_str().len() <= MAX_SOCKET_PATH_BYTES
            && editor_platform::ensure_private_dir(&crate::StdFileSystem, &dir).is_ok()
        {
            return path;
        }
    }
    shared_tmp_socket_path()
}

#[cfg(unix)]
fn shared_tmp_socket_path() -> PathBuf {
    PathBuf::from(format!("/tmp/editor-ipc-{}.sock", current_uid()))
}

#[cfg(not(unix))]
fn shared_tmp_socket_path() -> PathBuf {
    std::env::temp_dir().join(SOCKET_NAME)
}

#[cfg(unix)]
pub(crate) fn current_uid() -> u32 {
    extern "C" {
        fn getuid() -> u32;
    }
    // SAFETY: `getuid` has no preconditions and cannot fail.
    unsafe { getuid() }
}

/// Outcome of starting a GUI: this process serves IPC, or the request went to the instance
/// that already does (and this process should exit).
pub enum Claim {
    Primary(IpcInbox),
    Forwarded,
}

/// Become the IPC server at `socket_path`, or, when another GUI already answers there, forward
/// `requests` (e.g. `Open`/`OpenFolder` with absolute paths) plus a focus request to it.
/// Errors (e.g. a foreign file at the path) are returned so the caller can still run, just
/// without IPC.
pub fn claim_or_forward(
    socket_path: PathBuf,
    requests: &[IpcCommand],
    on_wake: Arc<dyn Fn() + Send + Sync>,
) -> io::Result<Claim> {
    match listen(socket_path.clone(), on_wake) {
        Ok(inbox) => Ok(Claim::Primary(inbox)),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            for cmd in requests {
                if let IpcReply::Error(msg) = send_command(&socket_path, cmd)? {
                    return Err(io::Error::other(msg));
                }
            }
            send_command(&socket_path, &IpcCommand::Action("focus".to_string()))?;
            Ok(Claim::Forwarded)
        }
        Err(e) => Err(e),
    }
}

/// Serve `socket_path`: a background thread accepts clients and queues their commands in the
/// returned inbox (dropping it removes the socket). Replaces a stale socket of ours; fails with
/// `AddrInUse` when another GUI already answers there, and `PermissionDenied` when the path
/// belongs to someone else.
#[cfg(unix)]
pub fn listen(socket_path: PathBuf, on_wake: Arc<dyn Fn() + Send + Sync>) -> io::Result<IpcInbox> {
    use std::os::unix::fs::PermissionsExt;
    if std::fs::symlink_metadata(&socket_path).is_ok() {
        verify_socket_owner(&socket_path)?;
        if matches!(send_ping(&socket_path), Ok(IpcReply::Pong)) {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "another editor GUI instance is already listening",
            ));
        }
        let _ = std::fs::remove_file(&socket_path);
    }

    let listener = UnixListener::bind(&socket_path)?;
    let guard = SocketGuard {
        socket_path,
        stop: Arc::new(AtomicBool::new(false)),
    };
    std::fs::set_permissions(&guard.socket_path, std::fs::Permissions::from_mode(0o600))?;

    let (tx, rx) = sync_channel::<PendingIpc>(MAX_QUEUED_IPC);
    let stop_flag = Arc::clone(&guard.stop);
    // Blocking `accept()`: zero idle CPU. Persistent errors back off up to 1 s.
    std::thread::spawn(move || {
        let mut backoff_ms = 0u64;
        while !stop_flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    backoff_ms = 0;
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
                    handle_client(stream, &tx, &on_wake);
                }
                Err(_) => {
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).clamp(50, 1000);
                    std::thread::sleep(Duration::from_millis(backoff_ms));
                }
            }
        }
    });

    Ok(IpcInbox::new(rx, Box::new(guard)))
}

#[cfg(not(unix))]
pub fn listen(_socket_path: PathBuf, _on_wake: Arc<dyn Fn() + Send + Sync>) -> io::Result<IpcInbox> {
    Err(unsupported())
}

/// Stops the accept thread and removes the socket when the inbox is dropped.
#[cfg(unix)]
struct SocketGuard {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
}

#[cfg(unix)]
impl Drop for SocketGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Unblock the blocking `accept()`, then remove the socket file.
        #[cfg(unix)]
        let _ = UnixStream::connect(&self.socket_path);
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

#[cfg(unix)]
fn handle_client(
    mut stream: UnixStream,
    queue: &SyncSender<PendingIpc>,
    on_wake: &Arc<dyn Fn() + Send + Sync>,
) {
    use std::io::Read;
    let Ok(reader_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(reader_stream.take(MAX_IPC_LINE_BYTES));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() || line.is_empty() {
        return;
    }
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let reply = if trimmed == "PING" {
        IpcReply::Pong
    } else {
        match IpcCommand::from_wire(trimmed) {
            None => IpcReply::Error("unknown IPC command".to_string()),
            Some(cmd) => match queue.try_send(PendingIpc::new(cmd, Box::new(stream))) {
                Ok(()) => {
                    on_wake();
                    return;
                }
                Err(TrySendError::Full(pending) | TrySendError::Disconnected(pending)) => {
                    // The GUI is busy (or gone): answer on the connection we were handed back.
                    pending.respond(IpcReply::Error("editor is busy".to_string()));
                    return;
                }
            },
        }
    };
    let _ = stream.write_all(reply.to_wire().as_bytes());
    let _ = stream.flush();
}

/// Refuse to talk to (or replace) a path that is not a socket owned by the current user, so
/// another local account can never impersonate the editor.
#[cfg(unix)]
fn verify_socket_owner(socket_path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let meta = std::fs::symlink_metadata(socket_path)?;
    if !meta.file_type().is_socket() || meta.uid() != current_uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "IPC socket is not owned by the current user",
        ));
    }
    Ok(())
}

pub fn send_ping(socket_path: &Path) -> io::Result<IpcReply> {
    send_raw(socket_path, "PING\n")
}

pub fn send_command(socket_path: &Path, cmd: &IpcCommand) -> io::Result<IpcReply> {
    send_raw(socket_path, &cmd.to_wire())
}

#[cfg(unix)]
fn send_raw(socket_path: &Path, wire: &str) -> io::Result<IpcReply> {
    use std::io::Read;
    verify_socket_owner(socket_path)?;
    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(wire.as_bytes())?;
    stream.flush()?;
    let mut reader = BufReader::new(stream.take(MAX_IPC_LINE_BYTES));
    let mut line = String::new();
    reader.read_line(&mut line)?;
    Ok(IpcReply::from_wire(&line))
}

#[cfg(not(unix))]
fn send_raw(_socket_path: &Path, _wire: &str) -> io::Result<IpcReply> {
    Err(unsupported())
}

#[cfg(not(unix))]
fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "IPC is not available on this OS yet")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn ipc_server_and_client_round_trip() {
        let sock = std::env::temp_dir().join(format!("editor_ipc_unit_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let woken = Arc::new(AtomicBool::new(false));
        let w2 = Arc::clone(&woken);
        let server = listen(
            sock.clone(),
            Arc::new(move || {
                w2.store(true, Ordering::SeqCst);
            }),
        )
        .unwrap();

        assert_eq!(send_ping(&sock).unwrap(), IpcReply::Pong);
        // A second server on the same path is refused while the first answers.
        let second = listen(sock.clone(), Arc::new(|| {}));
        assert_eq!(second.err().map(|e| e.kind()), Some(io::ErrorKind::AddrInUse));

        let s2 = sock.clone();
        let client_t = thread::spawn(move || send_command(&s2, &IpcCommand::Status).unwrap());

        let mut received = None;
        for _ in 0..200 {
            if let Some(p) = server.try_recv() {
                received = Some(p);
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let pending = received.expect("server should receive STATUS command");
        assert!(woken.load(Ordering::SeqCst));
        assert_eq!(pending.cmd, IpcCommand::Status);
        pending.respond(IpcReply::Json("{\"dirty\":false}".to_string()));
        assert_eq!(
            client_t.join().unwrap(),
            IpcReply::Json("{\"dirty\":false}".to_string())
        );

        drop(server);
        assert!(!sock.exists(), "socket should be removed on drop");
    }

    #[test]
    fn second_instance_forwards_to_the_first() {
        let sock = std::env::temp_dir().join(format!("editor_ipc_claim_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let Claim::Primary(server) = claim_or_forward(sock.clone(), &[], Arc::new(|| {})).unwrap()
        else {
            panic!("first claim must be primary");
        };
        let s2 = sock.clone();
        let second = thread::spawn(move || {
            claim_or_forward(s2, &[IpcCommand::Open(PathBuf::from("/a.rs"))], Arc::new(|| {}))
                .map(|c| matches!(c, Claim::Forwarded))
        });
        let mut got = Vec::new();
        while got.len() < 2 {
            if let Some(p) = server.try_recv() {
                got.push(p.cmd.clone());
                p.respond(IpcReply::Opened);
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
        assert!(second.join().unwrap().unwrap());
        assert_eq!(
            got,
            vec![
                IpcCommand::Open(PathBuf::from("/a.rs")),
                IpcCommand::Action("focus".to_string())
            ]
        );
    }

    #[test]
    fn refuses_paths_that_are_not_our_socket() {
        let path = std::env::temp_dir().join(format!("editor_ipc_fake_{}.sock", std::process::id()));
        std::fs::write(&path, b"not a socket").unwrap();
        assert!(send_ping(&path).is_err());
        let err = listen(path.clone(), Arc::new(|| {})).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(path.exists(), "a foreign file is never deleted");
        std::fs::remove_file(&path).unwrap();
    }
}
