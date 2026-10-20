// StellateMind MCP 服务器（headless，stdio 传输，对齐 SpriteSheetTool 的模式）。
//
// 启动方式：StellateMind.exe --mcp
// MCP 客户端（Claude Desktop / Cursor / WorkBuddy 等）按 mcpServers 配置拉起本进程，
// 通过 stdin/stdout 的换行分隔 JSON-RPC 2.0 通信。全程无窗口、无托盘、无日志混流。
//
// 设计约束（对齐参考实现）：
// - TOOL_DEFS 是工具的单一注册表：MCP 注册与设置界面显示都从这里来，两边永远一致；
// - 工具实现直接复用 store/brainstorm（与 HTTP API 同源），headless 下直接读写数据目录；
// - 注意：MCP 进程与 GUI 进程同时写盘时依赖原子写（临时文件 + rename）保证不写坏；
//   两个进程同时改动同一主题时最后一次写入胜出，与 serve.js 时代的单写者假设一致。

use crate::brainstorm;
use crate::llm;
use crate::store::{
    self, clean_text, count_jsonl, find_node, now_iso, read_json_file, trash_list,
    write_json_atomic, AppState, GENERATING, MAX_DETAIL_CHARS, MAX_LABEL_CHARS,
};
use serde_json::{json, Map, Value};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

pub const SERVER_NAME: &str = "stellatemind";
pub const PROTOCOL_VERSION: &str = "2024-11-05";

// ---------------------------------------------------------------------------
// 工具单一注册表：(名称, 一句话描述) —— 设置界面显示与 MCP 注册共用
// ---------------------------------------------------------------------------
pub const TOOL_DEFS: &[(&str, &str)] = &[
    ("get_state", "看板概览：当前主题、节点数、生成模型、队列与回收站状态"),
    ("get_graph", "读取当前主题的完整树（[id] 缩进文本，含 label/detail/收藏）"),
    ("list_topics", "列出全部脑暴主题（名称、节点数、更新时间、是否当前）"),
    ("create_topic", "新建一个空白主题并切换为当前"),
    ("switch_topic", "切换当前脑暴主题"),
    ("add_node", "新建节点：parent 必填（root 为根），label 4-12 字，detail 一句话"),
    ("update_node", "修改节点：label / detail 至少给一个"),
    ("delete_node", "删除节点及整个子树（先进回收站，可恢复）"),
    ("move_node", "移动节点到新父节点（防环：不能移到自身或其后代下）"),
    ("generate_topic", "AI 整树生成新主题：主题名 + 层数(2-5) + 分层要求 + 发散度"),
    ("expand_node", "AI 展开某节点：自动避开已有子分支方向，生成 3 个新分支"),
    ("chat_edit", "AI 对话修改当前树：自然语言描述需求，返回 reply 与修改数"),
    ("evaluate", "AI 全盘评估：一句话核心 + 四套最佳组合（最新颖/最协调/最落地/最跳跃）"),
    ("set_structure", "切换主题结构（tree 发散树 / chain 线性递进），优先用已缓存版本"),
    ("restructure", "AI 把现有内容重组为目标结构（tree / chain），会调用模型"),
    ("delete_topic", "删除整个主题（先进回收站，可恢复）"),
    ("list_trash", "列出回收站项目"),
    ("restore_trash", "从回收站恢复主题或分支"),
];

pub fn tool_schema(name: &str) -> Value {
    let schema = |props: Value, required: &[&str]| {
        json!({
            "type": "object",
            "properties": props,
            "required": required
        })
    };
    match name {
        "get_state" => schema(json!({}), &[]),
        "get_graph" => schema(json!({}), &[]),
        "list_topics" => schema(json!({}), &[]),
        "create_topic" => schema(
            json!({ "name": { "type": "string", "description": "主题名（4-40 字）" } }),
            &["name"],
        ),
        "switch_topic" => schema(
            json!({ "name": { "type": "string", "description": "要切换到的主题名" } }),
            &["name"],
        ),
        "add_node" => schema(
            json!({
                "parent": { "type": "string", "description": "父节点 id（root 为根）" },
                "label": { "type": "string", "description": "节点名，4-12 字" },
                "detail": { "type": "string", "description": "一句话说明，15-40 字" },
                "nodeId": { "type": "string", "description": "可选：指定节点 id（默认自动 n{n}）" }
            }),
            &["parent", "label"],
        ),
        "update_node" => schema(
            json!({
                "nodeId": { "type": "string", "description": "要修改的节点 id" },
                "label": { "type": "string", "description": "新名称（可选）" },
                "detail": { "type": "string", "description": "新说明（可选）" }
            }),
            &["nodeId"],
        ),
        "delete_node" => schema(
            json!({ "nodeId": { "type": "string", "description": "要删除的节点 id（连同子树，root 不可删）" } }),
            &["nodeId"],
        ),
        "move_node" => schema(
            json!({
                "nodeId": { "type": "string", "description": "要移动的节点 id" },
                "newParent": { "type": "string", "description": "新父节点 id" }
            }),
            &["nodeId", "newParent"],
        ),
        "generate_topic" => schema(
            json!({
                "topic": { "type": "string", "description": "主题名" },
                "depth": { "type": "integer", "description": "层数 2-5（默认 3）" },
                "requirement": { "type": "string", "description": "分层要求（可选，逐层落实）" },
                "divergeLevel": { "type": "integer", "description": "发散度 0-100（默认 50）" }
            }),
            &["topic"],
        ),
        "expand_node" => schema(
            json!({
                "nodeId": { "type": "string", "description": "要展开的节点 id" },
                "requirement": { "type": "string", "description": "额外要求（可选）" },
                "divergeLevel": { "type": "integer", "description": "发散度 0-100（默认 50）" }
            }),
            &["nodeId"],
        ),
        "chat_edit" => schema(
            json!({
                "message": { "type": "string", "description": "自然语言修改需求" },
                "history": { "type": "array", "description": "可选：[{role,content}] 最近对话" }
            }),
            &["message"],
        ),
        "evaluate" => schema(
            json!({
                "topic": { "type": "string", "description": "主题名（默认当前主题）" },
                "selected": { "type": "array", "description": "可选：用户已选节点 id 数组" }
            }),
            &[],
        ),
        "set_structure" | "restructure" => schema(
            json!({
                "structure": { "type": "string", "enum": ["tree", "chain"], "description": "目标结构" },
                "topic": { "type": "string", "description": "主题名（默认当前主题）" },
                "divergeLevel": { "type": "integer", "description": "重组时的发散度 0-100（默认 50）" },
                "depth": { "type": "integer", "description": "重组时的层数 2-4（默认沿用现主题）" }
            }),
            &["structure"],
        ),
        "delete_topic" => schema(
            json!({ "name": { "type": "string", "description": "要删除的主题名" } }),
            &["name"],
        ),
        "list_trash" => schema(json!({}), &[]),
        "restore_trash" => schema(
            json!({ "id": { "type": "string", "description": "回收站项 id（先用 list_trash 获取）" } }),
            &["id"],
        ),
        _ => schema(json!({}), &[]),
    }
}

pub fn tools_list_json() -> Value {
    let tools: Vec<Value> = TOOL_DEFS
        .iter()
        .map(|(name, desc)| {
            json!({ "name": name, "description": desc, "inputSchema": tool_schema(name) })
        })
        .collect();
    json!({ "tools": tools })
}

/// 客户端 mcpServers 配置 JSON（保留：设置界面也可直接调本函数生成）
#[allow(dead_code)]
pub fn client_config_json() -> String {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| r"C:\...\StellateMind.exe".into());
    let config = json!({
        "mcpServers": {
            "stellatemind": { "command": exe, "args": ["--mcp"] }
        }
    });
    serde_json::to_string_pretty(&config).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 工具实现（headless，直接走 store/brainstorm）
// ---------------------------------------------------------------------------

/// 从回收站恢复：主题 → 写回 topics/；分支 → 挂回原父（id 冲突跳过）
fn restore_trash(state: &Arc<AppState>, id: &str) -> Value {
    if id.is_empty() {
        return tool_err("id 必填（先用 list_trash 获取）");
    }
    let tp = match store::trash_path(state, id) {
        Some(p) => p,
        None => return tool_err("回收站项不存在"),
    };
    if !tp.exists() {
        return tool_err("回收站项不存在");
    }
    let (_, rec) = match read_json_file(&tp) {
        Some(v) => v,
        None => return tool_err("回收站记录损坏"),
    };
    let rtype = rec.get("type").and_then(|t| t.as_str()).unwrap_or("");
    if rtype == "topic" {
        let raw = rec.get("name").and_then(|n| n.as_str()).unwrap_or("").trim().chars().take(40).collect::<String>();
        if raw.is_empty() {
            return tool_err("回收站记录缺少主题名");
        }
        let mut name: String = raw
            .chars()
            .map(|c| match c {
                '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                _ => c,
            })
            .collect();
        if state.topics_dir().join(format!("{name}.json")).exists() {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
                & 0xffff;
            name = format!("{}-恢复-{:x}", name, stamp);
        }
        let data = rec.get("data").cloned().unwrap_or(json!({}));
        if let Err(e) = write_json_atomic(&state.topics_dir().join(format!("{name}.json")), &data) {
            return tool_err(&format!("写入失败: {e}"));
        }
        state.set_current(&name);
        let _ = std::fs::remove_file(&tp);
        return tool_text(json!({ "ok": true, "restored": name, "kind": "topic" }));
    }
    // 子树恢复
    let topic = rec.get("topic").and_then(|t| t.as_str()).unwrap_or("").to_string();
    let graph_path = state.graph_path_for(if topic.is_empty() { None } else { Some(&topic) });
    if !graph_path.exists() {
        return tool_err(&format!("原主题「{topic}」已不存在，无法恢复子树"));
    }
    let mut graph = match read_json_file(&graph_path) {
        Some((_, v)) => v,
        None => return tool_err("主题数据损坏"),
    };
    let restore_parent = rec
        .get("parentId")
        .and_then(|p| p.as_str())
        .filter(|p| find_node(&graph, p).is_some())
        .unwrap_or("root")
        .to_string();
    let node_id = rec.get("nodeId").and_then(|n| n.as_str()).unwrap_or("").to_string();
    let empty = vec![];
    let rec_nodes = rec.get("nodes").and_then(|n| n.as_array()).unwrap_or(&empty);
    let mut restored = 0usize;
    {
        let arr = match graph.get_mut("nodes").and_then(|n| n.as_array_mut()) {
            Some(a) => a,
            None => return tool_err("图结构异常"),
        };
        for n in rec_nodes {
            let nid = n.get("id").and_then(|x| x.as_str()).unwrap_or("");
            if arr.iter().any(|g| g.get("id").and_then(|x| x.as_str()) == Some(nid)) {
                continue;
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
        return tool_err("没有可恢复的节点（id 全部冲突）");
    }
    graph["updatedAt"] = json!(now_iso());
    if let Err(e) = write_json_atomic(&graph_path, &graph) {
        return tool_err(&format!("写入失败: {e}"));
    }
    let _ = std::fs::remove_file(&tp);
    let root_label = rec.get("rootLabel").and_then(|r| r.as_str()).unwrap_or("").to_string();
    tool_text(json!({ "ok": true, "restored": root_label, "kind": "subtree", "topic": topic, "count": restored }))
}

fn tool_text(v: Value) -> Value {
    let text = match &v {
        Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    };
    json!({ "content": [{ "type": "text", "text": text }] })
}

fn tool_err(msg: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": msg }], "isError": true })
}

fn render_tree_text(graph: &Value) -> String {
    let nodes = graph.get("nodes").and_then(|n| n.as_array()).cloned().unwrap_or_default();
    let mut by_parent: std::collections::HashMap<String, Vec<&Value>> = std::collections::HashMap::new();
    for n in &nodes {
        let p = n
            .get("parent")
            .map(|x| {
                if x.is_null() {
                    "__root__".to_string()
                } else {
                    x.as_str().unwrap_or("__root__").to_string()
                }
            })
            .unwrap_or_else(|| "__root__".to_string());
        by_parent.entry(p).or_default().push(n);
    }
    let mut lines: Vec<String> = Vec::new();
    fn walk(id: &str, depth: usize, by: &std::collections::HashMap<String, Vec<&Value>>, lines: &mut Vec<String>) {
        if let Some(kids) = by.get(id) {
            for n in kids {
                let indent = "  ".repeat(depth);
                let nid = n.get("id").and_then(|x| x.as_str()).unwrap_or("");
                let label = n.get("label").and_then(|x| x.as_str()).unwrap_or("");
                let detail = n.get("detail").and_then(|x| x.as_str()).unwrap_or("");
                let fav = if n.get("favorite").and_then(|f| f.as_bool()).unwrap_or(false) { " ★" } else { "" };
                lines.push(format!("{indent}[{nid}] {label}{}{fav}", if detail.is_empty() { String::new() } else { format!(" — {detail}") }));
                walk(nid, depth + 1, by, lines);
            }
        }
    }
    walk("__root__", 0, &by_parent, &mut lines);
    lines.join("\n")
}

fn call_tool(state: &Arc<AppState>, name: &str, args: &Value) -> Value {
    let empty = json!({});
    let args = if args.is_object() { args } else { &empty };
    let graph_path = state.current_graph_path();
    match name {
        "get_state" => {
            let (nodes, topic_name) = read_json_file(&graph_path)
                .map(|(_, v)| {
                    (
                        v.get("nodes").and_then(|n| n.as_array()).map(|a| a.len()).unwrap_or(0),
                        v.get("topic").and_then(|t| t.as_str()).unwrap_or("").to_string(),
                    )
                })
                .unwrap_or((0, String::new()));
            let model = llm::load_config(&state.data_dir)
                .map(|c| c.model)
                .unwrap_or_else(|| "未配置".into());
            tool_text(json!({
                "currentTopic": topic_name,
                "nodeCount": nodes,
                "model": model,
                "generating": GENERATING.load(Ordering::Relaxed),
                "queueLength": count_jsonl(&state.queue_path()),
                "trashCount": trash_list(state).len(),
                "dataDir": state.data_dir.display().to_string()
            }))
        }
        "get_graph" => {
            let graph = match read_json_file(&graph_path) {
                Some((_, v)) => v,
                None => return tool_err("还没有主题，先用 create_topic 或 generate_topic"),
            };
            let topic = graph.get("topic").and_then(|t| t.as_str()).unwrap_or("").to_string();
            let text = render_tree_text(&graph);
            tool_text(json!({ "topic": topic, "tree": text }))
        }
        "list_topics" => {
            let mut out: Vec<Value> = Vec::new();
            let current = state.current_topic();
            if let Ok(rd) = std::fs::read_dir(state.topics_dir()) {
                for e in rd.flatten() {
                    let fname = e.file_name().to_string_lossy().to_string();
                    if !fname.ends_with(".json") {
                        continue;
                    }
                    let n = fname.trim_end_matches(".json").to_string();
                    if let Some((_, v)) = read_json_file(&state.topics_dir().join(&fname)) {
                        out.push(json!({
                            "name": n,
                            "nodeCount": v.get("nodes").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0),
                            "updatedAt": v.get("updatedAt").and_then(|u| u.as_str()).unwrap_or(""),
                            "isCurrent": n == current
                        }));
                    }
                }
            }
            out.sort_by(|a, b| {
                let ka = a.get("updatedAt").and_then(|x| x.as_str()).unwrap_or("");
                let kb = b.get("updatedAt").and_then(|x| x.as_str()).unwrap_or("");
                kb.cmp(ka)
            });
            tool_text(json!({ "topics": out, "current": current }))
        }
        "create_topic" => {
            let name = sanitize_topic(args.get("name"));
            if name.is_empty() {
                return tool_err("主题名不能为空");
            }
            let fp = state.topics_dir().join(format!("{name}.json"));
            if fp.exists() {
                return tool_err(&format!("主题「{name}」已存在"));
            }
            let graph = json!({
                "topic": name, "diverge": "balanced", "divergeLevel": 50,
                "createdAt": now_iso(), "updatedAt": now_iso(), "nodes": []
            });
            if let Err(e) = write_json_atomic(&fp, &graph) {
                return tool_err(&e);
            }
            state.set_current(&name);
            tool_text(json!({ "ok": true, "created": name }))
        }
        "switch_topic" => {
            let name = sanitize_topic(args.get("name"));
            if !state.topics_dir().join(format!("{name}.json")).exists() {
                return tool_err(&format!("主题「{name}」不存在"));
            }
            state.set_current(&name);
            tool_text(json!({ "ok": true, "current": name }))
        }
        "add_node" => {
            let parent = args.get("parent").and_then(|p| p.as_str()).unwrap_or("").to_string();
            let label = clean_text(args.get("label").cloned().unwrap_or(Value::Null), MAX_LABEL_CHARS);
            if parent.is_empty() {
                return tool_err("parent 必填（root 为根）");
            }
            if label.is_empty() {
                return tool_err("label 不能为空（4-12 字）");
            }
            let mut graph = match read_json_file(&graph_path) {
                Some((_, v)) => v,
                None => return tool_err("还没有主题"),
            };
            if find_node(&graph, &parent).is_none() && parent != "root" {
                return tool_err(&format!("父节点不存在: {parent}"));
            }
            let nodes = graph.get("nodes").and_then(|n| n.as_array()).cloned().unwrap_or_default();
            let node_id = args
                .get("nodeId")
                .and_then(|x| x.as_str())
                .map(String::from)
                .unwrap_or_else(|| next_node_id(&nodes));
            if find_node(&graph, &node_id).is_some() {
                return tool_err(&format!("节点 id 已存在: {node_id}"));
            }
            {
                let arr = graph["nodes"].as_array_mut().unwrap();
                arr.push(json!({
                    "id": node_id, "parent": parent, "label": label,
                    "detail": clean_text(args.get("detail").cloned().unwrap_or(Value::Null), MAX_DETAIL_CHARS),
                    "favorite": false
                }));
            }
            graph["updatedAt"] = json!(now_iso());
            if let Err(e) = write_json_atomic(&graph_path, &graph) {
                return tool_err(&e);
            }
            tool_text(json!({ "ok": true, "nodeId": node_id }))
        }
        "update_node" => {
            let node_id = args.get("nodeId").and_then(|n| n.as_str()).unwrap_or("").to_string();
            let mut graph = match read_json_file(&graph_path) {
                Some((_, v)) => v,
                None => return tool_err("还没有主题"),
            };
            let target = match graph
                .get_mut("nodes")
                .and_then(|n| n.as_array_mut())
                .and_then(|arr| {
                    arr.iter_mut()
                        .find(|n| n.get("id").and_then(|x| x.as_str()) == Some(node_id.as_str()))
                }) {
                Some(t) => t,
                None => return tool_err(&format!("节点不存在: {node_id}")),
            };
            let obj = target.as_object_mut().unwrap();
            if let Some(l) = args.get("label") {
                let v = clean_text(l.clone(), MAX_LABEL_CHARS);
                if !v.is_empty() {
                    obj.insert("label".into(), json!(v));
                }
            }
            if let Some(d) = args.get("detail") {
                obj.insert("detail".into(), json!(clean_text(d.clone(), MAX_DETAIL_CHARS)));
            }
            graph["updatedAt"] = json!(now_iso());
            if let Err(e) = write_json_atomic(&graph_path, &graph) {
                return tool_err(&e);
            }
            tool_text(json!({ "ok": true, "nodeId": node_id }))
        }
        "delete_node" => {
            let node_id = args.get("nodeId").and_then(|n| n.as_str()).unwrap_or("").to_string();
            if node_id.is_empty() {
                return tool_err("nodeId 必填");
            }
            // 删除前存档回收站（失败不阻塞）
            if let Some((_, graph)) = read_json_file(&graph_path) {
                if let Some((nodes, root_label, parent_id, parent_label)) =
                    store::subtree_records(&graph, &node_id)
                {
                    let _ = store::trash_save(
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
            match store::delete_subtree(state, &node_id) {
                Ok(removed) => tool_text(json!({ "ok": true, "removed": removed, "trashSaved": true })),
                Err((_, e)) => tool_err(&e),
            }
        }
        "move_node" => {
            let node_id = args.get("nodeId").and_then(|n| n.as_str()).unwrap_or("").to_string();
            let new_parent = args.get("newParent").and_then(|n| n.as_str()).unwrap_or("").to_string();
            if node_id.is_empty() || new_parent.is_empty() {
                return tool_err("nodeId 与 newParent 必填");
            }
            if node_id == "root" {
                return tool_err("根节点不可移动");
            }
            let mut graph = match read_json_file(&graph_path) {
                Some((_, v)) => v,
                None => return tool_err("还没有主题"),
            };
            if find_node(&graph, &node_id).is_none() || find_node(&graph, &new_parent).is_none() {
                return tool_err("节点不存在");
            }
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
                return tool_err("不能移动到自身或其子节点下");
            }
            if let Some(n) = graph
                .get_mut("nodes")
                .and_then(|n| n.as_array_mut())
                .and_then(|arr| {
                    arr.iter_mut()
                        .find(|n| n.get("id").and_then(|x| x.as_str()) == Some(node_id.as_str()))
                })
            {
                if let Some(o) = n.as_object_mut() {
                    o.insert("parent".into(), json!(new_parent));
                }
            }
            graph["updatedAt"] = json!(now_iso());
            if let Err(e) = write_json_atomic(&graph_path, &graph) {
                return tool_err(&e);
            }
            tool_text(json!({ "ok": true, "moved": true }))
        }
        "generate_topic" => {
            let body = json!({
                "mode": "new",
                "topic": args.get("topic").cloned().unwrap_or(Value::Null),
                "depth": args.get("depth").cloned().unwrap_or(json!(3)),
                "requirement": args.get("requirement").cloned().unwrap_or(json!("")),
                "divergeLevel": args.get("divergeLevel").cloned().unwrap_or(json!(50))
            });
            match brainstorm::generate(state, &body, true) {
                Ok(v) => tool_text(v),
                Err((_, e)) => tool_err(&e),
            }
        }
        "expand_node" => {
            let body = json!({
                "mode": "expand",
                "nodeId": args.get("nodeId").cloned().unwrap_or(Value::Null),
                "requirement": args.get("requirement").cloned().unwrap_or(json!("")),
                "divergeLevel": args.get("divergeLevel").cloned().unwrap_or(json!(50))
            });
            match brainstorm::generate(state, &body, true) {
                Ok(v) => tool_text(v),
                Err((_, e)) => tool_err(&e),
            }
        }
        "chat_edit" => {
            match brainstorm::chat(state, args, true) {
                Ok(v) => tool_text(v),
                Err((_, e)) => tool_err(&e),
            }
        }
        "evaluate" => match brainstorm::evaluate(state, args, true) {
            Ok(v) => tool_text(v),
            Err((_, e)) => tool_err(&e),
        },
        "set_structure" => {
            let structure = args.get("structure").and_then(|s| s.as_str()).unwrap_or("");
            if structure != "tree" && structure != "chain" {
                return tool_err("structure 必须是 tree 或 chain");
            }
            let body = json!({
                "mode": "switchstruct",
                "structure": structure,
                "topic": args.get("topic").cloned().unwrap_or(json!(""))
            });
            match brainstorm::generate(state, &body, true) {
                Ok(v) => tool_text(v),
                Err((_, e)) => tool_err(&e),
            }
        }
        "restructure" => {
            let structure = args.get("structure").and_then(|s| s.as_str()).unwrap_or("");
            if structure != "tree" && structure != "chain" {
                return tool_err("structure 必须是 tree 或 chain");
            }
            let body = json!({
                "mode": "restructure",
                "structure": structure,
                "topic": args.get("topic").cloned().unwrap_or(json!("")),
                "divergeLevel": args.get("divergeLevel").cloned().unwrap_or(json!(50)),
                "depth": args.get("depth").cloned().unwrap_or(json!(3))
            });
            match brainstorm::generate(state, &body, true) {
                Ok(v) => tool_text(v),
                Err((_, e)) => tool_err(&e),
            }
        }
        "delete_topic" => {
            let name = sanitize_topic(args.get("name"));
            if name.is_empty() {
                return tool_err("name 必填");
            }
            let fp = state.topics_dir().join(format!("{name}.json"));
            if !fp.exists() {
                return tool_err(&format!("主题不存在: {name}"));
            }
            if let Some((_, data)) = read_json_file(&fp) {
                let _ = store::trash_save(
                    state,
                    json!({ "type": "topic", "name": name, "data": data, "deletedAt": now_iso() }),
                );
            }
            if let Err(e) = std::fs::remove_file(&fp) {
                return tool_err(&format!("删除失败: {e}"));
            }
            let mut current = state.current_topic();
            if current == name {
                let mut rest: Vec<(String, String)> = Vec::new();
                if let Ok(rd) = std::fs::read_dir(state.topics_dir()) {
                    for e in rd.flatten() {
                        let fname = e.file_name().to_string_lossy().to_string();
                        if !fname.ends_with(".json") {
                            continue;
                        }
                        let n = fname.trim_end_matches(".json").to_string();
                        let updated = read_json_file(&state.topics_dir().join(&fname))
                            .and_then(|(_, v)| v.get("updatedAt").and_then(|u| u.as_str()).map(String::from))
                            .unwrap_or_default();
                        rest.push((n, updated));
                    }
                }
                rest.sort_by(|a, b| b.1.cmp(&a.1));
                current = rest.first().map(|(n, _)| n.clone()).unwrap_or_default();
                state.set_current(&current);
            }
            tool_text(json!({ "ok": true, "deleted": name, "current": current }))
        }
        "list_trash" => {
            let items = trash_list(state);
            tool_text(json!({ "ok": true, "count": items.len(), "items": items }))
        }
        "restore_trash" => {
            let id = args.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
            restore_trash(state, &id)
        }
        _ => tool_err(&format!("未知工具: {name}")),
    }
}

fn sanitize_topic(v: Option<&Value>) -> String {
    let raw = match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    // 统一走 store 的实现，避免各处规则漂移
    store::safe_topic_name(&raw)
}

fn next_node_id(nodes: &[Value]) -> String {
    let mut max = 0u64;
    for n in nodes {
        if let Some(id) = n.get("id").and_then(|x| x.as_str()) {
            if let Some(num) = id.strip_prefix('n') {
                if let Ok(v) = num.parse::<u64>() {
                    max = max.max(v);
                }
            }
        }
    }
    format!("n{}", max + 1)
}

// ---------------------------------------------------------------------------
// stdio JSON-RPC 循环
// ---------------------------------------------------------------------------

fn rpc_result(id: Option<Value>, result: Value) -> String {
    let mut obj = Map::new();
    obj.insert("jsonrpc".into(), json!("2.0"));
    if let Some(id) = id {
        obj.insert("id".into(), id);
    }
    obj.insert("result".into(), result);
    serde_json::to_string(&Value::Object(obj)).unwrap_or_default()
}

fn rpc_error(id: Option<Value>, code: i64, message: &str) -> String {
    let mut obj = Map::new();
    obj.insert("jsonrpc".into(), json!("2.0"));
    if let Some(id) = id {
        obj.insert("id".into(), id);
    }
    obj.insert(
        "error".into(),
        json!({ "code": code, "message": message }),
    );
    serde_json::to_string(&Value::Object(obj)).unwrap_or_default()
}

/// headless MCP 主循环：stdin 逐行读，stdout 写响应。进程退出由客户端关闭 stdin 触发。
pub fn run_stdio(data_dir: PathBuf) {
    let started = std::time::Instant::now();
    std::fs::create_dir_all(&data_dir).ok();
    store::seed_if_empty(&data_dir);
    llm::seed_config(&data_dir);
    let state = Arc::new(AppState::new(data_dir));

    // 会话标记：连上即置 open，看板据此立刻显示绿灯
    store::write_session(&state, true, "mcp", 0);

    // 常驻心跳：MCP 连上即让看板显示「AI 在线」（20 秒不刷新才失效，
    // 主动退出另有 closed 标记，立刻转黄，不用等超时）
    {
        let hb_state = Arc::clone(&state);
        std::thread::spawn(move || loop {
            store::write_heartbeat(&hb_state, false, "mcp");
            std::thread::sleep(std::time::Duration::from_millis(3000));
        });
    }

    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue; // 非 JSON 行忽略（容忍客户端噪音）
        };
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("").to_string();
        let id = msg.get("id").cloned();
        let has_id = msg.get("id").is_some();

        if method == "initialize" {
            let result = json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": SERVER_NAME,
                    "version": env!("CARGO_PKG_VERSION")
                }
            });
            writeln!(out, "{}", rpc_result(id, result)).ok();
            out.flush().ok();
        } else if method == "notifications/initialized" || (method.starts_with("notifications/") && !has_id) {
            // 通知不回包
        } else if method == "ping" {
            writeln!(out, "{}", rpc_result(id, json!({}))).ok();
            out.flush().ok();
        } else if method == "tools/list" {
            writeln!(out, "{}", rpc_result(id, tools_list_json())).ok();
            out.flush().ok();
        } else if method == "tools/call" {
            let params = msg.get("params").cloned().unwrap_or(json!({}));
            let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            let result = call_tool(&state, &name, &args);
            writeln!(out, "{}", rpc_result(id, result)).ok();
            out.flush().ok();
        } else if has_id {
            // 未知请求方法
            writeln!(out, "{}", rpc_error(id, -32601, &format!("未知方法: {method}"))).ok();
            out.flush().ok();
        }
    }

    // 干净退出：长会话立刻转黄；短命进程（客户端逐次启动）不写墓碑，避免灯乱跳
    store::write_session(&state, false, "mcp", started.elapsed().as_millis());
}
