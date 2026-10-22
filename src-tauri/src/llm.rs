// 兜底大模型生成器：没有外部 AI 会话接入时，自动消费生成队列。
//
// 设计原则：
//   1. 外部 AI 优先 —— 外部值守/写回在忙（wait-job / process-queue 的 busy 心跳新鲜）时让路
//   2. requestId 幂等 —— 与外部 AI 抢到同一任务也不会重复生成（queue_consume 保证）
//   3. 失败退避 —— API 出错后退避重试，避免烧坏队列；错误写入 interactions.jsonl 可查
//
// 配置：数据目录 llm.json（首次启动自动写入默认值，用户可编辑关闭）：
//   { "enabled": true, "baseUrl": "https://dudua.synology.me:8443/dudu-api/v1",
//     "apiKey": "sk-...", "model": "dudu-1.0-flash" }
use crate::store::{
    append_event, chat_result_put, clean_text, external_present, local_busy_now, now_iso,
    queue_consume, queue_remove, read_json_file, write_heartbeat, write_text_atomic, AppState,
    MAX_LABEL_CHARS,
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

/// 首次启动写入默认配置（dudu-1.0-flash 兜底，走 dudu-api 网关）
pub fn seed_config(data_dir: &Path) {
    let path = config_path(data_dir);
    if path.exists() {
        return;
    }
    let default = json!({
        "enabled": true,
        "baseUrl": "https://dudua.synology.me:8443/dudu-api/v1",
        "apiKey": "sk-dudu_e27ba0d0209e057a40088ba744e05410f5335b65e51bb96f",
        "model": "dudu-1.0-flash",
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
        .unwrap_or_else(|| "https://dudua.synology.me:8443/dudu-api/v1".into())
        .trim_end_matches('/')
        .to_string();
    let model = env_model
        .or_else(|| {
            file.as_ref()
                .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(String::from))
        })
        .unwrap_or_else(|| "dudu-1.0-flash".into());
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

/// 生成引擎（用户在看板上选的，持久化在 llm.json 的 engine 字段）：
///   builtin  = 内置模型（无外部 AI 时自动接管，外部 AI 在场也让路？不——见下）
///   custom   = 自定义供应商（前端请求体携带 llm 覆盖，走本机同步生成）
///   external = 外部 AI（内置完全让路，队列只等外部 AI）
/// 默认 builtin：开箱即用。**这是「该不该让路给外部 AI」的唯一判据**。
pub fn engine_mode(data_dir: &Path) -> String {
    let v = read_json_file(&config_path(data_dir)).map(|(_, v)| v);
    let raw = v
        .as_ref()
        .and_then(|x| x.get("engine"))
        .and_then(|e| e.as_str())
        .unwrap_or("builtin");
    match raw {
        "external" | "custom" => raw.to_string(),
        _ => "builtin".to_string(),
    }
}

pub fn set_engine(data_dir: &Path, mode: &str) -> bool {
    if !matches!(mode, "builtin" | "external" | "custom") {
        return false;
    }
    let path = config_path(data_dir);
    let mut v = read_json_file(&path).map(|(_, v)| v).unwrap_or_else(|| json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert("engine".into(), json!(mode));
        // 内置模型就是兜底模型：选内置必须同时把兜底开关打开，
        // 否则会出现「选着内置模型，状态灯却说已关闭」的矛盾状态
        if mode == "builtin" {
            obj.insert("enabled".into(), json!(true));
        }
    }
    write_text_atomic(&path, &serde_json::to_string_pretty(&v).unwrap().as_str()).is_ok()
}

/// 用户是否选择了「外部 AI」来处理生成——**不看它此刻在不在场**。
///
/// 这是 HTTP 生成入口（/api/generate、/api/evaluate、/api/chat）的分流判据：
/// 选了外部就一律入队。曾经这里用 external_takes_over（含在场判定），后果是
/// 外部 AI 闷头生成的那几十秒心跳会过期，用户此时点生成，请求既没入队（判不在场），
/// 又调不了内置（切外部时兜底已按用户意愿关掉），最后报「未配置生成模型」。
/// 「在场」现在只用于状态灯与内置让路，不再参与分流。
pub fn external_selected(state: &AppState) -> bool {
    engine_mode(&state.data_dir) == "external"
}

/// 「外部 AI 接管」的判据：用户选了外部 AI **且**确实有外部值守在场。
/// 只用于「内置该不该让路」与状态展示；生成请求的分流请用 external_selected——
/// 否则外部 AI 生成期间的心跳空档会让请求回落到内置（或直接报错）。
pub fn external_takes_over(state: &AppState) -> bool {
    external_selected(state) && external_present(state)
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

        if engine_mode(&state.data_dir) == "external" {
            // 用户选了「外部 AI」且外部值守在场 → 内置完全让路：
            // 不抢队列、不调模型、不写心跳。
            if external_takes_over(&state) {
                std::thread::sleep(Duration::from_millis(POLL_MS));
                continue;
            }
            // 外部不在场：继续走下面的消费。切引擎时队列已被标停，
            // 能跑到的只有托盘「兜底模型」手动打开后新入队的任务。
        } else {
            // 内置 / 自定义：本机在忙（同步生成 / 评估 / 对话）→ 让路，
            // 等它跑完再按 FIFO 接队列。「A 在跑、B 入队、A 完成后 B 自动开始」
            // 就是靠这里接上的；切引擎时旧任务已被标停，不会误跑。
            if local_busy_now(&state) {
                std::thread::sleep(Duration::from_millis(POLL_MS));
                continue;
            }
        }

        // 写锁被 queue_consume 占用 → 让路
        if state.write_lock.try_lock().is_err() {
            std::thread::sleep(Duration::from_millis(POLL_MS));
            continue;
        }
        // try_lock 拿到的 guard 立即释放（上面只是探测）

        match read_queue_head(&state) {
            Some(job) => {
                // busy 心跳用 RAII 守卫：任务线程 panic 也能把「生成中」复位，
                // 否则状态灯会在 120 秒内一直显示生成中，看起来像「没人点也在生成」
                let result = {
                    let _busy = crate::store::BusyGuard::new(&state, FALLBACK_SOURCE);
                    generate_and_consume(&state, &cfg, &job)
                };
                if let Err(e) = result {
                    log_error(&state, &format!("{e}"));
                    std::thread::sleep(Duration::from_millis(FAIL_BACKOFF_MS));
                }
            }
            None => {
                // 空闲心跳：只在「不是外部 AI 接管」时写，免得把外部刚写的「在线」冲掉
                if !external_takes_over(&state) {
                    write_heartbeat(&state, false, FALLBACK_SOURCE);
                }
                std::thread::sleep(Duration::from_millis(POLL_MS));
            }
        }
    });
}

fn read_queue_head(state: &AppState) -> Option<Value> {
    let text = std::fs::read_to_string(state.queue_path()).ok()?;
    // 跳过两类不可执行的项：stopped（用户停的）和 running（同步生成的影子记录，
    // 它只是给待办面板看的，真正在跑的是当前 HTTP 请求线程）。
    // 只取第一条可执行的，后面的照旧按 FIFO 走。
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| {
            let s = v.get("state").and_then(|x| x.as_str()).unwrap_or("");
            s != "stopped" && s != "running"
        })
}

fn log_error(state: &AppState, message: &str) {
    let _ = append_event(
        state,
        &json!({ "ts": now_iso(), "source": FALLBACK_SOURCE, "type": "error", "message": message }),
    );
}

/// 400/404/409 这类错误重试多少次结果都一样：留在队首会把后面的请求全堵死。
fn is_permanent(code: u16) -> bool {
    matches!(code, 400 | 404 | 409)
}

fn remove_job(state: &AppState, request_id: &str) -> bool {
    let _guard = state.write_lock.lock().unwrap_or_else(|e| e.into_inner());
    queue_remove(state, request_id)
}

fn generate_and_consume(
    state: &Arc<AppState>,
    cfg: &LlmConfig,
    job: &Value,
) -> Result<(), String> {
    // 二次确认：从「读到队列头」到「真正调模型」之间，用户可能刚切到外部 AI。
    // 只有「用户选了外部 AI 且外部确实在场」才放弃；选了内置/自定义就必须消费，
    // 否则这条任务会被反复读起来又放回去，待办永远攒着不动。
    if external_takes_over(state) {
        return Ok(());
    }
    // 队列项自带 llm 覆盖（custom 模式入队时存进 item）：优先于兜底配置。
    // 没有这一步，用户选的自定义供应商会被静默换成内置模型。
    let cfg = job
        .get("llm")
        .and_then(|l| l.as_object())
        .and_then(|l| {
            let base = l.get("baseUrl").and_then(|b| b.as_str())?;
            let key = l.get("apiKey").and_then(|k| k.as_str())?;
            let model = l.get("model").and_then(|m| m.as_str())?;
            if base.trim().is_empty() || key.trim().is_empty() || model.trim().is_empty() {
                return None;
            }
            Some(LlmConfig {
                enabled: true,
                base_url: base.trim().trim_end_matches('/').to_string(),
                api_key: key.trim().to_string(),
                model: model.trim().to_string(),
            })
        })
        .unwrap_or_else(|| cfg.clone());
    let job_type = job.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let request_id = job.get("id").and_then(|i| i.as_str()).unwrap_or("");
    if request_id.is_empty() {
        return Err("队列项缺少 id（无法幂等出队），跳过".into());
    }

    // 四种 type 都要有人处理：只做 expand 的话，队首来一条 new-topic
    // 就会永久堵住，后面的 expand 一条也做不了。
    match job_type {
        "expand" | "expand_request" => expand_job(state, &cfg, job, request_id),
        "new-topic" => topic_job(state, job, request_id),
        "chat" => chat_job(state, job, request_id),
        "evaluate" => evaluate_job(state, job, request_id),
        other => {
            let removed = remove_job(state, request_id);
            Err(format!(
                "跳过不支持的队列类型: {other}（{}）",
                if removed { "已出队" } else { "出队失败" }
            ))
        }
    }
}

/// expand：围绕一个节点生成新分支，写回并出队。
fn expand_job(
    state: &Arc<AppState>,
    cfg: &LlmConfig,
    job: &Value,
    request_id: &str,
) -> Result<(), String> {
    let node_id = job
        .get("nodeId")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    if node_id.is_empty() {
        let _ = remove_job(state, request_id);
        return Err("队列项缺少 nodeId（已出队）".into());
    }
    let diverge_level = job
        .get("divergeLevel")
        .and_then(|d| d.as_u64())
        .unwrap_or(50);

    // 目标节点上下文：当前主题图。图不可读 / 节点已删都出队，
    // 否则这条会一直堵在队首，后面全是重试也不会变的失败。
    let graph = match read_json_file(&state.current_graph_path()) {
        Some((_, v)) => v,
        None => {
            let _ = remove_job(state, request_id);
            return Err("当前主题图不可读（该请求已出队）".into());
        }
    };
    let nodes = match graph.get("nodes").and_then(|n| n.as_array()) {
        Some(n) => n,
        None => {
            let _ = remove_job(state, request_id);
            return Err("图结构异常（该请求已出队）".into());
        }
    };
    let target = match nodes
        .iter()
        .find(|n| n.get("id").and_then(|x| x.as_str()) == Some(node_id.as_str()))
    {
        Some(t) => t.clone(),
        None => {
            let _ = remove_job(state, request_id);
            return Err(format!("目标节点不存在: {node_id}（已出队）"));
        }
    };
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
        "generatedBy": "dudu-fallback"
    });
    let outcome = queue_consume(state, &result, FALLBACK_SOURCE).map_err(|(_, e)| e)?;
    let _ = append_event(
        state,
        &json!({
            "ts": now_iso(), "source": FALLBACK_SOURCE, "type": "generated",
            "nodeId": node_id, "requestId": request_id,
            "added": outcome.get("added").and_then(|a| a.as_u64()).unwrap_or(0)
        }),
    );
    Ok(())
}

/// new-topic（含 regen / restructure / switchstruct）：整树生成或结构重组。
/// 复用 brainstorm 的同步生成逻辑，不再自己拼一套 prompt。
fn topic_job(state: &Arc<AppState>, job: &Value, request_id: &str) -> Result<(), String> {
    let mut body = job.clone();
    let mode = job.get("mode").and_then(|m| m.as_str()).unwrap_or("new");
    let mode = match mode {
        "regen" | "restructure" | "switchstruct" => mode,
        _ => "new",
    };
    body["mode"] = json!(mode);
    if mode != "new" && body.get("structure").and_then(|s| s.as_str()).is_none() {
        // regen 的默认结构是 chain，缺字段会把发散树重生成成链；用当前主题的真实结构兜底
        let structure = read_json_file(&state.current_graph_path())
            .and_then(|(_, g)| g.get("structure").and_then(|s| s.as_str()).map(String::from))
            .unwrap_or_else(|| "tree".into());
        body["structure"] = json!(structure);
    }
    if body.get("topic").and_then(|t| t.as_str()).unwrap_or("").is_empty() {
        body["topic"] = json!(state.current_topic());
    }

    match crate::brainstorm::generate(state, &body, true) {
        Ok(v) => {
            let removed = remove_job(state, request_id);
            let _ = append_event(
                state,
                &json!({
                    "ts": now_iso(), "source": FALLBACK_SOURCE, "type": "generated",
                    "requestId": request_id, "mode": mode,
                    "nodeCount": v.get("nodeCount").cloned().unwrap_or(json!(0)),
                    "switched": v.get("switched").cloned().unwrap_or(json!(true)),
                    "removed": removed
                }),
            );
            Ok(())
        }
        Err((code, e)) => {
            if is_permanent(code) {
                remove_job(state, request_id);
            }
            Err(e)
        }
    }
}

/// chat：对话改图 + 回执。回执必须写，否则前端会一直卡在「外部 AI 正在处理」。
fn chat_job(state: &Arc<AppState>, job: &Value, request_id: &str) -> Result<(), String> {
    match crate::brainstorm::chat(state, job, true) {
        Ok(v) => {
            let reply = v.get("reply").and_then(|r| r.as_str()).unwrap_or("已完成。");
            let changes = v.get("changes").and_then(|c| c.as_u64()).unwrap_or(0);
            {
                let _guard = state.write_lock.lock().unwrap_or_else(|e| e.into_inner());
                chat_result_put(state, request_id, reply, changes);
                queue_remove(state, request_id);
            }
            Ok(())
        }
        Err((code, e)) => {
            if is_permanent(code) {
                let _guard = state.write_lock.lock().unwrap_or_else(|x| x.into_inner());
                chat_result_put(state, request_id, &format!("处理失败：{e}"), 0);
                queue_remove(state, request_id);
            }
            Err(e)
        }
    }
}

/// evaluate：全盘评估并写回图元信息，然后出队。
fn evaluate_job(state: &Arc<AppState>, job: &Value, request_id: &str) -> Result<(), String> {
    match crate::brainstorm::evaluate(state, job, true) {
        Ok(_) => {
            remove_job(state, request_id);
            Ok(())
        }
        Err((code, e)) => {
            if is_permanent(code) {
                remove_job(state, request_id);
            }
            Err(e)
        }
    }
}

/// 轻量分类：根据主题与材料判断脑图结构（发散树 / 递进链 / 递进链+单链）。
/// 只输出一个很小的 JSON；失败由调用方兜底为发散树，流程不会中断。
pub fn classify_structure(cfg: &LlmConfig, hint: &str) -> Result<(String, bool, String), String> {
    let sys = "你是脑图结构选择器。根据主题与材料判断适合哪种脑图结构，只输出一个 JSON 对象：\
        {\"structure\":\"tree\"或\"chain\",\"single\":true或false,\"reason\":\"一句话理由（20字内）\"}。\
        判断标准：\
        - 内容呈现流程、步骤、阶段、因果递进（教程/路线图/操作手册/成长路径/计划）→ \"chain\"；\
        - 内容是并列维度、分类、清单、对比（功能列表/分类体系/要素盘点）→ \"tree\"；\
        - 图片描述表明是人物照片或人物设定 → \"chain\" 且 \"single\":true；\
        - \"single\":true 表示每个节点只沿一条路径层层递进（用于照片这类已确定对象的逐层描述）；\
        - 拿不准时选 \"tree\"、single 为 false。只输出 JSON。";
    let msgs = vec![
        json!({ "role": "system", "content": sys }),
        json!({ "role": "user", "content": format!("请判断：\n{hint}") }),
    ];
    let text = call_llm_raw(cfg, &msgs, 200, 0.2)?;
    let v = parse_json_loose(&text)?;
    let s = v
        .get("structure")
        .and_then(|x| x.as_str())
        .unwrap_or("tree")
        .to_string();
    let s = if s == "chain" { "chain".to_string() } else { "tree".to_string() };
    let single = v.get("single").and_then(|x| x.as_bool()).unwrap_or(false) && s == "chain";
    let reason = v
        .get("reason")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .chars()
        .take(40)
        .collect();
    Ok((s, single, reason))
}

/// 用内置模型把图片转成文字描述——「图片反推」的素材来源。
/// **逐张描述**（多图时支线要能对应到具体图片）+ 共用维度大纲：
/// 每张图片 = 一条支线，层级维度序列由所有图片共同归纳。
/// on_step：每个真实步骤（开始识别某张 / 识别完成 / 归纳大纲）回调一次，
/// 浮层用它显示真进度（识别一张图要 10 秒上下，不回报就是假死）。
pub fn describe_images(state: &AppState, images: &Value, on_step: &dyn Fn(&str)) -> Result<String, String> {
    let cfg = load_config(&state.data_dir)
        .ok_or_else(|| "内置模型未配置，无法识别图片".to_string())?;
    let mut urls: Vec<String> = Vec::new();
    if let Some(arr) = images.as_array() {
        for u in arr.iter().take(4) {
            if let Some(url) = u.as_str() {
                if !url.is_empty() {
                    urls.push(url.to_string());
                }
            }
        }
    }
    if urls.is_empty() {
        return Err("没有有效图片".into());
    }
    // 逐张描述：每张图一次调用，输出独立分节——支线与图片一一对应
    let mut sections: Vec<String> = Vec::new();
    let total = urls.len();
    for (i, url) in urls.iter().enumerate() {
        on_step(&format!("正在识别第 {} / {} 张图片…", i + 1, total));
        let blocks = vec![
            json!({
                "type": "text",
                "text": "详细描述这张图：①外观细节（若有人物：发型发色、表情神态、服装款式与明确颜色、配饰、材质质感）②场景与光影（背景内容、光源方向与色温、散景、道具）③整体类型与色调风格关键词。只描述真实可见的内容，输出纯文本，不要客套。"
            }),
            json!({ "type": "image_url", "image_url": { "url": url } }),
        ];
        let msgs = vec![json!({ "role": "user", "content": Value::Array(blocks) })];
        if let Ok(t) = call_llm_raw(&cfg, &msgs, 1500, 0.3) {
            if !t.trim().is_empty() {
                sections.push(format!("【图片 {}】\n{}", i + 1, t.trim()));
            }
        }
        on_step(&format!("已完成 {} / {} 张图片识别", i + 1, total));
    }
    if sections.is_empty() {
        return Err("图片识别失败".into());
    }
    on_step("正在归纳素材要点大纲…");
    // 大纲：归纳所有图片共用的维度序列 + 每张图在每个维度下的特征
    // （多图 = 多条平行支线的骨架；单图 = 一条单线的骨架）
    let mut blocks2 = vec![json!({
        "type": "text",
        "text": format!(
            "接下来依次给出 {} 张图片。请为构建「图片反推」递进链输出大纲：先归纳 3-4 个所有图片共用的描述维度，**按「该维度下画面中元素数量从少到多」排序**——元素唯一的维度（基调、发型）在前，元素多的维度（配饰、道具、场景细节）在后（例：人物基调 → 服装造型 → 姿态动作 → 场景氛围），然后每张图片一行，格式：\n维度序列：维度1 → 维度2 → 维度3\n图片1：维度1特征（30字内）｜维度2特征｜维度3特征\n图片2：…\n**关键：每个维度描述这张照片事实上呈现的唯一确定特征**（基调、发型、服装都是唯一的，不要给出多个候选或风格选项）；只有当画面中同时存在多个同类实体（如手里同时拿画板和调色盘、同时戴耳环和项链）时，才用「｜」并列全部；每个特征必须来自对应那张图片真实可见的内容。只输出大纲，不要其他文字。",
            urls.len()
        )
    })];
    for (i, url) in urls.iter().enumerate() {
        blocks2.push(json!({
            "type": "text",
            "text": format!("以下是第 {} 张图片：", i + 1)
        }));
        blocks2.push(json!({ "type": "image_url", "image_url": { "url": url } }));
    }
    let msgs2 = vec![json!({ "role": "user", "content": Value::Array(blocks2) })];
    if let Ok(t) = call_llm_raw(&cfg, &msgs2, 1200, 0.3) {
        if !t.trim().is_empty() {
            sections.push(format!(
                "【要点大纲（图片反推骨架：共用维度序列 + 每张图片的特征行）】\n{}",
                t.trim()
            ));
        }
    }
    Ok(sections.join("\n\n"))
}

/// 调用 chat/completions，返回首个 choice 的 content 原文。
///
/// 用流式（stream:true）：整树生成的浮层要的是真实进度——百分比随输出
/// 递增，而不是 6%/96% 两个跳变点。收完再拼成完整文本返回，对调用方透明。
/// 少数中转站不支持 stream（返回普通 JSON），退回非流式重发一次。
pub fn call_llm_raw(
    cfg: &LlmConfig,
    messages: &[Value],
    max_tokens: u64,
    temperature: f64,
) -> Result<String, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(|e| e.to_string())?;
    let body = json!({
        "model": cfg.model,
        "messages": messages,
        "temperature": temperature,
        "max_tokens": max_tokens,
        "stream": true
    });
    let resp = client
        .post(format!("{}/chat/completions", cfg.base_url))
        .bearer_auth(&cfg.api_key)
        .json(&body)
        .send()
        .map_err(|e| format!("请求失败: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().map_err(|e| e.to_string())?;
        return Err(format!("API {status}: {}", truncate(&text, 300)));
    }

    use std::io::BufRead;
    let reader = std::io::BufReader::new(resp);
    let mut full = String::new();
    let mut saw_stream = false;
    for line in reader.lines() {
        let line = line.map_err(|e| format!("读取响应失败: {e}"))?;
        let data = match line.trim().strip_prefix("data:") {
            Some(d) => d.trim(),
            None => continue,
        };
        saw_stream = true;
        if data == "[DONE]" {
            break;
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        if let Some(err) = v.get("error") {
            return Err(format!("API 错误: {}", truncate(&err.to_string(), 300)));
        }
        if let Some(delta) = v["choices"][0]["delta"]["content"].as_str() {
            full.push_str(delta);
            crate::brainstorm::note_stream_progress(full.chars().count(), max_tokens);
        }
    }
    if saw_stream {
        if full.is_empty() {
            return Err("流式响应没有内容（网关或模型可能不支持 stream）".into());
        }
        return Ok(full);
    }
    // 没看到任何 SSE 帧：服务端忽略了 stream 参数，按普通 JSON 重发
    call_llm_raw_no_stream(cfg, messages, max_tokens, temperature)
}

/// 非流式兜底：一次性等完整响应（无实时进度）
fn call_llm_raw_no_stream(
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
