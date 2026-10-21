// 内置 AI 生成业务：从 tnfb 网页版 server.js 移植。
//   /api/generate  mode=new    整树生成（主题/层数/分层要求/发散度）
//   /api/generate  mode=expand 展开节点（3 个子分支，避开已有方向）
//   /api/chat      对话修改（reply + actions: add/update/delete，校验后写盘）
// 与 tnfb 的差异：数据层走 store.rs（桌面版多主题 + 原子写），模型层走 llm.rs（带纠错重试）。
use crate::llm::{call_llm_json, LlmConfig};
use crate::store::{
    clean_text, find_node, now_iso, write_json_atomic, AppState,
    GENERATING, MAX_DETAIL_CHARS, MAX_LABEL_CHARS,
};
use serde_json::{json, Map, Value};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

// ---------- 工具 ----------

fn sanitize_topic_name(name: &Value) -> String {
    let raw = match name {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    // 统一走 store 的实现：分隔符、控制字符、Windows 保留名、结尾点空格都处理
    crate::store::safe_topic_name(&raw)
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

/// 把请求里携带的参考材料拼成可放进 prompt 的文本段（每条截 12 万字）。
fn material_block(materials: &Value) -> String {
    let Some(arr) = materials.as_array() else {
        return String::new();
    };
    let mut out = String::new();
    for m in arr.iter().take(10) {
        let name = m.get("name").and_then(|x| x.as_str()).unwrap_or("未命名");
        let text = m.get("text").and_then(|x| x.as_str()).unwrap_or("");
        if text.trim().is_empty() {
            continue;
        }
        let clipped: String = text.chars().take(120_000).collect();
        out.push_str(&format!("\n【参考材料：{name}】\n{clipped}\n"));
    }
    out
}

fn build_new_topic_messages(
    topic: &str,
    depth: u64,
    requirement: &str,
    diverge_level: u64,
    materials: &Value,
    images: &Value,
) -> Vec<Value> {
    let sys = "你是一个头脑风暴引擎。严格只输出一个 JSON 对象，不要输出任何解释文字或 Markdown 代码块之外的内容。\
        JSON 结构：{\"label\":\"根节点名\",\"detail\":\"根节点一句话说明\",\"children\":[{\"label\":\"...\",\"detail\":\"...\",\"children\":[...]}]}\
        要求：label 简短（4-12 字）；detail 是一句 15-40 字的说明；不要重复方向；不要输出注释。\
        如果提供了【参考材料】，这是最高优先级规则：必须且只能使用材料中出现的要点构建分支，\
        材料的每个主要部分都应体现在分支里；分支 label 可以概括，但 detail 必须引用材料的具体内容；\
        材料里没有的方向一律不要添加，宁可分支少也不许凭空发散。";
    let mat = material_block(materials);
    let user = format!(
        "主题：{topic}\n树深度：{depth} 层（含根节点）。{}\n发散风格：{}（发散度 {diverge_level}/100）\n{}{}只输出 JSON。",
        depth_guide_text(depth),
        tone_text(diverge_level),
        if requirement.is_empty() {
            String::new()
        } else {
            format!("分层要求（必须遵守，逐层落实）：{requirement}\n")
        },
        if mat.is_empty() {
            String::new()
        } else {
            format!("以下是根据材料做脑图的依据，分支必须来自材料内容：\n{mat}\n")
        }
    );
    let mut user_content: Value = json!(user);
    // 图片：整树生成同样支持多模态输入（content 数组）
    if let Some(imgs) = images.as_array().filter(|a| !a.is_empty()) {
        let mut blocks = vec![json!({ "type": "text", "text": user })];
        for u in imgs.iter().take(4) {
            if let Some(url) = u.as_str() {
                if !url.is_empty() {
                    blocks.push(json!({ "type": "image_url", "image_url": { "url": url } }));
                }
            }
        }
        user_content = Value::Array(blocks);
    }
    vec![
        json!({ "role": "system", "content": sys }),
        json!({ "role": "user", "content": user_content }),
    ]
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
/// 基础配置只在「没有合法覆盖」时才是必需的——兜底开关（llm.json enabled）
/// 不该绑架自定义模型：用户关掉内置兜底、只用自定义模型是合法状态。
fn resolve_llm(state: &AppState, body: &Value) -> Result<LlmConfig, (u16, String)> {
    let base_cfg = crate::llm::load_config(&state.data_dir);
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
    base_cfg.ok_or((400, "未配置生成模型（llm.json 已禁用或缺少 apiKey）".to_string()))
}

/// 外部 AI 值守期间，内置模型一律不参与（HTTP 与 MCP 两条入口共用）
const GUARDED_MSG: &str =
    "外部 AI 值守中，内置模型已停用；请让外部 AI 直接写图，或先断开外部 AI";

/// `allow_external`：调用方本身就是外部 AI 通道（MCP stdio）。
///
/// 「内置模型让路」的本意是防止兜底线程跟外部值守抢队列，但 MCP 工具
/// （generate_topic / expand_node / chat_edit / evaluate / restructure）是
/// 外部 AI 显式请求「用内置模型生成」的入口。MCP 进程一起来就每 3 秒写
/// source="mcp" 的心跳，会让 external_present() 恒为 true——若不豁免，
/// 这批工具会永远返回 409，等于注册了却不可用。
/// 因此 MCP 传 true，HTTP 通道传 false（保持原语义）。
/// 生成互斥锁的 RAII 守卫：**无论正常返回还是线程 panic，Drop 都会释放**。
/// 原实现是 generate() 末尾手写 store(false)，一旦生成线程 panic（锁锁毒、
/// 数组越界、第三方库断言失败…），GENERATING 会永久为 true，之后所有生成
/// 请求立刻 429，前端表现为「点生成，动效一闪就没了」。
struct GenGuard;

impl Drop for GenGuard {
    fn drop(&mut self) {
        GENERATING.store(false, Ordering::SeqCst);
    }
}

/// 最近一次生成活动时间（毫秒时间戳）：入口、进度更新都会刷新。
/// 看门狗据此判断「持锁但长时间无进度」= 请求已悬挂或线程已死。
static LAST_GEN_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// 超过这个时长没有任何生成活动，认定锁已悬挂并强制释放
const STALE_GEN_MS: u64 = 8 * 60 * 1000;

fn touch_gen() {
    LAST_GEN_MS.store(now_ms(), Ordering::SeqCst);
}

fn acquire_gen(busy_msg: &str) -> Result<GenGuard, (u16, String)> {
    if GENERATING.swap(true, Ordering::SeqCst) {
        return Err((429, busy_msg.to_string()));
    }
    touch_gen();
    Ok(GenGuard)
}

/// 看门狗：常驻线程每 10 秒调一次。持锁但 8 分钟没有任何进度 → 强制释放，
/// 让下一次生成能正常开始（并把「已释放」写进进度，前端能看到原因）。
pub fn generation_watchdog() {
    if !GENERATING.load(Ordering::SeqCst) {
        return;
    }
    let last = LAST_GEN_MS.load(Ordering::SeqCst);
    if last == 0 || now_ms().saturating_sub(last) < STALE_GEN_MS {
        return;
    }
    GENERATING.store(false, Ordering::SeqCst);
    prog_end(Some("上一次生成长时间无响应，已自动释放生成锁，可直接重试"));
    println!("GEN    看门狗释放悬挂的生成锁（超过 {} 秒无进度）", STALE_GEN_MS / 1000);
}

pub fn generate(
    state: &AppState,
    body: &Value,
    allow_external: bool,
) -> Result<Value, (u16, String)> {
    if !allow_external && crate::llm::external_takes_over(state) {
        return Err((409, GUARDED_MSG.into()));
    }
    let mode = body.get("mode").and_then(|m| m.as_str()).unwrap_or("");
    // 互斥：一次只跑一个同步生成任务（Drop 保证任何路径都释放）
    let _guard = acquire_gen("有生成任务正在进行中，请稍候")?;
    // busy 心跳 RAII：panic 也能复位，避免「生成中」残留
    let _busy = crate::store::BusyGuard::new(state, "fallback-llm");
    let result = generate_inner(state, body, mode);
    // 兜底：任何早退路径若漏了 prog_end，前端会永远停在「生成中」的浮层上；
    // 同时把错误原因写进进度，恢复中的前端才能显示「为什么失败」
    if let Err((_, msg)) = &result {
        prog_end(Some(msg));
    }
    result
}

fn generate_inner(state: &AppState, body: &Value, mode: &str) -> Result<Value, (u16, String)> {
    // 请求级 LLM 覆盖（body.llm）优先于内置兜底配置
    let cfg: LlmConfig = resolve_llm(state, body)?;

    // 结构重组 / 切换 / 重生成
    if mode == "regen" {
        return gen_regen(state, body, &cfg);
    }
    if mode == "restructure" {
        return gen_restructure(state, body, &cfg);
    }
    if mode == "switchstruct" {
        return gen_switchstruct(state, body);
    }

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
        let requested = body
            .get("structure")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        prog_begin(&topic, depth, &format!("生成「{}」", topic));
        let mut materials = body.get("materials").cloned().unwrap_or(Value::Null);
        let mut images = body.get("images").cloned().unwrap_or(Value::Null);
        // 图片识别：统一由内置模型出文字描述。custom 看不了图 → 描述当材料、原图撤下；
        // builtin → 原图保留直接多模态，描述只用于结构判断
        let used_custom = body
            .get("llm")
            .and_then(|l| l.as_object())
            .map(|o| !o.is_empty())
            .unwrap_or(false);
        let has_images = images.as_array().map(|a| !a.is_empty()).unwrap_or(false);
        let img_total = images.as_array().map(|a| a.len()).unwrap_or(0);
        let mut image_desc = String::new();
        if has_images {
            // 文字素材的「分析」发生在生成阶段（流式），这里先如实报告载入量
            let text_chars: usize = materials
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| m.get("text").and_then(|x| x.as_str()))
                        .map(|s| s.chars().count())
                        .sum()
                })
                .unwrap_or(0);
            if text_chars > 0 {
                prog_set(3, "prepare", &format!("文字素材已载入（共 {text_chars} 字）…"));
            }
            prog_set(4, "prepare", &format!("正在解析图片素材（共 {img_total} 张）…"));
            let parsed_desc = crate::llm::describe_images(state, &images, &|msg: &str| {
                // 真进度：每识别一张图回调两次（开始/完成），百分比随完成张数推进
                let done_n = match msg.find("已完成") {
                    Some(pos) => msg[pos + "已完成".len()..]
                        .trim()
                        .split(|c: char| !c.is_ascii_digit())
                        .next()
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(0),
                    None => 0,
                };
                let pct = 4 + (done_n * 14 / img_total.max(1));
                prog_set((pct.min(18)) as u64, "prepare", &format!("解析图片素材（共 {img_total} 张）：{msg}"));
            });
            match parsed_desc {
                Ok(desc) if !desc.trim().is_empty() => {
                    // 描述**无条件**进材料：递进链的提示词不吃图，全靠描述；
                    // 发散树则描述 + 原图双保险（多模态 + 文字各一份）
                    let entry = json!({
                        "name": "图片内容（内置模型识别）",
                        "text": desc.clone()
                    });
                    if let Some(arr) = materials.as_array_mut() {
                        arr.push(entry);
                    } else {
                        materials = json!([entry]);
                    }
                    if used_custom {
                        // 自定义供应商多半看不了图：原图撤下，全靠描述
                        images = Value::Null;
                    }
                    image_desc = desc;
                }
                _ => { /* 识别失败：custom 硬试原图；builtin 原图照常走多模态 */ }
            }
        }
        // 智能结构选择：auto → 有图片直接走「单链反推」（用户要求：图片类强制单链）；
        // 纯文本材料才做轻量分类（失败兜底发散树，流程不中断）
        let (structure, single) = if requested == "auto" && has_images {
            let note = if img_total > 1 { "每张图片一条支线" } else { "单链反推" };
            prog_set(6, "prepare", &format!("AI 判断：图片素材 → 递进链（{note}）"));
            ("chain".to_string(), img_total == 1)
        } else if requested == "auto" {
            prog_set(4, "prepare", "AI 正在判断适合的脑图结构…");
            let mut hint = format!("主题：{topic}\n");
            if !requirement.is_empty() {
                hint.push_str(&format!("要求：{requirement}\n"));
            }
            if let Some(arr) = materials.as_array() {
                for m in arr.iter().take(10) {
                    let name = m.get("name").and_then(|x| x.as_str()).unwrap_or("材料");
                    let text = m.get("text").and_then(|x| x.as_str()).unwrap_or("");
                    let clip: String = text.chars().take(1500).collect();
                    hint.push_str(&format!("材料【{name}】：{clip}\n"));
                }
            }
            if !image_desc.is_empty() {
                let d: String = image_desc.chars().take(2000).collect();
                hint.push_str(&format!("图片内容描述：{d}\n"));
            }
            match crate::llm::classify_structure(&cfg, &hint) {
                Ok((s, sg, reason)) => {
                    let name = if s == "chain" { "递进链" } else { "发散树" };
                    prog_set(6, "prepare", &format!("AI 判断：适合{name}（{reason}）"));
                    (s, sg)
                }
                Err(_) => ("tree".to_string(), false),
            }
        } else if requested == "chain" {
            // 手选递进链 + 图片：同样按图片反推走（单图=单线，多图=每图一支线），
            // 不能掉回通用发散规则——之前第 1 层就分叉的漏洞就在这
            ("chain".to_string(), has_images && img_total == 1)
        } else {
            ("tree".to_string(), false)
        };
        prog_set(6, "stream", "AI 正在逐字生成，请勿关闭页面…");
        let messages = if structure == "chain" {
            build_chain_new_messages(&topic, depth, &requirement, diverge_level, &materials, single, &images, img_total)
        } else {
            build_new_topic_messages(&topic, depth, &requirement, diverge_level, &materials, &images)
        };
        let max_tokens = if depth >= 4 || single { 20000 } else { 9000 };
        let tree = match call_llm_json(&cfg, messages, max_tokens, 0.4 + (diverge_level as f64 / 100.0) * 0.6, &state.data_dir) {
            Ok(v) => v,
            Err(e) => {
                prog_end(Some(&e));
                return Err((500, e));
            }
        };
        prog_set(96, "parse", "正在解析与校验数据…");
        let norm = if structure == "chain" {
            normalize_chain_tree(&tree, &topic, single, img_total)
        } else {
            None
        };
        let layers: Vec<String> = if structure == "chain" {
            norm.as_ref().map(|(_, l)| l.clone()).unwrap_or_else(|| {
                tree.get("layers")
                    .and_then(|l| l.as_array())
                    .map(|a| a.iter().map(|x| clamp_label(x)).filter(|s| !s.is_empty()).take(8).collect())
                    .unwrap_or_default()
            })
        } else {
            Vec::new()
        };
        let body_tree = norm.map(|(t, _)| t).unwrap_or(tree);
        let nodes = flatten_tree(&body_tree);
        if nodes.is_empty() {
            prog_end(Some("模型没有生成有效节点，请重试"));
            return Err((500, "模型没有生成有效节点，请重试".into()));
        }
        let count = nodes.len();
        let data = json!({
            "topic": topic,
            "structure": structure,
            "layers": layers,
            "diverge": if diverge_level <= 33 { "conservative" } else if diverge_level >= 67 { "divergent" } else { "balanced" },
            "divergeLevel": diverge_level,
            "requirement": requirement,
            "depth": depth,
            "createdAt": now_iso(),
            "contentRev": 0,
            "nodes": nodes,
        });
        prog_set(99, "write", "正在保存…");
        {
            // 与外部 AI 的写回串行，避免整树替换覆盖并发写入
            let _guard = state.write_lock.lock().unwrap();
        write_json_atomic(&fp, &data).map_err(|e| (500, e))?;
        }
        state.set_current(&topic);
        prog_set(100, "done", "完成");
        prog_end(None);
        // 材料与图片随主题持久化：切换结构重新生成时后端自动取回，不用前端重发
        crate::store::save_attachments(state, &topic, &materials, &images);
        return Ok(json!({ "ok": true, "topic": topic, "structure": structure, "nodeCount": count }));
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
        let graph = crate::store::read_json_file(&graph_path)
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
        let messages = if structure_of(&graph) == "chain" {
            let layers: Vec<String> = graph
                .get("layers")
                .and_then(|l| l.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            // 回溯从根到当前节点的链路
            let mut rev: Vec<Value> = Vec::new();
            let mut cursor = Some(node_id.clone());
            let mut guard = 0;
            while let Some(cid) = cursor {
                if guard > 30 {
                    break;
                }
                guard += 1;
                match find_node(&graph, &cid) {
                    Some(n) => {
                        rev.push(n.clone());
                        cursor = n.get("parent").and_then(|p| p.as_str()).map(String::from);
                    }
                    None => break,
                }
            }
            rev.reverse();
            let chain_depth = if rev.is_empty() { 0 } else { rev.len() as u64 - 1 };
            let next_layer = layers.get(chain_depth as usize).cloned().unwrap_or_default();
            let mut parts: Vec<String> = Vec::new();
            for (i, n) in rev.iter().enumerate().skip(1) {
                let label = n.get("label").and_then(|l| l.as_str()).unwrap_or("");
                let prefix = layers.get(i - 1).map(|l| format!("{}·", l)).unwrap_or_default();
                if i == rev.len() - 1 {
                    parts.push(format!("{}{}（当前节点）", prefix, label));
                } else {
                    parts.push(format!("{}{}", prefix, label));
                }
            }
            let path_text = if parts.is_empty() { node_label.clone() } else { parts.join(" → ") };
            build_chain_expand_messages(&topic, chain_depth, &next_layer, &path_text, diverge_level, &requirement)
        } else {
            build_expand_messages(&topic, &node_label, &node_detail, &siblings, diverge_level, &requirement)
        };
        let parsed = call_llm_json(&cfg, messages, 4000, 0.4 + (diverge_level as f64 / 100.0) * 0.6, &state.data_dir)
            .map_err(|e| (500, e))?;
        let kids = parsed.get("children").and_then(|c| c.as_array()).cloned().unwrap_or_default();
        let added_out;
        {
            // 生成期间图可能已被外部 AI 改过（外部模型优先级最高）。
            // 因此写盘段：拿写锁 → 重新读磁盘最新图 → 把新分支合并进去，绝不覆盖别人的改动。
            let _guard = state.write_lock.lock().unwrap();
            let mut latest = crate::store::read_json_file(&graph_path)
                .map(|(_, v)| v)
                .unwrap_or_else(|| graph.clone());
            let arr = latest["nodes"]
                .as_array_mut()
                .ok_or((500, "图结构异常".to_string()))?;
            if !arr
                .iter()
                .any(|n| n.get("id").and_then(|x| x.as_str()) == Some(node_id.as_str()))
            {
                return Err((404, "目标节点已不存在（生成期间被删除），未写入".into()));
            }
            // 以最新图上的子分支为准去重，而不是生成前的快照
            let existing: Vec<String> = arr
                .iter()
                .filter(|n| n.get("parent").and_then(|p| p.as_str()) == Some(node_id.as_str()))
                .filter_map(|n| n.get("label").and_then(|l| l.as_str()).map(String::from))
                .collect();
            let mut new_nodes: Vec<Value> = Vec::new();
            for k in &kids {
                let label = clamp_label(k.get("label").unwrap_or(&Value::Null));
                if label.is_empty() || existing.iter().any(|s| s == &label) {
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
                return Err((
                    409,
                    "模型返回的分支全部与现有子分支重复，未写入（可能有其他生成先到）".into(),
                ));
            }
            arr.extend(new_nodes);
            // 生成完成必须停止流光
            if let Some(obj) = arr.iter_mut().find(|n| n.get("id").and_then(|x| x.as_str()) == Some(node_id.as_str())) {
                if let Some(o) = obj.as_object_mut() {
                    o.remove("pending");
                    o.remove("pendingAt");
                }
            }
            latest["updatedAt"] = json!(now_iso());
            write_json_atomic(&graph_path, &latest).map_err(|e| (500, e))?;
            added_out = added_now;
        }
        return Ok(json!({ "ok": true, "topic": topic, "nodeId": node_id, "added": added_out }));
    }

    Err((400, "未知 mode，支持 new / expand".into()))
}


// ================= 生成进度（前端等待浮层轮询 /api/progress） =================

#[derive(Default)]
struct Progress {
    active: bool,
    pct: u64,
    phase: String,
    note: String,
    topic: String,
    depth: u64,
    updated_at: u64,
    // 流式生成的节流游标：收到多少字、进度走到哪，避免每个 token 都碰一次状态
    stream_chars: usize,
    stream_pct: u64,
}

static PROGRESS: OnceLock<Mutex<Progress>> = OnceLock::new();

fn prog() -> &'static Mutex<Progress> {
    PROGRESS.get_or_init(|| Mutex::new(Progress::default()))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn prog_begin(topic: &str, depth: u64, note: &str) {
    touch_gen();
    if let Ok(mut p) = prog().lock() {
        p.active = true;
        p.pct = 2;
        p.phase = "prepare".into();
        p.note = note.to_string();
        p.topic = topic.to_string();
        p.depth = depth;
        p.updated_at = now_ms();
        p.stream_chars = 0;
        p.stream_pct = 0;
    }
}

fn prog_set(pct: u64, phase: &str, note: &str) {
    touch_gen();
    if let Ok(mut p) = prog().lock() {
        p.pct = p.pct.max(pct.min(100));
        p.phase = phase.to_string();
        p.note = note.to_string();
        p.updated_at = now_ms();
    }
}

fn prog_end(err: Option<&str>) {
    if let Ok(mut p) = prog().lock() {
        p.active = false;
        if let Some(e) = err {
            p.phase = "error".into();
            p.note = e.to_string();
        }
        p.updated_at = now_ms();
    }
}

pub fn progress_snapshot() -> Value {
    let (active, pct, phase, note, topic, depth, updated_at) = match prog().lock() {
        Ok(p) => (p.active, p.pct, p.phase.clone(), p.note.clone(), p.topic.clone(), p.depth, p.updated_at),
        Err(_) => (false, 0, String::new(), String::new(), String::new(), 0, 0),
    };
    json!({
        "ok": true,
        "active": active,
        "pct": pct,
        "phase": phase,
        "note": note,
        "topic": topic,
        "depth": depth,
        "updatedAt": updated_at
    })
}

/// 流式生成的实时进度：llm.rs 的流式读取每收到一段内容就调一次。
///
/// 之前浮层的百分比是假的——只有 6%/96%/99%/100% 四个跳变点，模型生成期间
/// 停在 6% 不动。现在按「已输出字数 / max_tokens」折算 6%→94% 的真实递增，
/// 浮层能看到百分比随输出一路涨。evaluate / chat 没有活跃的 prog，直接忽略。
pub fn note_stream_progress(chars: usize, max_tokens: u64) {
    let Ok(mut p) = prog().lock() else { return };
    if !p.active {
        return;
    }
    let max = max_tokens.max(1) as f64;
    let frac = (chars as f64 / max).min(1.0);
    let pct = (6.0 + frac * 88.0) as u64;
    // 节流：进度不足 2% 且字数不足 200 就不刷新；但距上次刷新超过 2 秒必刷，
    // 否则模型输出慢时浮层会长时间冻结在同一个百分比（用户看到的就是"46% 不动"）
    let stale = now_ms() - p.updated_at > 2000;
    if !stale && pct <= p.stream_pct && chars.saturating_sub(p.stream_chars) < 200 {
        return;
    }
    p.stream_pct = pct;
    p.stream_chars = chars;
    p.pct = p.pct.max(pct.min(94));
    p.note = format!("AI 正在生成，已输出 {chars} 字…");
    p.updated_at = now_ms();
}

// ================= 线性递进（chain）提示词 =================

fn tone_of(lvl: u64) -> &'static str {
    if lvl <= 33 {
        "务实收敛，贴近常见可落地的方向"
    } else if lvl >= 67 {
        "大胆跨领域联想，允许非常规角度"
    } else {
        "平衡兼顾常规与新颖角度"
    }
}

fn build_chain_new_messages(topic: &str, depth: u64, requirement: &str, diverge: u64, materials: &Value, single: bool, images: &Value, img_count: usize) -> Vec<Value> {
    let tone = tone_of(diverge);
    let has_material = material_block(materials).len() > 0;
    // 单链模式（人物照片等已确定对象）：每层只有 1 个节点，特征必须来自材料/照片
    let rule3 = if single {
        "3) 第 k 层节点必须严格属于 layers 中第 k 个维度：label 是选项短名（4-14 字）；detail 是 **40-90 字的详细描述**——颜色写明确颜色、款式写具体款式、质感与位置都要交代清，且必须能在材料或图片描述中找到依据；"
    } else {
        "3) 第 k 层节点必须严格属于 layers 中第 k 个维度：label 是选项短名（4-14 字，尽量具体、有画面感）；detail 是一句 15-40 字的说明，写清该层的具体内容；"
    };
    // 单链模式（人物照片等已确定对象）：每层只有 1 个节点，特征必须来自材料/照片
    // 图片反推规则三态：单图=严格单线；多图=每张图一条支线（每层节点数=图片数）；无图=通用
    let rule4: String = if single {
        "4) 这是一次【图片反推】：把这张照片逆向拆解成一条层层深入的构建链——**第 1 层到第 3 层每层只允许 1 个节点（主干单线：基调唯一、服装唯一、姿态唯一，绝对禁止并列或列出候选）**；**从第 4 层起才允许同类并列（最多 4 个，如画面中同时存在的多件配饰、多件道具）**；维度按元素数量从少到多排列；所有 label/detail 必须取自材料或图片描述中真实可见的特征；材料中的【要点大纲】是层骨架，直接采用（可细化措辞，不得改变维度）；".to_string()
    } else if img_count >= 2 {
        format!(
            "4) 【图片反推·多图】：材料中有 {img_count} 张图片的独立描述（【图片 1】到【图片 {img_count}】）。层级序列 layers 是所有图片共用的维度；**每一层的子节点必须恰好 {img_count} 个，按编号顺序每张图片各对应一个节点**；每个节点的 label/detail 只能使用对应那张图片描述里的特征，图片之间不得混用特征；"
        )
    } else {
        "4) 每个节点下给 2-3 个选项，且每个选项必须落在从根到该节点这条链路已确定的语境里，不许回到通用清单；".to_string()
    };
    let rule5 = if single {
        "5) 层层收束：越往下越具体、越聚焦；整条链 4-7 层（含根）；每个**末梢节点**（没有子节点的节点）的 detail 是从根到它完整串联的**一段完整设定描述（100 字以上）**，像一段可直接使用的人物/对象完整设定；"
    } else {
        "5) 层层收束：越往下越具体、越聚焦；允许部分选项提前收尾，不必每条都走满全部层；规模控制：3 层以内约 15~40 个节点，4~5 层约 40~80 个节点；"
    };
    // 材料在场时「按材料生成」是最高优先级规则，压过一切发散倾向
    let mat_rule = if has_material && single {
        "\n**最高优先级规则：所有 label 与 detail 都必须取材于下方【参考材料】中明确出现的内容（尤其是图片描述里的特征），材料里没有的方向一个都不许出现。宁可少一层，也不许编造。**"
    } else if has_material {
        "\n**注意：分支必须取材于下方【参考材料】中明确出现的内容，材料里没有的方向不要凭空添加。**"
    } else {
        ""
    };
    let sys = "你是一个「线性递进」头脑风暴引擎：围绕主题沿一条思路层层深入，每一层只聚焦一个维度，下一层必须站在上一层确定的语境里继续具体化——像一步步写出一段完整描述，而不是把维度平铺成并列分类。\
严格只输出一个 JSON 对象，不要输出任何解释文字或代码块之外的内容。\
JSON 结构：{\"layers\":[\"层1名\",\"层2名\",\"层3名\"],\"root\":{\"label\":\"主题\",\"detail\":\"一句话总述并点出链路（如：按 ①穿搭 ②场景 ③神态 层层递进）\",\"children\":[{\"label\":\"...\",\"detail\":\"...\",\"children\":[...]}]}}\
生成规则：\
1) 整棵树共用同一条层级序列（layers），层名按排序原则拟定；用户指定了顺序就必须照用；\
2) 层级排序原则：按「选择空间从小到大、对后续的约束从强到弱」——选项少、决定快、会约束后面内容的维度放最前（如 类型/基调/风格），可能性多、需要大量展开思考的维度放后面（如 剧情/细节/画面）；先收窄、后深入；\
".to_string() + rule3 + rule4.as_str() + rule5 +
"6) 同一层只能是同一个维度，禁止把不同维度混在同一层的兄弟节点里。" + mat_rule;
    let depth_line = if single {
        "层数由特征维度决定（建议 4-7 层，含根），写进 JSON 的 layers 字段".to_string()
    } else {
        format!("共 {depth} 层（沿层级序列从第 1 个维度递进到第 {depth} 个维度）")
    };
    let user = format!(
        "主题：{}\n{}\n层级序列：{}\n发散风格：{}（发散度 {}/100）\n{}{}现在只输出 JSON。",
        topic,
        depth_line,
        if requirement.is_empty() {
            "由你按排序原则拟定，并写进 JSON 的 layers 字段"
        } else {
            "若分层要求中指定了顺序，必须照用；未指定则按排序原则由你拟定，并写进 JSON 的 layers 字段"
        },
        tone,
        diverge,
        if requirement.is_empty() {
            String::new()
        } else {
            format!("分层要求（必须遵守）：{}\n", requirement)
        },
        {
            // 参考材料：递进链的分支也必须来自材料内容
            let mat = material_block(materials);
            if mat.is_empty() {
                String::new()
            } else {
                format!("以下是做脑图的依据材料，各层选项必须从材料中提炼：{}\n", mat)
            }
        }
    );
    // 图片直连多模态：描述失败时模型仍能亲眼看图（内容必须贴图的双保险）
    let mut user_content: Value = json!(user);
    if let Some(imgs) = images.as_array().filter(|a| !a.is_empty()) {
        let mut blocks = vec![json!({ "type": "text", "text": user })];
        for u in imgs.iter().take(4) {
            if let Some(url) = u.as_str() {
                if !url.is_empty() {
                    blocks.push(json!({ "type": "image_url", "image_url": { "url": url } }));
                }
            }
        }
        user_content = Value::Array(blocks);
    }
    vec![json!({"role":"system","content":sys}), json!({"role":"user","content":user_content})]
}

fn build_chain_expand_messages(
    topic: &str,
    depth: u64,
    next_layer: &str,
    path_text: &str,
    diverge: u64,
    requirement: &str,
) -> Vec<Value> {
    let tone = if diverge <= 33 {
        "务实收敛"
    } else if diverge >= 67 {
        "大胆跨领域"
    } else {
        "平衡"
    };
    let sys = "你是一个「线性递进」头脑风暴引擎。请给当前节点生成“下一步”的 2-3 个选项：比当前节点更具体，且必须接住这条链路已确定的语境。\
严格只输出一个 JSON 对象：{\"children\":[{\"label\":\"...\",\"detail\":\"...\"},...]}，不要输出其他内容。\
label 是短名（4-14 字，具体、有画面感）；detail 一句话 15-40 字。
**类别约束（最重要）**：新选项必须严格属于「下一层维度」这一类别——与本层其他选项是同一类事物的不同具体化，绝不允许把其他维度的特征（如把服装细节混进场景层）塞进来；与已有兄弟选项互斥、不重复；若材料中有对应特征，优先取材于材料。";
    let user = format!(
        "主题：{}\n链路：{}\n当前节点层级：第 {} 层{}\n发散风格：{}（{}/100）\n{}只输出 JSON。",
        topic,
        path_text,
        depth,
        if next_layer.is_empty() {
            "\n（已是最后一层：改为给出 2-3 个更细的落地细节）".to_string()
        } else {
            format!("\n下一层维度：{}", next_layer)
        },
        tone,
        diverge,
        if requirement.is_empty() {
            String::new()
        } else {
            format!("额外要求：{}\n", requirement)
        }
    );
    vec![json!({"role":"system","content":sys}), json!({"role":"user","content":user})]
}

fn build_restructure_messages(
    target: &str,
    tree_text: &str,
    depth: u64,
    diverge: u64,
    notes_text: &str,
    cur_layers: &str,
    src_l1: &str,
    req: &str,
) -> Vec<Value> {
    let is_chain = target == "chain";
    let tone = tone_of(diverge);
    let sys = format!(
        "你是一个头脑风暴引擎。这是一次【结构重组】任务：用户已经围绕主题做过一轮脑暴，现在要把现有内容重新组织成{}结构。\
最高优先级：若用户消息中给出「层级方向备注」，重组后的层级必须严格按备注执行——layers 数组、每层名称与聚焦方向都要与备注一致，不得另拟、不得遗漏。\
{}\
重组要求：保留现有脑暴中有价值的内容与措辞（可以精炼、合并、微调），按目标结构重新组织；允许少量补齐，但不要凭空发明与原内容无关的新方向。\
发散风格：{}（发散度 {}/100）。\
只输出一个 JSON 对象{}。",
        if is_chain { "「线性递进」" } else { "「发散分类」" },
        if is_chain {
            "递进结构：沿一条思路层层深入，每一层只聚焦一个维度，下一层必须站在上一层确定的语境里继续具体化；层级排序按「选择空间从小到大、对后续约束从强到弱」。"
        } else {
            "发散结构：围绕主题铺开多个方向（一级），每个方向再各自展开子分支，逐层落到具体内容。"
        },
        tone,
        diverge,
        if is_chain {
            "：{\"layers\":[\"层1\",\"层2\"],\"root\":{\"label\":\"主题\",\"detail\":\"总述\",\"children\":[...]}}"
        } else {
            "：{\"root\":{\"label\":\"主题\",\"detail\":\"总述\",\"children\":[...]}}"
        }
    );
    let user = format!(
        "目标结构：{}\n目标层数：{}\n{}\n{}\n{}\n{}\n现有内容：\n{}\n请按目标结构重组，只输出 JSON。",
        if is_chain { "线性递进" } else { "发散分类" },
        depth,
        if notes_text.is_empty() {
            String::new()
        } else {
            format!("层级方向备注（必须遵守）：{}", notes_text)
        },
        if cur_layers.is_empty() {
            String::new()
        } else {
            format!("当前层级序列：{}", cur_layers)
        },
        if src_l1.is_empty() {
            String::new()
        } else {
            format!("现有的一级方向：{}", src_l1)
        },
        if req.is_empty() {
            String::new()
        } else {
            format!("原始分层要求：{}", req)
        },
        tree_text
    );
    vec![json!({"role":"system","content":sys}), json!({"role":"user","content":user})]
}

/// 把模型返回的链式结构归一化成 {root:{...}} + layers
/// 多图反推的层内容量兜底：每层子节点数超过图片张数时截断（每图一个节点）。
fn prune_chain_layer_cap(node: &mut Value, cap: usize) {
    if cap == 0 {
        return;
    }
    if let Some(children) = node.get_mut("children").and_then(|c| c.as_array_mut()) {
        if children.len() > cap {
            children.truncate(cap);
        }
        for c in children.iter_mut() {
            prune_chain_layer_cap(c, cap);
        }
    }
}



/// 图片反推链的形态兜底（按深度）：**第 1-3 层每层只允许 1 个主干节点**——
/// 基调/发型/服装这类维度在一张照片里事实唯一，模型列候选时在这里被硬裁回单线；
/// 第 4 层起才允许同类并列（每层最多 4 个）。depth：root=0，children 是第 1 层。
fn prune_image_chain(node: &mut Value, depth: u32) {
    if let Some(children) = node.get_mut("children").and_then(|c| c.as_array_mut()) {
        if !children.is_empty() {
            let layer = depth + 1;
            if layer <= 3 {
                if children.len() > 1 {
                    children.truncate(1);
                }
            } else if children.len() > 4 {
                children.truncate(4);
            }
        }
        for c in children.iter_mut() {
            prune_image_chain(c, depth + 1);
        }
    }
}

fn normalize_chain_tree(tree: &Value, fallback: &str, single: bool, img_count: usize) -> Option<(Value, Vec<String>)> {
    if let Some(root) = tree.get("root") {
        if root.is_object() {
            let mut root_val = root.clone();
            // 形态兜底：单图反推=前 3 层严格单线、第 4 层起同类并列；多图=每层恰好图片张数
            if single {
                prune_image_chain(&mut root_val, 0);
            } else if img_count >= 2 {
                prune_chain_layer_cap(&mut root_val, img_count);
            }
            let layers: Vec<String> = tree
                .get("layers")
                .and_then(|l| l.as_array())
                .map(|a| {
                    a.iter()
                        .map(|x| {
                            if x.is_string() {
                                clamp_label(x)
                            } else {
                                clamp_label(x.get("focus").or_else(|| x.get("label")).unwrap_or(&Value::Null))
                            }
                        })
                        .filter(|s| !s.is_empty())
                        .take(8)
                        .collect()
                })
                .unwrap_or_default();
            return Some((json!({ "root": root_val }), layers));
        }
    }
    let arr = tree.get("layers")?.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let mut kids: Vec<Value> = Vec::new();
    for ly in arr {
        if let Some(t) = ly.as_str() {
            kids.push(json!({ "label": clamp_label(&json!(t)), "detail": "" }));
            continue;
        }
        let obj = match ly.as_object() {
            Some(o) => o,
            None => continue,
        };
        let lb = obj
            .get("focus")
            .or_else(|| obj.get("label"))
            .or_else(|| obj.get("name"))
            .map(|v| clamp_label(v))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "未命名层".to_string());
        let dt = obj
            .get("context_entry")
            .or_else(|| obj.get("detail"))
            .or_else(|| obj.get("desc"))
            .map(|v| clamp_detail(v))
            .unwrap_or_default();
        let items = obj
            .get("content")
            .and_then(|c| c.as_array())
            .or_else(|| obj.get("items").and_then(|c| c.as_array()));
        let ch: Vec<Value> = items
            .map(|a| {
                a.iter()
                    .map(|it| {
                        let l = if it.is_string() {
                            clamp_label(it)
                        } else {
                            clamp_label(it.get("label").or_else(|| it.get("name")).unwrap_or(&Value::Null))
                        };
                        json!({ "label": l, "detail": "" })
                    })
                    .filter(|v| !v.get("label").and_then(|l| l.as_str()).unwrap_or("").is_empty())
                    .collect()
            })
            .unwrap_or_default();
        kids.push(json!({ "label": lb, "detail": dt, "children": ch }));
    }
    if kids.is_empty() {
        return None;
    }
    let labels: Vec<String> = kids
        .iter()
        .map(|k| k.get("label").and_then(|l| l.as_str()).unwrap_or("").to_string())
        .collect();
    let theme = tree
        .get("theme")
        .or_else(|| tree.get("label"))
        .map(|v| clamp_label(v))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| clamp_label(&json!(fallback)));
    let detail = format!("按 {} 层层递进", labels.join(" → "));
    let root = json!({ "label": theme, "detail": detail, "children": kids });
    Some((json!({ "root": root }), labels.into_iter().take(8).collect()))
}

fn nodes_of(graph: &Value) -> Vec<Value> {
    graph.get("nodes").and_then(|n| n.as_array()).cloned().unwrap_or_default()
}

fn structure_of(graph: &Value) -> String {
    graph
        .get("structure")
        .and_then(|s| s.as_str())
        .unwrap_or("tree")
        .to_string()
}

// ---------- mode=regen（按指定结构整体重生成） ----------
fn gen_regen(state: &AppState, body: &Value, cfg: &LlmConfig) -> Result<Value, (u16, String)> {
    let target = if body.get("structure").and_then(|s| s.as_str()) == Some("tree") { "tree" } else { "chain" };
    let level = body.get("divergeLevel").and_then(|d| d.as_u64()).unwrap_or(50).clamp(0, 100);
    let depth = body.get("depth").and_then(|d| d.as_u64()).unwrap_or(2).clamp(2, 4);
    let req: String = body.get("requirement").and_then(|r| r.as_str()).unwrap_or("").chars().take(500).collect();
    let cur = {
        let t = sanitize_topic_name(body.get("topic").unwrap_or(&Value::Null));
        if t.is_empty() { state.current_topic() } else { t }
    };
    let gp = state.topics_dir().join(format!("{}.json", cur));
    let graph = crate::store::read_json_file(&gp).map(|(_, v)| v).ok_or((404, "还没有主题".to_string()))?;
    let old_nodes = nodes_of(&graph);
    if old_nodes.is_empty() {
        return Err((400, "还没有主题".into()));
    }
    prog_begin(&cur, depth, &format!("正在以「{}」结构重新生成…", if target == "chain" { "递进链" } else { "发散树" }));
    prog_set(6, "stream", "AI 正在重新生成，请勿关闭页面…");
    // 附件兜底：前端切换结构时不重发材料/图片，从主题附件文件里取回，
    // 模型仍然看得到原始材料，不会因为重新生成就凭空发散
    let mut materials = body.get("materials").cloned().unwrap_or(Value::Null);
    let mut images = body.get("images").cloned().unwrap_or(Value::Null);
    let body_has_m = materials.as_array().map(|a| !a.is_empty()).unwrap_or(false);
    let body_has_i = images.as_array().map(|a| !a.is_empty()).unwrap_or(false);
    if !body_has_m || !body_has_i {
        let saved = crate::store::load_attachments(state, &cur);
        if !body_has_m {
            if let Some(arr) = saved
                .get("materials")
                .and_then(|m| m.as_array())
                .filter(|a| !a.is_empty())
            {
                materials = json!(arr);
            }
        }
        if !body_has_i {
            if let Some(arr) = saved
                .get("images")
                .and_then(|m| m.as_array())
                .filter(|a| !a.is_empty())
            {
                images = json!(arr);
            }
        }
    }
    // 递进链的提示词不吃图片：重新生成为链时先用内置模型把图转成文字描述
    if target == "chain"
        && images.as_array().map(|a| !a.is_empty()).unwrap_or(false)
    {
        if let Ok(desc) = crate::llm::describe_images(state, &images, &|msg: &str| {
            prog_set(8, "prepare", &format!("解析图片素材：{msg}"));
        }) {
            if !desc.trim().is_empty() {
                let entry = json!({ "name": "图片内容（内置模型识别）", "text": desc });
                if let Some(marr) = materials.as_array_mut() {
                    marr.push(entry);
                } else {
                    materials = json!([entry]);
                }
                images = Value::Null;
            }
        }
    }
    let messages = if target == "chain" {
        build_chain_new_messages(&cur, depth, &req, level, &materials, false, &images, materials.as_array().map(|a| a.iter().filter(|m| m.get("name").and_then(|n| n.as_str()).unwrap_or("").starts_with("图片内容")).count()).unwrap_or(0))
    } else {
        build_new_topic_messages(&cur, depth, &req, level, &materials, &images)
    };
    let max_tokens = if depth >= 4 { 20000 } else { 9000 };
    let tree = match call_llm_json(cfg, messages, max_tokens, 0.4 + (level as f64 / 100.0) * 0.6, &state.data_dir) {
        Ok(v) => v,
        Err(e) => {
            prog_end(Some(&e));
            return Err((500, e));
        }
    };
    prog_set(96, "parse", "正在解析与校验数据…");
    let norm = if target == "chain" { normalize_chain_tree(&tree, &cur, false, 0) } else { None };
    let layers: Vec<String> = if target == "chain" {
        norm.as_ref().map(|(_, l)| l.clone()).unwrap_or_else(|| {
            tree.get("layers")
                .and_then(|l| l.as_array())
                .map(|a| a.iter().map(|x| clamp_label(x)).filter(|s| !s.is_empty()).take(8).collect())
                .unwrap_or_default()
        })
    } else {
        Vec::new()
    };
    let body_tree = norm.map(|(t, _)| t).unwrap_or(tree);
    let nodes = flatten_tree(&body_tree);
    if nodes.is_empty() {
        prog_end(Some("模型没有生成有效节点，请重试"));
        return Err((500, "模型没有生成有效节点，请重试".into()));
    }
    let mut versions = graph.get("structVersions").cloned().unwrap_or_else(|| json!({}));
    if let Some(v) = versions.as_object_mut() {
        let old_struct = structure_of(&graph);
        v.insert(old_struct, json!({
            "depth": graph.get("depth").cloned().unwrap_or(json!(depth)),
            "layers": graph.get("layers").cloned().unwrap_or(json!([])),
            "nodes": old_nodes
        }));
        v.insert(target.to_string(), json!({
            "depth": depth, "layers": layers, "nodes": nodes
        }));
    }
    prog_set(99, "write", "正在保存…");
    let rev = graph.get("contentRev").and_then(|r| r.as_u64()).unwrap_or(0) + 1;
    let data = json!({
        "topic": cur,
        "structure": target,
        "layers": layers,
        "diverge": if level <= 33 { "conservative" } else if level >= 67 { "divergent" } else { "balanced" },
        "divergeLevel": level,
        "requirement": req,
        "depth": depth,
        "createdAt": graph.get("createdAt").cloned().unwrap_or_else(|| json!(now_iso())),
        "updatedAt": now_iso(),
        "contentRev": rev,
        "nodes": nodes,
        "structVersions": versions
    });
    {
        // 与外部 AI 的写回串行，避免整树替换覆盖并发写入
        let _guard = state.write_lock.lock().unwrap();
    write_json_atomic(&gp, &data).map_err(|e| (500, e))?;
    }
    prog_set(100, "done", "完成");
    prog_end(None);
    // 本次重生成实际使用的材料/图片回写附件：后续切换继续可用
    crate::store::save_attachments(state, &cur, &materials, &images);
    Ok(json!({ "ok": true, "topic": cur, "structure": target, "nodeCount": data["nodes"].as_array().map(|a| a.len()).unwrap_or(0) }))
}

// ---------- mode=restructure（现有内容重组成另一结构） ----------
fn gen_restructure(state: &AppState, body: &Value, cfg: &LlmConfig) -> Result<Value, (u16, String)> {
    let target = if body.get("structure").and_then(|s| s.as_str()) == Some("tree") { "tree" } else { "chain" };
    let level = body.get("divergeLevel").and_then(|d| d.as_u64()).unwrap_or(50).clamp(0, 100);
    let cur = {
        let t = sanitize_topic_name(body.get("topic").unwrap_or(&Value::Null));
        if t.is_empty() { state.current_topic() } else { t }
    };
    let gp = state.topics_dir().join(format!("{}.json", cur));
    let graph = crate::store::read_json_file(&gp).map(|(_, v)| v).ok_or((404, "还没有主题".to_string()))?;
    let old_nodes = nodes_of(&graph);
    if old_nodes.len() < 3 {
        return Err((400, "当前主题内容太少，无法重组".into()));
    }
    if structure_of(&graph) == target {
        return Err((400, "当前主题已经是该结构".into()));
    }
    let cur_layers: Vec<String> = graph
        .get("layers")
        .and_then(|l| l.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let depth = if target == "chain" {
        if !cur_layers.is_empty() {
            (cur_layers.len() as u64).clamp(2, 4)
        } else {
            graph.get("depth").and_then(|d| d.as_u64()).unwrap_or(3).clamp(2, 4)
        }
    } else {
        graph.get("depth").and_then(|d| d.as_u64()).unwrap_or(3).clamp(2, 4)
    };
    let notes_text = graph
        .get("layerNotes")
        .and_then(|n| n.as_object())
        .map(|o| {
            let mut ks: Vec<u64> = o.keys().filter_map(|k| k.parse::<u64>().ok()).collect();
            ks.sort();
            ks.iter()
                .filter_map(|k| o.get(&k.to_string()).and_then(|v| v.as_str()).map(|v| format!("第{}层：{}", k, v)))
                .collect::<Vec<String>>()
                .join("；")
        })
        .unwrap_or_default();
    let src_l1 = old_nodes
        .iter()
        .filter(|n| n.get("parent").and_then(|p| p.as_str()) == Some("root"))
        .filter_map(|n| n.get("label").and_then(|l| l.as_str()).map(String::from))
        .take(8)
        .collect::<Vec<String>>()
        .join("、");
    prog_begin(&cur, depth, &format!("正在重组为{}…", if target == "chain" { "递进链" } else { "发散树" }));
    prog_set(6, "stream", "AI 正在重组结构，请勿关闭页面…");
    let tree_text = render_tree_text(&graph);
    let messages = build_restructure_messages(
        target,
        &tree_text,
        depth,
        level,
        &notes_text,
        &cur_layers.join(" → "),
        &src_l1,
        graph.get("requirement").and_then(|r| r.as_str()).unwrap_or(""),
    );
    let max_tokens = if depth >= 4 { 20000 } else { 12000 };
    let tree = match call_llm_json(cfg, messages, max_tokens, 0.4 + (level as f64 / 100.0) * 0.6, &state.data_dir) {
        Ok(v) => v,
        Err(e) => {
            prog_end(Some(&e));
            return Err((500, e));
        }
    };
    prog_set(96, "parse", "正在解析与校验数据…");
    let norm = if target == "chain" { normalize_chain_tree(&tree, &cur, false, 0) } else { None };
    let layers: Vec<String> = if target == "chain" {
        norm.as_ref().map(|(_, l)| l.clone()).unwrap_or_else(|| {
            tree.get("layers")
                .and_then(|l| l.as_array())
                .map(|a| a.iter().map(|x| clamp_label(x)).filter(|s| !s.is_empty()).take(8).collect())
                .unwrap_or_default()
        })
    } else {
        Vec::new()
    };
    let body_tree = norm.map(|(t, _)| t).unwrap_or(tree);
    let nodes = flatten_tree(&body_tree);
    if nodes.is_empty() {
        prog_end(Some("模型没有生成有效节点，请重试"));
        return Err((500, "模型没有生成有效节点，请重试".into()));
    }
    let mut versions = graph.get("structVersions").cloned().unwrap_or_else(|| json!({}));
    if let Some(v) = versions.as_object_mut() {
        let old_struct = structure_of(&graph);
        v.insert(old_struct, json!({
            "depth": graph.get("depth").cloned().unwrap_or(json!(depth)),
            "layers": graph.get("layers").cloned().unwrap_or(json!([])),
            "nodes": old_nodes
        }));
        v.insert(target.to_string(), json!({ "depth": depth, "layers": layers, "nodes": nodes }));
    }
    prog_set(99, "write", "正在保存…");
    // 内容整块换掉了，rev 必须递增：前端靠 evaluations.rev 判断评估是否过期
    let rev = graph.get("contentRev").and_then(|r| r.as_u64()).unwrap_or(0) + 1;
    let data = json!({
        "topic": cur,
        "structure": target,
        "layers": layers,
        "contentRev": rev,
        "structVersions": versions,
        "diverge": graph.get("diverge").cloned().unwrap_or(json!("balanced")),
        "divergeLevel": level,
        "requirement": graph.get("requirement").cloned().unwrap_or(json!("")),
        "depth": depth,
        "createdAt": graph.get("createdAt").cloned().unwrap_or_else(|| json!(now_iso())),
        "updatedAt": now_iso(),
        "nodes": nodes
    });
    {
        // 与外部 AI 的写回串行，避免整树替换覆盖并发写入
        let _guard = state.write_lock.lock().unwrap();
    write_json_atomic(&gp, &data).map_err(|e| (500, e))?;
    }
    prog_set(100, "done", "完成");
    prog_end(None);
    Ok(json!({ "ok": true, "topic": cur, "structure": target, "nodeCount": data["nodes"].as_array().map(|a| a.len()).unwrap_or(0) }))
}

// ---------- mode=switchstruct（用缓存版本切换结构） ----------
fn gen_switchstruct(state: &AppState, body: &Value) -> Result<Value, (u16, String)> {
    let target = if body.get("structure").and_then(|s| s.as_str()) == Some("tree") { "tree" } else { "chain" };
    let cur = {
        let t = sanitize_topic_name(body.get("topic").unwrap_or(&Value::Null));
        if t.is_empty() { state.current_topic() } else { t }
    };
    let gp = state.topics_dir().join(format!("{}.json", cur));
    let graph = crate::store::read_json_file(&gp).map(|(_, v)| v).ok_or((404, "还没有主题".to_string()))?;
    if nodes_of(&graph).is_empty() {
        return Err((400, "还没有主题".into()));
    }
    if structure_of(&graph) == target {
        return Err((400, "当前主题已经是该结构".into()));
    }
    let mut versions = graph.get("structVersions").cloned().unwrap_or_else(|| json!({}));
    if let Some(v) = versions.as_object_mut() {
        let old_struct = structure_of(&graph);
        v.insert(old_struct, json!({
            "depth": graph.get("depth").cloned().unwrap_or(json!(3)),
            "layers": graph.get("layers").cloned().unwrap_or(json!([])),
            "nodes": nodes_of(&graph)
        }));
    }
    let cached = versions.get(target).cloned().unwrap_or(Value::Null);
    let cached_nodes = nodes_of(&cached);
    if cached_nodes.is_empty() {
        return Ok(json!({ "ok": true, "switched": false, "reason": "需要AI生成" }));
    }
    // 切到缓存版本同样是换了一整份内容：rev 递增，评估才不会继续挂在旧内容上
    let rev = graph.get("contentRev").and_then(|r| r.as_u64()).unwrap_or(0) + 1;
    let data = json!({
        "topic": cur,
        "structure": target,
        "layers": cached.get("layers").cloned().unwrap_or(json!([])),
        "diverge": graph.get("diverge").cloned().unwrap_or(json!("balanced")),
        "divergeLevel": graph.get("divergeLevel").cloned().unwrap_or(json!(50)),
        "requirement": graph.get("requirement").cloned().unwrap_or(json!("")),
        "depth": cached.get("depth").cloned().unwrap_or(json!(3)),
        "createdAt": graph.get("createdAt").cloned().unwrap_or_else(|| json!(now_iso())),
        "updatedAt": now_iso(),
        "contentRev": rev,
        "nodes": cached_nodes,
        "structVersions": versions
    });
    {
        // 与外部 AI 的写回串行，避免整树替换覆盖并发写入
        let _guard = state.write_lock.lock().unwrap();
    write_json_atomic(&gp, &data).map_err(|e| (500, e))?;
    }
    Ok(json!({ "ok": true, "switched": true, "structure": target, "nodeCount": data["nodes"].as_array().map(|a| a.len()).unwrap_or(0) }))
}

// ================= 全盘评估（/api/evaluate） =================

fn build_evaluate_messages(graph: &Value, tree_text: &str, sel_text: &str) -> Vec<Value> {
    let is_chain = structure_of(graph) == "chain";
    let layers = graph
        .get("layers")
        .and_then(|l| l.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect::<Vec<String>>().join(" → "))
        .unwrap_or_default();
    let sys = format!(
        "你是一位资深创意评审。用户给了你一整套头脑风暴材料（{}结构）。\
你的任务【把全部材料放在一起通盘判断】：先提炼一句核心，再分别给出四个维度的最佳组合（不是主推/备选，而是四种不同的“最好”）：\
① kind=\"novel\" 最新颖：最跳出套路、最有反差与新鲜感的一套；\
② kind=\"coherent\" 最协调：各部分风格统一、气质一致、逻辑最自洽的一套；\
③ kind=\"actionable\" 最落地：每一项都能直接执行/直接写成具体内容的一套；\
④ kind=\"leap\" 最跳跃：故意跨分支（跨层级）连接——挑出彼此不在正常结构路径上的节点，用“潜在关联”把它们串起来（意象、材质、动作、情绪的暗合），每一跳都要解释这个关联为什么成立（why）。整体要给人“没想到但说得通”的惊喜感。\
{}\
novelty/actionability/coherence 为 0-10 整数评分；reason 为该组合的一句话理由。\
links 仅在 leap 里给：按 nodes 顺序描述相邻两个节点之间的关联含义（why，一句话），并给出 tag——不超过 6 个字的简短概括（例如“同色呼应”“情绪递进”）；from/to 用真实节点 id。\
用户标★收藏或已放入池子的条目通常更符合其口味，可适度提高权重。nodes 只能使用输入中出现的真实节点 id。\
严格只输出 JSON：{{\"core\":\"一句话核心\",\"paths\":[{{\"kind\":\"novel\",\"nodes\":[\"n3\",\"n8\"],\"novelty\":9,\"actionability\":6,\"coherence\":7,\"reason\":\"…\"}},{{\"kind\":\"leap\",\"nodes\":[\"n3\",\"n11\",\"n20\"],\"novelty\":9,\"actionability\":7,\"coherence\":6,\"reason\":\"…\",\"links\":[{{\"from\":\"n3\",\"to\":\"n11\",\"why\":\"…\",\"tag\":\"同色呼应\"}}]}}]}}",
        if is_chain { "线性递进" } else { "发散分类" },
        if is_chain {
            "线性递进：novel/coherent/actionable 每条 = 从根到叶的完整链路（每层选 1 个）；leap = 跨层跳跃的 4~6 个节点序列 + 每一跳的 links。"
        } else {
            "发散分类：novel/coherent/actionable 每条 = 每个一级分支各挑 1 个条目（尽量覆盖全部分支）；leap = 跨分支挑 4~6 个节点 + 每一跳的 links。"
        }
    );
    let topic = graph.get("topic").and_then(|t| t.as_str()).unwrap_or("");
    let user = format!(
        "主题：{}\n结构：{}{}\n{}\
完整脑暴材料：\n{}\n请通盘评估，按四个维度输出，只输出 JSON。",
        topic,
        if is_chain { "线性递进" } else { "发散分类" },
        if is_chain && !layers.is_empty() { format!("（层级：{}）", layers) } else { String::new() },
        if sel_text.is_empty() { String::new() } else { format!("用户已选（池子）：{}\n", sel_text) },
        tree_text
    );
    vec![json!({"role":"system","content":sys}), json!({"role":"user","content":user})]
}

pub fn evaluate(
    state: &AppState,
    body: &Value,
    allow_external: bool,
) -> Result<Value, (u16, String)> {
    if !allow_external && crate::llm::external_takes_over(state) {
        return Err((409, GUARDED_MSG.into()));
    }
    if GENERATING.swap(true, Ordering::SeqCst) {
        return Err((429, "有生成任务正在进行中，请稍后再评估".into()));
    }
    let _guard = GenGuard;
    touch_gen();
    let _busy = crate::store::BusyGuard::new(state, "evaluate");
    let result = evaluate_inner(state, body);
    result
}

fn evaluate_inner(state: &AppState, body: &Value) -> Result<Value, (u16, String)> {
    let cur = {
        let t = sanitize_topic_name(body.get("topic").unwrap_or(&Value::Null));
        if t.is_empty() { state.current_topic() } else { t }
    };
    let gp = state.topics_dir().join(format!("{}.json", cur));
    let graph = crate::store::read_json_file(&gp).map(|(_, v)| v).ok_or((404, "当前主题不存在".to_string()))?;
    let nodes = nodes_of(&graph);
    if nodes.len() < 3 {
        return Err((400, "当前主题内容太少，无法评估".into()));
    }
    let cfg = resolve_llm(state, body)?;
    let sel_ids: Vec<String> = body
        .get("selected")
        .and_then(|s| s.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .take(60)
                .collect()
        })
        .unwrap_or_default();
    let sel_text = sel_ids
        .iter()
        .filter_map(|id| find_node(&graph, id).map(|n| {
            format!("{}({})", n.get("label").and_then(|l| l.as_str()).unwrap_or(""), id)
        }))
        .collect::<Vec<String>>()
        .join("、");
    let messages = build_evaluate_messages(&graph, &render_tree_text(&graph), &sel_text);
    let out = call_llm_json(&cfg, messages, 6000, 0.3, &state.data_dir).map_err(|e| (500, e))?;

    let ids: std::collections::HashSet<String> = nodes
        .iter()
        .filter_map(|n| n.get("id").and_then(|i| i.as_str()).map(String::from))
        .collect();
    let allow = ["novel", "coherent", "actionable", "leap"];
    let mut paths: Vec<Value> = Vec::new();
    if let Some(arr) = out.get("paths").and_then(|p| p.as_array()) {
        for p in arr {
            let kind = match p.get("kind").and_then(|k| k.as_str()) {
                Some(k) if allow.contains(&k) => k.to_string(),
                _ => continue,
            };
            let pnodes: Vec<String> = p
                .get("nodes")
                .and_then(|n| n.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str())
                        .filter(|s| ids.contains(*s))
                        .take(12)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let min_n = if kind == "leap" { 3 } else { 2 };
            if pnodes.len() < min_n {
                continue;
            }
            let mut links: Vec<Value> = Vec::new();
            if kind == "leap" {
                if let Some(ls) = p.get("links").and_then(|l| l.as_array()) {
                    for l in ls.iter().take(8) {
                        let from = l.get("from").and_then(|x| x.as_str()).unwrap_or("");
                        let to = l.get("to").and_then(|x| x.as_str()).unwrap_or("");
                        if !ids.contains(from) || !ids.contains(to) {
                            continue;
                        }
                        if !pnodes.iter().any(|x| x == from) || !pnodes.iter().any(|x| x == to) {
                            continue;
                        }
                        links.push(json!({
                            "from": from,
                            "to": to,
                            "why": clamp_detail(l.get("why").unwrap_or(&Value::Null)),
                            "tag": clamp_label(l.get("tag").unwrap_or(&Value::Null)).chars().take(8).collect::<String>()
                        }));
                    }
                }
            }
            let score = |k: &str| -> u64 {
                p.get(k)
                    .and_then(|v| v.as_f64())
                    .map(|f| f.max(0.0).min(10.0).round() as u64)
                    .unwrap_or(0)
            };
            paths.push(json!({
                "kind": kind,
                "nodes": pnodes,
                "novelty": score("novelty"),
                "actionability": score("actionability"),
                "coherence": score("coherence"),
                "reason": clamp_detail(p.get("reason").unwrap_or(&Value::Null)),
                "links": links
            }));
            if paths.len() >= 5 {
                break;
            }
        }
    }
    if paths.len() < 2 {
        return Err((500, "模型没有给出有效路径，请重试".into()));
    }
    let evaluation = json!({
        "v": 2,
        "rev": graph.get("contentRev").and_then(|r| r.as_u64()).unwrap_or(0),
        "structure": structure_of(&graph),
        "at": now_iso(),
        "core": clamp_detail(out.get("core").unwrap_or(&Value::Null)),
        "paths": paths
    });
    // 只覆盖 evaluations 这一个字段，且基于磁盘最新图写。
    // 评估期间外部 AI 可能加过节点，整份快照写回会把它们抹掉。
    {
        let _guard = state.write_lock.lock().unwrap();
        let mut latest = crate::store::read_json_file(&gp)
            .map(|(_, v)| v)
            .unwrap_or_else(|| graph.clone());
        latest["evaluations"] = evaluation.clone();
        latest["updatedAt"] = json!(now_iso());
        write_json_atomic(&gp, &latest).map_err(|e| (500, e))?;
    }
    Ok(json!({ "ok": true, "evaluation": evaluation }))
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
fn execute_chat_actions(
    state: &AppState,
    graph: &mut Value,
    actions: &Value,
) -> (usize, Vec<String>) {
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
            let mut doomed: Vec<String> = vec![id.clone()];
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
            // 与 /api/graph/delete 一致：删除前先存回收站，用户能恢复。
            // nodes 的可变借用到这里已经用完，可以再借整张图取子树记录。
            if let Some((rec_nodes, root_label, parent_id, parent_label)) =
                crate::store::subtree_records(graph, &id)
            {
                let _ = crate::store::trash_save(
                    state,
                    json!({
                        "type": "subtree", "topic": state.current_topic(),
                        "nodeId": id, "rootLabel": root_label,
                        "parentId": parent_id, "parentNodeLabel": parent_label,
                        "nodes": rec_nodes, "deletedAt": now_iso()
                    }),
                );
            }
            if let Some(arr) = graph.get_mut("nodes").and_then(|n| n.as_array_mut()) {
                arr.retain(|n| {
                    let nid = n.get("id").and_then(|x| x.as_str()).unwrap_or("");
                    !doomed.iter().any(|d| d == nid)
                });
            }
            changes += 1;
        }
    }
    (changes, notes)
}

fn build_chat_messages(
    graph: &Value,
    message: &str,
    history: &Value,
    materials: &Value,
    images: &Value,
) -> Vec<Value> {
    let sys = "你是脑图编辑助手，可以直接修改用户的脑图。严格只输出一个 JSON 对象，格式：\
        {\"reply\":\"用中文简短说明你做了哪些修改或回答用户\",\"actions\":[...]}。\
        actions 每项是一种操作：\
        {\"op\":\"add\",\"parent\":\"<父节点id>\",\"label\":\"...\",\"detail\":\"...\",\"children\":[可选嵌套子节点]}；\
        {\"op\":\"update\",\"node\":\"<节点id>\",\"label\":\"...\",\"detail\":\"...\"}（label/detail 至少给一个）；\
        {\"op\":\"delete\",\"node\":\"<节点id>\"}（会连同子树删除，root 不可删）。\
        要求：label 4-12 字，detail 一句 15-40 字；新增节点不要与同级已有节点重复；\
        root 是根节点 id；纯提问或不需要修改时 actions 返回 []。\
        用户可能附上文件/表格/图片等【材料】：材料里有结构化信息时，按用户意图提炼成节点加进脑图；\
        图片材料请结合画面内容分析。只输出 JSON，不要其他文字。";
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
    // 材料作为独立消息插入：不受 user_msg 的 1000 字截断影响
    if let Some(arr) = materials.as_array() {
        for m in arr.iter().take(10) {
            let name = m.get("name").and_then(|x| x.as_str()).unwrap_or("未命名");
            let text = m.get("text").and_then(|x| x.as_str()).unwrap_or("");
            if text.trim().is_empty() {
                continue;
            }
            let clipped: String = text.chars().take(120_000).collect();
            msgs.push(json!({ "role": "user", "content": format!("【材料：{name}】\n{clipped}") }));
            msgs.push(json!({ "role": "assistant", "content": "材料已收到，请继续说明需求。" }));
        }
    }
    let user_msg: String = message.chars().take(1000).collect();
    let mut user_content: Value = json!(format!(
        "当前脑图「{topic}」的完整结构（[id] 缩进表示层级）：\n{}\n\n用户要求：{user_msg}\n只输出 JSON。",
        render_tree_text(graph)
    ));
    // 图片：最后一条 user 消息改为内容块数组（OpenAI 兼容的多模态形式）
    if let Some(imgs) = images.as_array().filter(|a| !a.is_empty()) {
        let mut blocks = vec![json!({ "type": "text", "text": user_content })];
        for u in imgs.iter().take(4) {
            if let Some(url) = u.as_str() {
                if !url.is_empty() {
                    blocks.push(json!({ "type": "image_url", "image_url": { "url": url } }));
                }
            }
        }
        user_content = Value::Array(blocks);
    }
    msgs.push(json!({ "role": "user", "content": user_content }));
    msgs
}

pub fn chat(
    state: &AppState,
    body: &Value,
    allow_external: bool,
) -> Result<Value, (u16, String)> {
    if !allow_external && crate::llm::external_takes_over(state) {
        return Err((409, GUARDED_MSG.into()));
    }
    let message = body
        .get("message")
        .and_then(|m| m.as_str())
        .map(str::trim)
        .unwrap_or("");
    // 带材料/图片时允许不写字：给一句默认指令
    let has_material = body
        .get("materials")
        .and_then(|m| m.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    let has_images = body
        .get("images")
        .and_then(|m| m.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    let message = if message.is_empty() && (has_material || has_images) {
        "分析这些材料，把要点整理进脑图"
    } else {
        message
    };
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
    let _guard = GenGuard;
    touch_gen();
    let _busy = crate::store::BusyGuard::new(state, "fallback-llm");
    let result = chat_inner(state, body, message, &mut graph, &empty);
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
    let mut materials = body.get("materials").cloned().unwrap_or(Value::Null);
    let mut images = body.get("images").cloned().unwrap_or(Value::Null);
    let lvl = graph.get("divergeLevel").and_then(|d| d.as_u64()).unwrap_or(50);
    let temp = 0.5 + (lvl as f64 / 100.0) * 0.4;
    let has_images = images.as_array().map(|a| !a.is_empty()).unwrap_or(false);
    let used_custom = body
        .get("llm")
        .and_then(|l| l.as_object())
        .map(|o| !o.is_empty())
        .unwrap_or(false);
    // 两段式：自定义供应商多半看不了图——先用内置模型把图片转成文字描述，
    // 描述作为材料交给自定义模型，既保住用户选的模型，又不会丢图片信息
    if has_images && used_custom {
        match crate::llm::describe_images(state, &images, &|_| {}) {
            Ok(desc) if !desc.trim().is_empty() => {
                let entry = json!({ "name": "图片内容（内置模型识别）", "text": desc });
                if let Some(arr) = materials.as_array_mut() {
                    arr.push(entry);
                } else {
                    materials = json!([entry]);
                }
                images = Value::Null;
            }
            _ => { /* 内置识别失败：保留 images，让自定义模型自己试，失败再回退 */ }
        }
    }
    let messages = build_chat_messages(graph, message, &history, &materials, &images);
    let (parsed, via_fallback) = match call_llm_json(&cfg, messages.clone(), 6000, temp, &state.data_dir) {
        Ok(v) => (v, false),
        Err(e) if has_images && used_custom => match crate::llm::load_config(&state.data_dir) {
            Some(fb) => (
                call_llm_json(&fb, messages, 6000, temp, &state.data_dir).map_err(|e2| {
                    (500, format!("{e}；改用内置模型重试仍失败：{e2}"))
                })?,
                true,
            ),
            None => return Err((500, e)),
        },
        Err(e) => return Err((500, e)),
    };
    let mut reply: String = parsed
        .get("reply")
        .and_then(|r| r.as_str())
        .unwrap_or("已完成。")
        .chars()
        .take(800)
        .collect();
    if via_fallback {
        reply.push_str("\n（自定义模型无法处理图片，已自动改用内置模型）");
    }
    let actions = parsed.get("actions").cloned().unwrap_or(Value::Null);
    // 写盘段：拿写锁 → 重新读磁盘最新图 → 在最新图上重放 actions。
    // 生成期间外部 AI 可能已经改过这张图（外部模型优先级最高），
    // 直接写旧快照会把它的改动整片覆盖掉。
    let (changes, notes, node_count) = {
        let _guard = state.write_lock.lock().unwrap();
        let gp = state.current_graph_path();
        let mut latest = crate::store::read_json_file(&gp)
            .map(|(_, v)| v)
            .unwrap_or_else(|| graph.clone());
        let (changes, notes) = execute_chat_actions(state, &mut latest, &actions);
        if changes > 0 {
            latest["updatedAt"] = json!(now_iso());
            write_json_atomic(&gp, &latest).map_err(|e| (500, e))?;
        }
        let n = latest
            .get("nodes")
            .and_then(|n| n.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        (changes, notes, n)
    };
    Ok(json!({
        "ok": true,
        "reply": reply + if notes.is_empty() { String::new() } else { format!("（部分操作被跳过：{}）", notes.join("；")) }.as_str(),
        "changes": changes,
        "nodeCount": node_count
    }))
}

#[cfg(test)]
mod chat_trash_tests {
    use super::*;

    fn temp_state(label: &str, graph: Value) -> (AppState, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "smt_chat_{label}_{}",
            crate::store::now_ms()
        ));
        let _ = std::fs::create_dir_all(dir.join("topics"));
        std::fs::write(dir.join("current.txt"), "测试").unwrap();
        write_json_atomic(&dir.join("topics").join("测试.json"), &graph).unwrap();
        (AppState::new(dir.clone()), dir)
    }

    /// 对话里的 delete 与 /api/graph/delete 必须同语义：删掉的子树能恢复。
    #[test]
    fn chat_delete_goes_to_trash() {
        let (state, dir) = temp_state(
            "trash",
            json!({"topic":"测试","nodes":[
                {"id":"root","parent":null,"label":"根"},
                {"id":"a","parent":"root","label":"甲"},
                {"id":"a1","parent":"a","label":"甲一"},
                {"id":"b","parent":"root","label":"乙"}
            ]}),
        );
        let mut graph = crate::store::read_json_file(&state.current_graph_path())
            .unwrap()
            .1;
        let (changes, notes) =
            execute_chat_actions(&state, &mut graph, &json!([{"op":"delete","node":"a"}]));
        assert_eq!(changes, 1);
        assert!(notes.is_empty(), "notes={notes:?}");

        let ids: Vec<&str> = graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|n| n["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["root", "b"], "a 及其子节点都应删除");

        let trash = crate::store::trash_list(&state);
        assert_eq!(trash.len(), 1, "必须留下一条回收站记录");
        assert_eq!(trash[0]["type"], json!("subtree"));
        assert_eq!(trash[0]["count"], json!(2));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod struct_tests {
    use super::*;

    /// 切换结构会整块换内容：必须刷新 updatedAt 并递增 contentRev，
    /// 否则主题列表时间显示为空、评估结果也不会失效。
    #[test]
    fn switchstruct_stamps_updated_at_and_bumps_rev() {
        let dir = std::env::temp_dir().join(format!(
            "smt_struct_{}",
            crate::store::now_ms()
        ));
        let _ = std::fs::create_dir_all(dir.join("topics"));
        std::fs::write(dir.join("current.txt"), "测试").unwrap();
        let graph = json!({
            "topic":"测试","structure":"tree","contentRev":3,
            "diverge":"balanced","divergeLevel":50,"depth":3,
            "createdAt":"2026-01-01T00:00:00.000Z",
            "nodes":[{"id":"root","parent":null,"label":"根"}],
            "structVersions":{"chain":{"depth":3,"layers":[],"nodes":[
                {"id":"root","parent":null,"label":"根"},
                {"id":"n1","parent":"root","label":"一"}
            ]}}
        });
        write_json_atomic(&dir.join("topics").join("测试.json"), &graph).unwrap();
        let state = AppState::new(dir.clone());

        let v = gen_switchstruct(&state, &json!({"topic":"测试","structure":"chain"})).unwrap();
        assert_eq!(v["switched"], json!(true));

        let g = crate::store::read_json_file(&state.current_graph_path())
            .unwrap()
            .1;
        assert_eq!(g["structure"], json!("chain"));
        assert_eq!(g["contentRev"], json!(4), "内容换了，rev 必须 +1");
        assert!(
            g.get("updatedAt").and_then(|u| u.as_str()).is_some(),
            "必须写 updatedAt"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
