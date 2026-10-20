// 自动更新：检查 → 提示 → 下载 → 静默安装并自动重启。
//
// 服务端零配置：把安装包（StellateMind-vX.Y.Z.exe）直接上传到
// https://dudua.synology.me:8443/download/StellateMind/ 目录即可，
// .index.php 负责生成目录列表，客户端解析 HTML 里版本号最高的安装包。
//
// 交互模式（与 SpriteSheetTool 一致）：启动后后台静默检查一次，发现新版本
// 时通知前端弹「立即更新 / 稍后再说」，用户点了才下载安装；手动检查的
// 结果（失败 / 无安装包）会明确报错，不静默吞掉。
//
// **单 worker 约束**：tiny_http 只有一个 worker 线程，检查/下载绝不能在
// HTTP 路由里同步执行（会卡死看板全部轮询）——这里所有耗时操作都在
// 后台线程，路由只读写 state.update 状态并通过 /api/update/status 暴露。
//
// **证书**：reqwest + rustls 默认严格校验证书（CN=dudua.synology.me），
// 不做任何回落——证书失效时检查更新会明确报错，绝不静默降级。
//
// **静默安装**：安装包用 Inno Setup 6 打包（与 SpriteSheetTool 同款），静默参数：
// /SILENT（不询问、显示进度）+ /SUPPRESSMSGBOXES + /NORESTART + /CLOSEAPPLICATIONS
// （用 Windows Restart Manager 关闭运行中的旧实例）；安装器的 [Run] 段未加
// skipifsilent，静默安装完成后会自动以原用户身份拉起新版本——无需本程序做任何事。
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::store::AppState;

const UPDATE_PAGE_URL: &str =
    "https://dudua.synology.me:8443/download/StellateMind/.index.php";
const CHECK_TIMEOUT: Duration = Duration::from_secs(8);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const USER_AGENT: &str = "StellateMind-Updater/1.0";

/// 安装包文件名约定：StellateMind-v1.2.3.exe（下划线连字符均容忍）
const INSTALLER_PATTERN: &str = r"StellateMind[-_]v?(\d+(?:\.\d+)*)\.exe";

/// 只允许从这台更新源下载安装包（主机 + 端口 + 协议全部锁定）
const UPDATE_HOST: &str = "dudua.synology.me";
const UPDATE_PORT: u16 = 8443;

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

fn installer_regex() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(INSTALLER_PATTERN).expect("安装包文件名正则"))
}

fn parse_version(text: &str) -> Vec<u64> {
    let mut parts = Vec::new();
    for seg in text.trim().split('.') {
        let digits: String = seg.chars().filter(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            break;
        }
        parts.push(digits.parse::<u64>().unwrap_or(0));
    }
    parts
}

fn version_gt(a: &str, b: &str) -> bool {
    parse_version(a) > parse_version(b)
}

fn http_client(timeout: Duration) -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(timeout)
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| format!("HTTP 客户端构建失败: {e}"))
}

// ---------------------------------------------------------------------------
// 状态机：phase ∈ idle | checking | downloading | restarting | error
//   available: true 表示已发现新版本，等待用户确认
//   lastResult: 最近一次检查的原始结果（update/latest/no_installer）
// ---------------------------------------------------------------------------

fn log_event(state: &AppState, event_type: &str, message: &str) {
    let _ = crate::store::append_jsonl(
        &state.event_path(),
        &json!({
            "ts": crate::store::now_iso(),
            "source": "updater",
            "type": event_type,
            "message": message
        }),
    );
}

/// GET /api/update/status 的数据源：当前状态 + 本机版本
pub fn status(state: &AppState) -> Value {
    let st = state.update.lock().unwrap().clone();
    let mut out = st;
    out["currentVersion"] = json!(current_version());
    out
}

/// 启动自动检查（GUI 启动后调用；--mcp 模式不会走到这里）。
/// 无更新 / 失败都静默，发现新版本时置 available=true 供前端轮询提示。
pub fn spawn_startup_check(state: Arc<AppState>) {
    std::thread::spawn(move || {
        // 延迟 2.5 秒，让窗口先起来（对齐 SpriteSheetTool 的做法）
        std::thread::sleep(Duration::from_millis(2500));
        run_check(&state, true);
    });
}

/// 手动检查（前端「检查更新」按钮 / POST /api/update/check）。
/// 手动检查的所有结果都会写进 lastResult，前端据此明确提示。
pub fn spawn_manual_check(state: Arc<AppState>) -> bool {
    {
        let mut st = state.update.lock().unwrap();
        let phase = st["phase"].as_str().unwrap_or("idle");
        if phase == "checking" || phase == "downloading" || phase == "restarting" {
            return false; // 已有任务在跑
        }
        st["checking"] = json!(true);
        st["phase"] = json!("checking");
    }
    std::thread::spawn(move || run_check(&state, false));
    true
}

fn run_check(state: &AppState, silent: bool) {
    let result = check();
    {
        let mut st = state.update.lock().unwrap();
        st["checking"] = json!(false);
        match &result {
            Ok(v) => {
                st["lastResult"] = json!(v);
                st["phase"] = json!("idle");
                if v.get("status").and_then(|s| s.as_str()) == Some("update") {
                    st["available"] = json!(true);
                    st["version"] = v.get("version").cloned().unwrap_or(json!(null));
                    st["url"] = v.get("url").cloned().unwrap_or(json!(null));
                } else {
                    st["available"] = json!(false);
                }
            }
            Err(e) => {
                st["phase"] = json!("idle");
                st["available"] = json!(false);
                st["lastResult"] = json!({ "status": "error", "reason": e });
                if silent {
                    log_event(state, "error", &format!("自动检查更新失败: {e}"));
                }
            }
        }
    }
}

/// 检查更新目录，返回 update/latest/no_installer 三种状态之一
fn check() -> Result<Value, String> {
    let client = http_client(CHECK_TIMEOUT)?;
    let resp = client
        .get(UPDATE_PAGE_URL)
        .send()
        .map_err(|e| format!("请求更新目录失败: {e}"))?
        .error_for_status()
        .map_err(|e| format!("更新目录响应异常: {e}"))?;
    let final_url = resp.url().clone();
    let html = resp.text().map_err(|e| format!("读取目录列表失败: {e}"))?;

    // 从目录 HTML 中找出版本号最高的安装包（相对链接按最终地址解析）
    let mut best: Option<(Vec<u64>, String, String)> = None;
    for cap in installer_regex().captures_iter(&html) {
        let whole = cap.get(0).unwrap().as_str();
        let ver_str = cap.get(1).unwrap().as_str();
        let ver = parse_version(ver_str);
        let url = final_url
            .join(whole)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| {
                format!("{}/{}", UPDATE_PAGE_URL.trim_end_matches(".index.php"), whole)
            });
        if best.as_ref().map(|(b, _, _)| ver > *b).unwrap_or(true) {
            best = Some((ver, ver_str.to_string(), url));
        }
    }
    let Some((_, ver_str, url)) = best else {
        return Ok(json!({
            "status": "no_installer",
            "pageUrl": UPDATE_PAGE_URL
        }));
    };
    if version_gt(&ver_str, current_version()) {
        Ok(json!({ "status": "update", "version": ver_str, "url": url }))
    } else {
        Ok(json!({ "status": "latest", "version": ver_str }))
    }
}

/// 确认更新：后台下载安装包 → 静默安装 → 退出本进程（安装器装完拉起新版本）。
/// 返回 false 表示已有任务在跑或 URL 不合法（调用方返回 4xx）。
pub fn spawn_apply(state: Arc<AppState>, url: &str) -> Result<(), String> {
    // 安全校验：只允许从更新源主机下载，防止把任意 URL 喂给安装器
    let parsed = reqwest::Url::parse(url).map_err(|_| "URL 无效".to_string())?;
    let allowed = parsed.host_str() == Some(UPDATE_HOST)
        && parsed.port_or_known_default() == Some(UPDATE_PORT)
        && parsed.scheme() == "https";
    if !allowed {
        return Err(format!("拒绝从非更新源下载: {url}"));
    }
    {
        let mut st = state.update.lock().unwrap();
        st["phase"] = json!("downloading");
        st["message"] = json!("");
    }
    let url = url.to_string();
    std::thread::spawn(move || match download(&url) {
        Ok(installer) => {
            {
                let mut st = state.update.lock().unwrap();
                st["phase"] = json!("restarting");
            }
            log_event(&state, "update", &format!("开始安装更新: {}", installer.display()));
            install_and_exit(&installer, &state.event_path());
        }
        Err(e) => {
            let mut st = state.update.lock().unwrap();
            st["phase"] = json!("error");
            st["message"] = json!(e);
            log_event(&state, "error", &format!("下载更新失败: {e}"));
        }
    });
    Ok(())
}

/// 下载安装包到系统临时目录
fn download(url: &str) -> Result<PathBuf, String> {
    let client = http_client(DOWNLOAD_TIMEOUT)?;
    let mut resp = client
        .get(url)
        .send()
        .map_err(|e| format!("下载失败: {e}"))?
        .error_for_status()
        .map_err(|e| format!("下载响应异常: {e}"))?;
    let fname = url
        .rsplit('/')
        .next()
        .unwrap_or("StellateMind-update.exe")
        .to_string();
    let target = std::env::temp_dir().join(&fname);
    let mut file =
        std::fs::File::create(&target).map_err(|e| format!("创建临时文件失败: {e}"))?;
    std::io::copy(&mut resp, &mut file).map_err(|e| format!("写入临时文件失败: {e}"))?;
    drop(file);
    let size = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
    if size < 1024 * 1024 {
        let _ = std::fs::remove_file(&target);
        return Err(format!("下载的文件过小（{size} 字节），已放弃安装"));
    }
    Ok(target)
}

/// 静默安装并退出当前应用（安装器 [Run] 段装完会自动拉起新版本）。
///
/// 顺序：spawn 安装器（Inno /SILENT 静默 + /CLOSEAPPLICATIONS 关旧实例）
/// → 延迟 800ms 退出本进程。退出前留出时间让 HTTP 响应发出；若安装器
/// 启动失败则记录事件、不退出，用户可以继续使用旧版本。
fn install_and_exit(installer_path: &PathBuf, event_path: &std::path::Path) {
    let spawn_result = std::process::Command::new(installer_path)
        .args(["/SILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/CLOSEAPPLICATIONS"])
        .spawn();
    if let Err(e) = spawn_result {
        let _ = crate::store::append_jsonl(
            event_path,
            &json!({
                "ts": crate::store::now_iso(),
                "source": "updater",
                "type": "error",
                "message": format!("启动安装器失败: {e}")
            }),
        );
        return;
    }
    std::thread::sleep(Duration::from_millis(800));
    std::process::exit(0);
}
