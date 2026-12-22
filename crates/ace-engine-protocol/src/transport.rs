//! Client-side local control transport constants and connection helpers.
use crate::rpc::EngineControlClient;
use eyre::{Context, Result};
use remoc::ConnectExt;

#[cfg(windows)]
pub const ENGINE_PIPE_PATH: &str = r"\\.\pipe\AceBlockerEngineControlV1";
#[cfg(target_os = "linux")]
pub const ENGINE_SOCKET_PATH: &str = "/run/ace-blocker-control/engine-control.sock";

#[cfg(windows)]
pub async fn open_control_pipe(
    path: &str,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use std::time::Duration;
    use tokio::net::windows::named_pipe::ClientOptions;
    use windows::Win32::Foundation::ERROR_PIPE_BUSY;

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
