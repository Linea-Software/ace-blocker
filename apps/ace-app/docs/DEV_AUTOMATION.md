# Inspect the native UI with WebdriverIO

ACE uses the WebdriverIO Tauri service to test its actual desktop WebView.
Tests can use native Tauri APIs and the normal engine IPC that checks policies.
A browser at `localhost:1420` does not provide this IPC.

## Run the native smoke test

Run these steps from `ace-blocker/apps/ace-app`:

1. Install dependencies with `bun install --frozen-lockfile`.
2. Start the debug app with `bun run tauri dev`. On Linux, startup also builds and registers the account callback receiver before Vite starts on port 1420. The command builds `target/debug/ace-app`.
3. Open another terminal and run `bun run test:native`. WDIO starts a **second** instance of the debug binary with its embedded WebDriver driver. The development build must be compiled through `bun run tauri dev` or `cargo build -p ace-app --bin ace-app` while Vite dev is available. A `tauri build --debug --no-bundle` with Vite **production** assets intentionally does not contain the debug-only guest adapter, so WDIO cannot use that build.
4. Read `e2e/native/read-only.smoke.spec.ts`. This test opens different screens and saves `ace-native-ui-smoke.png` in the system temporary directory.

The integration uses `wdio.conf.ts`, `src/main.tsx`,
`src-tauri/src/lib.rs`, and `src-tauri/capabilities/default.json`. By default
`test:native` runs only `read-only.smoke.spec.ts`, including actual Tauri
`app_version` IPC and an internal-route reload. The localization screenshot
QA suite is opt-in with `ACE_NATIVE_VISUAL_QA=1` because it changes the selected
locale and writes screenshots outside the repository.

## Native browser login during development

Start the local website on localhost:5173 and the desktop normally. Connect
from Settings → License. Tauri opens the browser and receives a temporary
loopback callback. No custom URI registration or helper binary is required.
Use isolated test accounts for real authorization. The native process still
requires read access to the engine capability through the installation's
restricted group/ACLs; never make the token world-readable.

## Keep debug and release separate

Rust registers `tauri-plugin-wdio` and `tauri-plugin-wdio-webdriver`
only with `#[cfg(debug_assertions)]`.
Release binaries do not register these plugins.
The guest JavaScript adapter loads only when Vite has `import.meta.env.DEV`
and the app runs in Tauri.
Production bundles do not include this adapter.
This integration does not add Cargo features, environment flags, Tauri
configurations, or an HTTP engine interface.

The test runner starts the WebDriver server.
An ordinary debug session does not start it.
WebDriver can execute code in the app WebView.
Do not give remote clients access to an active test session.

A test that clicks a UI control can change real settings.
Use read-only smoke tests on the developer instance.
Use disposable test profiles for tests that change state.
Use disposable VM validation for native security and lock behavior.
WDIO does not bypass engine authorization, lock restrictions, or watchdog protection.

If native tests fail after a Rust change, rebuild the debug binary.
Linux can also need WebKitGTK runtime dependencies.

References: https://tauri.app/develop/tests/webdriver/ and https://webdriver.io/docs/desktop-testing/tauri/plugin-setup .
