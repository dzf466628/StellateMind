// StellateMind 数据层：图 / 队列 / 心跳 / 主题的读写与校验。
// 从 serve.js + process-queue.js 移植，语义保持一致：
//   原子写（tmp + rename）、label≤40 / detail≤120 截断、单根校验、
//   new-topic 覆盖保护、requestId 幂等出队、pending 清除。
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::io::Write as IoWrite;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_LABEL_CHARS: usize = 40;
pub const MAX_DETAIL_CHARS: usize = 120;
const HEARTBEAT_FRESH_MS: u128 = 20_000;
const BUSY_HOLD_MS: u128 = 120_000;
/// 事件日志上限：超过就只留最近 2000 行。
/// 前端每 2 秒读一次 /api/graph，而它会顺带统计事件行数——日志不封顶，
/// 这个统计就会随着使用时间越来越慢。
const EVENT_MAX_BYTES: u64 = 1_048_576;
const EVENT_KEEP_LINES: usize = 2_000;

/// 进程内所有 jsonl 追加串行化：请求改成多线程处理后，
/// 两个 append 同时写同一文件会交错出半行坏数据。
static APPEND_LOCK: Mutex<()> = Mutex::new(());

/// 内置生成（/api/generate、/api/chat）进行中标志：
/// 兜底值守看到它置位时让路，避免与同步生成并发写同一主题文件
pub static GENERATING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 在图中找节点（返回克隆，避免借用纠缠）
pub fn find_node<'a>(graph: &'a Value, id: &str) -> Option<&'a Value> {
    graph
        .get("nodes")?
        .as_array()?
        .iter()
        .find(|n| n.get("id").and_then(|x| x.as_str()) == Some(id))
}

pub struct AppState {
    pub data_dir: PathBuf,
    current: Mutex<String>,
    /// queue/consume 写回互斥：tiny_http 多 worker 下保证写回串行
    pub write_lock: Mutex<()>,
    /// 自动更新状态机（updater.rs 维护，/api/update/status 暴露给前端）
    pub update: Mutex<Value>,
}

impl AppState {
    pub fn new(data_dir: PathBuf) -> Self {
        // current.txt 可能被旧版本或手工改坏（含 .. 或路径分隔符），读入时就清洗
        let current = fs::read_to_string(data_dir.join("current.txt"))
            .map(|s| safe_topic_name(&s))
            .unwrap_or_default();
        AppState {
            data_dir,
            current: Mutex::new(current),
            write_lock: Mutex::new(()),
            update: Mutex::new(json!({
                "phase": "idle", "checking": false, "available": false,
                "version": null, "url": null, "lastResult": null, "message": ""
            })),
        }
    }

    pub fn topics_dir(&self) -> PathBuf {
        self.data_dir.join("topics")
    }
    pub fn current_topic(&self) -> String {
        self.current.lock().unwrap().clone()
    }
    pub fn set_current(&self, topic: &str) {
        let safe = safe_topic_name(topic);
        *self.current.lock().unwrap() = safe.clone();
        let _ = fs::write(self.data_dir.join("current.txt"), safe);
    }
    /// 目标图文件：有主题名 → topics/<主题>.json；无 → 旧版单主题 graph.json
    /// 这里再清洗一次是兜底：调用方即使漏了，也不会写出 topics 目录。
    pub fn graph_path_for(&self, topic: Option<&str>) -> PathBuf {
        match topic.map(safe_topic_name) {
            Some(t) if !t.is_empty() => self.topics_dir().join(format!("{t}.json")),
            _ => self.data_dir.join("graph.json"),
        }
    }
    pub fn current_graph_path(&self) -> PathBuf {
        let cur = self.current_topic();
        self.graph_path_for(if cur.is_empty() { None } else { Some(&cur) })
    }
    pub fn queue_path(&self) -> PathBuf {
        self.data_dir.join("pending.jsonl")
    }
    pub fn event_path(&self) -> PathBuf {
        self.data_dir.join("interactions.jsonl")
    }
    pub fn heartbeat_path(&self) -> PathBuf {
        self.data_dir.join("agent.heartbeat")
    }
    /// 内置模型（兜底值守）专用心跳文件。
    /// 外部 AI（MCP / HTTP 客户端）与内置模型各写各的文件，
    /// 否则两个进程每 3 秒互相覆盖，状态灯会在绿/黄之间闪。
    pub fn heartbeat_builtin_path(&self) -> PathBuf {
        self.data_dir.join("agent.heartbeat.builtin")
    }
    /// 外部 AI 的会话标记：open=连接中 / closed=已主动断开。
    /// 有了它，断开时能立刻转黄，不用干等心跳超时。
    pub fn session_path(&self) -> PathBuf {
        self.data_dir.join("agent.session")
    }
    #[allow(dead_code)]
    pub fn lock_path(&self) -> PathBuf {
        self.data_dir.join("agent.lock")
    }
    /// 回收站目录（删除的主题 / 子树存档）
    pub fn trash_dir(&self) -> PathBuf {
        self.data_dir.join("trash")
    }
}

pub fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

pub fn now_iso() -> String {
    chrono_now_iso()
}

// 用 std 手写 UTC ISO 字符串，避免引入 chrono：
// 天数算法（Howard Hinnant civil_from_days）
fn chrono_now_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.000Z")
}

pub fn clean_text(v: Value, max_chars: usize) -> String {
    let s = match v {
        Value::String(s) => s,
        Value::Null => String::new(),
        other => other.to_string(),
    };
    s.trim().chars().take(max_chars).collect()
}

pub fn read_json_file(path: &Path) -> Option<(u128, Value)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis();
    let text = fs::read_to_string(path).ok()?;
    let val = serde_json::from_str(&text).ok()?;
    Some((mtime, val))
}

/// 原子写：先写同目录临时文件，再 rename 覆盖（Windows 上 std::fs::rename 可替换已存在文件）
pub fn write_text_atomic(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    // tmp 名必须每次唯一：同进程多个线程（兜底/消费/生成）并发写同一路径时，
    // 只用 pid 会造成两个线程抢占同一个 tmp，rename 出去的可能是半截 JSON。
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        seq
    ));
    {
        let mut f = fs::File::create(&tmp).map_err(|e| e.to_string())?;
        f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().ok();
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

pub fn write_json_atomic(path: &Path, value: &Value) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    text.push('\n');
    write_text_atomic(path, &text)
}

pub fn read_jsonl(path: &Path, limit: Option<usize>) -> Vec<Value> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let mut items: Vec<Value> = text
        .split('\n')
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    if let Some(n) = limit {
        if items.len() > n {
            items = items.split_off(items.len() - n);
        }
    }
    items
}

pub fn count_jsonl(path: &Path) -> usize {
    fs::read_to_string(path)
        .map(|t| t.split('\n').filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0)
}

fn append_jsonl_locked(path: &Path, item: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    use std::fs::OpenOptions;
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    let mut line = serde_json::to_string(item).map_err(|e| e.to_string())?;
    line.push('\n');
    f.write_all(line.as_bytes()).map_err(|e| e.to_string())
}

pub fn append_jsonl(path: &Path, item: &Value) -> Result<(), String> {
    let _guard = APPEND_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    append_jsonl_locked(path, item)
}

/// 追加一条事件，并在文件超过阈值时只保留最近若干行。
/// 事件只用于排查，不需要永久保留；不封顶会让 /api/graph 的行数统计越来越慢。
pub fn append_event(state: &AppState, item: &Value) -> Result<(), String> {
    let path = state.event_path();
    let _guard = APPEND_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    append_jsonl_locked(&path, item)?;
    let too_big = fs::metadata(&path).map(|m| m.len() > EVENT_MAX_BYTES).unwrap_or(false);
    if too_big {
        if let Ok(text) = fs::read_to_string(&path) {
            let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
            if lines.len() > EVENT_KEEP_LINES {
                let mut tail = lines[lines.len() - EVENT_KEEP_LINES..].join("\n");
                tail.push('\n');
                let _ = write_text_atomic(&path, &tail);
            }
        }
    }
    Ok(())
}

pub fn empty_graph(topic: &str) -> Value {
    let now = now_iso();
    json!({
        "topic": topic,
        "diverge": "balanced",
        "divergeLevel": 50,
        "createdAt": now,
        "updatedAt": now,
        "nodes": []
    })
}

// ---------- 心跳 / 状态 ----------

/// 内置模型自己打的 heartbeat（其余 source 一律视为外部活动）
fn is_builtin_source(source: &str) -> bool {
    source == "fallback-llm"
}

pub fn write_heartbeat(state: &AppState, busy: bool, source: &str) {
    let rec = json!({
        "ts": now_ms() as u64,
        "iso": now_iso(),
        "busy": busy,
        "source": source
    });
    // 分流写：内置模型写 .builtin，外部写入主心跳
    let path = if is_builtin_source(source) {
        state.heartbeat_builtin_path()
    } else {
        state.heartbeat_path()
    };
    let _ = write_text_atomic(&path, &rec.to_string());
}

/// 按 requestId 移除一条队列项（外部 AI 处理完 chat/evaluate 这类
/// 不走 queue_consume 的请求时用）。返回是否真的删掉了。
pub fn queue_remove(state: &AppState, request_id: &str) -> bool {
    let path = state.queue_path();
    let text = fs::read_to_string(&path).unwrap_or_default();
    let mut kept: Vec<String> = Vec::new();
    let mut removed = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let id = serde_json::from_str::<Value>(line)
            .ok()
            .and_then(|v| v.get("id").and_then(|x| x.as_str()).map(String::from))
            .unwrap_or_default();
        if id == request_id {
            removed = true;
            continue;
        }
        kept.push(line.to_string());
    }
    if removed {
        let mut out = kept.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        let _ = write_text_atomic(&path, &out);
    }
    removed
}

/// 队列项是否被用户按了「停止」。
fn item_stopped(v: &Value) -> bool {
    v.get("state").and_then(|s| s.as_str()) == Some("stopped")
}

/// 把队列里所有「等待中」的任务标记为已停止（切换生成引擎时调用）。
///
/// 语义：换引擎 = 换人干活，队列里还没人认领的活先停住，由用户在待办面板决定
/// 「继续执行」还是删掉。已停止的项保持原样；解析不了的行原样保留——一次标记
/// 绝不能把用户的队列写坏。
pub fn queue_stop_all(state: &AppState) -> usize {
    let _guard = state.write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let path = state.queue_path();
    let text = fs::read_to_string(&path).unwrap_or_default();
    let mut out: Vec<String> = Vec::new();
    let mut stopped = 0usize;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(mut v) => {
                if !item_stopped(&v) {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("state".into(), json!("stopped"));
                        obj.insert("stoppedAt".into(), json!(now_iso()));
                    }
                    stopped += 1;
                }
                out.push(v.to_string());
            }
            Err(_) => out.push(line.to_string()),
        }
    }
    if stopped > 0 {
        write_lines_atomic(&path, out);
    }
    stopped
}

/// 单条停止 / 恢复。返回是否找到了该条（找不到说明已被删或已出队）。
pub fn queue_set_stopped(state: &AppState, request_id: &str, stopped: bool) -> bool {
    let _guard = state.write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let path = state.queue_path();
    let text = fs::read_to_string(&path).unwrap_or_default();
    let mut out: Vec<String> = Vec::new();
    let mut found = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(mut v) => {
                let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("");
                if id == request_id {
                    found = true;
                    if let Some(obj) = v.as_object_mut() {
                        if stopped {
                            obj.insert("state".into(), json!("stopped"));
                            obj.insert("stoppedAt".into(), json!(now_iso()));
                        } else {
                            // 恢复成「等待中」= 把标记整个删掉，别留一个 stopped=false 引歧义
                            obj.remove("state");
                            obj.remove("stoppedAt");
                        }
                    }
                }
                out.push(v.to_string());
            }
            Err(_) => out.push(line.to_string()),
        }
    }
    if found {
        write_lines_atomic(&path, out);
    }
    found
}

fn write_lines_atomic(path: &Path, lines: Vec<String>) {
    let mut text = lines.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    let _ = write_text_atomic(path, &text);
}

/// 队列内排序：把某条任务在「未开始的任务」里上移 / 下移一位。
///
/// running（正在执行）的影子不参与移动——它已经在跑了，位置没有意义；
/// 遇到解析不了的坏行直接拒绝重排，宁可不动也不把用户的队列写坏。
pub fn queue_move(state: &AppState, request_id: &str, dir: &str) -> bool {
    let _guard = state.write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let path = state.queue_path();
    let text = fs::read_to_string(&path).unwrap_or_default();
    let non_empty = text.lines().filter(|l| !l.trim().is_empty()).count();
    let mut items: Vec<Value> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect();
    if items.len() != non_empty {
        return false;
    }
    let movable: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, v)| {
            let s = v.get("state").and_then(|x| x.as_str()).unwrap_or("");
            s != "running"
        })
        .map(|(i, _)| i)
        .collect();
    let pos = match movable.iter().position(|&i| {
        items[i].get("id").and_then(|x| x.as_str()) == Some(request_id)
    }) {
        Some(p) => p,
        None => return false,
    };
    let target = match dir {
        "up" if pos > 0 => movable[pos - 1],
        "down" if pos + 1 < movable.len() => movable[pos + 1],
        _ => return false,
    };
    items.swap(movable[pos], target);
    let lines: Vec<String> = items.iter().map(|v| v.to_string()).collect();
    write_lines_atomic(&path, lines);
    true
}

/// 对话回执：外部 AI 处理完 chat 请求后写这里，前端轮询取回复。
pub fn chat_result_path(state: &AppState) -> PathBuf {
    state.data_dir.join("chat-results.json")
}

/// 写入一条对话回执，并顺手清掉一小时前的旧记录（文件不至于无限膨胀）
pub fn chat_result_put(state: &AppState, request_id: &str, reply: &str, changes: u64) {
    let path = chat_result_path(state);
    let mut map: Map<String, Value> = fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let now = now_ms() as u64;
    map.retain(|_, v| {
        v.get("ts")
            .and_then(|x| x.as_u64())
            .map(|t| now.saturating_sub(t) < 3_600_000)
            .unwrap_or(false)
    });
    map.insert(
        request_id.to_string(),
        json!({ "reply": reply, "changes": changes, "ts": now }),
    );
    let _ = write_text_atomic(&path, &Value::Object(map).to_string());
}

pub fn chat_result_get(state: &AppState, request_id: &str) -> Option<Value> {
    let text = fs::read_to_string(chat_result_path(state)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.get(request_id).cloned()
}

/// 读心跳。外部进程正 rename 覆盖的瞬间可能拿到空/半截内容，
/// 这里重试几次，避免一次读失败就把状态灯打成「不可用」。
fn read_heartbeat_file(path: &Path) -> (u128, bool, String) {
    const RETRY: usize = 6;
    for attempt in 0..RETRY {
        if let Ok(t) = fs::read_to_string(path) {
            if let Ok(v) = serde_json::from_str::<Value>(&t) {
                return (
                    v.get("ts").and_then(|x| x.as_u64()).unwrap_or(0) as u128,
                    v.get("busy").and_then(|x| x.as_bool()).unwrap_or(false),
                    v.get("source")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                );
            }
        }
        if attempt + 1 < RETRY {
            std::thread::sleep(std::time::Duration::from_millis(6));
        }
    }
    (0, false, String::new())
}

/// 只有这两种 source 代表「外部 AI 接上了看板」。
/// evaluate / regen 等是本地线程自己写的，不能当作外部在场的证据，
/// 否则内置模型跑完一次任务就会把自己判成「有外部值守」而停摆。
/// 注意：queue_consume 现在按调用方传入 source（外部=http，内置=fallback-llm），
/// 不再固定写一个非白名单来源——那会让外部写回期间被误判为「没人值守」。
const GUARD_SOURCES: [&str; 2] = ["mcp", "http"];

/// 外部在场的宽限期。客户端可能每次调用都新起一个进程（MCP 常见行为），
/// 进程退出到下次启动之间没有心跳；窗口太短就会黄绿乱跳，太长则停了还显示在线。
/// 30 秒：足以跨过"逐次启动"的空档，又不会让人等太久才看到离线。
const EXTERNAL_GRACE_MS: u128 = 30_000;

/// 短命会话不算「断开」：只有活过这个时长的会话正常退出，才立刻判离线。
/// 否则每调一次就退一次，灯会跟着闪。
const SESSION_MIN_LIVED_MS: u128 = 30_000;

// ---------- 「在不在轮询」的独立判定 ----------
//
// 心跳只能证明「它调过某个接口」，证明不了「它还在取任务」。
// 最常见的失败就是：外部 AI 接了命令，GET /api/health 一次、GET /api/queue 一次，
// 看到队列是空的就回一句「我准备好了」收工——心跳因此新鲜 30 秒，灯是绿的，
// 可用户点按钮进的队列没人取。光靠提示词管不住这种行为（换哪个 AI 都可能这样），
// 所以这里单独记两件事：
//   · 最后一次 GET /api/queue 的时刻（真正的轮询动作）
//   · 最后一次写回的时刻（consume / done / chat reply，说明它正在处理某一条）
// 两者都凉了、队列里又压着东西，就是「连上了但没在取任务」，界面直接亮警告。
static LAST_POLL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LAST_TAKE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static POLL_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// 队列「从空变非空」的时刻，用来算队首等了多久
static QUEUE_SINCE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 多久没拉队列就算「没在轮询」。命令里要求 2~3 秒一次，12 秒 = 连丢四五个周期。
const POLL_FRESH_MS: u128 = 12_000;
/// 写回动作之后的一段「别催我」时间：AI 常常取走一条后闷头生成几十秒，
/// 这段时间不拉队列是正常的，不能报「没在轮询」。
const TAKE_HOLD_MS: u128 = 90_000;
/// 队列压着任务、又没人取的持续时间达到这个量，界面才亮警告（避免抖动误报）
const STALL_MS: u128 = 12_000;

/// 外部 AI 每 GET 一次 /api/queue 就打一次点
pub fn note_poll() {
    LAST_POLL_MS.store(now_ms() as u64, std::sync::atomic::Ordering::Relaxed);
    POLL_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// 外部 AI 有写回动作（consume / done / chat reply）→ 它正在处理某一条
pub fn note_take() {
    LAST_TAKE_MS.store(now_ms() as u64, std::sync::atomic::Ordering::Relaxed);
}

/// 轮询判定结果
struct PollVerdict {
    polling: bool,
    stalled: bool,
    queue_wait: u128,
}

/// 纯函数，便于单测：给几个时间戳就能算出「在不在轮询」「要不要报警」。
fn poll_verdict(
    now: u128,
    poll_ts: u128,
    take_ts: u128,
    queue_len: usize,
    queue_since: u128,
    ext_present: bool,
    busy_held: bool,
) -> PollVerdict {
    let age = |ts: u128| if ts > 0 { now.saturating_sub(ts) } else { u128::MAX };
    let poll_age = age(poll_ts);
    let take_age = age(take_ts);
    // 轮询中 = 最近真的拉过队列；或者刚取走一条正在闷头生成（这段时间不拉队列是正常的）；
    // 或者它自己声明了 busy。
    let polling = poll_age < POLL_FRESH_MS
        || (take_ts > 0 && take_age < TAKE_HOLD_MS)
        || busy_held;
    let queue_wait = if queue_len > 0 && queue_since > 0 {
        now.saturating_sub(queue_since)
    } else {
        0
    };
    // 「连上了但没在取任务」：外部在场 + 队列压着活 + 没人取，且已经持续够久。
    // 这是最坑的状态——灯是绿的，看起来一切正常，实际点什么都没反应。
    let stalled = ext_present && queue_len > 0 && !polling && queue_wait >= STALL_MS;
    PollVerdict { polling, stalled, queue_wait }
}

/// 外部 AI 是否在场（= 灯该不该绿 + 内置模型该不该让路）。
pub fn external_present(state: &AppState) -> bool {
    let (last, busy, src) = read_heartbeat_file(&state.heartbeat_path());
    if last == 0 {
        return false;
    }
    let age = now_ms().saturating_sub(last);
    // 主动声明「我在生成」(busy:true) 的外部心跳，宽限期拉长到 BUSY_HOLD_MS。
    // 外部 AI 生成一条常常要几十秒，这期间它不会去轮询 /api/queue，心跳自然断档；
    // 只按 30 秒算的话，宽限期一过兜底就会把队列里的下一条抢走——
    // 违背「有外部模型就优先用外部模型」。busy 是它自己声明的，认它。
    let grace = if busy { BUSY_HOLD_MS } else { EXTERNAL_GRACE_MS };
    if age >= grace || !GUARD_SOURCES.contains(&src.as_str()) {
        return false;
    }
    // 只有「长会话正常退出」才立刻判离线；短命进程的退出标记忽略
    if let Some((open, ts, lived)) = read_session(state) {
        if !open && lived >= SESSION_MIN_LIVED_MS && ts >= last {
            return false;
        }
    }
    true
}

fn read_session(state: &AppState) -> Option<(bool, u128, u128)> {
    let text = fs::read_to_string(state.session_path()).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    Some((
        v.get("open")?.as_bool()?,
        v.get("ts")?.as_u64()? as u128,
        v.get("livedMs").and_then(|x| x.as_u64()).unwrap_or(0) as u128,
    ))
}

/// 外部 AI 会话开关。MCP 连上写 open=true，退出写 open=false（带存活时长）。
pub fn write_session(state: &AppState, open: bool, source: &str, lived_ms: u128) {
    let rec = json!({
        "open": open,
        "ts": now_ms() as u64,
        "livedMs": lived_ms as u64,
        "iso": now_iso(),
        "source": source
    });
    let _ = write_text_atomic(&state.session_path(), &rec.to_string());
}

/// busy 心跳的 RAII 守卫：无论正常返回还是线程 panic，Drop 都会把 busy 复位。
/// 原实现是手写成对调用，panic 时「生成中」会残留到 120 秒保鲜期结束。
pub struct BusyGuard<'a> {
    state: &'a AppState,
    source: &'static str,
}

impl<'a> BusyGuard<'a> {
    pub fn new(state: &'a AppState, source: &'static str) -> Self {
        write_heartbeat(state, true, source);
        BusyGuard { state, source }
    }
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        write_heartbeat(self.state, false, self.source);
    }
}

/// 当前是否有生成占用（同步生成 / 兜底线程）。看板「待办任务」据此标注「处理中」。
pub fn busy_now(state: &AppState) -> bool {
    let now = now_ms();
    let (t1, b1, _) = read_heartbeat_file(&state.heartbeat_path());
    let (t2, b2, _) = read_heartbeat_file(&state.heartbeat_builtin_path());
    (b1 && t1 > 0 && now.saturating_sub(t1) < BUSY_HOLD_MS)
        || (b2 && t2 > 0 && now.saturating_sub(t2) < BUSY_HOLD_MS)
        || GENERATING.load(std::sync::atomic::Ordering::Relaxed)
}

/// 本机（内置 / 自定义引擎）是否在忙，**不含外部 AI 的 busy**。
///
/// 内置 / 自定义模式下决定「新请求要不要转入队列」用它：busy_now 会把外部 AI
/// 的 busy 心跳也算进来，而外部生成一忙就是几十秒——用户切回内置后点的第一个
/// 生成会被误判成忙、错误地进了队列。这里只认本机来源的 busy
/// （fallback-llm / evaluate / chat 写的心跳 + 同步生成的 GENERATING 标志）。
pub fn local_busy_now(state: &AppState) -> bool {
    if GENERATING.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    let now = now_ms();
    for path in [state.heartbeat_path(), state.heartbeat_builtin_path()] {
        let (ts, busy, src) = read_heartbeat_file(&path);
        if busy
            && ts > 0
            && now.saturating_sub(ts) < BUSY_HOLD_MS
            && !GUARD_SOURCES.contains(&src.as_str())
        {
            return true;
        }
    }
    false
}

pub fn agent_status(state: &AppState, port: u16) -> Value {
    let now = now_ms();

    let (ext_last, ext_busy, ext_src) = read_heartbeat_file(&state.heartbeat_path());
    let (bi_last, bi_busy, bi_src) = read_heartbeat_file(&state.heartbeat_builtin_path());

    let age_of = |ts: u128| -> u128 {
        if ts > 0 {
            now.saturating_sub(ts)
        } else {
            u128::MAX
        }
    };
    let ext_age = age_of(ext_last);
    let bi_age = age_of(bi_last);

    // 只有用户手动选了「外部 AI」，外部心跳才参与状态判定；
    // 选了内置/自定义时，外部残留心跳不能让状态灯显示「在线/没在取任务」。
    let ext_present =
        crate::llm::engine_mode(&state.data_dir) == "external" && external_present(state);
    let ext_busy_held = ext_busy && ext_last > 0 && ext_age < BUSY_HOLD_MS && ext_present;
    // 外部在场时不看内置模型的 busy：内置让路后心跳会停，残留的 busy=true
    // 会让灯在 120 秒里一直显示「生成中」（黄），和外部在线打架。
    let bi_busy_held = bi_busy && bi_last > 0 && bi_age < BUSY_HOLD_MS && !ext_present;
    let bi_ready = bi_last > 0 && bi_age < HEARTBEAT_FRESH_MS;

    // 谁在忙就报谁忙；两边都忙时优先报内置模型（它说的「生成中」更具体）。
    // 都不忙时：外部在场 → online；否则内置就绪 → offline+fallback（前端黄）；都过期 → red
    let (status, last, hb_source) = if bi_busy_held && !ext_busy_held {
        ("busy", bi_last, bi_src)
    } else if ext_busy_held {
        ("busy", ext_last, ext_src)
    } else if ext_present {
        ("online", ext_last, ext_src)
    } else if bi_ready {
        ("offline", bi_last, bi_src)
    } else if ext_last >= bi_last {
        ("offline", ext_last, ext_src)
    } else {
        ("offline", bi_last, bi_src)
    };
    let hb_age = age_of(last);

    let queue_len = count_jsonl(&state.queue_path());

    // ---- 「在不在轮询」 ----
    use std::sync::atomic::Ordering::Relaxed;
    // 队首等了多久：从「队列由空变非空」开始算
    let q_since = if queue_len == 0 {
        QUEUE_SINCE_MS.store(0, Relaxed);
        0
    } else {
        let cur = QUEUE_SINCE_MS.load(Relaxed);
        if cur == 0 {
            let n = now as u64;
            QUEUE_SINCE_MS.store(n, Relaxed);
            n as u128
        } else {
            cur as u128
        }
    };
    let pv = poll_verdict(
        now,
        LAST_POLL_MS.load(Relaxed) as u128,
        LAST_TAKE_MS.load(Relaxed) as u128,
        queue_len,
        q_since,
        ext_present,
        ext_busy_held,
    );
    let poll_age = age_of(LAST_POLL_MS.load(Relaxed) as u128);

    json!({
        "ok": true,
        "now": now as u64,
        "lastHeartbeat": last as u64,
        "heartbeatAgeMs": if last > 0 { hb_age as u64 } else { 0 },
        "heartbeatSource": hb_source,
        "busy": status == "busy",
        "lock": Value::Null,
        "queueLength": queue_len,
        "status": status,
        // 轮询存活度：polling=false 时前端要显式提示「AI 没在取任务」
        "polling": pv.polling,
        "pollAgeMs": if poll_age == u128::MAX { 0 } else { poll_age as u64 },
        "pollCount": POLL_COUNT.load(Relaxed),
        "queueWaitMs": pv.queue_wait as u64,
        "stalled": pv.stalled,
        "connectCommand": build_connect_command(state, port)
    })
}

fn build_connect_command(state: &AppState, port: u16) -> String {
    let dir = state.data_dir.display().to_string();
    let url = format!("http://127.0.0.1:{port}");
    let text = r#"【StellateMind 看板连接请求】
看板地址：__URL__
形态：桌面版，窗口即看板；界面和 HTTP API 用同一个端口
数据目录：__DIR__

你现在是这个看板的「外部 AI」。看板自己不会生成内容——用户的请求会排进队列，等你处理。你在线期间，看板的内置模型完全停用。

━━ 铁律：这条命令的核心是「值守循环」，不是「查一次」 ━━
  收到这条命令后，第一件事就是进入循环：
      while 用户没说「停」:
          GET __URL__/api/queue          # 每 2~3 秒一次，别更慢
          有 items → 处理队首一条 → 写回 → 立刻回到循环
          没 items → 等 2~3 秒，继续
  · 不许只查一次就回「队列是空的」然后收工——空队列是常态，继续等。
  · 不许等用户催你才动。用户点了界面上的按钮，请求就已经在队列里了。
  · 处理完一条不等于结束，继续取下一条，直到用户明确说「停」。
  · 如果你只能在被唤起时执行（比如在对话里跑）：每次被唤起先取一次队列，
    把积压的都处理完再回话；回话时告诉用户「值守还在继续」。
  · 反复空转也不要停：看板靠你的心跳判断「AI 在线」，停了状态灯就黄了。
  · 看板会盯着这条循环：你停止拉队列十几秒，而队列里又有活，状态灯就会变成
    橙色「AI 没在取任务」——用户一眼就能看出你收工了。所以别停。
  · 你守不住就别硬扛：优先派子智能体/子进程去守（见下面「零」），
    主对话负责跟用户对话，值守交给独立执行体。

零、先决定用什么守（这一步最容易翻车，先看这里）
  多数 AI 宿主是「回合制」：你回完一句话，这一轮就结束了，循环也跟着停。
  这才是「查一次就收工」的真正原因——不是你不听话，是宿主不给你常驻。

  (A) 宿主支持子智能体 / 子进程 / 后台任务 / 常驻线程   ← 首选，主对话立刻空出来
      （subagent / sub-process / background task，各家叫法不同，机制是同一个：
        派一个独立的执行体在后台跑，你的主对话回完话也不影响它）
      派一个专门值守，现成指令直接取：
          GET __URL__/api/watch-prompt
      返回整段可以原样派给它的任务书（含循环命令、写回协议、踩过的坑）。
      不要自己硬扛常驻：你是回合制的，回完这句话这一轮就结束了。

  (B) 宿主只能前台跑命令
      用看板自带的值守脚本，一次调用等 85 秒，别让一轮对话只换来一次检查：
          python "__WATCH__" --wait 85 --tag r1
      打印 JOB {json} = 队首任务；打印 IDLE = 再调一次。
      **每轮把 --tag 换成新的数字**：不少宿主有「重复调用」检测，
      参数完全一样的连续调用会被判成空转而把你打断。

  (C) 只能手动
      每次被唤起先把队列拉空，再回话。

一、开工前核对（只做一次）
  GET __URL__/api/health
  → 确认 current（当前主题）、nodeCount、queueCount

二、轮询细节（配合上面的铁律）
  返回 {"ok":true,"items":[{...}]}，items 里的 id 就是下面要用的 requestId。
  队列项字段：type / id / nodeId / label / topic / requirement / divergeLevel
  （requirement 是用户写的额外要求，有就必须遵守）
  · 一次只处理队首一条，写完再看下一条
  · 轮询期间可以正常跟用户对话，但轮询不能断

三、写内容前先读图（别跳过）
  GET __URL__/api/graph → graph.nodes 是全部节点，parent 为 null 的是根。
  给某节点生成子分支前，先看它已有的子节点标签，别重复已有方向。

四、按队列项的 type 处理

  0) 通用数据约束（写回端会截断，超了排版会坏）
     label：4-12 字最合适，最长 40 字
     detail：一句话 15-40 字，最长 120 字
     label 必填非空；缺 label 的分支会被丢弃
     参考 divergeLevel（0-100）：≤33 务实收敛，34-66 平衡，≥67 大胆跨领域

  1) expand —— 展开某个节点（给 2~4 个分支）
     避开该节点已有子节点与同级兄弟的方向。
     POST __URL__/api/queue/consume
     {"requestId":"<id>","type":"expand","nodeId":"<节点>",
      "branches":[{"label":"新分支","detail":"一句话说明"}]}
     → 返回 added / skipped / remaining。requestId 已被处理过会返回 skip:true，
       这是正常的（说明别人先处理了），不要重试。
     → added:0 = 给的分支全和已有子节点重名。不算失败，也不用重试，往下取。
     → 400 且说明里带「该请求已出队」= 目标节点/主题已被删除。重试结果一样，
       服务端已经把它移出队列了，直接取下一条。

  2) new-topic —— 新建主题 / 整树重做
     POST __URL__/api/queue/consume
     {"requestId":"<id>","type":"new-topic","topic":"<主题名>",
      "branches":[{"label":"一级","detail":"..","children":[{"label":"二级","detail":".."}]}],
      "replace":true}
     · 主题已存在且非空时，不带 replace:true 会被 409 拒绝
     · 正常新建（队列项 mode 为 new）不用加 replace；整块重做才加
     · children 可以一直往下套（最多 12 层）：写 chain（递进链）就必须靠它，
       每层只放一个分支；只给单层 branches 出来的是一层发散

  3) chat —— 用户在看板对话面板里说话
     a. 要改图就先改（新建节点必须带 create:true，否则 404）：
        POST __URL__/api/graph/patch
        {"nodeId":"<节点>","patch":{"create":true,"parent":"<父节点>","label":"...","detail":"..."}}
        （改已有节点：patch 里只给 label / detail 即可，不要带 create）
     b. 然后必须回话，不回用户界面会一直卡在「外部 AI 正在处理」：
        POST __URL__/api/chat/reply
        {"requestId":"<id>","reply":"给用户看的话","changes":改动节点数}

  4) evaluate —— 重新评估（结构必须完整，少字段面板会是空白）
     把结果写到图元信息（/api/meta 对 evaluations 是整个字段覆盖）：
     POST __URL__/api/meta {"evaluations":{
       "v":2,"rev":<当前 contentRev，没有就 0>,"structure":"tree 或 chain",
       "at":"<ISO 时间，必须每次都是新值>",
       "core":"一句话核心",
       "paths":[
         {"kind":"novel","nodes":[真实节点id],"novelty":0-10,"actionability":0-10,
          "coherence":0-10,"reason":"一句话理由"},
         {"kind":"coherent","nodes":[...],"novelty":..,"actionability":..,"coherence":..,"reason":".."},
         {"kind":"actionable","nodes":[...],...},
         {"kind":"leap","nodes":[4~6 个真实 id],"novelty":..,"actionability":..,"coherence":..,
          "reason":"..","links":[{"from":"id","to":"id","why":"为什么这两个有关联","tag":"≤6字"}]}
       ]
     }}
     · kind 四种都要给：novel 最新颖 / coherent 最协调 / actionable 最落地 / leap 最跳跃
     · nodes 只能用 GET /api/graph 里真实存在的 id，不能编
     · "at" 必须是新时间，前端靠它判断「评估已完成」
     写完再出队：POST __URL__/api/queue/done {"requestId":"<id>"}

五、做完必须回复（别静默处理）
  · 每处理完一条队列项，都要跟用户说一句话：加了几个分支、分别叫什么、为什么这么给。
  · 一次处理多条就合并成一条简短汇报；不要把过程里的 JSON、id 原样丢给用户。
  · 出错也要说明：这条为什么没写进去（重名 / 目标已删 / 内容不合法），以及你打算怎么处理。
  · 队列为空时不用反复报告"没有任务"；只在有进展、有异常或用户问起时开口。

六、通用规则
  · 不认识的 type：POST __URL__/api/queue/done {"requestId":"<id>"} 出队，避免堆积
  · 调用这些接口会自动刷新在线心跳，状态灯保持绿色
  · 不要调用 /api/queue/clear（会把用户的待办一起清掉）
  · 不要直接改数据目录里的 topics/*.json，一律走上面的 API
  · 用户说「停」或连接中断，才停止轮询
"#;
    let watch = match watch_script_path() {
        Some(p) => p.display().to_string(),
        // 脚本找不到时别给一条跑不通的命令：退回「直接拉队列」并说明
        None => "(找不到 watch-queue.py，改用 GET __URL__/api/queue 每 2~3 秒拉一次)".to_string(),
    };
    text.replace("__URL__", &url)
        .replace("__DIR__", &dir)
        .replace("__WATCH__", &watch)
}

/// 值守脚本的位置：优先 exe 同级的 scripts/，其次上一级（开发态在 src-tauri/target/release）。
fn watch_script_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let cands = [
        dir.join("scripts").join("watch-queue.py"),
        dir.join("..").join("..").join("..").join("scripts").join("watch-queue.py"),
        dir.join("..").join("scripts").join("watch-queue.py"),
    ];
    cands.into_iter().find(|p| p.exists())
}

/// 「派给子智能体」的完整任务书。
///
/// 为什么要有这个接口：现在多数 AI 宿主都是回合制的，它自己守不住——
/// 回完一句话这一轮就结束了。正确做法是让宿主派一个子智能体去守，
/// 但用户不可能自己写那段任务书。所以由看板生成，界面上一个按钮复制走。
pub fn build_watch_prompt(port: u16) -> String {
    let url = format!("http://127.0.0.1:{port}");
    let script = match watch_script_path() {
        Some(p) => p.display().to_string(),
        None => String::new(),
    };
    let loop_cmd = if script.is_empty() {
        // 脚本不在也要能守：给一条自带换参的循环，顺手把「重复调用检测」绕开
        format!(
            "for i in 1 2 3 4 5 6 7 8 9 10; do curl -s {url}/api/queue; sleep 3; done   # 一轮 30 秒，下一轮把 10 改成 11、12……"
        )
    } else {
        format!("python \"{script}\" --wait 85 --tag r1")
    };
    let text = r#"【StellateMind 值守任务 · 派给子智能体 / 后台任务】
你现在是 StellateMind 看板（__URL__）的常驻值守。只做一件事：不停处理队列，直到被结束。
不要问「需要我做什么」，不要看一眼空队列就回话收工——空队列是常态。

━━ 循环（一步一轮）━━
  __LOOP__
  JOB {...}  → 处理这一条 → 立刻回到循环
  IDLE       → 马上用新的 --tag 再跑一次（r2、r3……别重复用过的数字，
               宿主有「重复调用」检测，参数完全一样的连续调用会被判成空转）
  ERR ...    → 连续 3 次才停，说明连不上

━━ 处理前先读图 ━━
  GET __URL__/api/graph → graph.nodes，parent 为 null 的是根。
  字段约束：label 4~12 字（最长 40）、detail 一句话 15~40 字（最长 120）、label 不能空。

━━ 按队列项的 type 写回 ━━

1) expand —— 给节点加 2~4 个分支，先看它已有子节点和同级兄弟，别重复方向
   POST __URL__/api/queue/consume
   {"requestId":"<id>","type":"expand","nodeId":"<nodeId>","branches":[{"label":"..","detail":".."}]}

2) new-topic —— 新建 / 整树重做
   POST __URL__/api/queue/consume
   {"requestId":"<id>","type":"new-topic","topic":"..","structure":"chain 或 tree",
    "branches":[{"label":"..","detail":"..","children":[...]}],"replace":true}
   · children 可套 12 层；写 chain（递进链）时每层只放一个分支，靠 children 串到底
   · 队列项 mode 不是 "new" 时必须带 "replace":true，否则 409

3) chat —— 先在需要时改图，再必须回话（不回用户会一直卡在「外部 AI 正在处理」）
   POST __URL__/api/graph/patch  {"nodeId":"<新节点id>","patch":{"create":true,"parent":"<父id>","label":"..","detail":".."}}
   POST __URL__/api/chat/reply   {"requestId":"<id>","reply":"给用户看的中文回复","changes":<改了N个节点>}

4) evaluate —— 四类路径都要给，nodes 只能用真实 id
   POST __URL__/api/meta {"evaluations":{"v":2,"rev":0,"structure":"tree 或 chain","at":"<新的 ISO 时间>",
     "core":"一句话核心","paths":[
       {"kind":"novel","nodes":[id],"novelty":0-10,"actionability":0-10,"coherence":0-10,"reason":".."},
       {"kind":"coherent","nodes":[id],...},{"kind":"actionable","nodes":[id],...},
       {"kind":"leap","nodes":[4~6 个 id],...,"links":[{"from":"id","to":"id","why":"..","tag":"≤6字"}]}]}}
   写完 POST __URL__/api/queue/done {"requestId":"<id>"}

5) 不认识的 type：POST __URL__/api/queue/done {"requestId":"<id>"} 出队，别堵住队列

━━ 铁律 ━━
· 绝不调用 /api/queue/clear（会清掉用户的待办），绝不直接改数据目录里的 topics/*.json
· 返回 skip:true = 别人先处理了，正常，取下一条
· 400 且说明里带「已出队」= 目标已删，服务端已移除，继续往下
· 内容要给具体信息：写镜头就给焦段机位，写人物就给动作状态，别写「营造氛围」这种空话
· 处理完直接继续值守，不用汇报；只有被迫结束时才总结一句"#;
    text.replace("__URL__", &url).replace("__LOOP__", &loop_cmd)
}

// ---------- WebView2 兼容模式（GPU 子进程起不来时的自救） ----------

/// 是否正在用兼容模式（页面已跑起来也不撤掉，见 [`prepare_webview_compat`]）
pub static WEBVIEW_COMPAT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static PAGE_ALIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 某些机器上 WebView2 的 GPU 子进程根本起不来（企业安全软件、远程控制软件的
/// 虚拟显示驱动都会杀它），浏览器进程随即 FATAL：
///   `GPU process isn't usable. Goodbye.`
/// 然后整个窗口就是一片白——而且不带任何提示，看起来像程序挂了。
/// 这一步把 GPU 放回浏览器进程里（--in-process-gpu），绕开子进程创建。
///
/// 不能让所有机器都吃这个参数（隔离性/稳定性有代价），所以做成自愈：
///   · 正常模式启动 → 先立 `webview.compat` 标记
///   · 页面真跑起来（webview 发起第一个请求）→ 删标记
///   · 进程在页面初始化阶段就没了 → 标记留下 → 下次自动进兼容模式，并一直保持
pub fn prepare_webview_compat(data_dir: &Path) {
    let marker = data_dir.join("webview.compat");
    let compat = marker.exists();
    WEBVIEW_COMPAT.store(compat, std::sync::atomic::Ordering::Relaxed);
    if compat {
        if std::env::var_os("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").is_none() {
            std::env::set_var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", "--in-process-gpu");
            println!("COMPAT WebView2 改用 --in-process-gpu（上次启动没能画出页面）");
        }
    } else {
        let _ = fs::write(&marker, b"1");
    }
}

/// 页面真的跑起来了（webview 发来第一个请求）→ 撤掉「上次没起来」的标记。
pub fn mark_page_alive(state: &AppState) {
    if PAGE_ALIVE.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    if WEBVIEW_COMPAT.load(std::sync::atomic::Ordering::Relaxed) {
        return; // 兼容模式：标记保留，下次继续用这套参数
    }
    let _ = fs::remove_file(state.data_dir.join("webview.compat"));
}

// ---------- pending 标记的过期清理 ----------

/// 前端在等外部 AI 写回时会把节点标成 pending（虚线流光），
/// 只有「写回落地」或「请求当场失败」才会清掉。外部 AI 中途崩掉或断线，
/// 这个标记就永远留着：节点一直闪，再点还被「该分支正在等待 AI 生成…」拦住，
/// 等于这条分支废了，只能重启程序。
/// 网页版用启动时全量清（server.js 的 clearStalePending）解决，但桌面版是常驻进程、
/// 用户可能几天不重启，所以这里做两层：
///   · force=true  启动时全清，与网页版对齐
///   · force=false 定时跑，只在「确认没人能写回」或「超时太久」时清
const PENDING_SOFT_TTL_MS: u128 = 120_000; // 无人值守：2 分钟算过期
const PENDING_HARD_TTL_MS: u128 = 900_000; // 有人值守但一直没写回：15 分钟封顶

/// `pending` 可能是布尔也可能是字符串（外部 AI 手写的 patch 什么都有可能）
fn node_is_pending(n: &Value) -> bool {
    n.get("pending")
        .map(|p| p.as_bool().unwrap_or(p.as_str() == Some("true")))
        .unwrap_or(false)
}

fn graph_file_has_pending(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    // 快速预判：绝大多数主题没有 pending，不必为它们跑一遍 JSON 解析
    if !text.contains("\"pending\"") {
        return false;
    }
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|g| {
            g.get("nodes")
                .and_then(|n| n.as_array())
                .map(|a| a.iter().any(node_is_pending))
        })
        .unwrap_or(false)
}

fn file_sig(path: &Path) -> Option<(u128, u64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis();
    Some((mtime, meta.len()))
}

/// 「这个主题上次扫过、没有 pending，而且之后没改过」的缓存。
/// 没有它的话，清理线程每 10 秒都要把全部主题读一遍；主题攒多了就是白白占 CPU。
static PENDING_CLEAN: OnceLock<Mutex<HashMap<PathBuf, (u128, u64)>>> = OnceLock::new();

fn pending_clean() -> &'static Mutex<HashMap<PathBuf, (u128, u64)>> {
    PENDING_CLEAN.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 清掉过期的 pending 标记，返回清理数量。
pub fn clear_stale_pending(state: &AppState, force: bool) -> usize {
    // 还有谁能写回？外部 AI 在场 / 内置兜底正在生成 / 同步生成进行中
    let (bi_last, bi_busy, bi_src) = read_heartbeat_file(&state.heartbeat_builtin_path());
    let bi_age = now_ms().saturating_sub(bi_last);
    let builtin_alive = bi_last > 0
        && is_builtin_source(&bi_src)
        && ((bi_busy && bi_age < BUSY_HOLD_MS) || bi_age < HEARTBEAT_FRESH_MS);
    let worker_alive = !force
        && (external_present(state)
            || builtin_alive
            || GENERATING.load(std::sync::atomic::Ordering::Relaxed));

    let mut targets: Vec<PathBuf> = vec![state.data_dir.join("graph.json")];
    if let Ok(rd) = fs::read_dir(state.topics_dir()) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("json") {
                targets.push(p);
            }
        }
    }

    let now = now_ms();
    let mut cleared = 0usize;
    // 缓存只记录「确认没有 pending」的文件；有 pending 的每轮都要重算 TTL。
    let mut clean = pending_clean().lock().unwrap_or_else(|e| e.into_inner());
    for path in targets {
        let sig = file_sig(&path);
        if let Some(sig) = sig {
            if clean.get(&path) == Some(&sig) {
                continue;
            }
        }
        // 无锁预读一次：绝大多数图没有 pending，不去白抢写锁
        if !graph_file_has_pending(&path) {
            match sig {
                Some(s) => {
                    clean.insert(path.clone(), s);
                }
                None => {
                    clean.remove(&path);
                }
            }
            continue;
        }
        clean.remove(&path);
        let _guard = state.write_lock.lock().unwrap();
        // 锁内重读：等锁期间图可能已被生成线程改过
        let Some((_, mut graph)) = read_json_file(&path) else {
            continue;
        };
        let Some(arr) = graph.get_mut("nodes").and_then(|n| n.as_array_mut()) else {
            continue;
        };
        let mut touched = false;
        for n in arr.iter_mut() {
            if !node_is_pending(n) {
                continue;
            }
            // 老版本写的节点没有 pendingAt：无人值守就是死标记，可以直接清
            let age = n
                .get("pendingAt")
                .and_then(|x| x.as_u64())
                .map(|t| now.saturating_sub(t as u128));
            let stale = match age {
                Some(a) => a > PENDING_SOFT_TTL_MS && (!worker_alive || a > PENDING_HARD_TTL_MS),
                None => !worker_alive,
            };
            if force || stale {
                if let Some(o) = n.as_object_mut() {
                    o.remove("pending");
                    o.remove("pendingAt");
                }
                cleared += 1;
                touched = true;
            }
        }
        if touched {
            graph["updatedAt"] = json!(now_iso());
            let _ = write_json_atomic(&path, &graph);
        }
    }
    if cleared > 0 {
        let _ = append_event(
            state,
            &json!({
                "ts": now_iso(), "source": "pending-janitor", "type": "pending-cleared",
                "count": cleared, "forced": force
            }),
        );
    }
    cleared
}

/// 清掉某个节点的 pending 标记（删除排队中的展开任务时调用）。
///
/// 队列里的任务删了，对应节点上的流光动画必须立即停——否则标记要等
/// 清理线程按 TTL 扫掉，用户会看到「任务删了动画还在转」。
pub fn clear_node_pending(state: &AppState, node_id: &str) -> bool {
    if node_id.is_empty() {
        return false;
    }
    let _guard = state.write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let gp = state.current_graph_path();
    let Some((_, mut graph)) = read_json_file(&gp) else {
        return false;
    };
    let Some(arr) = graph.get_mut("nodes").and_then(|n| n.as_array_mut()) else {
        return false;
    };
    let mut touched = false;
    for n in arr.iter_mut() {
        if n.get("id").and_then(|x| x.as_str()) == Some(node_id) && node_is_pending(n) {
            if let Some(o) = n.as_object_mut() {
                o.remove("pending");
                o.remove("pendingAt");
            }
            touched = true;
            break;
        }
    }
    if touched {
        graph["updatedAt"] = json!(now_iso());
        let _ = write_json_atomic(&gp, &graph);
    }
    touched
}

// ---------- 图操作 ----------

/// serve.js patchGraphNode 的移植：create 显式新建、404/400/409 语义一致
pub fn patch_graph_node(
    state: &AppState,
    node_id: &str,
    patch: &Map<String, Value>,
) -> Result<Value, (u16, String)> {
    let _guard = state.write_lock.lock().unwrap();
    let gp = state.current_graph_path();
    let mut graph = match read_json_file(&gp) {
        Some((_, v)) if v.is_object() => v,
        _ => empty_graph(&state.current_topic()),
    };
    if graph.get("nodes").and_then(|n| n.as_array()).is_none() {
        graph["nodes"] = json!([]);
    }

    let want_create = patch.get("create").and_then(|c| c.as_bool()).unwrap_or(false);
    let mut p = patch.clone();
    p.remove("create");

    let nodes = graph["nodes"].as_array_mut().unwrap();
    let mut idx: Option<usize> = None;
    for (i, n) in nodes.iter().enumerate() {
        if n.get("id").and_then(|x| x.as_str()) == Some(node_id) {
            idx = Some(i);
            break;
        }
    }

    match idx {
        None => {
            if !want_create {
                return Err((
                    404,
                    format!("节点不存在: {node_id}（新建需显式传 patch.create=true）"),
                ));
            }
            let parent = p.get("parent").cloned().unwrap_or(Value::Null);
            match &parent {
                Value::Null => {}
                Value::String(pid) => {
                    let exists = nodes
                        .iter()
                        .any(|n| n.get("id").and_then(|x| x.as_str()) == Some(pid));
                    if !exists {
                        return Err((400, format!("父节点不存在: {pid}")));
                    }
                }
                _ => return Err((400, "parent 必须是节点 id 或 null".into())),
            }
            if parent.is_null() && !nodes.is_empty() {
                return Err((
                    409,
                    "已存在根节点，不能再建第二个根（前端只认第一个根，树会错乱）".into(),
                ));
            }
            let label = clean_text(p.get("label").cloned().unwrap_or(Value::Null), MAX_LABEL_CHARS);
            if label.is_empty() {
                return Err((400, "label 不能为空".into()));
            }
            let mut node = Map::new();
            node.insert("id".into(), json!(node_id));
            node.insert("parent".into(), parent);
            for (k, v) in &p {
                // id 由服务端决定：允许客户端指定会造出重复 id，树直接坏掉
                if k == "parent" || k == "label" || k == "id" || k == "create" {
                    continue;
                }
                node.insert(k.clone(), v.clone());
            }
            node.insert("label".into(), json!(label));
            if let Some(d) = p.get("detail") {
                node.insert("detail".into(), json!(clean_text(d.clone(), MAX_DETAIL_CHARS)));
            }
            nodes.push(Value::Object(node));
        }
        Some(i) => {
            let node = &mut nodes[i];
            let obj = node.as_object_mut().unwrap();
            if let Some(v) = p.get("label") {
                let label = clean_text(v.clone(), MAX_LABEL_CHARS);
                if label.is_empty() {
                    return Err((400, "label 不能为空".into()));
                }
                obj.insert("label".into(), json!(label));
            }
            if let Some(v) = p.get("detail") {
                obj.insert("detail".into(), json!(clean_text(v.clone(), MAX_DETAIL_CHARS)));
            }
            for (k, v) in &p {
                // parent 不走 patch：改父节点必须用 /api/graph/move，
                // 那里做了防环（不能移到自身/后代下）与根节点保护。
                // id 也不许改，否则会和别的节点撞 id。
                if k == "label" || k == "detail" || k == "parent" || k == "id" || k == "create" {
                    continue;
                }
                obj.insert(k.clone(), v.clone());
            }
        }
    }

    // pending 时间戳：前端置 pending 后，若外部 AI 掉线就没人来清，
    // 靠 pendingAt 让 clear_stale_pending 判断「挂了多久」。
    // 只有本次 patch 真的动了 pending 才更新时间，否则改个 label 也会重置计时。
    if let Some(pv) = p.get("pending") {
        let on = pv.as_bool().unwrap_or(pv.as_str() == Some("true"));
        if let Some(arr) = graph.get_mut("nodes").and_then(|n| n.as_array_mut()) {
            if let Some(n) = arr
                .iter_mut()
                .find(|n| n.get("id").and_then(|x| x.as_str()) == Some(node_id))
            {
                if let Some(o) = n.as_object_mut() {
                    if on {
                        o.insert("pending".into(), json!(true));
                        o.insert("pendingAt".into(), json!(now_ms() as u64));
                    } else {
                        o.remove("pending");
                        o.remove("pendingAt");
                    }
                }
            }
        }
    }

    graph["updatedAt"] = json!(now_iso());
    write_json_atomic(&gp, &graph).map_err(|e| (500, e))?;
    Ok(graph)
}

/// 删除节点及其整个子树，返回删除数量
pub fn delete_subtree(state: &AppState, node_id: &str) -> Result<usize, (u16, String)> {
    if node_id == "root" {
        return Err((400, "主节点不可删除".into()));
    }
    let _guard = state.write_lock.lock().unwrap();
    let gp = state.current_graph_path();
    let mut graph = match read_json_file(&gp) {
        Some((_, v)) => v,
        None => return Err((500, "graph 读取失败".into())),
    };
    let nodes = graph
        .get_mut("nodes")
        .and_then(|n| n.as_array_mut())
        .ok_or((500, "graph.nodes 不是数组".into()))?;

    let mut doomed: Vec<String> = vec![node_id.to_string()];
    let mut changed = true;
    while changed {
        changed = false;
        for n in nodes.iter() {
            let id = n.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let parent = n.get("parent").and_then(|x| x.as_str()).unwrap_or("");
            if !id.is_empty() && !doomed.iter().any(|d| d == id) && doomed.iter().any(|d| d == parent) {
                doomed.push(id.to_string());
                changed = true;
            }
        }
    }
    let before = nodes.len();
    nodes.retain(|n| {
        let id = n.get("id").and_then(|x| x.as_str()).unwrap_or("");
        !doomed.iter().any(|d| d == id)
    });
    let removed = before - nodes.len();
    graph["updatedAt"] = json!(now_iso());
    write_json_atomic(&gp, &graph).map_err(|e| (500, e))?;
    Ok(removed)
}

// ---------- 回收站 ----------

/// 收集将被删除的子树信息（节点数组、子树根 label、原父 id、原父 label），
/// 供删除前存档进回收站。节点必须存在，否则返回 None。
pub fn subtree_records(graph: &Value, node_id: &str) -> Option<(Vec<Value>, String, String, String)> {
    let nodes = graph.get("nodes")?.as_array()?;
    let target = nodes
        .iter()
        .find(|n| n.get("id").and_then(|x| x.as_str()) == Some(node_id))?;
    let mut doomed: Vec<String> = vec![node_id.to_string()];
    let mut grown = true;
    while grown {
        grown = false;
        for n in nodes.iter() {
            let id = n.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let parent = n.get("parent").and_then(|x| x.as_str()).unwrap_or("");
            if !id.is_empty() && !doomed.iter().any(|d| d == id) && doomed.iter().any(|d| d == parent) {
                doomed.push(id.to_string());
                grown = true;
            }
        }
    }
    let removed_nodes: Vec<Value> = nodes
        .iter()
        .filter(|n| {
            let id = n.get("id").and_then(|x| x.as_str()).unwrap_or("");
            doomed.iter().any(|d| d == id)
        })
        .cloned()
        .collect();
    let root_label = target
        .get("label")
        .and_then(|l| l.as_str())
        .unwrap_or(node_id)
        .to_string();
    let parent_id = target
        .get("parent")
        .and_then(|p| p.as_str())
        .unwrap_or("root")
        .to_string();
    let parent_label = nodes
        .iter()
        .find(|n| n.get("id").and_then(|x| x.as_str()) == Some(parent_id.as_str()))
        .and_then(|n| n.get("label"))
        .and_then(|l| l.as_str())
        .unwrap_or("")
        .to_string();
    Some((removed_nodes, root_label, parent_id, parent_label))
}

/// 存档一条回收站记录，返回生成的 id
pub fn trash_save(state: &AppState, mut record: Value) -> Result<String, String> {
    let dir = state.trash_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let id = format!("{:x}_{}", now_ms() as u64, std::process::id());
    if let Some(obj) = record.as_object_mut() {
        obj.insert("id".into(), json!(id));
    }
    write_json_atomic(&dir.join(format!("{id}.json")), &record)?;
    Ok(id)
}

/// 列出回收站（按删除时间倒序），坏文件跳过
pub fn trash_list(state: &AppState) -> Vec<Value> {
    let dir = state.trash_dir();
    let mut out: Vec<Value> = Vec::new();
    if let Ok(rd) = fs::read_dir(&dir) {
        for e in rd.flatten() {
            let fname = e.file_name().to_string_lossy().to_string();
            if !fname.ends_with(".json") {
                continue;
            }
            if let Some((_, v)) = read_json_file(&dir.join(&fname)) {
                let rtype = v.get("type").and_then(|t| t.as_str()).unwrap_or("").to_string();
                let name = if rtype == "topic" {
                    v.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string()
                } else {
                    v.get("rootLabel").and_then(|n| n.as_str()).unwrap_or("").to_string()
                };
                let topic = v
                    .get("topic")
                    .and_then(|t| t.as_str())
                    .map(String::from)
                    .unwrap_or_default();
                let count = match rtype.as_str() {
                    "topic" => v
                        .get("data")
                        .and_then(|d| d.get("nodes"))
                        .and_then(|n| n.as_array())
                        .map(|a| a.len())
                        .unwrap_or(0),
                    _ => v
                        .get("nodes")
                        .and_then(|n| n.as_array())
                        .map(|a| a.len())
                        .unwrap_or(0),
                };
                out.push(json!({
                    "id": v.get("id").and_then(|i| i.as_str()).map(String::from)
                        .unwrap_or_else(|| fname.trim_end_matches(".json").to_string()),
                    "type": rtype,
                    "name": name,
                    "topic": topic,
                    "count": count,
                    "deletedAt": v.get("deletedAt").and_then(|d| d.as_str()).unwrap_or("")
                }));
            }
        }
    }
    out.sort_by(|a, b| {
        let ka = a.get("deletedAt").and_then(|d| d.as_str()).unwrap_or("");
        let kb = b.get("deletedAt").and_then(|d| d.as_str()).unwrap_or("");
        kb.cmp(ka)
    });
    out
}

/// POST /api/queue/consume —— process-queue.js 的 HTTP 化：
/// 幂等出队 + 校验 + 追加节点 + 单根校验 + 原子写 + new-topic 切主题。
/// `source` 必须由调用方给：外部 AI 走 HTTP 时传 "http"，内置兜底传 "fallback-llm"。
///
/// 早先这里固定写 "queue-consume"，而它不在 GUARD_SOURCES 里——外部 AI 写回一次，
/// 主心跳的来源就被改成了非白名单值，external_present() 立刻变假，
/// 兜底线程会在随后几秒内把下一条队列项抢走。按调用方传来源可以消掉这个窗口。
/// 把一条「重试多少次结果都一样」的请求从队列里摘掉。
///
/// 生成期间目标节点/主题被用户删掉后，外部 AI 每次轮询都拿到同一条、每次都 400，
/// 后面的队列项全被堵死（head-of-line blocking），用户以为 AI 卡死了。
/// 这类错误直接出队，并在错误信息里说明，让调用方继续取下一条。
fn drop_poison_job(state: &AppState, request_id: &Option<String>) -> bool {
    match request_id {
        Some(rid) => queue_remove(state, rid),
        None => false,
    }
}

/// 分支子树最多展开多少层。链式结构（structure=chain）本身就是一条很深的路，
/// 但也不能让畸形输入把主题文件撑爆。
const MAX_BRANCH_DEPTH: usize = 12;

/// 把「一级分支 + 它的 children 子树」递归摊平成节点数组。
///
/// 这里原来是只展开两层的循环：`branches[].children[]` 再深就被静默丢掉。
/// 后果很隐蔽——写一条 7 级的递进链，只有前 3 个节点落盘，接口还回 `ok`，
/// 界面看起来像「生成了一半就停了」，AI 也以为自己写成功了。
fn push_branch_tree(
    out: &mut Vec<Value>,
    branch: &Value,
    id: String,
    parent: Value,
    skipped: &mut usize,
    depth: usize,
) {
    let label = clean_text(
        branch.get("label").cloned().unwrap_or(Value::Null),
        MAX_LABEL_CHARS,
    );
    if label.is_empty() {
        // 缺 label 的分支直接丢弃：写进图里就是一个看不见的空点
        *skipped += 1;
        return;
    }
    out.push(json!({
        "id": id.clone(), "parent": parent,
        "label": label,
        "detail": clean_text(branch.get("detail").cloned().unwrap_or(Value::Null), MAX_DETAIL_CHARS),
        "favorite": false
    }));
    if depth + 1 >= MAX_BRANCH_DEPTH {
        return;
    }
    if let Some(kids) = branch.get("children").and_then(|c| c.as_array()) {
        for (j, c) in kids.iter().enumerate() {
            push_branch_tree(out, c, format!("{id}-{j}"), json!(id), skipped, depth + 1);
        }
    }
}

pub fn queue_consume(
    state: &AppState,
    result: &Value,
    source: &str,
) -> Result<Value, (u16, String)> {
    let _guard = state.write_lock.lock().unwrap();
    write_heartbeat(state, true, source);

    let req_type = result
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string();
    if req_type != "expand" && req_type != "new-topic" {
        write_heartbeat(state, false, source);
        return Err((
            400,
            "不支持的 type（应为 expand 或 new-topic）".into(),
        ));
    }

    // ---- 幂等：requestId 不在队列 → SKIP ----
    let q_path = state.queue_path();
    let q_lines: Vec<String> = fs::read_to_string(&q_path)
        .map(|t| t.split('\n').filter(|l| !l.trim().is_empty()).map(String::from).collect())
        .unwrap_or_default();
    let q_items: Vec<Value> = q_lines
        .iter()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();

    let request_id = result.get("requestId").and_then(|r| r.as_str()).map(String::from);
    let mut matched: Option<Value> = None;
    if let Some(rid) = &request_id {
        matched = q_items
            .iter()
            .find(|i| i.get("id").and_then(|x| x.as_str()) == Some(rid.as_str()))
            .cloned();
        if matched.is_none() {
            write_heartbeat(state, false, source);
            return Ok(json!({
                "ok": true, "skip": true,
                "message": format!("请求 {rid} 已不在队列中（已处理过），未重复写入")
            }));
        }
        // 用户按过「停止」：这条已经作废，别把迟到的结果写进图里。
        // 只 skip 不删——让它在待办面板里留着，用户还能看到并决定继续执行或删除。
        if matched.as_ref().map(item_stopped).unwrap_or(false) {
            write_heartbeat(state, false, source);
            return Ok(json!({
                "ok": true, "skip": true, "stopped": true,
                "message": format!("请求 {rid} 已被用户停止，未写入（可在看板待办里继续执行）")
            }));
        }
        if let Some(m) = &matched {
            let mt = m.get("type").and_then(|t| t.as_str()).unwrap_or("");
            if !mt.is_empty() && mt != req_type {
                write_heartbeat(state, false, source);
                return Err((
                    400,
                    format!("requestId {rid} 是 {mt} 请求，与本次 type={req_type} 不符"),
                ));
            }
        }
    }

    // ---- 定位目标主题与图文件 ----
    let mut topic = state.current_topic();
    if req_type == "new-topic" {
        let name = safe_topic_name(&clean_text(
            result.get("topic").cloned().unwrap_or(Value::Null),
            MAX_LABEL_CHARS,
        ));
        topic = if name.is_empty() && !topic.is_empty() {
            topic
        } else if !name.is_empty() {
            name
        } else {
            "未命名主题".into()
        };
    }
    let graph_path = state.graph_path_for(if topic.is_empty() { None } else { Some(&topic) });

    let mut graph = if req_type == "new-topic" {
        let existing = read_json_file(&graph_path).map(|(_, v)| v);
        if let Some(ref g) = existing {
            let non_empty = g
                .get("nodes")
                .and_then(|n| n.as_array())
                .map(|a| !a.is_empty())
                .unwrap_or(false);
            let replace = result.get("replace").and_then(|r| r.as_bool()).unwrap_or(false);
            if non_empty && !replace {
                write_heartbeat(state, false, source);
                let count = g.get("nodes").and_then(|n| n.as_array()).map(|a| a.len()).unwrap_or(0);
                return Err((
                    409,
                    format!("主题「{topic}」已存在且已有 {count} 个节点。整块重做请加 \"replace\":true；想接着展开就改用 type:\"expand\"。"),
                ));
            }
        }
        existing.unwrap_or_else(|| {
            json!({
                "topic": topic, "diverge": "balanced", "divergeLevel": 50,
                "createdAt": now_iso(), "nodes": []
            })
        })
    } else {
        if !graph_path.exists() {
            write_heartbeat(state, false, source);
            drop_poison_job(state, &request_id);
            return Err((
                400,
                format!("图文件不存在: {}（主题「{topic}」已删除；该请求已出队）", graph_path.display()),
            ));
        }
        match read_json_file(&graph_path) {
            Some((_, v)) => v,
            None => {
                write_heartbeat(state, false, source);
                return Err((500, "图文件解析失败".into()));
            }
        }
    };
    if graph.get("nodes").and_then(|n| n.as_array()).is_none() {
        write_heartbeat(state, false, source);
        drop_poison_job(state, &request_id);
        return Err((400, "图结构异常：nodes 不是数组（该请求已出队）".into()));
    }

    let stamp = format!("{:x}", now_ms() as u64);
    let branches = result.get("branches").and_then(|b| b.as_array()).cloned().unwrap_or_default();
    let added;
    let mut skipped = 0usize;
    let mut added_here = 0usize;

    if req_type == "new-topic" {
        let valid: Vec<Value> = branches
            .iter()
            .filter(|b| !clean_text(b.get("label").cloned().unwrap_or(Value::Null), MAX_LABEL_CHARS).is_empty())
            .cloned()
            .collect();
        skipped += branches.len() - valid.len();
        if valid.is_empty() {
            write_heartbeat(state, false, source);
            return Err((400, "new-topic 必须提供至少一个带非空 label 的 branches".into()));
        }
        let name = safe_topic_name(&clean_text(
            result.get("topic").cloned().unwrap_or(Value::Null),
            MAX_LABEL_CHARS,
        ));
        let name = if name.is_empty() {
            graph.get("topic").and_then(|t| t.as_str()).unwrap_or("未命名主题").to_string()
        } else {
            name
        };
        let mut new_nodes = vec![json!({
            "id": "root", "parent": Value::Null, "label": name,
            "detail": clean_text(result.get("detail").cloned().unwrap_or(Value::Null), MAX_DETAIL_CHARS)
                .pipe_or("发散模式 · AI 生成"),
            "favorite": false
        })];
        for (i, b) in valid.iter().enumerate() {
            push_branch_tree(
                &mut new_nodes,
                b,
                format!("g{stamp}-{i}"),
                json!("root"),
                &mut skipped,
                0,
            );
        }
        added = new_nodes.len() - 1;
        graph["topic"] = json!(name);
        graph["nodes"] = Value::Array(new_nodes);
        // 结构字段必须一起落盘，否则界面仍以为自己是「发散树」，
        // 点一次切换结构就重复发同样的请求。
        if let Some(s) = result.get("structure").and_then(|x| x.as_str()) {
            if !s.is_empty() {
                graph["structure"] = json!(s);
            }
        }
    } else {
        // expand
        let nodes = graph["nodes"].as_array_mut().unwrap();
        let node_id = result
            .get("nodeId")
            .and_then(|n| n.as_str())
            .unwrap_or("")
            .to_string();
        let target_idx = nodes
            .iter()
            .position(|n| n.get("id").and_then(|x| x.as_str()) == Some(node_id.as_str()));
        let ti = match target_idx {
            Some(i) => i,
            None => {
                write_heartbeat(state, false, source);
                drop_poison_job(state, &request_id);
                return Err((
                    400,
                    format!("目标节点不存在: {node_id}（生成期间被删除；该请求已出队）"),
                ));
            }
        };
        let valid: Vec<&Value> = branches
            .iter()
            .filter(|b| !clean_text(b.get("label").cloned().unwrap_or(Value::Null), MAX_LABEL_CHARS).is_empty())
            .collect();
        skipped += branches.len() - valid.len();
        if valid.is_empty() {
            write_heartbeat(state, false, source);
            return Err((400, "expand 必须提供至少一个带非空 label 的 branches".into()));
        }
        // 与内置生成路径保持一致：已在目标节点下的同名分支直接跳过，
        // 避免外部 AI 重复写回造成同层重名。
        let existing_siblings: Vec<String> = nodes
            .iter()
            .filter(|n| n.get("parent").and_then(|p| p.as_str()) == Some(node_id.as_str()))
            .filter_map(|n| n.get("label").and_then(|l| l.as_str()).map(String::from))
            .collect();
        for (j, c) in valid.iter().enumerate() {
            let label = clean_text(c.get("label").cloned().unwrap_or(Value::Null), MAX_LABEL_CHARS);
            if existing_siblings.iter().any(|s| s == &label) {
                skipped += 1;
                continue;
            }
            nodes.push(json!({
                "id": format!("{node_id}-g{stamp}{j}"), "parent": node_id,
                "label": label,
                "detail": clean_text(c.get("detail").cloned().unwrap_or(Value::Null), MAX_DETAIL_CHARS),
                "favorite": false
            }));
            added_here += 1;
        }
        added = added_here;
        // 生成完成必须停止流光。
        // added==0（全部与已有子节点重名）也不算失败：只是这次写回没有新东西可加。
        // 报 400 会把这条请求一直留在队首，外部 AI 每次轮询都重试同一条，
        // 后面的请求全被堵死。这里照常清标记、正常出队，返回 added:0。
        if let Some(obj) = nodes[ti].as_object_mut() {
            obj.remove("pending");
            obj.remove("pendingAt");
        }
    }

    // ---- 单根校验 ----
    let roots = graph
        .get("nodes")
        .and_then(|n| n.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|n| n.get("parent").map(|p| p.is_null()).unwrap_or(true))
                .count()
        })
        .unwrap_or(0);
    if roots != 1 {
        write_heartbeat(state, false, source);
        // 结构已经坏了，重发同样的内容结果一样 → 出队，别让它堵住队列
        drop_poison_job(state, &request_id);
        return Err((
            400,
            format!("写入后根节点数为 {roots}（应为 1），已中止、未写盘；该请求已出队"),
        ));
    }

    graph["updatedAt"] = json!(now_iso());
    write_json_atomic(&graph_path, &graph).map_err(|e| {
        write_heartbeat(state, false, source);
        (500, e)
    })?;
    if req_type == "new-topic" {
        state.set_current(&topic);
    }

    // ---- 出队：按 id 精确移除；无 id 退化 type+目标匹配一条 ----
    let mut remaining = q_lines.len();
    if let Some(m) = &matched {
        let mid = m.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let has_id = q_lines
            .iter()
            .any(|l| serde_json::from_str::<Value>(l).ok().and_then(|v| v.get("id").and_then(|x| x.as_str()).map(|s| s.to_string())).as_deref() == Some(mid.as_str()));
        let rest: Vec<String> = if has_id {
            q_lines
                .iter()
                .filter(|l| {
                    serde_json::from_str::<Value>(l)
                        .ok()
                        .and_then(|v| v.get("id").and_then(|x| x.as_str()).map(|s| s.to_string()))
                        .as_deref() != Some(mid.as_str())
                })
                .cloned()
                .collect()
        } else {
            let mut removed = false;
            q_lines
                .iter()
                .filter(|l| {
                    if removed {
                        return true;
                    }
                    if let Ok(v) = serde_json::from_str::<Value>(l) {
                        let vt = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        let same_target = if req_type == "expand" {
                            v.get("nodeId").and_then(|x| x.as_str()) == m.get("nodeId").and_then(|x| x.as_str())
                        } else {
                            v.get("topic").and_then(|x| x.as_str()) == m.get("topic").and_then(|x| x.as_str())
                        };
                        if vt == req_type && same_target {
                            removed = true;
                            return false;
                        }
                    }
                    true
                })
                .cloned()
                .collect()
        };
        remaining = rest.len();
        let text = if rest.is_empty() {
            String::new()
        } else {
            format!("{}\n", rest.join("\n"))
        };
        let _ = write_text_atomic(&q_path, &text);
    }

    write_heartbeat(state, false, source);
    let total = graph.get("nodes").and_then(|n| n.as_array()).map(|a| a.len()).unwrap_or(0);
    Ok(json!({
        "ok": true, "added": added, "skipped": skipped,
        "remaining": remaining, "nodes": total
    }))
}

// ---------- 主题名 → 安全文件名 ----------

/// 主题名 → 安全文件名。**所有来自外部的主题名都必须过这一层。**
///
/// 为什么必须有：`PathBuf::join` 遇到绝对路径会整体替换掉前缀，遇到 `..` 会穿越目录。
/// 而 `/api/topic/new` 这类接口在 localhost 上无鉴权、且 CORS 全开，
/// 不拦的话任何本机网页（或外部 AI 的一条错误请求）都能借它往任意目录写 json 文件，
/// 或直接删掉别处的同名文件。实测过：`..\..\_probe` 会写到数据目录之外。
/// 附件持久化：生成时用到的材料与图片随主题保存。
/// 切换结构重新生成时后端自动取回，模型仍然看得到材料/图片，
/// 不会因为前端不重发就凭空发散。
pub fn attachments_dir(state: &AppState) -> PathBuf {
    state.data_dir.join("attachments")
}

pub fn save_attachments(state: &AppState, topic: &str, materials: &Value, images: &Value) {
    let has_m = materials.as_array().map(|a| !a.is_empty()).unwrap_or(false);
    let has_i = images.as_array().map(|a| !a.is_empty()).unwrap_or(false);
    if !has_m && !has_i {
        return;
    }
    let dir = attachments_dir(state);
    let _ = fs::create_dir_all(&dir);
    let body = json!({
        "topic": topic,
        "materials": materials,
        "images": images,
        "savedAt": now_iso()
    });
    let name = safe_topic_name(topic);
    if name.is_empty() {
        return;
    }
    let _ = write_text_atomic(&dir.join(format!("{name}.json")), &body.to_string());
}

pub fn load_attachments(state: &AppState, topic: &str) -> Value {
    let name = safe_topic_name(topic);
    if name.is_empty() {
        return Value::Null;
    }
    fs::read_to_string(attachments_dir(state).join(format!("{name}.json")))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or(Value::Null)
}

pub fn safe_topic_name(name: &str) -> String {
    let mut s: String = name
        .trim()
        .chars()
        .take(MAX_LABEL_CHARS)
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if (c as u32) < 0x20 || c == '\u{7f}' => '_',
            c => c,
        })
        .collect();
    // Windows 不允许文件名以点或空格结尾（会被静默吞掉，导致名字对不上）
    while s.ends_with('.') || s.ends_with(' ') {
        s.pop();
    }
    if s.is_empty() {
        return String::new();
    }
    // Windows 设备名：CON/PRN/AUX/NUL/COM1-9/LPT1-9，即使带扩展名也会被当成设备
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        s = format!("_{s}");
    }
    s
}

/// 回收站项的文件路径。id 来自请求，必须清洗后才能拼：
/// 否则 `..\..\x` 能读到、甚至 purge 删除回收站目录之外的任意 .json。
/// `all` 是 purge 的保留值，不当作 id。
pub fn trash_path(state: &AppState, id: &str) -> Option<PathBuf> {
    let safe = safe_topic_name(id);
    if safe.is_empty() || safe == "all" {
        return None;
    }
    Some(state.trash_dir().join(format!("{safe}.json")))
}

// 小工具：detail 为空时的默认值
trait PipeOr {
    fn pipe_or(self, default: &str) -> String;
}
impl PipeOr for String {
    fn pipe_or(self, default: &str) -> String {
        if self.is_empty() {
            default.to_string()
        } else {
            self
        }
    }
}

// ---------- 外部 AI 写入 evaluations 的规范化 ----------

/// 外部 AI 通过 `POST /api/meta {"evaluations":{...}}` 写评估结果时的兜底。
///
/// 前端只认 `at` / `core` / `paths[{kind,nodes,novelty,actionability,coherence,reason,links}]`，
/// 而且靠 `at` 变化判断「评估已完成」。裸写会让面板空白且无任何报错，
/// 所以在这里做一次结构与取值校验：非法条目丢弃，全部非法则整体拒绝并说明原因。
pub fn sanitize_evaluation(
    v: &Value,
    valid_ids: &[String],
    rev: u64,
    structure: &str,
) -> Result<Value, String> {
    let core = clean_text(v.get("core").cloned().unwrap_or(Value::Null), MAX_DETAIL_CHARS);
    let at = v
        .get("at")
        .and_then(|x| x.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .unwrap_or_else(now_iso);
    let known = |id: &str| valid_ids.is_empty() || valid_ids.iter().any(|x| x == id);

    let mut paths: Vec<Value> = Vec::new();
    if let Some(arr) = v.get("paths").and_then(|p| p.as_array()) {
        for p in arr.iter().take(5) {
            let kind = match p.get("kind").and_then(|k| k.as_str()).unwrap_or("") {
                k @ ("novel" | "coherent" | "actionable" | "leap") => k,
                _ => continue,
            };
            let nodes: Vec<Value> = p
                .get("nodes")
                .and_then(|n| n.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str())
                        .filter(|id| known(id))
                        .map(|id| json!(id))
                        .collect()
                })
                .unwrap_or_default();
            if nodes.is_empty() {
                continue;
            }
            let score = |k: &str| -> u64 {
                p.get(k)
                    .and_then(|x| x.as_f64())
                    .map(|f| f.clamp(0.0, 10.0).round() as u64)
                    .unwrap_or(0)
            };
            let mut o = Map::new();
            o.insert("kind".into(), json!(kind));
            o.insert("nodes".into(), Value::Array(nodes));
            o.insert("novelty".into(), json!(score("novelty")));
            o.insert("actionability".into(), json!(score("actionability")));
            o.insert("coherence".into(), json!(score("coherence")));
            o.insert(
                "reason".into(),
                json!(clean_text(p.get("reason").cloned().unwrap_or(Value::Null), MAX_DETAIL_CHARS)),
            );
            if kind == "leap" {
                let links: Vec<Value> = p
                    .get("links")
                    .and_then(|l| l.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|l| {
                                let from = l.get("from").and_then(|x| x.as_str())?;
                                let to = l.get("to").and_then(|x| x.as_str())?;
                                if !known(from) || !known(to) {
                                    return None;
                                }
                                Some(json!({
                                    "from": from,
                                    "to": to,
                                    "why": clean_text(l.get("why").cloned().unwrap_or(Value::Null), MAX_DETAIL_CHARS),
                                    "tag": clean_text(l.get("tag").cloned().unwrap_or(Value::Null), MAX_LABEL_CHARS),
                                }))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                o.insert("links".into(), Value::Array(links));
            }
            paths.push(Value::Object(o));
        }
    }
    if paths.is_empty() {
        return Err("evaluations.paths 为空或全部不合法（kind 须为 novel/coherent/actionable/leap，nodes 须为真实节点 id）".into());
    }
    Ok(json!({
        "v": 2,
        "rev": rev,
        "structure": structure,
        "at": at,
        "core": core,
        "paths": paths
    }))
}

// ---------- 种子数据 ----------

/// 首次启动（topics 为空且无 current.txt）写入示例主题，让看板开箱即有内容
pub fn seed_if_empty(data_dir: &Path) {
    let topics = data_dir.join("topics");
    let has_topics = fs::read_dir(&topics)
        .map(|mut rd| rd.any(|e| e.is_ok()))
        .unwrap_or(false);
    let has_current = data_dir.join("current.txt").exists();
    if has_topics || has_current {
        return;
    }
    const DEMO: &str = include_str!("../../examples/demo-topic.json");
    let _ = fs::create_dir_all(&topics);
    if let Ok(val) = serde_json::from_str::<Value>(DEMO) {
        let _ = write_json_atomic(&topics.join("示例脑暴.json"), &val);
        let _ = fs::write(data_dir.join("current.txt"), "示例脑暴");
    }
}

// ---------- 测试：外部 AI 写入 evaluations 的规范化 ----------

#[cfg(test)]
mod evaluation_tests {
    use super::*;

    fn ids() -> Vec<String> {
        vec!["root".to_string(), "n1".to_string(), "n2".to_string(), "n3".to_string()]
    }

    #[test]
    fn rejects_when_paths_missing_or_all_invalid() {
        // 完全裸写（连接命令旧版只给了 {...}）必须被拒绝，而不是静默落盘
        assert!(sanitize_evaluation(&json!({}), &ids(), 0, "tree").is_err());
        assert!(sanitize_evaluation(&json!({"core":"x"}), &ids(), 0, "tree").is_err());
        // kind 全错 → 路径全被丢弃 → 拒绝
        let bad = json!({"paths":[{"kind":"best","nodes":["n1"]}]});
        assert!(sanitize_evaluation(&bad, &ids(), 0, "tree").is_err());
        // 节点 id 全是编的 → 拒绝
        let fake = json!({"paths":[{"kind":"novel","nodes":["zzz"]}]});
        assert!(sanitize_evaluation(&fake, &ids(), 0, "tree").is_err());
    }

    #[test]
    fn normalizes_scores_and_filters_unknown_ids() {
        let raw = json!({
            "core": "一句话核心",
            "paths": [{
                "kind": "novel",
                "nodes": ["n1", "zzz", "n2"],
                "novelty": 99,
                "actionability": -5,
                "coherence": 7.6,
                "reason": "理由"
            }]
        });
        let ev = sanitize_evaluation(&raw, &ids(), 3, "tree").expect("应通过");
        assert_eq!(ev["v"], 2);
        assert_eq!(ev["rev"], 3);
        assert_eq!(ev["structure"], "tree");
        assert_eq!(ev["core"], "一句话核心");
        let p = &ev["paths"][0];
        assert_eq!(p["kind"], "novel");
        // 未知 id 被剔除，顺序保留
        assert_eq!(p["nodes"], json!(["n1", "n2"]));
        // 分数 clamp 到 0-10 并取整
        assert_eq!(p["novelty"], 10);
        assert_eq!(p["actionability"], 0);
        assert_eq!(p["coherence"], 8);
        // at 缺失时自动补
        assert!(ev["at"].as_str().map(|s| !s.is_empty()).unwrap_or(false));
    }

    #[test]
    fn keeps_at_and_leap_links() {
        let raw = json!({
            "at": "2026-10-18T05:00:00.000Z",
            "paths": [{
                "kind": "leap",
                "nodes": ["n1", "n2"],
                "links": [
                    {"from": "n1", "to": "n2", "why": "同色呼应", "tag": "色彩"},
                    {"from": "n1", "to": "zzz", "why": "编的", "tag": "x"}
                ]
            }]
        });
        let ev = sanitize_evaluation(&raw, &ids(), 0, "tree").expect("应通过");
        assert_eq!(ev["at"], "2026-10-18T05:00:00.000Z");
        let links = ev["paths"][0]["links"].as_array().unwrap();
        assert_eq!(links.len(), 1, "指向不存在节点的 link 应被剔除");
        assert_eq!(links[0]["tag"], "色彩");
    }
}

#[cfg(test)]
mod topic_name_tests {
    use super::safe_topic_name;

    #[test]
    fn blocks_path_traversal() {
        // 实测过这条能写到数据目录之外，必须被拦住
        let s = safe_topic_name("..\\..\\_probe");
        assert!(!s.contains('\\') && !s.contains('/'));
        assert!(!s.contains("..\\") && !s.contains("../"));
    }

    #[test]
    fn blocks_absolute_path() {
        let s = safe_topic_name("C://Windows//Temp//x");
        assert!(!s.contains(':') && !s.contains('\\'));
        let s2 = safe_topic_name("/etc/passwd");
        assert!(!s2.contains('/'));
    }

    #[test]
    fn strips_trailing_dots_and_spaces() {
        assert_eq!(safe_topic_name("脑暴..."), "脑暴");
        assert_eq!(safe_topic_name("脑暴   "), "脑暴");
    }

    #[test]
    fn escapes_windows_device_names() {
        assert_eq!(safe_topic_name("CON"), "_CON");
        assert_eq!(safe_topic_name("nul"), "_nul");
        assert_eq!(safe_topic_name("COM1"), "_COM1");
        // 普通名字不受影响
        assert_eq!(safe_topic_name("示例脑暴"), "示例脑暴");
    }

    #[test]
    fn empty_and_control_chars() {
        assert_eq!(safe_topic_name("   "), "");
        let s = safe_topic_name("a\u{0}b\tc");
        assert!(!s.contains('\u{0}') && !s.contains('\t'));
    }
}

// ---------- 测试：pending 标记的时间戳与过期清理 ----------

#[cfg(test)]
mod pending_tests {
    use super::*;

    fn tmp_state(label: &str) -> (AppState, PathBuf) {
        let dir = std::env::temp_dir().join(format!("smt_pending_{label}_{}", now_ms()));
        let _ = fs::create_dir_all(&dir);
        (AppState::new(dir.clone()), dir)
    }

    #[test]
    fn truthy_forms() {
        assert!(node_is_pending(&json!({ "pending": true })));
        assert!(node_is_pending(&json!({ "pending": "true" })));
        assert!(!node_is_pending(&json!({ "pending": false })));
        assert!(!node_is_pending(&json!({})));
    }

    #[test]
    fn patch_stamps_and_clears_pending_at() {
        let (state, dir) = tmp_state("stamp");
        let gp = dir.join("graph.json");
        write_json_atomic(
            &gp,
            &json!({"topic":"t","nodes":[{"id":"root","parent":null,"label":"根"}]}),
        )
        .unwrap();

        let mut on = Map::new();
        on.insert("pending".into(), json!(true));
        patch_graph_node(&state, "root", &on).unwrap();
        let g = read_json_file(&gp).unwrap().1;
        assert_eq!(g["nodes"][0]["pending"], json!(true));
        assert!(g["nodes"][0]["pendingAt"].as_u64().unwrap() > 0);

        let mut off = Map::new();
        off.insert("pending".into(), json!(false));
        patch_graph_node(&state, "root", &off).unwrap();
        let g2 = read_json_file(&gp).unwrap().1;
        assert!(g2["nodes"][0].get("pending").is_none());
        assert!(g2["nodes"][0].get("pendingAt").is_none());
    }

    #[test]
    fn force_clear_wipes_dead_markers() {
        let (state, dir) = tmp_state("force");
        let gp = dir.join("graph.json");
        write_json_atomic(
            &gp,
            &json!({"topic":"t","nodes":[
                {"id":"root","parent":null,"label":"根"},
                {"id":"a","parent":"root","label":"甲","pending":true,"pendingAt":1u64}
            ]}),
        )
        .unwrap();
        assert_eq!(clear_stale_pending(&state, true), 1);
        let g = read_json_file(&gp).unwrap().1;
        assert!(g["nodes"][1].get("pending").is_none());
        assert!(g["nodes"][1].get("pendingAt").is_none());
        // 幂等：没有残留时不应重复计数
        assert_eq!(clear_stale_pending(&state, true), 0);
    }

    #[test]
    fn keeps_fresh_pending() {
        let (state, dir) = tmp_state("fresh");
        let gp = dir.join("graph.json");
        write_json_atomic(
            &gp,
            &json!({"topic":"t","nodes":[
                {"id":"root","parent":null,"label":"根"},
                {"id":"a","parent":"root","label":"甲","pending":true,"pendingAt": now_ms() as u64}
            ]}),
        )
        .unwrap();
        // 刚打上的标记不能清：用户可能正在等生成
        assert_eq!(clear_stale_pending(&state, false), 0);
        let g = read_json_file(&gp).unwrap().1;
        assert!(g["nodes"][1].get("pending").is_some());
    }
}

// ---------- 测试：队列写回的出队行为 ----------

#[cfg(test)]
mod queue_tests {
    use super::*;

    fn setup(label: &str, graph: Value) -> (AppState, PathBuf) {
        let dir = std::env::temp_dir().join(format!("smt_queue_{label}_{}", now_ms()));
        let _ = fs::create_dir_all(&dir);
        write_json_atomic(&dir.join("graph.json"), &graph).unwrap();
        (AppState::new(dir.clone()), dir)
    }

    #[test]
    fn drops_job_when_target_node_is_gone() {
        // 目标节点在生成期间被删：必须出队，否则这条会永远堵在队首
        let (state, dir) = setup(
            "gone",
            json!({"topic":"t","nodes":[{"id":"root","parent":null,"label":"根"}]}),
        );
        append_jsonl(
            &dir.join("pending.jsonl"),
            &json!({"id":"q1","type":"expand","nodeId":"gone"}),
        )
        .unwrap();
        let r = queue_consume(
            &state,
            &json!({"requestId":"q1","type":"expand","nodeId":"gone","branches":[{"label":"x"}]}),
            "http",
        );
        assert!(r.is_err());
        assert_eq!(count_jsonl(&dir.join("pending.jsonl")), 0);
    }

    /// 链式结构测试：7 级一条线。原来只展开两层，第 4 级之后的节点会被静默丢掉。
    #[test]
    fn new_topic_keeps_deep_chain() {
        let dir = std::env::temp_dir().join(format!("smt_chain_{}", now_ms()));
        let _ = fs::create_dir_all(&dir);
        let state = AppState::new(dir.clone());

        let mut leaf = json!({"label":"第7步","detail":"七"});
        for i in (1..7).rev() {
            leaf = json!({"label": format!("第{i}步"), "detail": "..", "children": [leaf]});
        }
        append_jsonl(&state.queue_path(), &json!({"id":"q1","type":"new-topic"})).unwrap();

        let r = queue_consume(
            &state,
            &json!({"requestId":"q1","type":"new-topic","topic":"链",
                    "structure":"chain","branches":[leaf]}),
            "http",
        )
        .unwrap();
        assert_eq!(r["added"], json!(7), "7 级链必须全部落盘");
        let g = read_json_file(&state.current_graph_path()).unwrap().1;
        let nodes = g["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 8);                 // root + 7
        assert_eq!(g["structure"], json!("chain"));
        // 每一层都只有一个孩子，且父指针连成一条线
        let mut cur = "root";
        for _ in 0..7 {
            let kids: Vec<_> = nodes.iter()
                .filter(|n| n.get("parent").and_then(|p| p.as_str()) == Some(cur))
                .collect();
            assert_eq!(kids.len(), 1, "{cur} 下应该只有一个分支");
            cur = kids[0]["id"].as_str().unwrap();
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_branches_dequeue_without_error() {
        // 分支全和已有子节点重名：不算失败，added:0 正常出队，并清掉流光
        let (state, dir) = setup(
            "dup",
            json!({"topic":"t","nodes":[
                {"id":"root","parent":null,"label":"根","pending":true,"pendingAt": 1u64},
                {"id":"a","parent":"root","label":"甲"}
            ]}),
        );
        append_jsonl(
            &dir.join("pending.jsonl"),
            &json!({"id":"q2","type":"expand","nodeId":"root"}),
        )
        .unwrap();
        let r = queue_consume(
            &state,
            &json!({"requestId":"q2","type":"expand","nodeId":"root","branches":[{"label":"甲"}]}),
            "http",
        )
        .unwrap();
        assert_eq!(r["added"], json!(0));
        assert_eq!(count_jsonl(&dir.join("pending.jsonl")), 0);
        let g = read_json_file(&dir.join("graph.json")).unwrap().1;
        assert!(g["nodes"][0].get("pending").is_none());
    }
}

#[cfg(test)]
mod poll_tests {
    //! 「AI 只查一次就收工」的兜底判定。
    //! 这是软件层的地基：提示词写死了轮询铁律，但换哪个 AI 都可能不按它做，
    //! 所以状态必须能从「有没有真的在拉队列」里读出来，而不是相信它自称在线。
    use super::*;

    const T0: u128 = 1_000_000;

    /// 真实链路：外部 AI 只调了一次探活接口（心跳新鲜、灯是绿的），
    /// 但从没拉过队列，队列里压着用户的请求 —— 必须报 stalled。
    #[test]
    fn agent_status_flags_an_ai_that_only_checked_once() {
        use std::sync::atomic::Ordering::Relaxed;
        let dir = std::env::temp_dir().join(format!("smt_poll_{}", now_ms()));
        let _ = fs::create_dir_all(&dir);
        let state = AppState::new(dir.clone());
        // 这条链路模拟「用户选了外部 AI」：只有这个模式下外部心跳才参与状态判定
        crate::llm::set_engine(&dir, "external");

        write_heartbeat(&state, false, "http");            // 刚探活：人还连着
        append_jsonl(&state.queue_path(), &json!({"id":"q1","type":"expand"})).unwrap();
        LAST_POLL_MS.store(0, Relaxed);                    // 从没拉过队列
        LAST_TAKE_MS.store(0, Relaxed);
        QUEUE_SINCE_MS.store((now_ms() - 20_000) as u64, Relaxed);  // 这条已经等了 20 秒

        let st = agent_status(&state, 3210);
        assert_eq!(st["status"], json!("online"), "心跳新鲜 → 灯是绿的（所以才骗人）");
        assert_eq!(st["polling"], json!(false));
        assert_eq!(st["stalled"], json!(true));
        assert!(st["queueWaitMs"].as_u64().unwrap() >= 20_000);

        // 它回来拉一次队列就该恢复正常
        note_poll();
        let st = agent_status(&state, 3210);
        assert_eq!(st["polling"], json!(true));
        assert_eq!(st["stalled"], json!(false));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fresh_poll_means_polling() {
        // 3 秒前刚拉过队列 → 正常值守
        let v = poll_verdict(T0 + 3000, T0, 0, 2, T0 - 60_000, true, false);
        assert!(v.polling);
        assert!(!v.stalled);
    }

    #[test]
    fn stopped_after_one_check_is_flagged() {
        // 典型故障：接上后拉过一次队列就收工。60 秒没动静、队列里压着 2 条
        let v = poll_verdict(T0 + 60_000, T0, 0, 2, T0 + 1_000, true, false);
        assert!(!v.polling);
        assert!(v.stalled, "连上了却不取任务，必须报出来");
        assert_eq!(v.queue_wait, 59_000);
    }

    #[test]
    fn long_generation_is_not_a_stall() {
        // 取走一条后闷头生成 60 秒：不拉队列是正常的，别误报
        let v = poll_verdict(T0 + 60_000, T0 - 30_000, T0 + 5_000, 1, T0 + 5_000, true, false);
        assert!(v.polling);
        assert!(!v.stalled);

        // 自己声明了 busy 也一样
        let v = poll_verdict(T0 + 100_000, 0, 0, 3, T0, true, true);
        assert!(v.polling);
        assert!(!v.stalled);
    }

    #[test]
    fn empty_queue_never_stalls() {
        // 队列是空的，没人拉也不算问题——没活可干
        let v = poll_verdict(T0 + 600_000, 0, 0, 0, 0, true, false);
        assert!(!v.polling);
        assert!(!v.stalled);
        assert_eq!(v.queue_wait, 0);
    }

    #[test]
    fn no_external_agent_means_no_stall_alarm() {
        // 外部 AI 根本没接：状态灯本来就不是绿的，别再叠一个「没在取任务」
        let v = poll_verdict(T0 + 600_000, 0, 0, 5, T0, false, false);
        assert!(!v.polling);
        assert!(!v.stalled);
    }

    #[test]
    fn stall_needs_a_moment_of_silence() {
        // 队列刚进来 3 秒、AI 上一轮轮询是 8 秒前：还不到报警的时候
        let v = poll_verdict(T0 + 10_000, T0 + 2_000, 0, 1, T0 + 7_000, true, false);
        assert!(v.polling);
        assert!(!v.stalled);

        // 同样 1 条活，但压了 20 秒没人取
        let v = poll_verdict(T0 + 25_000, T0, 0, 1, T0 + 5_000, true, false);
        assert!(!v.polling);
        assert!(v.stalled);
    }
}

#[cfg(test)]
mod watch_prompt_tests {
    //! 值守任务书是「软件兜住 AI 收工」的最终交付物：
    //! 用户复制走、派给子智能体，对方不读文档也能照做。所以它必须自洽——
    //! 地址对、循环命令在、四种写回格式齐全、并且明确写着「别问需要我做什么」。
    use super::*;

    #[test]
    fn watch_prompt_is_self_contained() {
        let p = build_watch_prompt(3210);
        assert!(p.contains("http://127.0.0.1:3210"), "看板地址必须在里面");
        assert!(p.contains("--tag"), "要提醒每轮换 tag（避开重复调用检测）");
        assert!(p.contains("/api/queue/consume"));
        assert!(p.contains("/api/chat/reply"));
        assert!(p.contains("/api/meta"));
        assert!(p.contains("不要问「需要我做什么」"));
        assert!(p.contains("JOB"), "要说明有活时脚本输出什么");
        assert!(p.contains("IDLE"), "要说明没活时输出什么，否则它会把空队列当结束");
        assert!(p.contains("绝不调用 /api/queue/clear"), "红线必须写死");
    }

    #[test]
    fn connect_command_points_at_watch_prompt() {
        // 连接命令要自己把「守不住就派子智能体」说清楚，不能指望用户去读 README
        let dir = std::env::temp_dir().join(format!("smt_cc_{}", now_ms()));
        let _ = fs::create_dir_all(&dir);
        let state = AppState::new(dir.clone());
        let cmd = build_connect_command(&state, 4321);
        assert!(cmd.contains("http://127.0.0.1:4321"));
        assert!(cmd.contains("/api/watch-prompt"));
        assert!(cmd.contains("子智能体"));
        assert!(cmd.contains("--tag"), "要提醒每轮换 tag");
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod event_tests {
    use super::*;

    /// 事件日志只用于排查，不能无限膨胀：超过上限后只留最近若干行。
    #[test]
    fn event_log_is_capped() {
        let dir = std::env::temp_dir().join(format!("smt_event_{}", now_ms()));
        let _ = fs::create_dir_all(&dir);
        let state = AppState::new(dir.clone());

        let mut big = String::new();
        for i in 0..3000 {
            big.push_str(&json!({"i": i, "pad": "x".repeat(400)}).to_string());
            big.push('\n');
        }
        fs::write(state.event_path(), big).unwrap();
        append_event(&state, &json!({"ts":"now","type":"probe"})).unwrap();

        let text = fs::read_to_string(state.event_path()).unwrap();
        let lines = text.lines().filter(|l| !l.trim().is_empty()).count();
        assert!(lines <= EVENT_KEEP_LINES, "lines={lines}");
        assert!(text.len() < EVENT_MAX_BYTES as usize, "size={}", text.len());
        assert!(
            text.lines().last().unwrap().contains("probe"),
            "刚写入的那条必须保留"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
