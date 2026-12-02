//! Shared local control transport. Remoc performs RPC/framing over OS streams.
//! Named pipe DACL denies remote clients and reserves new pipe instances for
//! the pipe owner (LocalSystem in production); RPC capabilities authorize writes.
use super::AppState;
use super::rpc::{EngineControlClient, EngineControlServerShared, EngineRpc};
use eyre::{Context, Result};
use remoc::ConnectExt;
use remoc::rtc::ServerShared;
use std::sync::Arc;

#[cfg(windows)]
pub const ENGINE_PIPE_PATH: &str = r"\\.\pipe\AceBlockerEngineControlV1";
#[cfg(target_os = "linux")]
pub const ENGINE_SOCKET_PATH: &str = "/run/ace-blocker-control/engine-control.sock";

#[cfg(windows)]
fn engine_pipe_security()
-> Result<interprocess::os::windows::security_descriptor::SecurityDescriptor> {
    use interprocess::os::windows::security_descriptor::SecurityDescriptor;

    // interprocess creates a new server instance on every accept(). Grant
    // FILE_CREATE_PIPE_INSTANCE (0x4) to the pipe owner, so manual user-mode
    // launches work without giving that permission to every client. The
    // production service runs as LocalSystem, which owns the pipe.
    let sddl = widestring::U16CString::from_str("D:P(A;;GA;;;SY)(A;;0x12019B;;;AU)(A;;0x4;;;OW)")?;
    SecurityDescriptor::deserialize(&sddl).wrap_err("invalid engine named pipe security")
}

#[cfg(windows)]
pub async fn serve(state: AppState) -> Result<()> {
    use interprocess::os::windows::named_pipe::{PipeListenerOptions, pipe_mode};
    let listener = PipeListenerOptions::new()
        .path(ENGINE_PIPE_PATH)
        .accept_remote(false)
        .security_descriptor(Some(engine_pipe_security()?))
        .create_tokio_duplex::<pipe_mode::Bytes>()
        .wrap_err("engine named pipe listener failed")?;
    tracing::info!("Engine control RPC listening on local named pipe");
    loop {
        let stream = listener
            .accept()
            .await
            .wrap_err("accepting engine control pipe")?;
        let state = state.clone();
        tokio::spawn(async move {
            let (rx, tx) = tokio::io::split(stream);
            let (server, client) =
                EngineControlServerShared::<_, remoc::codec::Default>::new(Arc::new(EngineRpc {
                    state,
                }));
            match remoc::Connect::io(remoc::Cfg::default(), rx, tx)
                .provide(client)
                .await
            {
                Ok(()) => {
                    if let Err(error) = server.serve().await {
                        tracing::warn!("Engine RPC session ended: {error}");
                    }
                }
                Err(error) => tracing::warn!("Engine RPC handshake failed: {error}"),
            }
        });
    }
}

// A temporary descriptor shortage must not kill the control plane (or the
// engine). Back off so the relay and existing sessions can release resources.
#[cfg(target_os = "linux")]
async fn accept_with_retry<T, F, Fut>(mut accept: F) -> std::io::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<T>>,
{
    loop {
        match accept().await {
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
                ) =>
            {
                tracing::warn!(%error, "control accept temporarily unavailable; retrying");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Interrupted | std::io::ErrorKind::ConnectionAborted
                ) =>
            {
                continue;
            }
            result => return result,
        }
    }
}

#[cfg(target_os = "linux")]
pub async fn serve(state: AppState) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::{UnixListener, UnixStream};
    let path = std::path::Path::new(ENGINE_SOCKET_PATH);
    // Never share the root-only watchdog directory with unprivileged clients.
    // /run is root-owned; the control directory is traversable but not writable
    // by regular users. The socket still relies on per-operation capability auth.
    let runtime_dir = path.parent().unwrap();
    std::fs::create_dir_all(runtime_dir)?;
    std::fs::set_permissions(runtime_dir, std::fs::Permissions::from_mode(0o755))?;
    if path.exists() {
        if UnixStream::connect(path).await.is_ok() {
            eyre::bail!("engine control socket is already in use");
        }
        std::fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
    tracing::info!("Engine control RPC listening on Unix socket");
    loop {
        let (stream, _) = accept_with_retry(|| listener.accept()).await?;
        let state = state.clone();
        tokio::spawn(async move {
            let (rx, tx) = tokio::io::split(stream);
            let (server, client) =
                EngineControlServerShared::<_, remoc::codec::Default>::new(Arc::new(EngineRpc {
                    state,
                }));
            match remoc::Connect::io(remoc::Cfg::default(), rx, tx)
                .provide(client)
                .await
            {
                Ok(()) => {
                    if let Err(error) = server.serve().await {
                        tracing::warn!("Engine RPC session ended: {error}");
                    }
                }
                Err(error) => tracing::warn!("Engine RPC handshake failed: {error}"),
            }
        });
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub async fn serve(_state: AppState) -> Result<()> {
    eyre::bail!("control transport only available on Windows/Linux")
}

#[cfg(windows)]
async fn open_control_pipe(
    path: &str,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use std::time::Duration;
    use tokio::net::windows::named_pipe::ClientOptions;
    use windows::Win32::Foundation::ERROR_PIPE_BUSY;

    // Remoc owns framing and acknowledgement. Use Tokio's byte-stream client
    // directly, avoiding interprocess's spawn_blocking FlushFileBuffers task
    // which can panic on runtime shutdown when its JoinHandle is cancelled.
    // The server keeps its existing DACL and interprocess listener.
    // ClientOptions defaults to SECURITY_IDENTIFICATION (no impersonation).
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ClientOptions::new().open(path) {
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                result => return result,
            }
        }
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "engine named pipe busy"))?
}

#[cfg(windows)]
pub async fn connect() -> Result<EngineControlClient> {
    let stream = open_control_pipe(ENGINE_PIPE_PATH)
        .await
        .wrap_err("connecting to engine named pipe")?;
    let (rx, tx) = tokio::io::split(stream);
    remoc::Connect::io(remoc::Cfg::default(), rx, tx)
        .consume()
        .await
        .wrap_err("establishing engine RPC client")
}

#[cfg(target_os = "linux")]
pub async fn connect() -> Result<EngineControlClient> {
    let stream = tokio::net::UnixStream::connect(ENGINE_SOCKET_PATH).await?;
    let (rx, tx) = tokio::io::split(stream);
    remoc::Connect::io(remoc::Cfg::default(), rx, tx)
        .consume()
        .await
        .wrap_err("establishing engine RPC client")
}

#[cfg(not(any(windows, target_os = "linux")))]
pub async fn connect() -> Result<EngineControlClient> {
    eyre::bail!("control transport only available on Windows/Linux")
}

#[cfg(all(windows, test))]
mod windows_tests {
    use super::{engine_pipe_security, open_control_pipe};
    use interprocess::os::windows::named_pipe::{PipeListenerOptions, pipe_mode};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn pipe_owner_can_accept_and_create_next_instance() -> eyre::Result<()> {
        let path = format!(r"\\.\pipe\AceEngineAclTest-{}", uuid::Uuid::new_v4());
        let listener = PipeListenerOptions::new()
            .path(path.as_str())
            .accept_remote(false)
            .security_descriptor(Some(engine_pipe_security()?))
            .create_tokio_duplex::<pipe_mode::Bytes>()?;

        // Repeat exchanges on the same listener, then close each client
        // immediately after a confirmed response.
        for _ in 0..32 {
            let mut client = open_control_pipe(&path).await?;
            // accept() creates the next instance before returning the connection.
            let mut server =
                tokio::time::timeout(Duration::from_secs(5), listener.accept()).await??;
            tokio::time::timeout(Duration::from_secs(5), async {
                client.write_all(b"ping").await?;
                client.flush().await?;
                let mut request = [0; 4];
                server.read_exact(&mut request).await?;
                assert_eq!(&request, b"ping");
                server.write_all(b"pong").await?;
                let mut reply = [0; 4];
                client.read_exact(&mut reply).await?;
                assert_eq!(&reply, b"pong");
                Ok::<_, std::io::Error>(())
            })
            .await??;
            drop((client, server));
        }
        Ok(())
    }
}

#[cfg(all(target_os = "linux", test))]
mod linux_tests {
    use super::ENGINE_SOCKET_PATH;
    use ace_watchdog_protocol::LINUX_WATCHDOG_RUNTIME_DIR;
    use std::path::Path;

    #[test]
    fn standard_user_control_socket_is_outside_private_watchdog_directory() {
        assert!(!Path::new(ENGINE_SOCKET_PATH).starts_with(LINUX_WATCHDOG_RUNTIME_DIR));
        assert!(ENGINE_SOCKET_PATH.starts_with("/run/ace-blocker-control/"));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod accept_retry_tests {
    use super::*;

    #[tokio::test]
    async fn descriptor_exhaustion_is_retried_without_exiting() {
        let mut attempts = 0;
        let result = accept_with_retry(|| {
            attempts += 1;
            std::future::ready(if attempts == 1 {
                Err(std::io::Error::from_raw_os_error(libc::EMFILE))
            } else {
                Ok(42)
            })
        })
        .await
        .unwrap();
        assert_eq!(result, 42);
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn unix_listener_recovers_after_real_descriptor_exhaustion() {
        const CHILD_FLAG: &str = "ACE_TEST_EMFILE_CHILD";
        if std::env::var_os(CHILD_FLAG).is_none() {
            // RLIMIT_NOFILE is process-wide. Exhaust it only in a dedicated
            // test child, never in the concurrent engine test harness.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "service::api::transport::accept_retry_tests::unix_listener_recovers_after_real_descriptor_exhaustion", "--nocapture"])
                .env(CHILD_FLAG, "1")
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "child did not execute the descriptor exhaustion test"
            );
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ipc.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let _client = tokio::net::UnixStream::connect(&path).await.unwrap();
        let mut limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: limits is a valid current-process rlimit; only the child soft
        // limit is reduced, after the listener and Tokio runtime are created.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) },
            0
        );
        limits.rlim_cur = limits.rlim_cur.min(64);
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limits) }, 0);
        let mut descriptors = Vec::new();
        loop {
            match std::fs::File::open("/dev/null") {
                Ok(file) => descriptors.push(file),
                Err(error) => {
                    assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
                    break;
                }
            }
        }
        let error = listener.accept().await.unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            drop(descriptors);
        });
        let accepted = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            accept_with_retry(|| listener.accept()),
        )
        .await
        .unwrap()
        .unwrap();
        drop(accepted);
        release.await.unwrap();
    }

    #[tokio::test]
    async fn permanent_listener_failure_is_not_swallowed() {
        let error = accept_with_retry(|| {
            std::future::ready(Err::<(), _>(std::io::Error::from_raw_os_error(libc::EBADF)))
        })
        .await
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EBADF));
    }
}
