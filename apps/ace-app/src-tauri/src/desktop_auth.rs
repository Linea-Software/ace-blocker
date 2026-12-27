//! One-shot native browser authorization; never a local engine API.
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_opener::OpenerExt;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::{timeout, Instant},
};
use url::Url;

#[cfg(debug_assertions)]
const SITE_ORIGIN: &str = "http://localhost:5173";
#[cfg(not(debug_assertions))]
const SITE_ORIGIN: &str = "https://aceblocker.com";

const CALLBACK: &str = "/auth/callback";
const LOGIN_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Default)]
pub struct DesktopAuthState(Mutex<Option<Option<oneshot::Sender<()>>>>);

// Keep the slot occupied even after cancel until the command exits.
struct Active<'a>(&'a DesktopAuthState);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.0 .0.lock() {
            *slot = None;
        }
    }
}

fn token() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}
fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}
fn valid_token(value: &str) -> bool {
    value.len() == 43
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn callback_code(bytes: &[u8], port: u16, expected_state: &str) -> Option<String> {
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut request = httparse::Request::new(&mut headers);
    let httparse::Status::Complete(end) = request.parse(bytes).ok()? else {
        return None;
    };
    if end != bytes.len() || request.method != Some("GET") {
        return None;
    }
    let mut hosts = request
        .headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("host"));
    let expected_host = format!("127.0.0.1:{port}");
    if hosts.next()?.value != expected_host.as_bytes() || hosts.next().is_some() {
        return None;
    }
    // Only an origin-form request target, never an absolute URL or other route.
    let path = request.path?;
    if !path.starts_with("/auth/callback?") {
        return None;
    }
    let url = Url::parse(&format!("http://{expected_host}{path}")).ok()?;
    if url.path() != CALLBACK || url.fragment().is_some() {
        return None;
    }
    let pairs: Vec<_> = url.query_pairs().collect();
    if pairs.len() != 2 {
        return None;
    }
    let state = pairs.iter().find(|(k, _)| k == "state")?.1.as_ref();
    let code = pairs.iter().find(|(k, _)| k == "code")?.1.as_ref();
    if state != expected_state || !valid_token(code) {
        return None;
    }
    Some(code.to_owned())
}

async fn read_callback(stream: &mut TcpStream, port: u16, state: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(1024);
    let mut buf = [0u8; 1024];
    loop {
        let n = stream.read(&mut buf).await.ok()?;
        if n == 0 || bytes.len() + n > 8192 {
            return None;
        }
        bytes.extend_from_slice(&buf[..n]);
        if bytes.windows(4).any(|w| w == b"\r\n\r\n") {
            return callback_code(&bytes, port, state);
        }
    }
}

async fn reply(stream: &mut TcpStream, success: bool, invalid: bool) {
    let (status, body) = if invalid {
        ("400 Bad Request", "Invalid authorization callback.")
    } else if success {
        (
            "200 OK",
            "Account connected. You can close this tab and return to Ace Blocker.",
        )
    } else {
        (
            "400 Bad Request",
            "Account connection failed. Return to Ace Blocker and try again.",
        )
    };
    let response = format!("HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'none'; frame-ancestors 'none'\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    let _ = timeout(
        Duration::from_secs(2),
        stream.write_all(response.as_bytes()),
    )
    .await;
}

async fn wait_callback(
    listener: &TcpListener,
    port: u16,
    state: &str,
) -> Result<(TcpStream, String), String> {
    loop {
        let (mut stream, _) = listener
            .accept()
            .await
            .map_err(|_| "Local authorization listener failed")?;
        if let Ok(Some(code)) = timeout(
            Duration::from_secs(2),
            read_callback(&mut stream, port, state),
        )
        .await
        {
            return Ok((stream, code));
        }
        reply(&mut stream, false, true).await;
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Exchange {
    api_key: String,
}

async fn redeem(code: String, verifier: String, port: u16) -> Result<(), String> {
    let exchange = tokio::task::spawn_blocking(move || -> Result<Exchange, String> {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(12)))
            .max_redirects(0)
            .http_status_as_error(false)
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .provider(ureq::tls::TlsProvider::NativeTls)
                    .build(),
            )
            .build();
        let agent = ureq::Agent::new_with_config(config);
        let mut response = agent
            .post(format!("{SITE_ORIGIN}/api/desktop-auth/exchange"))
            .send_json(json!({"code": code, "verifier": verifier, "port": port}))
            .map_err(|_| "Account server unavailable".to_string())?;
        if !response.status().is_success() {
            return Err("Authorization expired or rejected".into());
        }
        response
            .body_mut()
            .read_json::<Exchange>()
            .map_err(|_| "Invalid authorization response".to_string())
    })
    .await
    .map_err(|_| "Account server unavailable".to_string())??;
    if exchange.api_key.is_empty() {
        return Err("Missing authorization".into());
    }
    super::bridge_call_with_capability_refresh(
        "setApiKey",
        json!({"payload":{"apiKey":exchange.api_key}}),
    )
    .await
    .map_err(|_| "Could not import account into Ace Blocker")?;
    Ok(())
}

#[tauri::command]
pub async fn desktop_auth_start(
    app: AppHandle,
    state: State<'_, DesktopAuthState>,
) -> Result<String, String> {
    let (cancel, mut cancelled) = oneshot::channel();
    {
        let mut slot = state
            .0
            .lock()
            .map_err(|_| "Account connection unavailable")?;
        if slot.is_some() {
            return Err("Account connection already active".into());
        }
        *slot = Some(Some(cancel));
    }
    let _active = Active(&state);
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|_| "Could not open temporary login listener")?;
    let port = listener
        .local_addr()
        .map_err(|_| "Invalid local listener")?
        .port();
    let verifier = token();
    let csrf = token();
    let mut url =
        Url::parse(&format!("{SITE_ORIGIN}/connect")).map_err(|_| "Invalid account origin")?;
    url.query_pairs_mut()
        .append_pair("state", &csrf)
        .append_pair("challenge", &challenge(&verifier))
        .append_pair("port", &port.to_string());
    app.opener()
        .open_url(url.as_str(), None::<&str>)
        .map_err(|_| "Could not open browser")?;
    let deadline = Instant::now() + LOGIN_TIMEOUT;
    let (mut stream, code) = tokio::select! {
        biased;
        _ = &mut cancelled => return Ok("cancelled".into()),
        _ = tokio::time::sleep_until(deadline) => return Ok("expired".into()),
        result = wait_callback(&listener, port, &csrf) => result?,
    };
    drop(listener);
    // Once exchange starts, finish the import; cancel cannot interrupt a
    // possibly committed credential. No second login can start in parallel.
    {
        let mut slot = state
            .0
            .lock()
            .map_err(|_| "Account connection unavailable")?;
        if slot.as_ref().is_some_and(|s| s.is_none()) {
            return Ok("cancelled".into());
        }
        *slot = Some(None);
    }
    let result = redeem(code, verifier, port).await;
    reply(&mut stream, result.is_ok(), false).await;
    if result.is_ok() {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
        }
    }
    result.map(|_| "linked".into())
}

#[tauri::command]
pub fn desktop_auth_cancel(state: State<'_, DesktopAuthState>) -> Result<(), String> {
    if let Some(slot) = state
        .0
        .lock()
        .map_err(|_| "Account connection unavailable")?
        .as_mut()
    {
        if let Some(cancel) = slot.take() {
            let _ = cancel.send(());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn temporary_listener_accepts_only_matching_callback() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = token();
        let code = token();
        let target = format!("/auth/callback?code={code}&state={state}");
        let client = async {
            let mut socket = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            socket
                .write_all(
                    format!("GET /invalid HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
                )
                .await
                .unwrap();
            let mut response = Vec::new();
            socket.read_to_end(&mut response).await.unwrap();
            assert!(response.starts_with(b"HTTP/1.1 400"));
            let mut socket = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            socket
                .write_all(
                    format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
                )
                .await
                .unwrap();
        };
        let (callback, ()) = tokio::join!(
            timeout(
                Duration::from_secs(5),
                wait_callback(&listener, port, &state)
            ),
            client
        );
        let (_socket, received) = callback.unwrap().unwrap();
        assert_eq!(received, code);
        drop(listener);
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    }
    #[test]
    fn pkce_rfc7636_vector() {
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }
    #[test]
    fn callback_requires_exact_state_host_path_and_parameters() {
        let code = "A".repeat(43);
        let state = "B".repeat(43);
        let target = format!("/auth/callback?code={code}&state={state}");
        let request =
            |target: &str, host: &str| format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n");
        assert_eq!(
            callback_code(
                request(&target, "127.0.0.1:12345").as_bytes(),
                12345,
                &state
            ),
            Some(code)
        );
        for (target, host) in [
            (target.clone(), "evil.test"),
            (format!("{target}&state={state}"), "127.0.0.1:12345"),
            (
                target.replace("/auth/callback", "/other"),
                "127.0.0.1:12345",
            ),
            (target.replace(&state, "wrong"), "127.0.0.1:12345"),
        ] {
            assert!(callback_code(request(&target, host).as_bytes(), 12345, &state).is_none());
        }
    }
}
