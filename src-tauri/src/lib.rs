// StellateMind 桌面版应用壳：
//   单实例 → 种子数据 → 启动本地 HTTP 服务 → 托盘 → 主窗口加载内嵌看板。
use std::sync::OnceLock;
use tauri::Manager;

mod brainstorm;
mod llm;
mod mcp;
mod server;
mod stats;
mod store;
mod tray;
mod updater;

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

    prepare_webview_compat();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }))
        .invoke_handler(tauri::generate_handler![server_port])
        // 首帧画完再显示窗口：WebView2 在页面就绪前是白底，
        // 直接 visible=true 会先闪一下黑屏白框。
        .on_page_load(|webview, payload| {
            if matches!(payload.event(), tauri::webview::PageLoadEvent::Finished) {
                if let Some(w) = webview.app_handle().get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            }
        })
        .setup(|app| {
            // 数据目录：%APPDATA%/com.stellatemind.app
            let data_dir = app
                .path()
                .app_data_dir()
                .expect("无法确定应用数据目录");
            std::fs::create_dir_all(&data_dir)?;
            store::seed_if_empty(&data_dir);
            llm::seed_config(&data_dir);
            // 自愈：引擎=内置模型时兜底开关必须是开的（内置模型就是兜底模型）。
            // 老版本从「外部 AI」切回来可能留下 enabled=false，这里纠正一次。
            if llm::engine_mode(&data_dir) == "builtin" && !llm::is_enabled(&data_dir) {
                let _ = llm::set_enabled(&data_dir, true);
            }

            let state = std::sync::Arc::new(AppState::new(data_dir));
            // 上次运行遗留的 pending 一定是死标记（进程已经重启过，没人会再来写回）：
            // 不清掉的话节点会一直在闪，再点还被「正在等待 AI 生成」拦住。
            // 网页版在启动时做同样的事（server.js 的 clearStalePending）。
            let n = store::clear_stale_pending(&state, true);
            if n > 0 {
                println!("PENDING 启动清理 {n} 个残留标记");
            }
            let port = server::start_server(std::sync::Arc::clone(&state))
                .map_err(std::io::Error::other)?;
            let _ = SERVER_PORT.set(port);
            println!("READY http://127.0.0.1:{port}");
            println!("DATA   {}", state.data_dir.display());

            // 兜底大模型值守：无外部 AI 接入时自动消费生成队列
            llm::spawn_fallback(std::sync::Arc::clone(&state));

            // 启动后静默检查一次更新：发现新版本由前端轮询提示（--mcp 模式不会走到这里）
            updater::spawn_startup_check(std::sync::Arc::clone(&state));

            // 使用统计探针：start 上报 + 60 秒心跳；退出上报挂在托盘「退出」（--mcp 模式不上报）
            stats::init(&state.data_dir);

            // 常驻进程不能只靠重启清 pending：外部 AI 中途掉线时，
            // 定时把「没人能写回且已超时」的流光标记收掉（见 store::clear_stale_pending）；
            // 同时巡查生成锁：持锁但长期无进度 = 请求悬挂/线程已死，强制释放
            {
                let janitor = std::sync::Arc::clone(&state);
                std::thread::spawn(move || loop {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    store::clear_stale_pending(&janitor, false);
                    brainstorm::generation_watchdog();
                });
            }

            tray::create(app.handle())?;

            // 兜底：万一页面加载事件没触发，也不能永远不显示
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(2500));
                if let Some(w) = handle.get_webview_window("main") {
                    let _ = w.show();
                }
            });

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

/// WebView2 兼容模式判定（必须在 tauri::Builder 创建窗口之前跑）：
/// 上一次启动没把页面画出来，就说明这台机器的 GPU 子进程起不来，改用 --in-process-gpu。
fn prepare_webview_compat() {
    let dir = dirs_data_dir();
    let _ = std::fs::create_dir_all(&dir);
    store::prepare_webview_compat(&dir);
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
