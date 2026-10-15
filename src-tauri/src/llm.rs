// 兜底大模型生成器：没有外部 AI 会话接入时，自动消费生成队列。
//
// 设计原则：
//   1. 外部 AI 优先 —— 外部值守/写回在忙（wait-job / process-queue 的 busy 心跳新鲜）时让路
//   2. requestId 幂等 —— 与外部 AI 抢到同一任务也不会重复生成（queue_consume 保证）
//   3. 失败退避 —— API 出错后退避重试，避免烧坏队列；错误写入 interactions.jsonl 可查
//
// 配置：数据目录 llm.json（首次启动自动写入默认值，用户可编辑关闭）：
//   { "enabled": true, "baseUrl": "https://api.agnes-ai.cn/v1",
//     "apiKey": "sk-...", "model": "agnes-3.0-flash" }
use crate::store::{
    append_jsonl, clean_text, now_iso, queue_consume, read_json_file, write_heartbeat,
    write_text_atomic, AppState, GENERATING, MAX_LABEL_CHARS,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const FALLBACK_SOURCE: &str = "fallback-llm";
const POLL_MS: u64 = 3000;
const FAIL_BACKOFF_MS: u64 = 10_000;

#[derive(Clone)]
pub struct LlmConfig {
    #[allow(dead_code)]
    pub enabled: bool,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

pub fn config_path(data_dir: &Path) -> PathBuf {
    data_dir.join("llm.json")
}

/// xor 混淆的解码（与 tnfb 网页版 agnes.json 的 {"k":"..."} 格式互通）
fn deobfuscate_key(k_b64: &str) -> String {
    use base64::Engine;
    let secret = b"tnfb-2026-oct";
    let decoded = match base64::engine::general_purpose::STANDARD.decode(k_b64.trim()) {
        Ok(d) => d,
        Err(_) => return String::new(),
    };
    decoded
        .iter()
        .enumerate()
        .map(|(i, b)| (b ^ secret[i % secret.len()]) as char)
        .collect()
}

/// 首次启动写入默认配置（Agnes 3.0 Flash 兜底）
pub fn seed_config(data_dir: &Path) {
    let path = config_path(data_dir);
    if path.exists() {
        return;
    }
    let default = json!({
        "enabled": true,
        "baseUrl": "https://api.agnes-ai.cn/v1",
        "apiKey": "sk-m0YWHtCz5CQbNILFNigFqO1TW8IdbPL7phz0EZP9xllj3HFP",
        "model": "agnes-3.0-flash",
        "note": "兜底大模型：无外部 AI 接入时自动消费看板生成队列；enabled=false 关闭。也支持 {\"k\":\"<base64混淆>\"} 形式（与 tnfb 网页版互通）"
    });
    let _ = write_text_atomic(&path, &serde_json::to_string_pretty(&default).unwrap());
}

pub fn load_config(data_dir: &Path) -> Option<LlmConfig> {
    // 环境变量优先（与 tnfb 网页版约定一致）
    let env_key = std::env::var("AGNES_API_KEY").ok().filter(|k| !k.is_empty());
    let env_base = std::env::var("AGNES_BASE_URL").ok().filter(|b| !b.is_empty());
    let env_model = std::env::var("AGNES_MODEL").ok().filter(|m| !m.is_empty());

    let file = read_json_file(&config_path(data_dir)).map(|(_, v)| v);
    let enabled = file
        .as_ref()
        .and_then(|v| v.get("enabled"))
        .and_then(|e| e.as_bool())
        .unwrap_or(true); // 无 enabled 字段的配置（如 tnfb 的 agnes.json）默认视为启用
    let api_key = env_key.or_else(|| {
        file.as_ref().and_then(|v| {
            if let Some(k) = v.get("apiKey").and_then(|x| x.as_str()) {
                if !k.is_empty() {
                    return Some(k.to_string());
                }
            }
            // 兼容 {"k":"<base64(xor(key,'tnfb-2026-oct'))>"} 混淆形式
            v.get("k")
                .and_then(|x| x.as_str())
                .map(deobfuscate_key)
                .filter(|k| !k.is_empty())
        })
    })?;
    if !enabled {
        return None;
    }
    let base_url = env_base
        .or_else(|| {
            file.as_ref()
                .and_then(|v| v.get("baseUrl").and_then(|b| b.as_str()).map(String::from))
        })
        .unwrap_or_else(|| "https://api.agnes-ai.cn/v1".into())
        .trim_end_matches('/')
        .to_string();
    let model = env_model
        .or_else(|| {
            file.as_ref()
                .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(String::from))
        })
        .unwrap_or_else(|| "agnes-3.0-flash".into());
    Some(LlmConfig {
        enabled,
        base_url,
        api_key,
        model,
    })
}

pub fn set_enabled(data_dir: &Path, enabled: bool) -> bool {
    let path = config_path(data_dir);
    let mut v = read_json_file(&path).map(|(_, v)| v).unwrap_or_else(|| json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert("enabled".into(), json!(enabled));
    }
    write_text_atomic(&path, &serde_json::to_string_pretty(&v).unwrap().as_str())
        .is_ok()
}

pub fn is_enabled(data_dir: &Path) -> bool {
    load_config(data_dir).is_some()
}

/// 值守线程：让路规则 + 幂等消费
pub fn spawn_fallback(state: Arc<AppState>) {
    std::thread::spawn(move || loop {
        let cfg = load_config(&state.data_dir);
        let Some(cfg) = cfg else {
            // 兜底关闭：不碰心跳，把状态灯完全让给外部值守
            std::thread::sleep(Duration::from_millis(POLL_MS * 4));
            continue;
        };

        // 外部 AI 正在忙（busy 心跳新鲜且来源不是自己）→ 让路
        if external_busy(&state) {
            std::thread::sleep(Duration::from_millis(POLL_MS));
            continue;
        }
        // 内置同步生成（整树 / 对话修改）进行中 → 让路
        if GENERATING.load(std::sync::atomic::Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(POLL_MS));
            continue;
        }

        // 写锁被 queue_consume 占用 → 让路
        if state.write_lock.try_lock().is_err() {
            std::thread::sleep(Duration::from_millis(POLL_MS));
            continue;
        }
        // try_lock 拿到的 guard 立即释放（上面只是探测）

        match read_queue_head(&state) {
            Some(job) => {
                write_heartbeat(&state, true, FALLBACK_SOURCE);
                let result = generate_and_consume(&state, &cfg, &job);
                write_heartbeat(&state, false, FALLBACK_SOURCE);
                if let Err(e) = result {
                    log_error(&state, &format!("{e}"));
                    std::thread::sleep(Duration::from_millis(FAIL_BACKOFF_MS));
                }
            }
            None => {
                write_heartbeat(&state, false, FALLBACK_SOURCE);
                std::thread::sleep(Duration::from_millis(POLL_MS));
            }
        }
    });
}

fn external_busy(state: &AppState) -> bool {
    match std::fs::read_to_string(state.heartbeat_path()) {
        Ok(t) => match serde_json::from_str::<Value>(&t) {
            Ok(v) => {
                let ts = v.get("ts").and_then(|x| x.as_u64()).unwrap_or(0) as u128;
                let busy = v.get("busy").and_then(|x| x.as_bool()).unwrap_or(false);
                let source = v.get("source").and_then(|x| x.as_str()).unwrap_or("");
                let fresh = ts > 0
                    && now_iso_age_ms(ts) < 120_000;
                busy && fresh && source != FALLBACK_SOURCE
            }
            Err(_) => false,
        },
        Err(_) => false,
    }
}

fn now_iso_age_ms(ts_ms: u128) -> u128 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    now.saturating_sub(ts_ms)
}

fn read_queue_head(state: &AppState) -> Option<Value> {
    let text = std::fs::read_to_string(state.queue_path()).ok()?;
    let first = text.split('\n').find(|l| !l.trim().is_empty())?;
    serde_json::from_str(first).ok()
}

fn log_error(state: &AppState, message: &str) {
    let _ = append_jsonl(
        &state.event_path(),
        &json!({ "ts": now_iso(), "source": FALLBACK_SOURCE, "type": "error", "message": message }),
    );
}

fn generate_and_consume(
    state: &Arc<AppState>,
    cfg: &LlmConfig,
    job: &Value,
) -> Result<(), String> {
    let job_type = job.get("type").and_then(|t| t.as_str()).unwrap_or("");
    if job_type != "expand" && job_type != "expand_request" {
        // 只处理展开类请求；其他类型留给外部 AI / 人工
        return Err(format!("跳过不支持的队列类型: {job_type}（不消费，留给外部处理）"));
    }
    let node_id = job
        .get("nodeId")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    if node_id.is_empty() {
        return Err("队列项缺少 nodeId".into());
    }
    let request_id = job
        .get("id")
        .and_then(|i| i.as_str())
        .unwrap_or("")
        .to_string();
    if request_id.is_empty() {
        return Err("队列项缺少 id（无法幂等出队），跳过".into());
    }
    let diverge_level = job
        .get("divergeLevel")
        .and_then(|d| d.as_u64())
        .unwrap_or(50);

    // 目标节点上下文：当前主题图
    let graph = read_json_file(&state.current_graph_path())
        .map(|(_, v)| v)
        .ok_or("当前主题图不可读")?;
    let nodes = graph
        .get("nodes")
        .and_then(|n| n.as_array())
        .ok_or("图结构异常")?;
    let target = nodes
        .iter()
        .find(|n| n.get("id").and_then(|x| x.as_str()) == Some(node_id.as_str()))
        .ok_or(format!("目标节点不存在: {node_id}"))?
        .clone();
    let target_label = target.get("label").and_then(|l| l.as_str()).unwrap_or("");
    let target_detail = target.get("detail").and_then(|l| l.as_str()).unwrap_or("");
    let topic = graph.get("topic").and_then(|t| t.as_str()).unwrap_or("头脑风暴");
    // 避免重复：目标节点已有子节点 + 同级兄弟
    let existing_children: Vec<String> = nodes
        .iter()
        .filter(|n| n.get("parent").and_then(|p| p.as_str()) == Some(node_id.as_str()))
        .filter_map(|n| n.get("label").and_then(|l| l.as_str()).map(String::from))
        .collect();
    let siblings: Vec<String> = {
        let parent = target.get("parent").and_then(|p| p.as_str()).unwrap_or("");
        nodes
            .iter()
            .filter(|n| {
                n.get("id").and_then(|x| x.as_str()) != Some(node_id.as_str())
                    && n.get("parent").and_then(|p| p.as_str()) == Some(parent)
            })
            .filter_map(|n| n.get("label").and_then(|l| l.as_str()).map(String::from))
            .collect()
    };

    let user_prompt = format!(
        "主题：{topic}\n发散度：{diverge_level}/100（0-33 务实收敛，34-66 平衡，67-100 大胆跨领域）\n\
         请围绕节点「{target_label}」（说明：{target_detail}）展开 {n_branches} 个新的子分支。\n\
         已有子分支（不要重复）：{children}\n同级分支（方向上避开）：{siblings}\n\n\
         只输出 JSON，不要任何解释或代码块标记，格式：\n\
         {{\"branches\":[{{\"label\":\"4-12字分支名\",\"detail\":\"15-40字一句话说明\"}}]}}",
        n_branches = 3,
        children = if existing_children.is_empty() { "无".to_string() } else { existing_children.join("、") },
        siblings = if siblings.is_empty() { "无".to_string() } else { siblings.join("、") },
    );

    let branches = call_llm_branches(cfg, &user_prompt, &state.data_dir)?;
    if branches.is_empty() {
        return Err("模型未返回可用分支".into());
    }

    let result = json!({
        "requestId": request_id,
        "type": "expand",
        "nodeId": node_id,
        "branches": branches,
        "generatedBy": "agnes-fallback"
    });
    let outcome = queue_consume(state, &result).map_err(|(_, e)| e)?;
    let _ = append_jsonl(
        &state.event_path(),
        &json!({
            "ts": now_iso(), "source": FALLBACK_SOURCE, "type": "generated",
            "nodeId": node_id, "requestId": request_id,
            "added": outcome.get("added").and_then(|a| a.as_u64()).unwrap_or(0)
        }),
    );
    Ok(())
}

/// 调用 chat/completions，返回首个 choice 的 content 原文
pub fn call_llm_raw(
    cfg: &LlmConfig,
    messages: &[Value],
    max_tokens: u64,
    temperature: f64,
) -> Result<String, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|e| e.to_string())?;
    let body = json!({
        "model": cfg.model,
        "messages": messages,
        "temperature": temperature,
        "max_tokens": max_tokens
    });
    let resp = client
        .post(format!("{}/chat/completions", cfg.base_url))
        .bearer_auth(&cfg.api_key)
        .json(&body)
        .send()
        .map_err(|e| format!("请求失败: {e}"))?;
    let status = resp.status();
    let text = resp.text().map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("API {status}: {}", truncate(&text, 300)));
    }
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("响应解析失败: {e}"))?;
    if let Some(err) = v.get("error") {
        return Err(format!("API 错误: {}", truncate(&err.to_string(), 300)));
    }
    v.get("choices")
        .and_then(|c| c.as_array())
        .and_then(|c| c.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .map(String::from)
        .ok_or("响应缺少 choices[0].message.content".to_string())
}

/// 从模型输出里稳健地抠出 JSON（容忍 ```json 围栏与前后杂讯）
pub fn parse_json_loose(text: &str) -> Result<Value, String> {
    let mut t = text.trim().to_string();
    t = t.replace("```json", "```").replace("```JSON", "```");
    if let Some(fence) = t.find("```") {
        if let Some(end_rel) = t[fence + 3..].find("```") {
            t = t[fence + 3..fence + 3 + end_rel].to_string();
        }
    }
    let s = t.find('{').ok_or("模型输出中找不到 JSON")?;
    let e = t.rfind('}').ok_or("模型输出中找不到 JSON")?;
    if e <= s {
        return Err("JSON 对象不完整".into());
    }
    serde_json::from_str(&t[s..=e]).map_err(|e| format!("JSON 解析失败: {e}"))
}

/// 调 JSON 并自带一次纠错重试：模型偶发输出不合法 JSON 时，
/// 把原始输出喂回去要求重新输出；原始输出留档到数据目录 last-raw.txt 便于排查。
pub fn call_llm_json(
    cfg: &LlmConfig,
    mut messages: Vec<Value>,
    max_tokens: u64,
    temperature: f64,
    data_dir: &Path,
) -> Result<Value, String> {
    let mut last_err: Option<String> = None;
    for attempt in 0..2 {
        let temp = if attempt == 0 { temperature } else { temperature.min(0.6) };
        let text = call_llm_raw(cfg, &messages, max_tokens, temp)?;
        let _ = write_text_atomic(&data_dir.join("last-raw.txt"), &text);
        match parse_json_loose(&text) {
            Ok(v) => return Ok(v),
            Err(e) => {
                last_err = Some(e.clone());
                messages.push(json!({ "role": "assistant", "content": truncate(&text, 2000) }));
                messages.push(json!({ "role": "user", "content": format!(
                    "你上一次的输出不是合法 JSON（{e}）。请重新输出完整、严格合法的 JSON：不要尾逗号、数组元素之间必须有逗号、字符串内的双引号要转义。只输出 JSON，不要任何其他文字。"
                )}));
            }
        }
    }
    Err(format!(
        "模型连续两次输出都不是合法 JSON（{}），请重试",
        last_err.unwrap_or_default()
    ))
}

/// 模型接入探测：无状态转发（Key 不落盘），GET {base}/models 列模型并测延迟
pub fn probe(base_url: &str, api_key: &str) -> Value {
    let t0 = std::time::Instant::now();
    let base = base_url.trim().trim_end_matches('/').to_string();
    let key = api_key.trim().to_string();
    if !base.starts_with("http://") && !base.starts_with("https://") || key.is_empty() {
        return json!({ "ok": false, "error": "Base URL 与 API Key 必填", "ms": 0 });
    }
    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
    {
        Ok(c) => c,
        Err(e) => return json!({ "ok": false, "error": e.to_string(), "ms": 0 }),
    };
    match client
        .get(format!("{base}/models"))
        .bearer_auth(&key)
        .send()
    {
        Ok(resp) => {
            let ms = t0.elapsed().as_millis() as u64;
            let status = resp.status();
            let text = resp.text().unwrap_or_default();
            if !status.is_success() {
                return json!({ "ok": false, "error": format!("HTTP {status}：{}", truncate(&text, 200)), "ms": ms });
            }
            match serde_json::from_str::<Value>(&text) {
                Ok(d) => {
                    let models: Vec<String> = d
                        .get("data")
                        .or_else(|| d.get("models"))
                        .and_then(|x| x.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|m| {
                                    m.get("id")
                                        .or_else(|| m.get("name"))
                                        .and_then(|x| x.as_str())
                                        .map(String::from)
                                })
                                .filter(|s| !s.is_empty())
                                .collect()
                        })
                        .unwrap_or_default();
                    json!({ "ok": true, "models": models, "ms": ms })
                }
                Err(e) => json!({ "ok": false, "error": format!("响应解析失败: {e}"), "ms": ms }),
            }
        }
        Err(e) => json!({ "ok": false, "error": e.to_string(), "ms": t0.elapsed().as_millis() as u64 }),
    }
}

fn call_llm_branches(cfg: &LlmConfig, user_prompt: &str, data_dir: &Path) -> Result<Vec<Value>, String> {
    let messages = vec![
        json!({ "role": "system", "content": "你是头脑风暴看板的发散引擎。严格只输出一个 JSON 对象，不输出 markdown 代码块、不解释。label 用简短中文（4-12 字），detail 一句话（15-40 字）。" }),
        json!({ "role": "user", "content": user_prompt }),
    ];
    let v = call_llm_json(cfg, messages, 2048, 0.9, data_dir)?;
    parse_branches(&v)
}

/// 从 {"branches":[...]} 里取有效分支（缺 label 的丢弃，写回端还会再过滤一次）
fn parse_branches(v: &Value) -> Result<Vec<Value>, String> {
    let branches = v
        .get("branches")
        .and_then(|b| b.as_array())
        .cloned()
        .ok_or("JSON 中没有 branches 数组")?;
    Ok(branches
        .into_iter()
        .filter(|b| {
            !clean_text(b.get("label").cloned().unwrap_or(Value::Null), MAX_LABEL_CHARS)
                .is_empty()
        })
        .collect())
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect::<String>() + "…"
    }
}
