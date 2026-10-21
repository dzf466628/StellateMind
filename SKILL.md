---
name: stellate-mind
description: "StellateMind（星芒脑图）：Windows 桌面版的 3D 神经球 / 2D 思维导图头脑风暴看板。生成器是模型自己——界面负责表达意图，你通过本地 HTTP API 读队列、发散内容、写回图数据。触发场景：用户要做头脑风暴、脑暴、发散思考、灵感收集、主题拆解、选题/场景/剧情/人设构思；提到神经球、思维导图、脑图、mind map、brainstorm、idea board、思维发散、分支扩展、灵感树、星芒；要求「把想法展开成一棵树」「围绕某主题想想有哪些方向」「帮我发散一下」「继续展开这个分支」「再想几个」「换一批思路」；用户点开了看板并让你处理待生成请求（队列里有 requestId），或要求查看/整理已有脑图结构、收藏节点、聚焦某条分支、切换或新建脑暴主题、把脑图导出成文件。不适用：写正式文档、做 PPT/Excel/表格、与发散思考无关的编码或运维任务、纯闲聊。"
---

# StellateMind（stellate-mind）

本地运行的桌面版头脑风暴看板。**应用本身不生成内容**——你是生成器：从队列取活、发散内容、写回图数据。前端每 2 秒轮询一次，你写完它自动刷新。

数据是**多主题**的：每个主题一个文件 `topics/<主题名>.json`，当前在看的主题名记在 `current.txt`。两者都在
`%APPDATA%\com.stellatemind.app`。

---

## 先确认你在驱动什么

**只有桌面版。** 窗口就是看板，没有可打开的网页地址；界面和 HTTP API 共用一个本机端口。

| 项 | 值 |
| --- | --- |
| 启动 | `StellateMind.exe`（关窗口 = 收进托盘，服务继续跑） |
| 数据目录 | `%APPDATA%\com.stellatemind.app` |
| API | `http://127.0.0.1:<port>`，常用 3210，被占用会顺延 |
| 端口从哪来 | 用户给你的连接命令，或 `GET /api/health` 的 `port` |

**这套工程里没有 Node 服务端。** 不要去找 `serve.js`、`process-queue.js`、`wait-job.js`、`preflight.js`——
它们已经删除，所有读写一律走 HTTP。

| 动作 | 接口 |
| --- | --- |
| 取任务 | `GET /api/queue` → `items[].id` 即 requestId |
| 写回 expand / new-topic | `POST /api/queue/consume`（带 requestId，幂等） |
| 只出队不写内容 | `POST /api/queue/done {requestId}` |
| 对话修改回执 | `POST /api/chat/reply {requestId, reply, changes}` |
| 写评估 | `POST /api/meta {evaluations}`，再 `POST /api/queue/done` |
| 改图 | `POST /api/graph/patch`（新建必须 `patch.create:true`） |

如果宿支持 MCP，也可以让用户把 `StellateMind.exe --mcp` 配进 `mcpServers`，工具名见设置界面（18 个）。

---

## 触发条件

### 什么时候用
- 用户要头脑风暴 / 脑暴 / 发散思考 / 灵感收集 / 主题拆解
- 选题、场景、剧情、人设、命名等需要成批出点子的任务
- 用户提到神经球、思维导图、脑图、mind map、灵感树、分支扩展、星芒
- 看板队列里有待生成请求（界面上有块在流光），用户让你「处理一下」
- 用户要求查看、整理、聚焦已有脑图，或删改节点、切换主题、导出

### 什么时候不用
- 写正式文档、做 PPT/Excel、与发散无关的编码或运维
- 用户只想口头聊几句、不需要落到看板上
- 单点事实问答

---

## 前置检查（动手前一条命令）

```bash
curl -s http://127.0.0.1:<port>/api/health
```

看四个字段：`ok`、`current`（当前主题）、`nodeCount`、`queueCount`。`graphOk:false` 说明当前主题文件缺失，
让用户在看板里新建或切换一个主题，不要自己凭空造文件。

**不要硬编码 3210。** 端口可能因为被占用而顺延，一律以用户给你的地址或 `health.port` 为准。
桌面版是单实例，不会出现「同一台机器多个副本抢数据」的问题；但别的程序可能占着 3210。

---

## 标准工作流

1. `GET /api/queue` 取队首一条，记下 `id`（= requestId）和 `type`。
2. `GET /api/graph` 读图，**不要生成与现有子节点重复的 label**；parent 为 null 的是根。
3. 按 type 生成：
   - `expand`：给该节点 2~4 个子分支
   - `new-topic`：5~6 个一级分支，每个再带 2~3 个二级
   - 参考 `divergeLevel`（0-100）：≤33 务实收敛，34-66 平衡，≥67 大胆跨领域
4. `POST /api/queue/consume`，**带上 requestId**。
5. 向用户简述加了哪些分支（不要贴整段 JSON）。
6. 让用户看窗口——桌面版没有 URL 可打开。

```json
{"requestId":"q_xxx","type":"expand","nodeId":"b1","branches":[{"label":"新分支","detail":"一句话说明"}]}
{"requestId":"q_xxx","type":"new-topic","topic":"新主题","branches":[{"label":"一级","detail":"..","children":[{"label":"二级","detail":".."}]}]}
```

`children` 可以一直往下套（最多 12 层）。写 **chain（递进链）** 必须用它，而且每层只放一个分支：

```json
{"requestId":"q_xxx","type":"new-topic","topic":"主题","structure":"chain","replace":true,
 "branches":[{"label":"第1步","detail":"..","children":[{"label":"第2步","detail":"..","children":[{"label":"第3步","detail":".."}]}]}]}
```

---

## 值守：为什么必须交给子智能体

对话式 AI 是**回合制**的：你回完一句话，这一轮就结束了，循环跟着停。所以「查一次就回『队列是空的』」
往往不是不听话，是宿主不给常驻。

看板把值守做成了现成的东西：

```bash
curl -s http://127.0.0.1:<port>/api/watch-prompt
```

返回一段完整的子智能体任务书（循环命令 + 四种 type 的写回格式 + 数据约束），**原样派给子智能体或后台任务**即可。
界面上点右上角状态灯 → 「复制值守子智能体指令」拿到的就是这段。

宿主只能前台跑命令时，用长轮询脚本，一次调用等 85 秒：

```bash
python "<工程目录>/scripts/watch-queue.py" --wait 85 --tag r1
```

- 打印 `JOB {json}` = 队首任务；`IDLE` = 换个 `--tag`（r2、r3…）再调；`ERR` = 连不上，连续 3 次才停。
- **每轮换 tag**：不少宿主有「重复调用」检测，参数完全一样会被判成空转而打断。

⚠️ 不要用常驻心跳「假装在线」。灯亮着但没人消费队列，比灯是离线更糟。

---

## 状态灯（读心跳，不是读「连接」）

| 状态 | 判定 |
| --- | --- |
| 生成中 | 有新鲜 `agent.lock`，或 `busy:true` 心跳未超 120 秒 |
| 在线 | 心跳在 20 秒内 |
| 没在取任务（橙） | 心跳在 30 秒内、队列有活、12 秒没人拉 `/api/queue` |
| 离线 | 都不满足 |

三条必须知道的结论：

1. **「离线」不是故障。** 它只说明此刻没有值守进程在打心跳；写入是否成功看 `GET /api/graph` 的节点数。
2. **值守是「轮次内」的。** 一轮回答结束，心跳 20 秒后必然过期。
3. **别的会话不会替你值守。** 换模型、换宿主后灯就是离线，这是常态。

`POST /api/heartbeat {busy:true|false}` 只改灯，不产生任何内容。真要值守就跑循环。

---

## 写回协议（要点）

```
取 requestId → 读图 → 校验 → 追加节点 → 单根校验 → 原子写回 → 按 requestId 幂等出队
```

- **字段约束**：`label` 4-12 字最合适（最长 40 会被截断）；`detail` 一句话 15-40 字（最长 120）；
  `label` 必填非空，缺 label 的分支会被丢弃。写盘前必须恰好一个根节点，否则整条中止。
- **覆盖保护**：`new-topic` 遇到已存在且非空的主题会 409；整块重做要显式 `"replace":true`。
- **出队语义**：
  - `skip:true` —— 这条已不在队列（被别人消费过，或**被用户停止**）。**不要重试**。
    返回里带 `stopped:true` 就是用户按了停止：别换个 requestId 重发，等用户自己点「继续执行」。
  - `added:0` —— 分支全部与已有子节点重名。不算失败，请求已出队，继续取下一条。
  - 报错带「**该请求已出队**」—— 目标节点/主题在生成期间被删了，别重发。
  - 内容不合法（缺 label 等）—— 不会自动丢弃，改好内容用同一个 requestId 重发。
- **不要直接改 `topics/*.json`**，一律走 API。
- **不要调 `/api/queue/clear`**，那会清掉用户的待办。

---

## 常见请求 → 动作

| 用户说 | 你要做 |
| --- | --- |
| 「围绕 X 开个新脑暴」 | `POST /api/topic/new {name:'X'}`（同名 409 就改用 `/api/topic` 切过去），再走 new-topic 流程 |
| 「继续展开这个分支」 | 队列里取 expand → 生成子分支 → `/api/queue/consume` |
| 「再想几个 / 换一批」 | 对同一节点再生成，避开它已有子节点的 label |
| 「看看现在脑图什么样」 | `GET /api/graph`，按主题汇报结构，别输出原始 JSON |
| 「有哪些主题 / 换到那个主题」 | `GET /api/topics`；`POST /api/topic {name}` 切过去 |
| 「删掉某个节点」 | `POST /api/graph/delete {nodeId}`（连子树一起删，`root` 不可删） |
| 「改个名 / 补充说明」 | `POST /api/graph/patch {nodeId, patch:{label\|detail}}`；新建必须带 `patch.create:true` |
| 「这几个是我重点」 | 读 `/api/graph` 里 `favorite:true` 的节点 |
| 「导出」 | 桌面版在界面里导出（PNG / MD / 大纲 / JSON / CSV / OPML），没有命令行导出脚本 |

---

## 关键文件

| 文件 | 作用 |
| --- | --- |
| `topics/<主题>.json` | 每个主题的图数据（`topic` / `divergeLevel` / `nodes`），唯一真相源 |
| `current.txt` | 当前活跃主题名 |
| `pending.jsonl` | 生成请求队列，每条带唯一 `id` |
| `agent.heartbeat` / `agent.lock` | 心跳与写入锁，决定状态灯 |
| `interactions.jsonl` | 交互与错误日志 |
| `llm.json` | 兜底模型配置（外部 AI 接上后自动停用） |
| `scripts/watch-queue.py` | 值守长轮询脚本（工程目录下，不属于数据目录） |

---

## 别踩的坑

- **新建节点必须带 `patch.create:true`**：不带会被当成拼错的 id 拒绝（404），这是故意的。
- **label 要短**：过长会撑坏导图和 3D 标签排版。
- **别重复**：生成前先看已有子节点与同级兄弟。
- **别把「离线」当故障报给用户**：灯只是心跳时间窗。
- **别指望别的 AI 会话替你值守**：换会话后灯是离线属常态。
- **别手改 `current.txt` / `pending.jsonl` / `agent.lock`**：切主题用 `POST /api/topic`。
- **别把看板地址当成网页**：桌面版 `/` 只返回一段 JSON 提示，界面在应用窗口里。

---

## 完成后：让用户看到结果

桌面版**没有可打开的 URL**。写完直接说「结果已经在看板窗口里」，并带上**主题名**和**这次加了哪些分支**。

如果用户把窗口关进了托盘，提示他双击 `StellateMind.exe` 或点托盘图标把窗口调出来；不要让他去浏览器输地址。

---

## 自检

- `POST /api/queue/consume` 返回 `added > 0`，或 `skip:true` / `added:0` 且有明确原因。
- 目标父节点的 `pending` 标记消失（界面流光停止）。
- `GET /api/graph` 能看到新分支，且只有一个根节点。
- 状态灯是否在线与写入成败无关，别拿它判断结果。
