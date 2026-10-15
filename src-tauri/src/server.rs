// StellateMind HTTP 服务：serve.js 的 Rust 移植。
// 零模型调用、零 API Key —— 服务只负责 API（图 / 队列 / 主题 / 状态）。
// 与 serve.js 的差异：
//   1. 所有响应带 CORS 头（桌面窗口 origin 是 tauri://，需要跨域访问本服务）
//   2. 新增 POST /api/queue/consume：写回协议的幂等 HTTP 通道（原 process-queue.js 职责）
//   3. 静态页面不再由本服务提供（桌面窗口加载内嵌 dist；浏览器形态由 exe 承担）
use crate::store::*;
use serde_json::{json, Value};
use std::io::Read;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use tiny_http::{Header, Method, Response, Server};

static ACTIVE_PORT: AtomicU16 = AtomicU16::new(0);

pub fn active_port() -> u16 {
    ACTIVE_PORT.load(Ordering::Relaxed)
}

fn cors_headers() -> Vec<Header> {
    vec![
        Header::from_bytes(&b"Access-Control-Allow-Origin"[..], &b"*"[..]).unwrap(),
        Header::from_bytes(&b"Access-Control-Allow-Headers"[..], &b"Content-Type"[..]).unwrap(),
        Header::from_bytes(&b"Access-Control-Allow-Methods"[..], &b"GET, POST, OPTIONS"[..]).unwrap(),
    ]
}

fn json_response(code: u16, value: &Value) -> Response<std::io::Cursor<Vec<u8>>> {
    let body = serde_json::to_string(value).unwrap_or_else(|_| "{}".into());
    let mut resp = Response::from_string(body).with_status_code(code);
    for h in cors_headers() {
        resp = resp.with_header(h);
    }
    resp
}

/// 绑定端口（3210 起步顺延 20 次），并启动 4 个 worker 线程；返回实际端口
pub fn start_server(state: Arc<AppState>) -> Result<u16, String> {
    let mut port = 3210u16;
    let server = loop {
        match Server::http(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(_) if port < 3230 => port += 1,
            Err(e) => return Err(format!("无法绑定本地端口: {e}")),
        }
    };
    ACTIVE_PORT.store(port, Ordering::Relaxed);
    let server = Arc::new(server);
    for _ in 0..4 {
        let s = Arc::clone(&server);
        let st = Arc::clone(&state);
        std::thread::spawn(move || worker_loop(&st, &s));
    }
    Ok(port)
}

fn worker_loop(state: &Arc<AppState>, server: &Arc<Server>) {
    loop {
        let request = match server.recv() {
            Ok(r) => r,
            Err(_) => continue,
        };
        handle_request(state, request);
    }
}

fn read_body(request: &mut tiny_http::Request) -> Value {
    let mut buf = Vec::new();
    let mut reader = request.as_reader().take(2 * 1024 * 1024);
    let _ = reader.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    serde_json::from_str(&text).unwrap_or_else(|_| {
        if text.trim().is_empty() {
            json!({})
        } else {
            json!({ "raw": text })
        }
    })
}

fn handle_request(state: &Arc<AppState>, mut request: tiny_http::Request) {
    let method = request.method().clone();
    let url = request.url().to_string();
    let path = url.split('?').next().unwrap_or("/").to_string();

    if method == Method::Options {
        let mut resp = Response::empty(204);
        for h in cors_headers() {
            resp = resp.with_header(h);
        }
        let _ = request.respond(resp);
        return;
    }

    let outcome = route(state, &method, &path, || read_body(&mut request));
    let (code, value) = match outcome {
        Ok(v) => (200, v),
        Err((c, e)) => (c, json!({ "ok": false, "error": e })),
    };
    let _ = request.respond(json_response(code, &value));
}

fn route(
    state: &Arc<AppState>,
    method: &Method,
    path: &str,
    body: impl FnOnce() -> Value,
) -> Result<Value, (u16, String)> {
    let port = active_port();

    // ---- GET ----
    if method == &Method::Get {
        match path {
            "/" | "/index.html" => {
                return Ok(json!({
                    "ok": true,
                    "app": "StellateMind",
                    "mode": "desktop",
                    "hint": "看板在桌面窗口中运行；AI 请使用 /api/*。GET /api/health 核对环境。"
                }));
            }
            "/api/graph" => {
                let gp = state.current_graph_path();
                let cur = state.current_topic();
                let qc = count_jsonl(&state.queue_path());
                return match read_json_file(&gp) {
                    Some((mtime, graph)) => Ok(json!({
                        "ok": true,
                        "mtime": mtime,
                        "graph": graph,
                        "current": cur,
                        "queueCount": qc,
                        "eventCount": count_jsonl(&state.event_path())
                    })),
                    None => Ok(json!({
                        "ok": false,
                        "mtime": 0,
                        "error": format!("not found: {}", gp.display()),
                        "queueCount": qc,
                        "current": cur
                    })),
                };
            }
            "/api/topics" => {
                let topics_dir = state.topics_dir();
                let cur = state.current_topic();
                let mut list: Vec<Value> = Vec::new();
                if let Ok(rd) = std::fs::read_dir(&topics_dir) {
                    for entry in rd.flatten() {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if !name.ends_with(".json") {
                            continue;
                        }
                        let name = name.trim_end_matches(".json").to_string();
                        let fp = topics_dir.join(format!("{name}.json"));
                        let (_mtime, val) = read_json_file(&fp).unwrap_or((0, Value::Null));
                        let node_count = val
                            .get("nodes")
                            .and_then(|n| n.as_array())
                            .map(|a| a.len())
                            .unwrap_or(0);
                        let updated = val
                            .get("updatedAt")
                            .and_then(|u| u.as_str())
                            .map(String::from)
                            .unwrap_or_default();
                        let created = val
                            .get("createdAt")
                            .and_then(|u| u.as_str())
                            .map(String::from);
                        list.push(json!({
                            "name": name,
                            "nodeCount": node_count,
                            "updatedAt": updated,
                            "createdAt": created,
                            "isCurrent": name == cur
                        }));
                    }
                }
                list.sort_by(|a, b| {
                    let ka = a.get("updatedAt").and_then(|u| u.as_str()).unwrap_or("");
                    let kb = b.get("updatedAt").and_then(|u| u.as_str()).unwrap_or("");
                    kb.cmp(ka)
                });
                return Ok(json!({
                    "ok": true,
                    "current": cur,
                    "topicsDir": topics_dir.display().to_string(),
                    "topics": list
                }));
            }
            "/api/queue" => {
                return Ok(json!({
                    "ok": true,
                    "items": read_jsonl(&state.queue_path(), Some(200))
                }));
            }
            "/api/agent-status" => {
                let mut v = agent_status(state, port);
                // 兜底模型开关：前端据此把「离线」细分为「未连接但有兜底」
                if let Some(obj) = v.as_object_mut() {
                    obj.insert(
                        "fallback".into(),
                        json!(crate::llm::is_enabled(&state.data_dir)),
                    );
                }
                return Ok(v);
            }
            "/api/health" => {
                let gp = state.current_graph_path();
                let (g_ok, node_count) = match read_json_file(&gp) {
                    Some((_, v)) => (
                        true,
                        v.get("nodes").and_then(|n| n.as_array()).map(|a| a.len()).unwrap_or(0),
                    ),
                    None => (false, 0),
                };
                let model = crate::llm::load_config(&state.data_dir)
                    .map(|c| c.model)
                    .unwrap_or_else(|| "未配置".into());
                return Ok(json!({
                    "ok": true,
                    "port": port,
                    "workDir": state.data_dir.display().to_string(),
                    "topicsDir": state.topics_dir().display().to_string(),
                    "graphPath": gp.display().to_string(),
                    "current": state.current_topic(),
                    "queuePath": state.queue_path().display().to_string(),
                    "eventPath": state.event_path().display().to_string(),
                    "graphOk": g_ok,
                    "nodeCount": node_count,
                    "queueCount": count_jsonl(&state.queue_path()),
                    "eventCount": count_jsonl(&state.event_path()),
                    "generating": GENERATING.load(Ordering::Relaxed),
                    "model": model
                }));
            }
            _ => {}
        }
    }

    // ---- POST ----
    if method == &Method::Post {
        let payload = body();
        match path {
            "/api/topic" => {
                let name = payload
                    .get("name")
                    .and_then(|n| n.as_str())
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();
                if name.is_empty() {
                    return Err((400, "name 必填".into()));
                }
                let fp = state.topics_dir().join(format!("{name}.json"));
                if !fp.exists() {
                    return Err((404, "主题不存在".into()));
                }
                state.set_current(&name);
                return Ok(json!({ "ok": true, "current": name }));
            }
            "/api/topic/new" => {
                let name = payload
                    .get("name")
                    .and_then(|n| n.as_str())
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();
                if name.is_empty() {
                    return Err((400, "name 必填".into()));
                }
                let fp = state.topics_dir().join(format!("{name}.json"));
                if fp.exists() {
                    return Err((409, "主题已存在".into()));
                }
                let graph = empty_graph(&name);
                write_json_atomic(&fp, &graph).map_err(|e| (500, e))?;
                state.set_current(&name);
                return Ok(json!({ "ok": true, "current": name, "graph": graph }));
            }
            "/api/topic/delete" => {
                let name = payload
                    .get("name")
                    .and_then(|n| n.as_str())
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();
                if name.is_empty() {
                    return Err((400, "name 必填".into()));
                }
                let fp = state.topics_dir().join(format!("{name}.json"));
                if !fp.exists() {
                    return Err((404, "主题不存在".into()));
                }
                let was_current = state.current_topic() == name;
                std::fs::remove_file(&fp).map_err(|e| (500, e.to_string()))?;
                let mut current = state.current_topic();
                if was_current {
                    // 删掉的是当前主题：切到最近更新的其他主题，没有则清空
                    let mut rest: Vec<(String, String)> = Vec::new();
                    if let Ok(rd) = std::fs::read_dir(state.topics_dir()) {
                        for e in rd.flatten() {
                            let fname = e.file_name().to_string_lossy().to_string();
                            if !fname.ends_with(".json") {
                                continue;
                            }
                            let n = fname.trim_end_matches(".json").to_string();
                            let updated = read_json_file(&state.topics_dir().join(&fname))
                                .and_then(|(_, v)| {
                                    v.get("updatedAt")
                                        .and_then(|u| u.as_str())
                                        .map(String::from)
                                })
                                .unwrap_or_default();
                            rest.push((n, updated));
                        }
                    }
                    rest.sort_by(|a, b| b.1.cmp(&a.1));
                    current = rest.first().map(|(n, _)| n.clone()).unwrap_or_default();
                    state.set_current(&current);
                }
                return Ok(json!({ "ok": true, "deleted": name, "current": current }));
            }
            "/api/queue" => {
                let mut item = payload;
                if item.get("id").is_none() {
                    if let Some(obj) = item.as_object_mut() {
                        let id = format!(
                            "q_{:x}_{}",
                            now_ms() as u64,
                            random_suffix()
                        );
                        obj.insert("ts".into(), json!(now_iso()));
                        obj.insert("id".into(), json!(id));
                    }
                }
                let id = item
                    .get("id")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                append_jsonl(&state.queue_path(), &item).map_err(|e| (500, e))?;
                let total = count_jsonl(&state.queue_path());
                return Ok(json!({ "ok": true, "item": item, "total": total, "id": id }));
            }
            "/api/queue/clear" => {
                write_text_atomic(&state.queue_path(), "").map_err(|e| (500, e))?;
                return Ok(json!({ "ok": true, "total": 0 }));
            }
            "/api/generate" => {
                return crate::brainstorm::generate(state, &payload);
            }
            "/api/chat" => {
                return crate::brainstorm::chat(state, &payload);
            }
            "/api/queue/consume" => {
                return queue_consume(state, &payload);
            }
            "/api/meta" => {
                let gp = state.current_graph_path();
                let mut graph = match read_json_file(&gp) {
                    Some((_, v)) if v.is_object() => v,
                    _ => empty_graph(&state.current_topic()),
                };
                if let Some(obj) = payload.as_object() {
                    if let Some(gobj) = graph.as_object_mut() {
                        for (k, v) in obj {
                            if k == "nodes" {
                                continue;
                            }
                            gobj.insert(k.clone(), v.clone());
                        }
                    }
                }
                graph["updatedAt"] = json!(now_iso());
                write_json_atomic(&gp, &graph).map_err(|e| (500, e))?;
                return Ok(json!({ "ok": true, "graph": graph }));
            }
            "/api/graph/patch" => {
                let node_id = payload
                    .get("nodeId")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_string();
                if node_id.is_empty() {
                    return Err((400, "nodeId required".into()));
                }
                let patch = payload
                    .get("patch")
                    .and_then(|p| p.as_object())
                    .cloned()
                    .unwrap_or_default();
                let graph = patch_graph_node(state, &node_id, &patch)?;
                return Ok(json!({ "ok": true, "graph": graph }));
            }
            "/api/graph/delete" => {
                let node_id = payload
                    .get("nodeId")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_string();
                if node_id.is_empty() {
                    return Err((400, "nodeId 必填".into()));
                }
                let removed = delete_subtree(state, &node_id)?;
                return Ok(json!({ "ok": true, "removed": removed }));
            }
            "/api/event" => {
                let mut event = payload;
                if let Some(obj) = event.as_object_mut() {
                    obj.entry("ts".to_string())
                        .or_insert_with(|| json!(now_iso()));
                    obj.entry("source".to_string())
                        .or_insert_with(|| json!("view"));
                }
                append_jsonl(&state.event_path(), &event).map_err(|e| (500, e))?;
                let count = count_jsonl(&state.event_path());
                return Ok(json!({ "ok": true, "event": event, "eventCount": count }));
            }
            "/api/heartbeat" => {
                let busy = payload
                    .get("busy")
                    .and_then(|b| b.as_bool())
                    .unwrap_or(false);
                write_heartbeat(state, busy, "http");
                let (ts, _) = read_heartbeat_ts(state);
                return Ok(json!({
                    "ok": true,
                    "heartbeat": { "ts": ts, "iso": now_iso(), "busy": busy }
                }));
            }
            _ => {}
        }
    }

    Err((404, "Not found".into()))
}

fn read_heartbeat_ts(state: &AppState) -> (u64, bool) {
    match std::fs::read_to_string(state.heartbeat_path()) {
        Ok(t) => {
            if let Ok(v) = serde_json::from_str::<Value>(&t) {
                (
                    v.get("ts").and_then(|x| x.as_u64()).unwrap_or(0),
                    v.get("busy").and_then(|x| x.as_bool()).unwrap_or(false),
                )
            } else {
                (0, false)
            }
        }
        Err(_) => (0, false),
    }
}

fn random_suffix() -> String {
    // 轻量随机：时间 + 地址熵，队列 id 唯一性足够（与 serve.js 的 Math.random 同级别）
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("{:x}", t ^ (std::process::id() << 8))
}
