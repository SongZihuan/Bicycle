// Prevents an extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use bicycle_router::{
    config::{RouterConfig, default_config_path},
    control::pairing::PairingManager,
    logging, server,
};
use serde::Serialize;
use tauri::Manager;

/// Access info handed to the webview: where the router API lives and the
/// pairing token that guards `/control/*`.
struct AccessInfo {
    endpoint: String,
    token: String,
}

/// Holds the tracing file writer for the app's lifetime.
struct LogState(#[allow(dead_code)] logging::LogGuard);

#[derive(Serialize)]
struct RouterAccess {
    endpoint: String,
    token: String,
}

#[tauri::command]
fn router_access(state: tauri::State<'_, AccessInfo>) -> RouterAccess {
    RouterAccess {
        endpoint: state.endpoint.clone(),
        token: state.token.clone(),
    }
}

fn main() {
    tauri::Builder::default()
        .setup(|app| {
            // The desktop app hosts the router in-process: one window, one
            // control plane. Phones dial the worker port of this same process.
            let config = RouterConfig::load_or_default(&default_config_path())?;
            // Without this the desktop app had no logs at all (no console in
            // release builds); the guard keeps the file writer alive.
            let log_guard = logging::init(&config.log)?;
            app.manage(LogState(log_guard));
            let pairing = PairingManager::load_or_create(&config.data_dir, &config.router_name)?;
            app.manage(AccessInfo {
                endpoint: format!("http://127.0.0.1:{}", config.port),
                token: pairing.identity().token.clone(),
            });

            tauri::async_runtime::spawn(async move {
                if let Err(err) = server::run(config).await {
                    eprintln!("bicycle router stopped: {err:#}");
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![router_access])
        .run(tauri::generate_context!())
        .expect("error while running Bicycle");
}
