// StellateMind 桌面版应用壳：
//   单实例 → 种子数据 → 启动本地 HTTP 服务 → 托盘 → 主窗口加载内嵌看板。
use std::sync::OnceLock;
use tauri::Manager;
use tauri_plugin_autostart::MacosLauncher;

mod brainstorm;
mod llm;
mod mcp;
mod server;
mod store;
mod tray;

use store::AppState;

static SERVER_PORT: OnceLock<u16> = OnceLock::new();

#[tauri::command]
fn server_port() -> u16 {
    *SERVER_PORT.get().unwrap_or(&3210)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // MCP headless 模式：StellateMind.exe --mcp（由 MCP 客户端按 mcpServers 配置拉起）
    if std::env::args().any(|a| a == "--mcp") {
        let data_dir = dirs_data_dir();
        mcp::run_stdio(data_dir);
        return;
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }))
        .invoke_handler(tauri::generate_handler![server_port])
        .setup(|app| {
            // 数据目录：%APPDATA%/com.stellatemind.app
            let data_dir = app
                .path()
                .app_data_dir()
                .expect("无法确定应用数据目录");
            std::fs::create_dir_all(&data_dir)?;
            store::seed_if_empty(&data_dir);
            llm::seed_config(&data_dir);

            let state = std::sync::Arc::new(AppState::new(data_dir));
            let port = server::start_server(std::sync::Arc::clone(&state))
                .map_err(std::io::Error::other)?;
            let _ = SERVER_PORT.set(port);
            println!("READY http://127.0.0.1:{port}");
            println!("DATA   {}", state.data_dir.display());

            // 兜底大模型值守：无外部 AI 接入时自动消费生成队列
            llm::spawn_fallback(std::sync::Arc::clone(&state));

            tray::create(app.handle())?;

            Ok(())
        })
        .on_window_event(|window, event| {
            // 点关闭 = 隐藏到托盘（看板 + HTTP 服务常驻），托盘菜单可退出
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

/// 数据目录定位：GUI 与 MCP 模式共用（%APPDATA%/com.stellatemind.app）
fn dirs_data_dir() -> std::path::PathBuf {
    use std::path::PathBuf;
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.is_empty() {
            return PathBuf::from(appdata).join("com.stellatemind.app");
        }
    }
    // 非 Windows / 无 APPDATA 兜底：exe 同目录 ./data
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("data")))
        .unwrap_or_else(|| PathBuf::from("data"))
}
