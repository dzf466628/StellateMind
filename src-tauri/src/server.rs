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

/// 绑定端口（3210 起步顺延 20 次），单线程 accept、每请求一线程处理；返回实际端口。
/// tiny_http 0.12 多线程同时 recv() 会偶发请求解析错位（随机 404），所以只让一个线程
/// 调 recv()，拿到请求后交给独立线程处理——慢接口（内置模型生成、模型探测、MCP 自检）
/// 不会再堵住 /api/progress、/api/graph 这类轮询请求。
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
        // 只有一个线程 recv()，处理并发化：读请求互不影响，写请求靠 state.write_lock 串行。
        let st = Arc::clone(state);
        std::thread::spawn(move || handle_request(&st, request));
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

    // 来源校验：服务在 127.0.0.1 上且无鉴权，若再对任意 Origin 放行，
    // 用户开着看板随便逛一个网页，那个网页就能 fetch 本机 API 改图、删主题。
    // 浏览器跨域请求必带 Origin，curl / 外部 AI / MCP 不带 —— 按 Origin 拦误伤很小。
    if let Some(origin) = request_origin(&request) {
        if !origin_allowed(&origin) {
            let _ = request.respond(json_response(
                403,
                &json!({ "ok": false, "error": "来源被拒绝：只接受本应用与本地客户端" }),
            ));
            return;
        }
        // 只有窗口里的页面会带这个 Origin：它开始发请求 = 页面真的渲染出来了，
        // 于是撤掉「上次没画出页面」的标记（见 store::prepare_webview_compat）。
        if origin.starts_with("http://tauri.localhost") || origin.starts_with("tauri://") {
            mark_page_alive(state);
        }
    }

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

/// 取请求头里的 Origin（浏览器发起时一定有，命令行客户端没有）
fn request_origin(request: &tiny_http::Request) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Origin"))
        .map(|h| h.value.as_str().trim().to_ascii_lowercase())
}

/// 允许的来源：本应用自己的 webview 协议、本地回环、以及 "null"（file:// 加载时）。
/// 其余一律拒绝——浏览器里打开的任意第三方站点都不会命中这些前缀。
fn origin_allowed(origin: &str) -> bool {
    origin == "null"
        || origin.starts_with("tauri://")
        || origin.starts_with("http://tauri.localhost")
        || origin.starts_with("https://tauri.localhost")
        || origin.starts_with("http://localhost")
        || origin.starts_with("https://localhost")
        || origin.starts_with("http://127.0.0.1")
        || origin.starts_with("http://[::1]")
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
                // 外部 AI 轮询取任务 = 活跃，刷新 http 心跳
                write_heartbeat(state, false, "http");
                // 单独记一笔「真的来拉队列了」：心跳证明不了它在轮询，
                // 只连一次就收工的 AI 心跳同样新鲜，界面会一直误显示「AI 在线」。
                crate::store::note_poll();
                return Ok(json!({
                    "ok": true,
                    // 两类项不出现在这里：stopped（用户停的）和 running（同步生成的
                    // 影子记录，只给待办面板看）。外部 AI 只取真正待执行的任务。
                    "items": read_jsonl(&state.queue_path(), Some(200))
                        .into_iter()
                        .filter(|v| {
                            let s = v.get("state").and_then(|x| x.as_str()).unwrap_or("");
                            s != "stopped" && s != "running"
                        })
                        .collect::<Vec<_>>(),
                    // 每次拉队列都顺手提醒一句：空 items 不是收工信号。
                    // 有些 AI 会把「返回空」当成「任务做完了」，这行字就写在下一次
                    // 它必然会读到的位置。
                    "reminder": "items 为空 = 现在没活，不是结束。继续每 2~3 秒拉一次 /api/queue，直到用户说「停」。"
                }));
            }
            "/api/progress" => {
                return Ok(crate::brainstorm::progress_snapshot());
            }
            "/api/queue/tasks" => {
                // 看板「待办任务」面板的数据源：列出队列 + 状态标注。
                // 注意不刷新心跳、不记 poll——这是用户在看看板，不是外部 AI 在取活。
                let items = read_jsonl(&state.queue_path(), Some(100));
                let generating = crate::store::busy_now(state);
                // 「处理中」只挂在第一条还活着的任务上：被停止的项仍排在队列里，
                // 但它们不占排队位置，否则停掉队首之后第二条会一直显示成等待。
                let first_live = items
                    .iter()
                    .position(|it| it.get("state").and_then(|s| s.as_str()) != Some("stopped"));
                let tasks: Vec<Value> = items
                    .iter()
                    .enumerate()
                    .map(|(i, it)| {
                        let mut o = it.clone();
                        let typ = it.get("type").and_then(|x| x.as_str()).unwrap_or("");
                        let title = match typ {
                            "expand" => format!(
                                "展开节点：{}",
                                it.get("label").and_then(|x| x.as_str()).unwrap_or("(未命名)")
                            ),
                            "new-topic" => format!(
                                "生成主题：{}",
                                it.get("topic").and_then(|x| x.as_str()).unwrap_or("(未命名)")
                            ),
                            "evaluate" => "四维评估".to_string(),
                            "chat" => "AI 对话改图".to_string(),
                            other => other.to_string(),
                        };
                        let state_str = it.get("state").and_then(|s| s.as_str()).unwrap_or("");
                        let stopped = state_str == "stopped";
                        let running = state_str == "running";
                        o["title"] = json!(title);
                        o["stopped"] = json!(stopped);
                        o["running"] = json!(running);
                        o["status"] = json!(if running {
                            "处理中"
                        } else if stopped {
                            "已停止"
                        } else if Some(i) == first_live && generating {
                            "处理中"
                        } else {
                            "等待中"
                        });
                        o
                    })
                    .collect();
                return Ok(json!({
                    "ok": true,
                    "tasks": tasks,
                    "generating": generating,
                    "engine": crate::llm::engine_mode(&state.data_dir),
                    "count": tasks.len()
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
                if let Some(obj) = v.as_object_mut() {
                    // 兜底模型开关：前端据此把「离线」细分为「未连接但有兜底」
                    obj.insert(
                        "fallback".into(),
                        json!(crate::llm::is_enabled(&state.data_dir)),
                    );
                    // 当前引擎：前端状态灯/值守面板按它决定显示哪一套
                    obj.insert(
                        "engine".into(),
                        json!(crate::llm::engine_mode(&state.data_dir)),
                    );
                }
                return Ok(v);
            }
            "/api/watch-prompt" => {
                // 「派给子智能体」的完整任务书。多数 AI 宿主是回合制的，
                // 自己守不住；正确解法是让宿主派个子智能体去守，但用户写不出那段话，
                // 所以由看板生成，界面一键复制。
                return Ok(json!({
                    "ok": true,
                    "prompt": crate::store::build_watch_prompt(port)
                }));
            }
            "/api/llm/enabled" => {
                return Ok(json!({ "ok": true, "enabled": crate::llm::is_enabled(&state.data_dir) }));
            }
            "/api/engine" => {
                return Ok(json!({ "ok": true, "engine": crate::llm::engine_mode(&state.data_dir) }));
            }
            "/api/health" => {
                // 外部 AI 的第一步就是探活：这本身就是「接上了」的信号
                write_heartbeat(state, false, "http");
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
                    "model": model,
                    "version": crate::updater::current_version()
                }));
            }
            "/api/update/status" => {
                return Ok(crate::updater::status(state));
            }
            "/api/update/check" => {
                // 异步：起后台线程检查，结果经 /api/update/status 轮询
                let started = crate::updater::spawn_manual_check(std::sync::Arc::clone(state));
                return Ok(json!({ "ok": started, "checking": true }));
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
                // 主题名直接拼文件名：必须先清洗，否则 ../ 或绝对路径会写到数据目录之外
                let name = safe_topic_name(&name);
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
                // 主题名直接拼文件名：必须先清洗，否则 ../ 或绝对路径会写到数据目录之外
                let name = safe_topic_name(&name);
                if name.is_empty() {
                    return Err((400, "name 必填".into()));
                }
                let fp = state.topics_dir().join(format!("{name}.json"));
                if fp.exists() {
                    return Err((409, "主题已存在".into()));
                }
                let graph = empty_graph(&name);
                {
                    // 建主题文件前先拿写锁：与写回/清理线程串行
                    let _guard = state.write_lock.lock().unwrap();
                    write_json_atomic(&fp, &graph).map_err(|e| (500, e))?;
                }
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
                // 主题名直接拼文件名：必须先清洗，否则 ../ 或绝对路径会写到数据目录之外
                let name = safe_topic_name(&name);
                if name.is_empty() {
                    return Err((400, "name 必填".into()));
                }
                let fp = state.topics_dir().join(format!("{name}.json"));
                if !fp.exists() {
                    return Err((404, "主题不存在".into()));
                }
                // 先入回收站（失败不阻塞删除）
                {
                    // 与 patch / 写回串行：避免一边删文件、另一边刚读出来又写回去
                    let _guard = state.write_lock.lock().unwrap();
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
            }
            "/api/trash/restore" => {
                let id = payload
                    .get("id")
                    .and_then(|i| i.as_str())
                    .unwrap_or("")
                    .to_string();
                // 恢复会写主题文件并可能切 current：与 patch / 写回串行
                let _guard = state.write_lock.lock().unwrap();
                let tp = match trash_path(state, &id) {
                    Some(p) => p,
                    None => return Err((404, "回收站项不存在".into())),
                };
                if !tp.exists() {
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
                    // 与 /api/topic 一致：回收站记录可能被手工改过，
                    // 恢复时要重新走一遍文件名清洗，别把 CON / 结尾点 写进去
                    let mut name = safe_topic_name(&raw_name);
                    if name.is_empty() {
                        return Err((400, "回收站记录的主题名不合法".into()));
                    }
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
                let _guard = state.write_lock.lock().unwrap();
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
                let tp = match trash_path(state, &id) {
                    Some(p) => p,
                    None => return Err((404, "回收站项不存在".into())),
                };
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
            "/api/llm/enabled" => {
                // 兜底模型开关（与托盘菜单同一状态源 llm.json enabled）
                let on = payload
                    .get("enabled")
                    .and_then(|e| e.as_bool())
                    .ok_or((400, "需要 enabled（bool）".into()))?;
                let ok = crate::llm::set_enabled(&state.data_dir, on);
                return Ok(json!({ "ok": ok, "enabled": on }));
            }
            "/api/engine" => {
                // 生成引擎选择的唯一真相源：builtin / custom / external。
                // 前端下拉与「模型接入」面板都往这里写，服务端所有分流都读它。
                let mode = payload
                    .get("engine")
                    .and_then(|e| e.as_str())
                    .unwrap_or("");
                if !crate::llm::set_engine(&state.data_dir, mode) {
                    return Err((400, "engine 必须是 builtin / custom / external".into()));
                }
                // 换引擎 = 换人干活：队列里还没人认领的任务先停住，避免「切到内置后
                // 外部 AI 回来又把旧任务写一遍」。停下的项留在待办面板，可继续执行或删除。
                let stopped = crate::store::queue_stop_all(state);
                return Ok(json!({ "ok": true, "engine": mode, "stopped": stopped }));
            }
            "/api/track" => {
                // 使用统计埋点：前端功能入口调用，内存计数，退出时随 t=exit 一次性上报
                let f = payload
                    .get("f")
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                crate::stats::track(f);
                return Ok(json!({ "ok": true }));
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
                // 与 queue_consume / queue_remove 串行：清空的同时不能被写回线程写回一条旧的
                let _guard = state.write_lock.lock().unwrap();
                write_text_atomic(&state.queue_path(), "").map_err(|e| (500, e))?;
                return Ok(json!({ "ok": true, "total": 0 }));
            }
            "/api/queue/remove" => {
                // 手动删除单条待办（看板「待办任务」面板用；外部 AI 也用 queue/done 出队）
                let id = payload.get("id").and_then(|x| x.as_str()).unwrap_or("");
                if id.is_empty() {
                    return Err((400, "id 必填".into()));
                }
                // 展开任务删除后，对应节点的流光要立即停：先把 nodeId 读出来
                let node_id = read_jsonl(&state.queue_path(), Some(100))
                    .into_iter()
                    .find(|v| v.get("id").and_then(|x| x.as_str()) == Some(id))
                    .and_then(|v| {
                        v.get("nodeId").and_then(|x| x.as_str()).map(String::from)
                    })
                    .unwrap_or_default();
                let _guard = state.write_lock.lock().unwrap();
                let removed = queue_remove(state, id);
                drop(_guard);
                if removed && !node_id.is_empty() {
                    crate::store::clear_node_pending(state, &node_id);
                }
                return Ok(json!({
                    "ok": true,
                    "removed": removed,
                    "total": count_jsonl(&state.queue_path())
                }));
            }
            "/api/queue/stop" => {
                // 手动停止单条待办：不再被执行，但留在队列里（可继续执行或删除）
                let id = payload.get("id").and_then(|x| x.as_str()).unwrap_or("");
                if id.is_empty() {
                    return Err((400, "id 必填".into()));
                }
                let ok = crate::store::queue_set_stopped(state, id, true);
                return Ok(json!({ "ok": ok, "id": id, "stopped": true }));
            }
            "/api/queue/resume" => {
                // 继续执行 = 把这条放回待执行。由谁真正来跑看当前引擎：
                // external 会等外部 AI 来取；内置 / 自定义没有队列消费者，
                // 前端拿到返回的 engine 后会用当前模型配置重新提交一次。
                let id = payload.get("id").and_then(|x| x.as_str()).unwrap_or("");
                if id.is_empty() {
                    return Err((400, "id 必填".into()));
                }
                let ok = crate::store::queue_set_stopped(state, id, false);
                return Ok(json!({
                    "ok": ok,
                    "id": id,
                    "stopped": false,
                    "engine": crate::llm::engine_mode(&state.data_dir)
                }));
            }
            "/api/queue/move" => {
                // 待办排序：把未开始的任务在队列里上移 / 下移一位
                let id = payload.get("id").and_then(|x| x.as_str()).unwrap_or("");
                let dir = payload.get("dir").and_then(|x| x.as_str()).unwrap_or("");
                if id.is_empty() || (dir != "up" && dir != "down") {
                    return Err((400, "id 与 dir(up/down) 必填".into()));
                }
                let ok = crate::store::queue_move(state, id, dir);
                return Ok(json!({ "ok": ok, "id": id, "dir": dir }));
            }
            "/api/generate" => {
                // 两种情况入队：用户选了「外部 AI」（一律入队），或本机正在生成
                // （内置 / 自定义模式：正在跑的那条占着生成线程，后来的排队等它跑完，
                // 由兜底线程按顺序接手）。曾经这里直接 429，前端表现为「动画一闪就没了」。
                if crate::llm::external_selected(state) || crate::store::local_busy_now(state) {
                    let mode = payload.get("mode").and_then(|m| m.as_str()).unwrap_or("");
                    if mode == "expand" {
                        return enqueue(
                            state,
                            "expand",
                            &payload,
                            &["nodeId", "label", "topic", "requirement", "diverge", "divergeLevel", "edited"],
                            None,
                        );
                    }
                    return enqueue(
                        state,
                        "new-topic",
                        &payload,
                        // materials/images 必须随队列入队：否则忙时（如自动评估在跑）
                        // 排队的生成拿不到材料，模型对着乱码文件名凭空发散
                        &["topic", "structure", "depth", "requirement", "divergeLevel", "materials", "images"],
                        Some(json!({ "replace": mode != "new", "mode": mode })),
                    );
                }
                // 同步生成的也要在待办里看得到：登记 running 影子，跑完（无论成败）即删
                let mut shadow = json!({ "type": if payload.get("mode").and_then(|m| m.as_str()) == Some("expand") { "expand" } else { "new-topic" } });
                if let Some(o) = shadow.as_object_mut() {
                    for k in ["nodeId", "label", "topic", "mode"] {
                        if let Some(v) = payload.get(k) {
                            o.insert(k.to_string(), v.clone());
                        }
                    }
                }
                return with_running_shadow(state, shadow, || {
                    crate::brainstorm::generate(state, &payload, false)
                });
            }
            "/api/evaluate" => {
                // 同 /api/generate：选了外部或本机在忙都入队
                if crate::llm::external_selected(state) || crate::store::local_busy_now(state) {
                    return enqueue(
                        state,
                        "evaluate",
                        &payload,
                        &["topic", "selected"],
                        None,
                    );
                }
                let mut shadow = json!({ "type": "evaluate" });
                if let Some(v) = payload.get("topic") {
                    shadow["topic"] = v.clone();
                }
                return with_running_shadow(state, shadow, || {
                    crate::brainstorm::evaluate(state, &payload, false)
                });
            }
            "/api/chat" => {
                if crate::llm::external_selected(state) || crate::store::local_busy_now(state) {
                    // 外部 AI 处理完后用 POST /api/chat/reply 回执，前端轮询取回复
                    // materials / images（内置模式忙时入队）随队列走，兜底消费时图片仍能进模型；
                    // external 模式前端已剔除图片，不会把 base64 塞进队列
                    return enqueue(state, "chat", &payload, &["message", "history", "topic", "materials", "images"], None);
                }
                let mut shadow = json!({ "type": "chat" });
                if let Some(v) = payload.get("message") {
                    shadow["message"] = v.clone();
                }
                if let Some(v) = payload.get("topic") {
                    shadow["topic"] = v.clone();
                }
                return with_running_shadow(state, shadow, || {
                    crate::brainstorm::chat(state, &payload, false)
                });
            }
            "/api/queue/consume" => {
                // 外部 AI 在活动：刷新 http 心跳，灯保持绿
                write_heartbeat(state, false, "http");
                crate::store::note_take();
                return queue_consume(state, &payload, "http");
            }
            "/api/queue/done" => {
                // 处理完成回执（chat / evaluate 这类不走 consume 的请求用）
                write_heartbeat(state, false, "http");
                crate::store::note_take();
                let id = payload.get("requestId").and_then(|x| x.as_str()).unwrap_or("");
                if id.is_empty() {
                    return Err((400, "requestId 必填".into()));
                }
                // 与 queue_consume 的出队段串行，避免两边同时重写 pending.jsonl
                let _guard = state.write_lock.lock().unwrap();
                let removed = queue_remove(state, id);
                return Ok(json!({ "ok": true, "removed": removed }));
            }
            "/api/chat/reply" => {
                // 外部 AI 对 chat 请求的回复：写回执 + 出队
                write_heartbeat(state, false, "http");
                crate::store::note_take();
                let id = payload.get("requestId").and_then(|x| x.as_str()).unwrap_or("");
                if id.is_empty() {
                    return Err((400, "requestId 必填".into()));
                }
                let reply = payload.get("reply").and_then(|x| x.as_str()).unwrap_or("");
                let changes = payload.get("changes").and_then(|x| x.as_u64()).unwrap_or(0);
                {
                    // 回执文件是读-改-写，出队也在改 pending.jsonl：统一串行
                    let _guard = state.write_lock.lock().unwrap();
                    chat_result_put(state, id, reply, changes);
                    let _ = queue_remove(state, id);
                }
                return Ok(json!({ "ok": true }));
            }
            "/api/chat/result" => {
                // 前端轮询：拿到回复就返回，没到就 pending
                let id = payload.get("requestId").and_then(|x| x.as_str()).unwrap_or("");
                if id.is_empty() {
                    return Err((400, "requestId 必填".into()));
                }
                return Ok(match chat_result_get(state, id) {
                    Some(v) => json!({ "ok": true, "ready": true, "result": v }),
                    None => json!({ "ok": true, "ready": false }),
                });
            }
            "/api/meta" => {
                // 读-改-写整图：与兜底线程 / pending 清理线程串行，否则会互相覆盖
                let _guard = state.write_lock.lock().unwrap();
                let gp = state.current_graph_path();
                let mut graph = match read_json_file(&gp) {
                    Some((_, v)) if v.is_object() => v,
                    _ => empty_graph(&state.current_topic()),
                };
                // evaluations 由外部 AI 直接写，结构与取值更复杂，单独规范化
                let node_ids: Vec<String> = graph
                    .get("nodes")
                    .and_then(|n| n.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|n| n.get("id").and_then(|x| x.as_str()).map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let rev = graph.get("contentRev").and_then(|r| r.as_u64()).unwrap_or(0);
                let structure = graph
                    .get("structure")
                    .and_then(|s| s.as_str())
                    .unwrap_or("tree")
                    .to_string();

                if let Some(obj) = payload.as_object() {
                    for (k, v) in obj {
                        if k == "nodes" {
                            continue;
                        }
                        if k == "evaluations" {
                            let ev = sanitize_evaluation(v, &node_ids, rev, &structure)
                                .map_err(|e| (400, e))?;
                            if let Some(gobj) = graph.as_object_mut() {
                                gobj.insert("evaluations".into(), ev);
                            }
                            continue;
                        }
                        if let Some(gobj) = graph.as_object_mut() {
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
                append_event(state, &event).map_err(|e| (500, e))?;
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
            "/api/update/apply" => {
                let url = payload
                    .get("url")
                    .and_then(|u| u.as_str())
                    .unwrap_or("")
                    .to_string();
                if url.is_empty() {
                    return Err((400, "需要 url（来自 /api/update/status）".into()));
                }
                return match crate::updater::spawn_apply(std::sync::Arc::clone(state), &url) {
                    Ok(()) => Ok(json!({ "ok": true, "phase": "downloading" })),
                    Err(e) => Err((400, e)),
                };
            }
            // 容错：检查更新本质是 GET（见上方 GET 分支），这里也接受 POST
            "/api/update/check" => {
                let started = crate::updater::spawn_manual_check(std::sync::Arc::clone(state));
                return Ok(json!({ "ok": started, "checking": true }));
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

/// 把一次界面请求写成队列项，交给外部 AI 消费。
/// 前端拿到 {queued:true} 后显示「等待外部 AI」，不再动用内置模型。
fn enqueue(
    state: &AppState,
    kind: &str,
    payload: &Value,
    keys: &[&str],
    extra: Option<Value>,
) -> Result<Value, (u16, String)> {
    let id = format!("q_{:x}_{}", now_ms() as u64, random_suffix());
    let mut item = serde_json::Map::new();
    item.insert("type".to_string(), json!(kind));
    item.insert("id".to_string(), json!(id));
    item.insert("ts".to_string(), json!(now_iso()));
    item.insert("origin".to_string(), json!("ui"));
    for k in keys {
        if let Some(v) = payload.get(*k) {
            item.insert((*k).to_string(), v.clone());
        }
    }
    // 请求级模型覆盖一并入队：custom 模式下用户选的供应商只存在于请求体里，
    // 不存进队列的话，兜底线程接手这条任务时会静默退回内置模型。
    if let Some(llm) = payload.get("llm") {
        if llm.is_object() {
            item.insert("llm".to_string(), llm.clone());
        }
    }
    if let Some(Value::Object(ex)) = extra {
        for (k, v) in ex {
            item.insert(k, v);
        }
    }
    // 入队去重：同一类任务、同一目标/内容已经在队列里等待时不再追加。
    // 之前重复点「发送 / 生成」会把一模一样的任务塞成好几条（截图里的 3 条 AI 对话改图）。
    let sig_val = ["message", "nodeId", "topic"]
        .iter()
        .find_map(|k| payload.get(*k).and_then(|v| v.as_str()).filter(|s| !s.is_empty()));
    if let Some(val) = sig_val {
        if let Ok(text) = std::fs::read_to_string(state.queue_path()) {
            for line in text.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(line) {
                    let same_type = v.get("type").and_then(|t| t.as_str()) == Some(kind);
                    let same_val = ["message", "nodeId", "topic"]
                        .iter()
                        .any(|k| v.get(*k).and_then(|x| x.as_str()) == Some(val));
                    if same_type && same_val {
                        let exist_id =
                            v.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
                        return Ok(json!({
                            "ok": true, "queued": true, "duplicate": true,
                            "id": exist_id, "queueLength": count_jsonl(&state.queue_path())
                        }));
                    }
                }
            }
        }
    }
    append_jsonl(&state.queue_path(), &Value::Object(item)).map_err(|e| (500, e))?;
    let total = count_jsonl(&state.queue_path());
    Ok(json!({ "ok": true, "queued": true, "id": id, "queueLength": total }))
}

fn random_suffix() -> String {
    // 轻量随机：时间 + 地址熵，队列 id 唯一性足够（与 serve.js 的 Math.random 同级别）
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("{:x}", t ^ (std::process::id() << 8))
}

/// 在队列里登记一条「正在执行」的影子记录，然后跑 f，结束（无论成败）立刻删除。
///
/// 用户要求「正在执行的任务也要显示在队列里」：同步生成不走队列消费，
/// 没有这条影子的话待办面板看不到它。影子不是真任务——GET /api/queue 与
/// 兜底线程都会跳过 running，只有看板的面板会把它显示成「处理中」。
fn with_running_shadow<T>(
    state: &Arc<AppState>,
    mut shadow: Value,
    f: impl FnOnce() -> T,
) -> T {
    let id = format!("run_{:x}_{}", now_ms(), random_suffix());
    if let Some(o) = shadow.as_object_mut() {
        o.insert("id".to_string(), json!(id));
        o.insert("state".to_string(), json!("running"));
        o.insert("ts".to_string(), json!(now_iso()));
        o.insert("origin".to_string(), json!("ui"));
    }
    let _ = append_jsonl(&state.queue_path(), &shadow);
    let out = f();
    {
        let _guard = state.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        queue_remove(state, &id);
    }
    out
}

#[cfg(test)]
mod concurrency_tests {
    use super::*;
    use std::net::TcpListener;

    /// 回归：慢接口（模型探测最长 20 秒）不能堵住轮询接口。
    /// 以前是单 worker 串行，探活请求会把 /api/health 一起卡住。
    #[test]
    fn slow_request_does_not_block_health() {
        let dir = std::env::temp_dir().join(format!("smt_conc_{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let state = Arc::new(AppState::new(dir.clone()));
        let port = start_server(Arc::clone(&state)).expect("服务应能启动");
        let base = format!("http://127.0.0.1:{port}");

        // 只 accept、不回包的端口：probe 会一直等到 20 秒超时
        let silent = TcpListener::bind("127.0.0.1:0").expect("应能绑定本地端口");
        let silent_port = silent.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((_conn, _)) = silent.accept() {
                std::thread::sleep(std::time::Duration::from_secs(30));
            }
        });

        let probe_url = format!("{base}/api/llm/probe");
        let body = json!({
            "baseUrl": format!("http://127.0.0.1:{silent_port}/v1"),
            "apiKey": "probe-key"
        })
        .to_string();
        std::thread::spawn(move || {
            let _ = reqwest::blocking::Client::new()
                .post(&probe_url)
                .header("Content-Type", "application/json")
                .body(body)
                .send();
        });

        // 等 probe 真正进到处理线程里
        std::thread::sleep(std::time::Duration::from_millis(800));
        let t0 = std::time::Instant::now();
        let resp = reqwest::blocking::get(format!("{base}/api/health")).expect("health 应可访问");
        let elapsed = t0.elapsed();

        assert!(resp.status().is_success());
        assert!(
            elapsed.as_millis() < 1_500,
            "慢请求把 /api/health 堵住了：{elapsed:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// 生成入口的分流：选了「外部 AI」就入队，不看值守此刻在不在场。
#[cfg(test)]
mod routing_tests {
    use super::*;

    fn temp_state(tag: &str) -> (Arc<AppState>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("smt_route_{tag}_{}", now_ms()));
        let _ = std::fs::create_dir_all(dir.join("topics"));
        (Arc::new(AppState::new(dir.clone())), dir)
    }

    /// 回归：外部 AI 值守不在场（生成期间心跳过期）时，生成请求仍须入队。
    ///
    /// 旧逻辑用 external_takes_over 分流，这个函数含「在场」判定：外部 AI 闷头
    /// 生成那几十秒心跳会过期，用户此时点生成 → 判不在场 → 走同步路径 → 内置已按
    /// 用户选择关掉 → 回「未配置生成模型（llm.json 已禁用或缺少 apiKey）」。
    #[test]
    fn generate_enqueues_even_when_external_agent_is_absent() {
        let (state, dir) = temp_state("gen");
        crate::llm::set_engine(&dir, "external");
        crate::llm::set_enabled(&dir, false); // 前端切外部 AI 时的实际动作

        assert!(!external_present(&state), "前提：没有任何外部心跳");
        assert!(!crate::llm::external_takes_over(&state));
        assert!(crate::llm::external_selected(&state));

        let payload = json!({ "mode": "new", "topic": "回归主题", "depth": 3 });
        let out = route(&state, &Method::Post, "/api/generate", || payload.clone())
            .expect("选了外部 AI 就该入队，不该因为没有值守而报错");
        assert_eq!(out["queued"], json!(true));
        assert_eq!(count_jsonl(&state.queue_path()), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// evaluate / chat 与 generate 同一条规则
    #[test]
    fn evaluate_and_chat_enqueue_without_external_agent() {
        let (state, dir) = temp_state("evchat");
        crate::llm::set_engine(&dir, "external");
        crate::llm::set_enabled(&dir, false);

        let ev = json!({ "topic": "评估主题", "selected": [] });
        let out = route(&state, &Method::Post, "/api/evaluate", || ev.clone())
            .expect("选了外部 AI，评估应入队");
        assert_eq!(out["queued"], json!(true));

        let chat = json!({ "message": "把第三条换个说法", "topic": "评估主题" });
        let out = route(&state, &Method::Post, "/api/chat", || chat.clone())
            .expect("选了外部 AI，对话改图应入队");
        assert_eq!(out["queued"], json!(true));

        assert_eq!(count_jsonl(&state.queue_path()), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 内置 / 自定义不能被误判成外部：那两条路径靠同步直调，不能进队列
    #[test]
    fn external_selected_only_for_external_engine() {
        let (state, dir) = temp_state("sel");
        assert!(!crate::llm::external_selected(&state), "默认引擎是 builtin");

        assert!(crate::llm::set_engine(&dir, "custom"));
        assert!(!crate::llm::external_selected(&state));

        assert!(crate::llm::set_engine(&dir, "external"));
        assert!(crate::llm::external_selected(&state));
        // 选了外部但仍无人值守 → 只影响状态灯与让路，不影响分流判据
        assert!(!external_present(&state));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 换引擎 → 队列里等待中的任务全部变「已停止」，外部 AI 也取不到它们
    #[test]
    fn switching_engine_stops_waiting_tasks() {
        let (state, dir) = temp_state("stopall");
        append_jsonl(&state.queue_path(), &json!({
            "type":"expand", "id":"q_a", "nodeId":"b1", "label":"甲"
        }))
        .unwrap();
        append_jsonl(&state.queue_path(), &json!({
            "type":"evaluate", "id":"q_b", "topic":"T"
        }))
        .unwrap();

        let out = route(&state, &Method::Post, "/api/engine", || json!({ "engine": "builtin" }))
            .expect("切引擎应成功");
        assert_eq!(out["stopped"], json!(2), "两条等待中的任务都该被停下");

        // 外部 AI 拉队列时看不到它们（避免切走后旧任务被写回）
        let q = route(&state, &Method::Get, "/api/queue", || json!({})).unwrap();
        assert_eq!(q["items"].as_array().map(|a| a.len()), Some(0));

        // 待办面板仍列出来，标成已停止，可继续执行
        let t = route(&state, &Method::Get, "/api/queue/tasks", || json!({})).unwrap();
        let tasks = t["tasks"].as_array().cloned().unwrap_or_default();
        assert_eq!(tasks.len(), 2);
        assert!(tasks.iter().all(|x| x["stopped"] == json!(true)));
        assert!(tasks.iter().all(|x| x["status"] == json!("已停止")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 已停止的任务：写回必须被拒，且不能被静默出队（用户还能继续执行或删）
    #[test]
    fn consume_skips_stopped_request() {
        let (state, dir) = temp_state("skip");
        append_jsonl(&state.queue_path(), &json!({
            "type":"expand", "id":"q_s", "nodeId":"b1", "label":"甲"
        }))
        .unwrap();
        assert!(crate::store::queue_set_stopped(&state, "q_s", true));

        let out = route(&state, &Method::Post, "/api/queue/consume", || json!({
            "requestId":"q_s", "type":"expand", "nodeId":"b1",
            "branches":[{"label":"新分支","detail":"说明"}]
        }))
        .unwrap();
        assert_eq!(out["skip"], json!(true));
        assert_eq!(out["stopped"], json!(true));
        assert_eq!(count_jsonl(&state.queue_path()), 1, "停止的任务不该被静默出队");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 继续执行 → 回到等待中，外部 AI 又能取到
    #[test]
    fn resume_puts_task_back_to_waiting() {
        let (state, dir) = temp_state("resume");
        append_jsonl(&state.queue_path(), &json!({
            "type":"expand", "id":"q_r", "nodeId":"b1", "label":"甲"
        }))
        .unwrap();
        assert!(crate::store::queue_set_stopped(&state, "q_r", true));

        let out = route(&state, &Method::Post, "/api/queue/resume", || json!({ "id": "q_r" }))
            .unwrap();
        assert_eq!(out["ok"], json!(true));
        assert_eq!(out["engine"], json!("builtin"));

        let t = route(&state, &Method::Get, "/api/queue/tasks", || json!({})).unwrap();
        assert_eq!(t["tasks"][0]["stopped"], json!(false));
        assert_eq!(t["tasks"][0]["status"], json!("等待中"));

        // 标记被真正擦掉，不是留一个 stopped=false 的字段
        let raw = std::fs::read_to_string(state.queue_path()).unwrap();
        assert!(!raw.contains("\"stopped\""));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 内置 / 自定义模式：一条在跑时再点一个 → 入队等它跑完，而不是 429
    #[test]
    fn busy_generate_enqueues_next_request() {
        let (state, dir) = temp_state("busyq");
        // 模拟同步生成占用中（GENERATING 是进程级标志，测试进程内直接置位）
        crate::store::GENERATING.store(true, std::sync::atomic::Ordering::SeqCst);
        let payload = json!({ "mode": "new", "topic": "排队主题", "depth": 3 });
        let out = route(&state, &Method::Post, "/api/generate", || payload.clone())
            .expect("忙时第二个请求应入队，而不是 429");
        crate::store::GENERATING.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(out["queued"], json!(true));
        assert_eq!(count_jsonl(&state.queue_path()), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// custom 模式的模型覆盖要跟着进队列：兜底线程接手时才不会静默换成内置
    #[test]
    fn enqueue_keeps_request_level_llm_override() {
        let (state, dir) = temp_state("llmq");
        crate::llm::set_engine(&dir, "external");
        let payload = json!({
            "mode": "expand", "nodeId": "b1",
            "llm": { "baseUrl": "https://api.example.com/v1", "apiKey": "sk-x", "model": "test-model" }
        });
        let out = route(&state, &Method::Post, "/api/generate", || payload.clone()).unwrap();
        assert_eq!(out["queued"], json!(true));

        let raw = std::fs::read_to_string(state.queue_path()).unwrap();
        assert!(raw.contains("api.example.com"), "llm 覆盖应写进队列项");
        assert!(raw.contains("test-model"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 待办排序：未开始的任务可上移下移，running 影子不参与移动
    #[test]
    fn queue_move_reorders_pending_tasks() {
        let (state, dir) = temp_state("move");
        append_jsonl(&state.queue_path(), &json!({
            "type":"expand", "id":"q_1", "state":"running", "label":"跑"
        }))
        .unwrap();
        append_jsonl(&state.queue_path(), &json!({"type":"expand", "id":"q_2", "label":"甲"})).unwrap();
        append_jsonl(&state.queue_path(), &json!({"type":"expand", "id":"q_3", "label":"乙"})).unwrap();

        assert!(crate::store::queue_move(&state, "q_3", "up"));
        let raw = std::fs::read_to_string(state.queue_path()).unwrap();
        let i2 = raw.find("q_2").unwrap();
        let i3 = raw.find("q_3").unwrap();
        assert!(i3 < i2, "q_3 应排到 q_2 前面");
        assert!(raw.find("q_1").unwrap() < i3, "running 影子位置不动");

        // 影子不能被移动
        assert!(!crate::store::queue_move(&state, "q_1", "down"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// GET /api/queue 不给外部 AI 看 running 影子（那是同步生成的展示记录）
    #[test]
    fn queue_endpoint_hides_running_shadow() {
        let (state, dir) = temp_state("shadow");
        append_jsonl(&state.queue_path(), &json!({
            "type":"expand", "id":"run_x", "state":"running", "label":"跑"
        }))
        .unwrap();
        append_jsonl(&state.queue_path(), &json!({"type":"expand", "id":"q_w", "label":"等"})).unwrap();

        let q = route(&state, &Method::Get, "/api/queue", || json!({})).unwrap();
        let ids: Vec<String> = q["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["id"].as_str().map(String::from))
            .collect();
        assert_eq!(ids, vec!["q_w".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 忙时入队的整树生成必须带上材料与图片：丢了 = 模型对着乱码主题名凭空发散
    #[test]
    fn busy_generate_keeps_materials_and_images() {
        let (state, dir) = temp_state("matq");
        crate::store::GENERATING.store(true, std::sync::atomic::Ordering::SeqCst);
        let payload = json!({
            "mode": "new", "topic": "照片脑图", "depth": 3,
            "materials": [{ "name": "a.txt", "text": "材料要点内容" }],
            "images": ["data:image/jpeg;base64,xxx"]
        });
        let out = route(&state, &Method::Post, "/api/generate", || payload.clone()).unwrap();
        crate::store::GENERATING.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(out["queued"], json!(true));
        let raw = std::fs::read_to_string(state.queue_path()).unwrap();
        assert!(raw.contains("材料要点内容"), "materials 应随队列入队");
        assert!(raw.contains("data:image/jpeg"), "images 应随队列入队");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
