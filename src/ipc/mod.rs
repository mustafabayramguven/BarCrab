//! Local Unix domain socket IPC server (`$XDG_RUNTIME_DIR/barcrab.sock`) integrated directly
//! into `calloop` (zero extra threads, zero polling).

pub mod protocol;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use calloop::generic::Generic;
use calloop::{Interest, LoopHandle, Mode, PostAction};
use tracing::{debug, warn};

use crate::config::APP_NAME;
use crate::ipc::protocol::ControlRequest;

/// Resolve `$XDG_RUNTIME_DIR/barcrab.sock` (falling back to `/tmp/barcrab-<uid>.sock`).
pub fn socket_path() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir).join(format!("{APP_NAME}.sock"));
        }
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
    PathBuf::from(format!("/tmp/{APP_NAME}-{user}.sock"))
}

/// Remove the Unix socket file cleanly on exit.
pub struct SocketGuard(PathBuf);

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Bind `$XDG_RUNTIME_DIR/barcrab.sock` and attach a non-blocking `calloop` source.
pub fn attach_ipc_server<Data, F>(
    handle: &LoopHandle<'static, Data>,
    mut on_request: F,
) -> Option<SocketGuard>
where
    Data: 'static,
    F: FnMut(&mut Data, ControlRequest) -> String + 'static,
{
    let path = socket_path();
    prepare_socket_path(&path);

    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(err) => {
            warn!("Failed to bind IPC socket {}: {err}", path.display());
            return None;
        }
    };

    if let Err(err) = listener.set_nonblocking(true) {
        warn!("Failed to set IPC socket non-blocking: {err}");
        let _ = fs::remove_file(&path);
        return None;
    }

    let source = Generic::new(listener, Interest::READ, Mode::Level);
    let insert_res = handle.insert_source(source, move |_, listener, data| {
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                    let mut line = String::new();
                    let read_res = {
                        let mut reader = BufReader::new(&stream);
                        reader.read_line(&mut line)
                    };
                    if let Ok(n) = read_res {
                        if n > 0 {
                            let response = match serde_json::from_str::<ControlRequest>(line.trim())
                            {
                                Ok(req) => on_request(data, req),
                                Err(err) => {
                                    format!("{{\"ok\":false,\"error\":\"invalid request: {err}\"}}")
                                }
                            };
                            let _ = writeln!(stream, "{response}");
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) => {
                    debug!("IPC accept error: {err}");
                    break;
                }
            }
        }
        Ok(PostAction::Continue)
    });

    if let Err(err) = insert_res {
        warn!("Failed to register IPC socket in calloop: {err}");
        let _ = fs::remove_file(&path);
        return None;
    }

    debug!("Listening for control commands on {}", path.display());
    Some(SocketGuard(path))
}

/// Remove a stale socket file if no running instance answers on it.
fn prepare_socket_path(path: &Path) {
    if !path.exists() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        return;
    }
    // Check if an existing daemon is alive on the socket; if not, clean up the stale file.
    if UnixStream::connect(path).is_err() {
        let _ = fs::remove_file(path);
    } else {
        warn!(
            "Another {} instance appears to be listening on {}; replacing socket",
            APP_NAME,
            path.display()
        );
        let _ = fs::remove_file(path);
    }
}

/// Send a single `ControlRequest` to the running BarCrab daemon and return its JSON/text reply.
pub fn send_request(req: &ControlRequest) -> Result<String, String> {
    let path = socket_path();
    let mut stream = UnixStream::connect(&path).map_err(|err| {
        format!(
            "Could not connect to BarCrab daemon at {} ({err}). Is `barcrab` running?",
            path.display()
        )
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let payload = serde_json::to_string(req).map_err(|e| format!("serialize error: {e}"))?;
    writeln!(stream, "{payload}").map_err(|e| format!("write error: {e}"))?;
    let _ = stream.flush();

    let mut reply = String::new();
    let mut reader = BufReader::new(stream);
    reader
        .read_line(&mut reply)
        .map_err(|e| format!("read error: {e}"))?;
    Ok(reply.trim().to_string())
}
