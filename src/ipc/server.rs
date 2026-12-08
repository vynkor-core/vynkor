use crate::ipc::connection::ConnectionHandler;
use crate::ipc::messages::IncomingMessage;
use crate::utils::errors::VynkorError;
use crate::utils::sync::recover_poison;
use std::fs;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::task::JoinHandle;
use tracing::{info, warn};

// Only used when the staged path would not fit in sun_path (see bind_private).
static BIND_LOCK: Mutex<()> = Mutex::new(());
static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Longest socket path `bind(2)` accepts (sun_path minus the NUL).
const SUN_PATH_MAX: usize = 107;

/// Bind `socket_path` so that no one but us can ever connect to it before it
/// is 0o600 — without touching the process-wide umask (VULN-017).
///
/// The socket is bound inside a fresh 0o700 directory next to the target,
/// chmod'ed there, then renamed into place (rename is atomic on one
/// filesystem). Changing umask instead would leak 0o177 to every other thread
/// creating files at that moment (directories without their x bit, files
/// unreadable by group), which is what made parallel tests flaky.
fn bind_private(socket_path: &Path) -> Result<UnixListener, VynkorError> {
    let parent = match socket_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    };
    let stage_dir = parent.join(format!(
        ".vyn-bind-{}-{}",
        std::process::id(),
        STAGE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let staged = stage_dir.join("s");
    if staged.as_os_str().len() > SUN_PATH_MAX {
        return bind_with_umask(socket_path);
    }

    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&stage_dir)
            .map_err(VynkorError::Io)?;
    }
    let result = (|| {
        let listener = UnixListener::bind(&staged)?;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o600))?;
        fs::rename(&staged, socket_path)?;
        Ok::<_, std::io::Error>(listener)
    })();
    let _ = fs::remove_file(&staged);
    let _ = fs::remove_dir(&stage_dir);
    result.map_err(VynkorError::Io)
}

/// Fallback for socket paths so long that the staging directory would not
/// fit: restrictive umask around bind, serialized against other binds.
fn bind_with_umask(socket_path: &Path) -> Result<UnixListener, VynkorError> {
    let _guard = BIND_LOCK.lock().unwrap_or_else(recover_poison);
    let old_umask = nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o177));
    let r = UnixListener::bind(socket_path);
    nix::sys::stat::umask(old_umask);
    Ok(r?)
}

use metrics::counter;

pub struct UdsServer;

impl UdsServer {
    pub async fn start(
        socket_path: &Path,
        tx: tokio::sync::mpsc::Sender<IncomingMessage>,
        max_connections: usize,
        fragment_timeout_secs: u64,
        max_reassembly_streams: usize,
    ) -> Result<(JoinHandle<()>, tokio::sync::mpsc::Receiver<u64>), VynkorError> {
        // Never blindly unlink whatever sits at socket_path (BUG-006) — only
        // remove it if it's actually a socket (i.e. a stale one we or a prior
        // instance created). A pre-existing regular file/symlink there is
        // refused rather than deleted.
        match std::fs::symlink_metadata(socket_path) {
            Ok(meta) if meta.file_type().is_socket() => {
                let _ = std::fs::remove_file(socket_path);
            }
            Ok(_) => {
                return Err(VynkorError::Internal(format!(
                    "refusing to bind UDS socket: {} exists and is not a socket",
                    socket_path.display()
                )));
            }
            Err(_) => {}
        }

        // Socket is 0o600 before it becomes reachable at socket_path; the
        // explicit set_permissions() below is kept as defence-in-depth.
        let listener = bind_private(socket_path)?;
        fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))
            .map_err(VynkorError::Io)?;
        info!(
            "socket {} bound with 0o600 permissions",
            socket_path.display()
        );
        let counter = Arc::new(AtomicU64::new(1));
        let open_conns = Arc::new(AtomicUsize::new(0));
        let (disconnect_tx, disconnect_rx) = tokio::sync::mpsc::channel::<u64>(64);

        let handle = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        if open_conns.load(Ordering::Relaxed) >= max_connections {
                            warn!(
                                "UDS connection limit ({max_connections}) reached — rejecting connection"
                            );
                            counter!("ipc_connections_rejected_total").increment(1);
                            drop(stream);
                            continue;
                        }
                        let conn_id = counter.fetch_add(1, Ordering::Relaxed);
                        let open = open_conns.clone();
                        open.fetch_add(1, Ordering::Relaxed);
                        let (handler, _write_tx) = ConnectionHandler::with_limits(
                            conn_id,
                            stream,
                            tx.clone(),
                            disconnect_tx.clone(),
                            Duration::from_secs(fragment_timeout_secs),
                            max_reassembly_streams,
                        );
                        tokio::spawn(async move {
                            handler.run().await;
                            open.fetch_sub(1, Ordering::Relaxed);
                        });
                    }
                    // Accept errors (EMFILE/ENFILE/ECONNABORTED) are transient — keep
                    // the listener alive. A `while let Ok(..)` here would kill the whole
                    // accept loop on the first hiccup. Brief backoff avoids a busy spin
                    // when the cause persists (e.g. fd exhaustion).
                    Err(e) => {
                        warn!("UDS accept error: {e}; continuing");
                        counter!("ipc_accept_errors_total").increment(1);
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        });

        Ok((handle, disconnect_rx))
    }
}

#[cfg(test)]
mod tests {
    use super::bind_private;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn bind_private_is_0600_leaves_no_stage_dir_and_keeps_umask() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("k.sock");
        let before = nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o022));
        nix::sys::stat::umask(before);

        let _listener = bind_private(&sock).unwrap();

        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let after = nix::sys::stat::umask(before);
        assert_eq!(after, before, "umask must not change");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("k.sock")]);
        std::os::unix::net::UnixStream::connect(&sock).expect("socket reachable at final path");
    }

    #[tokio::test]
    async fn bind_private_falls_back_for_long_paths() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().to_string_lossy().len();
        // final path fits in sun_path, the staged one would not
        let name = "x".repeat(super::SUN_PATH_MAX - base - 1);
        let sock = dir.path().join(name);
        let _listener = bind_private(&sock).unwrap();
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::net::UnixStream;

    #[tokio::test]
    async fn uds_connection_limit_rejects_excess() {
        let sock_path = "/tmp/vynkor_test_conn_limit.sock";
        let _ = std::fs::remove_file(sock_path);

        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let (_handle, _disc) = UdsServer::start(std::path::Path::new(sock_path), tx, 1, 30, 64)
            .await
            .unwrap();

        // First connection: accepted (open_conns goes 0 → 1)
        let _c1 = UnixStream::connect(sock_path).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        // Second connection: limit reached — server drops stream, peer sees EOF
        let mut c2 = UnixStream::connect(sock_path).await.unwrap();
        let mut buf = [0u8; 1];
        let n = tokio::time::timeout(std::time::Duration::from_secs(1), c2.read(&mut buf))
            .await
            .expect("read timed out")
            .expect("read error");
        assert_eq!(n, 0, "excess connection must receive EOF");

        // _c1 kept alive to hold the slot during the test
        drop(_c1);
        let _ = std::fs::remove_file(sock_path);
    }
}
