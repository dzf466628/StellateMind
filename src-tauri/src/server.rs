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

/// 绑定端口（3210 起步顺延 20 次），启动单 worker 串行处理；返回实际端口。
/// 说明：tiny_http 0.12 多线程 accept 存在偶发请求解析错位（表现为随机 404），
/// 本地低并发场景单线程串行最稳，且天然为写回提供互斥语义。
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
    let st = Arc::clone(&state);
    let server = Arc::new(server);
    std::thread::spawn(move || worker_loop(&st, &server));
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
            "/api/trash" => {
                return Ok(json!({ "ok": true, "items": trash_list(state) }));
            }
            "/api/mcp/info" => {
                // MCP 设置界面数据源：启动命令、客户端配置 JSON、工具清单（单一注册表）
                let exe = std::env::current_exe()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                let tools: Vec<Value> = crate::mcp::TOOL_DEFS
                    .iter()
                    .map(|(name, desc)| json!({ "name": name, "description": desc }))
                    .collect();
                let config = json!({
                    "mcpServers": { "stellatemind": { "command": exe, "args": ["--mcp"] } }
                });
                return Ok(json!({
                    "ok": true,
                    "command": exe,
                    "args": ["--mcp"],
                    "configJson": serde_json::to_string_pretty(&config).unwrap_or_default(),
                    "tools": tools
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
                // 先入回收站（失败不阻塞删除）
                if let Some((_, data)) = read_json_file(&fp) {
                    let _ = trash_save(
                        state,
                        json!({ "type": "topic", "name": name, "data": data, "deletedAt": now_iso() }),
                    );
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
            "/api/trash/restore" => {
                let id = payload
                    .get("id")
                    .and_then(|i| i.as_str())
                    .unwrap_or("")
                    .to_string();
                let tp = state.trash_dir().join(format!("{id}.json"));
                if id.is_empty() || !tp.exists() {
                    return Err((404, "回收站项不存在".into()));
                }
                let (_, rec) = read_json_file(&tp).ok_or((500, "回收站记录损坏".into()))?;
                let rtype = rec.get("type").and_then(|t| t.as_str()).unwrap_or("");
                if rtype == "topic" {
                    // 主题恢复：同名冲突自动改名
                    let raw_name = rec
                        .get("name")
                        .and_then(|n| n.as_str())
                        .map(|s| s.trim().chars().take(40).collect::<String>())
                        .unwrap_or_default();
                    if raw_name.is_empty() {
                        return Err((400, "回收站记录缺少主题名".into()));
                    }
                    let mut name: String = raw_name
                        .chars()
                        .map(|c| match c {
                            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                            _ => c,
                        })
                        .collect();
                    if state.topics_dir().join(format!("{name}.json")).exists() {
                        name = format!("{}-恢复-{:x}", name, now_ms() as u64 & 0xffff);
                    }
                    let data = rec.get("data").cloned().unwrap_or(json!({}));
                    write_json_atomic(&state.topics_dir().join(format!("{name}.json")), &data)
                        .map_err(|e| (500, e))?;
                    state.set_current(&name);
                    let _ = std::fs::remove_file(&tp);
                    return Ok(json!({ "ok": true, "restored": name, "kind": "topic" }));
                }
                // 子树恢复：子树根挂回原父（原父不在则挂根），id 冲突的节点跳过
                let topic = rec
                    .get("topic")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string();
                let graph_path = state.graph_path_for(if topic.is_empty() { None } else { Some(&topic) });
                if !graph_path.exists() {
                    return Err((400, format!("原主题「{topic}」已不存在，无法恢复子树")));
                }
                let mut graph = read_json_file(&graph_path)
                    .map(|(_, v)| v)
                    .ok_or((500, "主题数据损坏".into()))?;
                let restore_parent = rec
                    .get("parentId")
                    .and_then(|p| p.as_str())
                    .filter(|p| find_node(&graph, p).is_some())
                    .unwrap_or("root")
                    .to_string();
                let node_id = rec
                    .get("nodeId")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_string();
                let empty = vec![];
                let rec_nodes = rec
                    .get("nodes")
                    .and_then(|n| n.as_array())
                    .unwrap_or(&empty);
                let mut restored = 0usize;
                {
                    let arr = graph
                        .get_mut("nodes")
                        .and_then(|n| n.as_array_mut())
                        .ok_or((500, "图结构异常".into()))?;
                    for n in rec_nodes {
                        let nid = n.get("id").and_then(|x| x.as_str()).unwrap_or("");
                        if arr
                            .iter()
                            .any(|g| g.get("id").and_then(|x| x.as_str()) == Some(nid))
                        {
                            continue; // id 冲突跳过
                        }
                        let mut node = n.clone();
                        if nid == node_id {
                            if let Some(o) = node.as_object_mut() {
                                o.insert("parent".into(), json!(restore_parent));
                            }
                        }
                        arr.push(node);
                        restored += 1;
                    }
                }
                if restored == 0 {
                    return Err((400, "没有可恢复的节点（id 全部冲突）".into()));
                }
                graph["updatedAt"] = json!(now_iso());
                write_json_atomic(&graph_path, &graph).map_err(|e| (500, e))?;
                let _ = std::fs::remove_file(&tp);
                let root_label = rec
                    .get("rootLabel")
                    .and_then(|r| r.as_str())
                    .unwrap_or("")
                    .to_string();
                return Ok(json!({
                    "ok": true, "restored": root_label, "kind": "subtree",
                    "topic": topic, "count": restored
                }));
            }
            "/api/trash/purge" => {
                let id = payload
                    .get("id")
                    .and_then(|i| i.as_str())
                    .unwrap_or("")
                    .to_string();
                let dir = state.trash_dir();
                let _ = std::fs::create_dir_all(&dir);
                if id == "all" {
                    let mut n = 0;
                    if let Ok(rd) = std::fs::read_dir(&dir) {
                        for e in rd.flatten() {
                            if e.file_name().to_string_lossy().ends_with(".json") {
                                let _ = std::fs::remove_file(e.path());
                                n += 1;
                            }
                        }
                    }
                    return Ok(json!({ "ok": true, "purged": "all", "count": n }));
                }
                let tp = dir.join(format!("{id}.json"));
                if id.is_empty() || !tp.exists() {
                    return Err((404, "回收站项不存在".into()));
                }
                std::fs::remove_file(&tp).map_err(|e| (500, e.to_string()))?;
                return Ok(json!({ "ok": true, "purged": id }));
            }
            "/api/llm/probe" => {
                let base_url = payload
                    .get("baseUrl")
                    .and_then(|b| b.as_str())
                    .unwrap_or("");
                let api_key = payload
                    .get("apiKey")
                    .and_then(|k| k.as_str())
                    .unwrap_or("");
                return Ok(crate::llm::probe(base_url, api_key));
            }
            "/api/mcp/test" => {
                // 自握手测试：拉起自身 --mcp 子进程做 initialize + tools/list，
                // 返回协议版本与工具清单（对齐 SpriteSheetTool 的「测试连接」）
                let exe = match std::env::current_exe() {
                    Ok(p) => p,
                    Err(e) => return Ok(json!({ "ok": false, "error": e.to_string() })),
                };
                let child = match std::process::Command::new(&exe)
                    .arg("--mcp")
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                {
                    Ok(c) => c,
                    Err(e) => return Ok(json!({ "ok": false, "error": e.to_string() })),
                };
                let mut child = child;
                let init_req = json!({
                    "jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "clientInfo": { "name": "stellatemind-self-test", "version": "0" }
                    }
                });
                let list_req = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
                if let Some(mut stdin) = child.stdin.take() {
                    use std::io::Write;
                    let _ = writeln!(stdin, "{init_req}");
                    let _ = writeln!(stdin, r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#);
                    let _ = writeln!(stdin, "{list_req}");
                    let _ = stdin.flush();
                }
                // 单 worker 简化握手读取：给子进程 3 秒，读它的 stdout
                let started = std::time::Instant::now();
                let mut protocol = String::new();
                let mut tool_count = 0usize;
                if let Some(stdout) = child.stdout.take() {
                    use std::io::BufRead;
                    let reader = std::io::BufReader::new(stdout);
                    for line in reader.lines() {
                        if started.elapsed() > std::time::Duration::from_secs(5) {
                            break;
                        }
                        let Ok(line) = line else { break };
                        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                        if v.get("id").and_then(|x| x.as_u64()) == Some(1) {
                            protocol = v
                                .pointer("/result/protocolVersion")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string();
                        }
                        if v.get("id").and_then(|x| x.as_u64()) == Some(2) {
                            tool_count = v
                                .pointer("/result/tools")
                                .and_then(|x| x.as_array())
                                .map(|a| a.len())
                                .unwrap_or(0);
                            break;
                        }
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                if tool_count > 0 {
                    return Ok(json!({
                        "ok": true,
                        "protocolVersion": protocol,
                        "toolCount": tool_count,
                        "message": format!("握手成功（协议 {protocol}），已注册 {tool_count} 个工具")
                    }));
                }
                return Ok(json!({ "ok": false, "error": "握手未完成（未收到 tools/list 响应）" }));
            }
            "/api/graph/move" => {
                let node_id = payload
                    .get("nodeId")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_string();
                let new_parent = payload
                    .get("newParent")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_string();
                if node_id.is_empty() || new_parent.is_empty() {
                    return Err((400, "需要 nodeId 与 newParent".into()));
                }
                if node_id == "root" {
                    return Err((400, "根节点不可移动".into()));
                }
                let _guard = state.write_lock.lock().unwrap();
                let gp = state.current_graph_path();
                let mut graph = read_json_file(&gp)
                    .map(|(_, v)| v)
                    .ok_or((404, "还没有主题".into()))?;
                if find_node(&graph, &node_id).is_none() || find_node(&graph, &new_parent).is_none() {
                    return Err((404, "节点不存在".into()));
                }
                // 防环：newParent 不能是 node_id 自己或其后代
                let mut descendants: Vec<String> = vec![node_id.clone()];
                let mut grown = true;
                while grown {
                    grown = false;
                    for n in graph.get("nodes").and_then(|n| n.as_array()).unwrap_or(&vec![]) {
                        let id = n.get("id").and_then(|x| x.as_str()).unwrap_or("");
                        let parent = n.get("parent").and_then(|x| x.as_str()).unwrap_or("");
                        if !id.is_empty()
                            && !descendants.iter().any(|d| d == id)
                            && descendants.iter().any(|d| d == parent)
                        {
                            descendants.push(id.to_string());
                            grown = true;
                        }
                    }
                }
                if descendants.iter().any(|d| d == &new_parent) {
                    return Err((400, "不能移动到自身或其子节点下".into()));
                }
                let cur_parent = find_node(&graph, &node_id)
                    .and_then(|n| n.get("parent"))
                    .and_then(|p| p.as_str())
                    .unwrap_or("")
                    .to_string();
                if cur_parent == new_parent {
                    return Ok(json!({ "ok": true, "moved": false, "note": "已在该父节点下" }));
                }
                if let Some(n) = graph
                    .get_mut("nodes")
                    .and_then(|n| n.as_array_mut())
                    .and_then(|arr| {
                        arr.iter_mut().find(|n| {
                            n.get("id").and_then(|x| x.as_str()) == Some(node_id.as_str())
                        })
                    })
                {
                    if let Some(o) = n.as_object_mut() {
                        o.insert("parent".into(), json!(new_parent));
                    }
                }
                graph["updatedAt"] = json!(now_iso());
                write_json_atomic(&gp, &graph).map_err(|e| (500, e))?;
                return Ok(json!({ "ok": true, "moved": true, "nodeId": node_id, "newParent": new_parent }));
            }
            "/api/queue" => {
                let mut item = payload;                if item.get("id").is_none() {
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
                // 删除前收集子树信息存入回收站（失败不阻塞删除）
                {
                    let gp = state.current_graph_path();
                    if let Some((_, graph)) = read_json_file(&gp) {
                        if let Some((nodes, root_label, parent_id, parent_label)) =
                            subtree_records(&graph, &node_id)
                        {
                            let _ = trash_save(
                                state,
                                json!({
                                    "type": "subtree", "topic": state.current_topic(),
                                    "nodeId": node_id, "rootLabel": root_label,
                                    "parentId": parent_id, "parentNodeLabel": parent_label,
                                    "nodes": nodes, "deletedAt": now_iso()
                                }),
                            );
                        }
                    }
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
