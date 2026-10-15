// StellateMind 数据层：图 / 队列 / 心跳 / 主题的读写与校验。
// 从 serve.js + process-queue.js 移植，语义保持一致：
//   原子写（tmp + rename）、label≤40 / detail≤120 截断、单根校验、
//   new-topic 覆盖保护、requestId 幂等出队、pending 清除。
use serde_json::{json, Map, Value};
use std::fs;
use std::io::Write as IoWrite;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_LABEL_CHARS: usize = 40;
pub const MAX_DETAIL_CHARS: usize = 120;
const HEARTBEAT_FRESH_MS: u128 = 9000;
const BUSY_HOLD_MS: u128 = 120_000;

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
}

impl AppState {
    pub fn new(data_dir: PathBuf) -> Self {
        let current = fs::read_to_string(data_dir.join("current.txt"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        AppState {
            data_dir,
            current: Mutex::new(current),
            write_lock: Mutex::new(()),
        }
    }

    pub fn topics_dir(&self) -> PathBuf {
        self.data_dir.join("topics")
    }
    #[allow(dead_code)]
    pub fn exports_dir(&self) -> PathBuf {
        self.data_dir.join("exports")
    }
    pub fn current_topic(&self) -> String {
        self.current.lock().unwrap().clone()
    }
    pub fn set_current(&self, topic: &str) {
        *self.current.lock().unwrap() = topic.to_string();
        let _ = fs::write(self.data_dir.join("current.txt"), topic);
    }
    /// 目标图文件：有主题名 → topics/<主题>.json；无 → 旧版单主题 graph.json
    pub fn graph_path_for(&self, topic: Option<&str>) -> PathBuf {
        match topic {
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
    let tmp = path.with_extension(format!(
        "tmp-{}",
        std::process::id()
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

pub fn append_jsonl(path: &Path, item: &Value) -> Result<(), String> {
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

pub fn write_heartbeat(state: &AppState, busy: bool, source: &str) {
    let rec = json!({
        "ts": now_ms() as u64,
        "iso": now_iso(),
        "busy": busy,
        "source": source
    });
    let _ = write_text_atomic(&state.heartbeat_path(), &rec.to_string());
}

fn read_heartbeat(state: &AppState) -> (u128, bool, String) {
    match fs::read_to_string(state.heartbeat_path()) {
        Ok(t) => match serde_json::from_str::<Value>(&t) {
            Ok(v) => (
                v.get("ts").and_then(|x| x.as_u64()).unwrap_or(0) as u128,
                v.get("busy").and_then(|x| x.as_bool()).unwrap_or(false),
                v.get("source")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
            ),
            Err(_) => (0, false, String::new()),
        },
        Err(_) => (0, false, String::new()),
    }
}

pub fn agent_status(state: &AppState, port: u16) -> Value {
    let now = now_ms();
    let (last, busy_flag, hb_source) = read_heartbeat(state);
    let hb_age = if last > 0 { now.saturating_sub(last) } else { 0 };
    let busy_held = busy_flag && last > 0 && hb_age < BUSY_HOLD_MS;
    // 「在线」只认外部 AI 的心跳：兜底值守自己打的心跳不算，
    // 否则桌面版会永远绿灯，看不出外部 AI 到底接没接。
    let online = last > 0 && hb_age < HEARTBEAT_FRESH_MS && hb_source != "fallback-llm";
    let status = if busy_held {
        "busy"
    } else if online {
        "online"
    } else {
        "offline"
    };
    let queue_len = count_jsonl(&state.queue_path());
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
        "connectCommand": build_connect_command(state, port)
    })
}

fn build_connect_command(state: &AppState, port: u16) -> String {
    let dir = state.data_dir.display().to_string();
    let url = format!("http://127.0.0.1:{port}");
    format!(
        "【StellateMind 看板连接请求】\n\
         看板地址：{url}（桌面版，窗口即看板；HTTP API 常驻同端口）\n\
         数据目录：{dir}\n\
         请按下面步骤连接：\n\
         1) GET {url}/api/health 核对数据目录与当前主题\n\
         2) GET {url}/api/queue 获取待生成请求（每条带唯一 id）\n\
         3) 生成内容后写回（推荐幂等通道）：\n\
            POST {url}/api/queue/consume {{\"requestId\":\"<队列项 id>\",\"type\":\"expand\",\"nodeId\":\"<节点>\",\"branches\":[{{\"label\":\"新分支\",\"detail\":\"一句话说明\"}}]}}\n\
            type=new-topic 时用 {{\"requestId\":\"..\",\"type\":\"new-topic\",\"topic\":\"主题名\",\"branches\":[...]}}；整块重做需 \"replace\":true\n\
         4) 不走队列的直接改图：POST {url}/api/graph/patch（新建节点必须 patch.create=true）\n\
         完成后把主题名与新增分支告知用户。"
    )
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
                if k == "parent" || k == "label" {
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
                if k == "label" || k == "detail" {
                    continue;
                }
                obj.insert(k.clone(), v.clone());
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
pub fn queue_consume(state: &AppState, result: &Value) -> Result<Value, (u16, String)> {
    let _guard = state.write_lock.lock().unwrap();
    write_heartbeat(state, true, "queue-consume");

    let req_type = result
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string();
    if req_type != "expand" && req_type != "new-topic" {
        write_heartbeat(state, false, "queue-consume");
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
            write_heartbeat(state, false, "queue-consume");
            return Ok(json!({
                "ok": true, "skip": true,
                "message": format!("请求 {rid} 已不在队列中（已处理过），未重复写入")
            }));
        }
        if let Some(m) = &matched {
            let mt = m.get("type").and_then(|t| t.as_str()).unwrap_or("");
            if !mt.is_empty() && mt != req_type {
                write_heartbeat(state, false, "queue-consume");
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
        let name = clean_text(result.get("topic").cloned().unwrap_or(Value::Null), MAX_LABEL_CHARS);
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
                write_heartbeat(state, false, "queue-consume");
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
            write_heartbeat(state, false, "queue-consume");
            return Err((400, format!("图文件不存在: {}（主题「{topic}」）", graph_path.display())));
        }
        match read_json_file(&graph_path) {
            Some((_, v)) => v,
            None => {
                write_heartbeat(state, false, "queue-consume");
                return Err((500, "图文件解析失败".into()));
            }
        }
    };
    if graph.get("nodes").and_then(|n| n.as_array()).is_none() {
        write_heartbeat(state, false, "queue-consume");
        return Err((400, "图结构异常：nodes 不是数组".into()));
    }

    let stamp = format!("{:x}", now_ms() as u64);
    let branches = result.get("branches").and_then(|b| b.as_array()).cloned().unwrap_or_default();
    let added;
    let mut skipped = 0usize;

    if req_type == "new-topic" {
        let valid: Vec<Value> = branches
            .iter()
            .filter(|b| !clean_text(b.get("label").cloned().unwrap_or(Value::Null), MAX_LABEL_CHARS).is_empty())
            .cloned()
            .collect();
        skipped += branches.len() - valid.len();
        if valid.is_empty() {
            write_heartbeat(state, false, "queue-consume");
            return Err((400, "new-topic 必须提供至少一个带非空 label 的 branches".into()));
        }
        let name = clean_text(result.get("topic").cloned().unwrap_or(Value::Null), MAX_LABEL_CHARS);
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
            let bid = format!("g{stamp}-{i}");
            new_nodes.push(json!({
                "id": bid, "parent": "root",
                "label": clean_text(b.get("label").cloned().unwrap_or(Value::Null), MAX_LABEL_CHARS),
                "detail": clean_text(b.get("detail").cloned().unwrap_or(Value::Null), MAX_DETAIL_CHARS),
                "favorite": false
            }));
            if let Some(kids) = b.get("children").and_then(|c| c.as_array()) {
                for (j, c) in kids.iter().enumerate() {
                    let cl = clean_text(c.get("label").cloned().unwrap_or(Value::Null), MAX_LABEL_CHARS);
                    if cl.is_empty() {
                        skipped += 1;
                        continue;
                    }
                    new_nodes.push(json!({
                        "id": format!("{bid}-{j}"), "parent": bid, "label": cl,
                        "detail": clean_text(c.get("detail").cloned().unwrap_or(Value::Null), MAX_DETAIL_CHARS),
                        "favorite": false
                    }));
                }
            }
        }
        added = new_nodes.len() - 1;
        graph["topic"] = json!(name);
        graph["nodes"] = Value::Array(new_nodes);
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
                write_heartbeat(state, false, "queue-consume");
                return Err((400, format!("目标节点不存在: {node_id}")));
            }
        };
        let valid: Vec<&Value> = branches
            .iter()
            .filter(|b| !clean_text(b.get("label").cloned().unwrap_or(Value::Null), MAX_LABEL_CHARS).is_empty())
            .collect();
        skipped += branches.len() - valid.len();
        if valid.is_empty() {
            write_heartbeat(state, false, "queue-consume");
            return Err((400, "expand 必须提供至少一个带非空 label 的 branches".into()));
        }
        for (j, c) in valid.iter().enumerate() {
            nodes.push(json!({
                "id": format!("{node_id}-g{stamp}{j}"), "parent": node_id,
                "label": clean_text(c.get("label").cloned().unwrap_or(Value::Null), MAX_LABEL_CHARS),
                "detail": clean_text(c.get("detail").cloned().unwrap_or(Value::Null), MAX_DETAIL_CHARS),
                "favorite": false
            }));
        }
        added = valid.len();
        // 生成完成必须停止流光
        if let Some(obj) = nodes[ti].as_object_mut() {
            obj.remove("pending");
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
        write_heartbeat(state, false, "queue-consume");
        return Err((400, format!("写入后根节点数为 {roots}（应为 1），已中止，未写盘")));
    }

    graph["updatedAt"] = json!(now_iso());
    write_json_atomic(&graph_path, &graph).map_err(|e| {
        write_heartbeat(state, false, "queue-consume");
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

    write_heartbeat(state, false, "queue-consume");
    let total = graph.get("nodes").and_then(|n| n.as_array()).map(|a| a.len()).unwrap_or(0);
    Ok(json!({
        "ok": true, "added": added, "skipped": skipped,
        "remaining": remaining, "nodes": total
    }))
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
