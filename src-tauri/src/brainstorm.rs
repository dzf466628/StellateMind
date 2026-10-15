// 内置 AI 生成业务：从 tnfb 网页版 server.js 移植。
//   /api/generate  mode=new    整树生成（主题/层数/分层要求/发散度）
//   /api/generate  mode=expand 展开节点（3 个子分支，避开已有方向）
//   /api/chat      对话修改（reply + actions: add/update/delete，校验后写盘）
// 与 tnfb 的差异：数据层走 store.rs（桌面版多主题 + 原子写），模型层走 llm.rs（带纠错重试）。
use crate::llm::{call_llm_json, LlmConfig};
use crate::store::{
    clean_text, find_node, now_iso, write_heartbeat, write_json_atomic, AppState,
    GENERATING, MAX_DETAIL_CHARS, MAX_LABEL_CHARS,
};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::atomic::Ordering;

// ---------- 工具 ----------

fn sanitize_topic_name(name: &Value) -> String {
    let raw = match name {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    let n: String = raw.trim().chars().take(40).collect();
    if n.is_empty() {
        return String::new();
    }
    n.chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect()
}

fn clamp_label(v: &Value) -> String {
    clean_text(v.clone(), MAX_LABEL_CHARS)
}

fn clamp_detail(v: &Value) -> String {
    clean_text(v.clone(), MAX_DETAIL_CHARS)
}

/// 下一个 n{n} 节点 id（与 tnfb 兼容；桌面版的 g…/b… id 不会冲突）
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

fn has_root(nodes: &[Value]) -> bool {
    #[allow(dead_code)]
    nodes
        .iter()
        .any(|n| n.get("parent").map(|p| p.is_null() || p.as_str() == Some("root")).unwrap_or(false))
}

// ---------- prompt（移植自 tnfb） ----------

const DEPTH_GUIDE: &str =
    "第 1 层是主题根节点，第 2 层放 6-8 个一级方向分支|\
     第 1 层是主题根节点，第 2 层放 5-6 个一级方向，第 3 层每个一级下挂 3-4 个具体分支|\
     第 1 层是主题根节点，第 2 层 5-6 个一级方向，第 3 层每个挂 3-4 个子分支，第 4 层再挂 2-3 个更具体的叶子|\
     第 1 层是主题根节点，往下每层 2-4 个子分支，逐层具体化，最深层落到可直接执行的细节";

fn depth_guide_text(depth: u64) -> &'static str {
    // DEPTH_GUIDE 用 | 分隔 2/3/4/5 层的引导语
    let parts: Vec<&str> = DEPTH_GUIDE.split('|').collect();
    match depth {
        2 => parts[0],
        4 => parts[2],
        5 => parts[3],
        _ => parts[1],
    }
}

fn tone_text(diverge_level: u64) -> &'static str {
    if diverge_level <= 33 {
        "务实收敛，贴近常见可落地的方向"
    } else if diverge_level >= 67 {
        "大胆跨领域联想，允许非常规角度"
    } else {
        "平衡兼顾常规与新颖角度"
    }
}

fn build_new_topic_messages(
    topic: &str,
    depth: u64,
    requirement: &str,
    diverge_level: u64,
) -> Vec<Value> {
    let sys = "你是一个头脑风暴引擎。严格只输出一个 JSON 对象，不要输出任何解释文字或 Markdown 代码块之外的内容。\
        JSON 结构：{\"label\":\"根节点名\",\"detail\":\"根节点一句话说明\",\"children\":[{\"label\":\"...\",\"detail\":\"...\",\"children\":[...]}]}\
        要求：label 简短（4-12 字）；detail 是一句 15-40 字的说明；不要重复方向；不要输出注释。";
    let user = format!(
        "主题：{topic}\n树深度：{depth} 层（含根节点）。{}\n发散风格：{}（发散度 {diverge_level}/100）\n{}只输出 JSON。",
        depth_guide_text(depth),
        tone_text(diverge_level),
        if requirement.is_empty() {
            String::new()
        } else {
            format!("分层要求（必须遵守，逐层落实）：{requirement}\n")
        }
    );
    vec![json!({ "role": "system", "content": sys }), json!({ "role": "user", "content": user })]
}

fn build_expand_messages(
    topic: &str,
    node_label: &str,
    node_detail: &str,
    siblings: &[String],
    diverge_level: u64,
    requirement: &str,
) -> Vec<Value> {
    let sys = "你是一个头脑风暴引擎。严格只输出一个 JSON 对象：{\"children\":[{\"label\":\"...\",\"detail\":\"...\"},...]}，不要输出其他内容。\
        label 简短（4-12 字），detail 一句 15-40 字的说明。";
    let user = format!(
        "脑暴主题：{topic}\n要展开的节点：「{node_label}」{}\n{}请给出 3 个新的子分支。发散风格：{}（{diverge_level}/100）。\n{}只输出 JSON。",
        if node_detail.is_empty() { String::new() } else { format!("（{node_detail}）") },
        if siblings.is_empty() {
            String::new()
        } else {
            format!("它已有的子分支（必须避开这些方向，不许重复）：{}\n", siblings.join("、"))
        },
        tone_text(diverge_level),
        if requirement.is_empty() {
            String::new()
        } else {
            format!("额外要求：{requirement}\n")
        }
    );
    vec![json!({ "role": "system", "content": sys }), json!({ "role": "user", "content": user })]
}

// ---------- 整树生成 ----------

/// 嵌套树 → 扁平 nodes[]（根 id = root，其余 n{n}）
fn flatten_tree(tree: &Value) -> Vec<Value> {
    let mut nodes: Vec<Value> = Vec::new();
    let mut counter: u64 = 0;
    fn walk(item: &Value, parent: Option<&str>, nodes: &mut Vec<Value>, counter: &mut u64) {
        let obj = match item.as_object() {
            Some(o) => o,
            None => return,
        };
        let label = clean_text(item.get("label").cloned().unwrap_or(Value::Null), MAX_LABEL_CHARS);
        if label.is_empty() {
            return;
        }
        *counter += 1;
        let id = match parent {
            None => "root".to_string(),
            Some(_) => format!("n{}", counter),
        };
        let mut node = Map::new();
        node.insert("id".into(), json!(id));
        node.insert(
            "parent".into(),
            match parent {
                None => Value::Null,
                Some(p) => json!(p),
            },
        );
        node.insert("label".into(), json!(label));
        node.insert(
            "detail".into(),
            json!(clean_text(item.get("detail").cloned().unwrap_or(Value::Null), MAX_DETAIL_CHARS)),
        );
        node.insert("favorite".into(), json!(false));
        nodes.push(Value::Object(node));
        if let Some(children) = obj.get("children").and_then(|c| c.as_array()) {
            for ch in children {
                walk(ch, Some(&id), nodes, counter);
            }
        }
    }
    // 兼容 {"root":{...}} 或直接 {...}
    let root_item = tree.get("root").unwrap_or(tree);
    walk(root_item, None, &mut nodes, &mut counter);
    nodes
}

/// 请求级 LLM 覆盖（对齐 tnfb 的 sanitizeLlm）：来自前端的自定义供应商配置，
/// 仅本次请求有效，绝不落盘。无效/缺失时返回 None 走内置兜底配置。
fn resolve_llm(state: &AppState, body: &Value) -> Result<LlmConfig, (u16, String)> {
    let base_cfg = crate::llm::load_config(&state.data_dir)
        .ok_or((400, "未配置生成模型（llm.json 已禁用或缺少 apiKey）".to_string()))?;
    if let Some(llm) = body.get("llm").and_then(|l| l.as_object()) {
        let base_url = llm
            .get("baseUrl")
            .and_then(|b| b.as_str())
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .unwrap_or_default();
        let api_key = llm
            .get("apiKey")
            .and_then(|k| k.as_str())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let model = llm
            .get("model")
            .and_then(|m| m.as_str())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let valid = (base_url.starts_with("http://") || base_url.starts_with("https://"))
            && !api_key.is_empty()
            && !model.is_empty();
        if valid {
            return Ok(LlmConfig {
                enabled: true,
                base_url,
                api_key,
                model,
            });
        }
    }
    Ok(base_cfg)
}

pub fn generate(state: &AppState, body: &Value) -> Result<Value, (u16, String)> {
    let mode = body.get("mode").and_then(|m| m.as_str()).unwrap_or("");
    // 互斥：一次只跑一个同步生成任务
    if GENERATING.swap(true, Ordering::SeqCst) {
        return Err((429, "有生成任务正在进行中，请稍候".into()));
    }
    write_heartbeat(state, true, "fallback-llm");
    let result = generate_inner(state, body, mode);
    write_heartbeat(state, false, "fallback-llm");
    GENERATING.store(false, Ordering::SeqCst);
    result
}

fn generate_inner(state: &AppState, body: &Value, mode: &str) -> Result<Value, (u16, String)> {
    // 请求级 LLM 覆盖（body.llm）优先于内置兜底配置
    let cfg: LlmConfig = resolve_llm(state, body)?;

    if mode == "new" {
        let topic = sanitize_topic_name(body.get("topic").unwrap_or(&Value::Null));
        let depth = body
            .get("depth")
            .and_then(|d| d.as_u64())
            .unwrap_or(3)
            .clamp(2, 5);
        let requirement: String = body
            .get("requirement")
            .and_then(|r| r.as_str())
            .unwrap_or("")
            .chars()
            .take(500)
            .collect();
        let diverge_level = body
            .get("divergeLevel")
            .and_then(|d| d.as_u64())
            .unwrap_or(50)
            .clamp(0, 100);
        if topic.is_empty() {
            return Err((400, "主题不能为空".into()));
        }
        let fp = state.topics_dir().join(format!("{topic}.json"));
        if let Some((_, existing)) = crate::store::read_json_file(&fp) {
            let non_empty = existing
                .get("nodes")
                .and_then(|n| n.as_array())
                .map(|a| !a.is_empty())
                .unwrap_or(false);
            if non_empty {
                return Err((409, format!("主题「{topic}」已存在，请换一个名字")));
            }
        }
        let messages = build_new_topic_messages(&topic, depth, &requirement, diverge_level);
        let max_tokens = if depth >= 4 { 20000 } else { 9000 };
        let tree = call_llm_json(&cfg, messages, max_tokens, 0.4 + (diverge_level as f64 / 100.0) * 0.6, &state.data_dir)
            .map_err(|e| (500, e))?;
        let nodes = flatten_tree(&tree);
        if nodes.is_empty() {
            return Err((500, "模型没有生成有效节点，请重试".into()));
        }
        let count = nodes.len();
        let data = json!({
            "topic": topic,
            "diverge": if diverge_level <= 33 { "conservative" } else if diverge_level >= 67 { "divergent" } else { "balanced" },
            "divergeLevel": diverge_level,
            "requirement": requirement,
            "depth": depth,
            "createdAt": now_iso(),
            "nodes": nodes,
        });
        write_json_atomic(&fp, &data).map_err(|e| (500, e))?;
        state.set_current(&topic);
        return Ok(json!({ "ok": true, "topic": topic, "nodeCount": count }));
    }

    if mode == "expand" {
        let node_id = body
            .get("nodeId")
            .and_then(|n| n.as_str())
            .unwrap_or("")
            .to_string();
        let requirement: String = body
            .get("requirement")
            .and_then(|r| r.as_str())
            .unwrap_or("")
            .chars()
            .take(500)
            .collect();
        let diverge_level = body
            .get("divergeLevel")
            .and_then(|d| d.as_u64())
            .unwrap_or(50)
            .clamp(0, 100);
        let graph_path = state.current_graph_path();
        let mut graph = crate::store::read_json_file(&graph_path)
            .map(|(_, v)| v)
            .ok_or((404, "还没有主题".to_string()))?;
        let topic = graph.get("topic").and_then(|t| t.as_str()).unwrap_or("").to_string();
        let nodes_arr = graph
            .get("nodes")
            .and_then(|n| n.as_array())
            .ok_or((500, "图结构异常".to_string()))?;
        let node = find_node(&graph, &node_id).cloned().ok_or((404, "目标节点不存在".to_string()))?;
        let node_label = node.get("label").and_then(|l| l.as_str()).unwrap_or("").to_string();
        let node_detail = node.get("detail").and_then(|l| l.as_str()).unwrap_or("").to_string();
        let siblings: Vec<String> = nodes_arr
            .iter()
            .filter(|n| n.get("parent").and_then(|p| p.as_str()) == Some(node_id.as_str()))
            .filter_map(|n| n.get("label").and_then(|l| l.as_str()).map(String::from))
            .collect();
        let messages =
            build_expand_messages(&topic, &node_label, &node_detail, &siblings, diverge_level, &requirement);
        let parsed = call_llm_json(&cfg, messages, 4000, 0.4 + (diverge_level as f64 / 100.0) * 0.6, &state.data_dir)
            .map_err(|e| (500, e))?;
        let kids = parsed.get("children").and_then(|c| c.as_array()).cloned().unwrap_or_default();
        let added_out;
        let mut new_nodes: Vec<Value> = Vec::new();
        {
            let arr = graph["nodes"].as_array_mut().unwrap();
            for k in &kids {
                let label = clamp_label(k.get("label").unwrap_or(&Value::Null));
                if label.is_empty() || siblings.iter().any(|s| s == &label) {
                    continue; // 空 label / 与已有子分支重复 → 跳过
                }
                let id = {
                    // 基于「已有节点 + 已排队新节点」取下一个 id
                    let mut all = arr.clone();
                    all.extend(new_nodes.iter().cloned());
                    next_node_id(&all)
                };
                new_nodes.push(json!({
                    "id": id, "parent": node_id, "label": label,
                    "detail": clamp_detail(k.get("detail").unwrap_or(&Value::Null)),
                    "favorite": false
                }));
            }
            let added_now = new_nodes.len();
            if added_now == 0 {
                return Err((500, "模型没有生成有效的新分支，请重试".into()));
            }
            arr.extend(new_nodes);
            // 生成完成必须停止流光
            if let Some(obj) = arr.iter_mut().find(|n| n.get("id").and_then(|x| x.as_str()) == Some(node_id.as_str())) {
                if let Some(o) = obj.as_object_mut() {
                    o.remove("pending");
                }
            }
            added_out = added_now;
        }
        graph["updatedAt"] = json!(now_iso());
        write_json_atomic(&graph_path, &graph).map_err(|e| (500, e))?;
        return Ok(json!({ "ok": true, "topic": topic, "nodeId": node_id, "added": added_out }));
    }

    Err((400, "未知 mode，支持 new / expand".into()))
}

// ---------- AI 对话修改 ----------

/// 当前树 → [id] 缩进文本（模型上下文）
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
    fn walk(id: &str, depth: usize, by_parent: &std::collections::HashMap<String, Vec<&Value>>, lines: &mut Vec<String>) {
        if let Some(kids) = by_parent.get(id) {
            for n in kids {
                let indent = "  ".repeat(depth);
                let label = n.get("label").and_then(|l| l.as_str()).unwrap_or("");
                let detail = n.get("detail").and_then(|l| l.as_str()).unwrap_or("");
                let nid = n.get("id").and_then(|l| l.as_str()).unwrap_or("");
                let fav = if n.get("favorite").and_then(|f| f.as_bool()).unwrap_or(false) { " ★收藏" } else { "" };
                lines.push(format!("{indent}[{nid}] {label}{}{fav}", if detail.is_empty() { String::new() } else { format!(" — {detail}") }));
                walk(nid, depth + 1, by_parent, lines);
            }
        }
    }
    walk("__root__", 0, &by_parent, &mut lines);
    lines.join("\n")
}

fn add_children(nodes: &mut Vec<Value>, parent_id: &str, children: &Value) -> usize {
    let mut added = 0;
    if let Some(arr) = children.as_array() {
        for ch in arr {
            let label = clamp_label(ch.get("label").unwrap_or(&Value::Null));
            if label.is_empty() {
                continue;
            }
            let id = next_node_id(nodes);
            nodes.push(json!({
                "id": id, "parent": parent_id, "label": label,
                "detail": clamp_detail(ch.get("detail").unwrap_or(&Value::Null)),
                "favorite": false
            }));
            added += 1;
            if let Some(grand) = ch.get("children") {
                added += add_children(nodes, &id, grand);
            }
        }
    }
    added
}

/// 执行对话修改 actions，返回（修改数, 跳过说明）
fn execute_chat_actions(graph: &mut Value, actions: &Value) -> (usize, Vec<String>) {
    let mut changes = 0usize;
    let mut notes: Vec<String> = Vec::new();
    let empty = vec![];
    let list = actions.as_array().unwrap_or(&empty);
    for (i, a) in list.iter().enumerate() {
        let op = a.get("op").and_then(|o| o.as_str()).unwrap_or("");
        let nodes = match graph.get_mut("nodes").and_then(|n| n.as_array_mut()) {
            Some(n) => n,
            None => break,
        };
        if op == "add" {
            let parent_id = a.get("parent").and_then(|p| p.as_str()).unwrap_or("");
            let parent_ok = if parent_id.is_empty() {
                false
            } else {
                nodes.iter().any(|n| n.get("id").and_then(|x| x.as_str()) == Some(parent_id))
                    || parent_id == "root" && nodes.iter().any(|n| n.get("id").and_then(|x| x.as_str()) == Some("root"))
            };
            let parent = if parent_ok {
                parent_id.to_string()
            } else if nodes.iter().any(|n| n.get("id").and_then(|x| x.as_str()) == Some("root")) {
                "root".to_string()
            } else {
                notes.push(format!("第{}条 add 被跳过：找不到父节点", i + 1));
                continue;
            };
            let label = clamp_label(a.get("label").unwrap_or(&Value::Null));
            if label.is_empty() {
                notes.push(format!("第{}条 add 被跳过：label 为空", i + 1));
                continue;
            }
            let id = next_node_id(nodes);
            nodes.push(json!({
                "id": id, "parent": parent, "label": label,
                "detail": clamp_detail(a.get("detail").unwrap_or(&Value::Null)),
                "favorite": false
            }));
            changes += 1;
            if let Some(children) = a.get("children") {
                changes += add_children(nodes, &id, children);
            }
        } else if op == "update" {
            let nid = a.get("node").and_then(|n| n.as_str()).unwrap_or("");
            let target = nodes.iter_mut().find(|n| n.get("id").and_then(|x| x.as_str()) == Some(nid));
            match target {
                None => notes.push(format!("第{}条 update 被跳过：节点不存在", i + 1)),
                Some(n) => {
                    let obj = n.as_object_mut().unwrap();
                    if let Some(l) = a.get("label") {
                        let v = clamp_label(l);
                        if !v.is_empty() {
                            obj.insert("label".into(), json!(v));
                        }
                    }
                    if let Some(d) = a.get("detail") {
                        obj.insert("detail".into(), json!(clamp_detail(d)));
                    }
                    changes += 1;
                }
            }
        } else if op == "delete" {
            let id = a.get("node").and_then(|n| n.as_str()).unwrap_or("").to_string();
            if id == "root" || !nodes.iter().any(|n| n.get("id").and_then(|x| x.as_str()) == Some(id.as_str())) {
                notes.push(format!("第{}条 delete 被跳过：节点不存在或是根节点", i + 1));
                continue;
            }
            let mut doomed: Vec<String> = vec![id];
            let mut grown = true;
            while grown {
                grown = false;
                for n in nodes.iter() {
                    let nid = n.get("id").and_then(|x| x.as_str()).unwrap_or("");
                    let pid = n.get("parent").and_then(|x| x.as_str()).unwrap_or("");
                    if !nid.is_empty()
                        && !doomed.iter().any(|d| d == nid)
                        && doomed.iter().any(|d| d == pid)
                    {
                        doomed.push(nid.to_string());
                        grown = true;
                    }
                }
            }
            nodes.retain(|n| {
                let nid = n.get("id").and_then(|x| x.as_str()).unwrap_or("");
                !doomed.iter().any(|d| d == nid)
            });
            changes += 1;
        }
    }
    (changes, notes)
}

fn build_chat_messages(graph: &Value, message: &str, history: &Value) -> Vec<Value> {
    let sys = "你是脑图编辑助手，可以直接修改用户的脑图。严格只输出一个 JSON 对象，格式：\
        {\"reply\":\"用中文简短说明你做了哪些修改或回答用户\",\"actions\":[...]}。\
        actions 每项是一种操作：\
        {\"op\":\"add\",\"parent\":\"<父节点id>\",\"label\":\"...\",\"detail\":\"...\",\"children\":[可选嵌套子节点]}；\
        {\"op\":\"update\",\"node\":\"<节点id>\",\"label\":\"...\",\"detail\":\"...\"}（label/detail 至少给一个）；\
        {\"op\":\"delete\",\"node\":\"<节点id>\"}（会连同子树删除，root 不可删）。\
        要求：label 4-12 字，detail 一句 15-40 字；新增节点不要与同级已有节点重复；\
        root 是根节点 id；纯提问或不需要修改时 actions 返回 []。只输出 JSON，不要其他文字。";
    let mut msgs = vec![json!({ "role": "system", "content": sys })];
    if let Some(h) = history.as_array() {
        for item in h
            .iter()
            .filter(|x| {
                matches!(x.get("role").and_then(|r| r.as_str()), Some("user") | Some("assistant"))
                    && x.get("content").and_then(|c| c.as_str()).map(|c| !c.trim().is_empty()).unwrap_or(false)
            })
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            let content: String = item
                .get("content")
                .and_then(|c| c.as_str())
                .unwrap_or("")
                .chars()
                .take(600)
                .collect();
            msgs.push(json!({ "role": item.get("role").and_then(|r| r.as_str()).unwrap_or("user"), "content": content }));
        }
    }
    let topic = graph.get("topic").and_then(|t| t.as_str()).unwrap_or("");
    let user_msg: String = message.chars().take(1000).collect();
    msgs.push(json!({
        "role": "user",
        "content": format!("当前脑图「{topic}」的完整结构（[id] 缩进表示层级）：\n{}\n\n用户要求：{user_msg}\n只输出 JSON。", render_tree_text(graph))
    }));
    msgs
}

pub fn chat(state: &AppState, body: &Value) -> Result<Value, (u16, String)> {
    let message = body
        .get("message")
        .and_then(|m| m.as_str())
        .map(str::trim)
        .unwrap_or("");
    if message.is_empty() {
        return Err((400, "消息不能为空".into()));
    }
    let graph_path = state.current_graph_path();
    let mut graph = crate::store::read_json_file(&graph_path)
        .map(|(_, v)| v)
        .ok_or((404, "还没有主题".to_string()))?;
    let empty = json!([]);
    let node_count = graph
        .get("nodes")
        .and_then(|n| n.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    if node_count == 0 {
        return Err((400, "当前主题是空的".into()));
    }
    if GENERATING.swap(true, Ordering::SeqCst) {
        return Err((429, "有生成任务正在进行中，请稍候".into()));
    }
    write_heartbeat(state, true, "fallback-llm");
    let result = chat_inner(state, body, message, &mut graph, &empty);
    write_heartbeat(state, false, "fallback-llm");
    GENERATING.store(false, Ordering::SeqCst);
    result
}

fn chat_inner(
    state: &AppState,
    body: &Value,
    message: &str,
    graph: &mut Value,
    _empty: &Value,
) -> Result<Value, (u16, String)> {
    let cfg: LlmConfig = resolve_llm(state, body)?;
    let history = body.get("history").cloned().unwrap_or(Value::Null);
    let messages = build_chat_messages(graph, message, &history);
    let lvl = graph.get("divergeLevel").and_then(|d| d.as_u64()).unwrap_or(50);
    let parsed = call_llm_json(&cfg, messages, 6000, 0.5 + (lvl as f64 / 100.0) * 0.4, &state.data_dir)
        .map_err(|e| (500, e))?;
    let reply: String = parsed
        .get("reply")
        .and_then(|r| r.as_str())
        .unwrap_or("已完成。")
        .chars()
        .take(800)
        .collect();
    let (changes, notes) = execute_chat_actions(graph, parsed.get("actions").unwrap_or(&Value::Null));
    if changes > 0 {
        graph["updatedAt"] = json!(now_iso());
        let gp = state.current_graph_path();
        write_json_atomic(&gp, graph).map_err(|e| (500, e))?;
    }
    let node_count = graph.get("nodes").and_then(|n| n.as_array()).map(|a| a.len()).unwrap_or(0);
    Ok(json!({
        "ok": true,
        "reply": reply + if notes.is_empty() { String::new() } else { format!("（部分操作被跳过：{}）", notes.join("；")) }.as_str(),
        "changes": changes,
        "nodeCount": node_count
    }))
}

// 保持 Path 导入使用（call_llm_json 参数类型）
#[allow(dead_code)]
fn _path_used(_p: &Path) {}
