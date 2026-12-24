mod desktop_auth;
mod diagnostics;
mod list_preview;
use ace_engine_protocol::bridge;
use ace_engine_protocol::rpc::RpcError;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{OnceLock, RwLock};
use tauri::ipc::Channel;

//mod api;
//use api::ace_engine::*;
#[cfg(not(target_os = "linux"))]
use app_dirs2::*;
#[cfg(not(target_os = "linux"))]
pub const APP_INFO: AppInfo = AppInfo {
    name: "AceBlocker",
    author: "LineaSoftware",
};

#[tauri::command]
fn is_debug_mode() -> bool {
    cfg!(debug_assertions)
}

#[tauri::command]
fn webdriver_enabled() -> bool {
    #[cfg(all(debug_assertions, feature = "e2e"))]
    {
        std::env::var_os(tauri_plugin_wdio_webdriver::PORT_ENV_VAR).is_some()
    }
    #[cfg(not(all(debug_assertions, feature = "e2e")))]
    {
        false
    }
}

#[tauri::command]
fn app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Returns the native OS locale, not the locale of the embedded web page.
#[tauri::command]
fn system_locale() -> Option<String> {
    sys_locale::get_locale()
}

pub fn get_capability_token_path() -> Result<PathBuf, String> {
    #[cfg(target_os = "linux")]
    {
        // The service must not disagree with this normal user's XDG_DATA_DIRS.
        Ok(PathBuf::from(ace_engine_protocol::LINUX_SHARED_DATA_DIR).join("capability.token"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut path = get_app_dir(AppDataType::SharedData, &APP_INFO, "")
            .map_err(|error| error.to_string())?;
        path.push("capability.token");
        Ok(path)
    }
}

static CACHED_CAPABILITY: OnceLock<RwLock<Option<String>>> = OnceLock::new();

fn capability_cache() -> &'static RwLock<Option<String>> {
    CACHED_CAPABILITY.get_or_init(|| RwLock::new(None))
}

fn read_engine_capability_from_disk() -> Option<String> {
    get_capability_token_path()
        .ok()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

// Never send the per-install capability back to the WebView. Credentials
// are read only by Rust and checked by the LocalSystem engine on each write.
// The token is cached in memory to avoid blocking disk I/O on every IPC call,
// and refreshed transparently if the engine rejects a stale token with 401.
fn read_engine_capability() -> Option<String> {
    if let Ok(guard) = capability_cache().read() {
        if let Some(token) = guard.as_ref() {
            return Some(token.clone());
        }
    }
    refresh_engine_capability()
}

fn refresh_engine_capability() -> Option<String> {
    let fresh = read_engine_capability_from_disk();
    if let Ok(mut guard) = capability_cache().write() {
        *guard = fresh.clone();
    }
    fresh
}

pub(crate) async fn bridge_call_with_capability_refresh(
    op: &str,
    args: Value,
) -> Result<Value, RpcError> {
    let capability = read_engine_capability();
    match bridge::call(op, args.clone(), capability.clone()).await {
        Err(error) if error.status == 401 => {
            let refreshed = refresh_engine_capability();
            if refreshed != capability && refreshed.is_some() {
                bridge::call(op, args, refreshed).await
            } else {
                Err(error)
            }
        }
        result => result,
    }
}

async fn bridge_stream_with_capability_refresh(
    op: &str,
    args: Value,
) -> Result<bridge::SitePackStatusReceiver, RpcError> {
    let capability = read_engine_capability();
    match bridge::stream(op, args.clone(), capability.clone()).await {
        Err(error) if error.status == 401 => {
            let refreshed = refresh_engine_capability();
            if refreshed != capability && refreshed.is_some() {
                bridge::stream(op, args, refreshed).await
            } else {
                Err(error)
            }
        }
        result => result,
    }
}

// A WebView may invoke registered commands with arbitrary JSON, regardless of
// what the TypeScript SDK exports. Privileged service lifecycle belongs to the
// independent installer/maintenance client, never to the desktop UI.
fn authorize_webview_operation(op: &str) -> Result<(), RpcError> {
    if op == "setApiKey" {
        return Err(RpcError {
            status: 403,
            code: "desktop_operation_forbidden".into(),
            error: "Account import is reserved for native browser authorization".into(),
        });
    }
    if op == "shutdown" {
        return Err(RpcError {
            status: 403,
            code: "desktop_operation_forbidden".into(),
            error: "Engine shutdown is reserved for authorized maintenance".into(),
        });
    }
    Ok(())
}

#[tauri::command]
async fn engine_call(op: String, args: Value) -> Result<Value, RpcError> {
    authorize_webview_operation(&op)?;
    bridge_call_with_capability_refresh(&op, args).await
}

#[tauri::command]
async fn engine_stream(
    op: String,
    args: Value,
    on_event: Channel<ace_engine_protocol::types::SitePackCreationStatus>,
) -> Result<(), RpcError> {
    authorize_webview_operation(&op)?;
    let mut receiver = bridge_stream_with_capability_refresh(&op, args).await?;
    loop {
        match receiver.recv().await {
            Ok(Some(event)) => on_event.send(event).map_err(|error| RpcError {
                status: 499,
                code: "client_disconnected".into(),
                error: error.to_string(),
            })?,
            Ok(None) => return Ok(()),
            Err(error) => {
                return Err(RpcError {
                    status: 502,
                    code: "stream_failed".into(),
                    error: error.to_string(),
                });
            }
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default()
        .manage(desktop_auth::DesktopAuthState::default())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(
            tauri_plugin_log::Builder::new()
                .level(tauri_plugin_log::log::LevelFilter::Info)
                .build(),
        )
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_opener::init());

    // The existing log plugin must initialize first. Release builds never
    // register WDIO. The embedded server starts only for an automation
    // session launched with `--features e2e` by WebdriverIO (which supplies
    // its port automatically), not for an ordinary debug app window.
    #[cfg(all(debug_assertions, feature = "e2e"))]
    let builder = if webdriver_enabled() {
        builder
            .plugin(tauri_plugin_wdio::init())
            .plugin(tauri_plugin_wdio_webdriver::init())
            .setup(|app| {
                app.add_capability(
                    tauri::ipc::CapabilityBuilder::new("wdio-e2e")
                        .window("main")
                        .permission("wdio:default")
                        .permission("wdio-webdriver:default"),
                )?;
                Ok(())
            })
    } else {
        builder
    };

    builder
        .invoke_handler(tauri::generate_handler![
            is_debug_mode,
            webdriver_enabled,
            engine_call,
            engine_stream,
            app_version,
            system_locale,
            diagnostics::diagnostics_preview,
            diagnostics::diagnostics_submit,
            list_preview::preview_custom_list,
            desktop_auth::desktop_auth_start,
            desktop_auth::desktop_auth_cancel
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::authorize_webview_operation;

    #[test]
    fn webview_shutdown_is_denied_before_capability_or_pipe_connection() {
        let error = authorize_webview_operation("shutdown").unwrap_err();
        assert_eq!(error.status, 403);
        assert_eq!(error.code, "desktop_operation_forbidden");
    }

    #[test]
    fn webview_account_import_is_denied() {
        assert_eq!(
            authorize_webview_operation("setApiKey").unwrap_err().status,
            403
        );
    }

    #[test]
    fn ordinary_desktop_and_stream_operations_remain_forwardable() {
        assert!(authorize_webview_operation("ping").is_ok());
        assert!(authorize_webview_operation("createNetworkBlock").is_ok());
        assert!(authorize_webview_operation("createSitePack").is_ok());
        assert!(authorize_webview_operation("resyncSitePack").is_ok());
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_shared_data_tests {
    #[test]
    fn app_and_engine_use_the_same_capability_file() {
        assert_eq!(
            super::get_capability_token_path().unwrap(),
            std::path::PathBuf::from(ace_engine_protocol::LINUX_SHARED_DATA_DIR).join("capability.token")
        );
    }
}
