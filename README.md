# StellateMind

本地运行的 3D 神经球 / 2D 思维导图头脑风暴看板，**Windows 桌面应用**。

设计前提：**生成器不在应用里。** 界面负责表达意图与呈现结果，内容由接上的外部 AI 生成。桌面版另带一个可选的兜底模型，外部 AI 一接上就自动让路。数据全部留在本机，HTTP 服务只监听 `127.0.0.1`。

配套的技能说明见 [SKILL.md](SKILL.md)（给外部 AI 看）；本文件面向人，偏操作与接口。

## 运行形态

只有桌面版（Tauri 2 + WebView2）。窗口就是看板，同时在本机起一个 HTTP API 供外部 AI 读写。

| 项 | 值 |
| --- | --- |
| 启动 | 双击 `StellateMind.exe` 或 `Start-StellateMind.bat` |
| 数据目录 | `%APPDATA%\com.stellatemind.app` |
| HTTP API | `http://127.0.0.1:3210`（被占用自动 +1，最多 20 次） |
| 前端 | 构建时由 `build.rs` 从 `index.html` 复制到 `desktop-dist/` 并打进 exe |
| MCP | `StellateMind.exe --mcp`（stdio，无窗口） |

没有 Node 服务端，也不需要 Node 运行时。

## 目录结构

```
StellateMind/
├── SKILL.md                 外部 AI 的操作说明（技能入口）
├── index.html               3D / 2D 看板前端（单文件，构建时打进 exe）
├── vendor/three.min.js      three.js r150
├── examples/demo-topic.json 首次启动的示例主题（编译期 include_str!）
├── src-tauri/               Rust 应用：HTTP 服务 / 数据层 / 内置模型 / MCP / 托盘
├── desktop-dist/            build.rs 生成的前端暂存目录（gitignore）
├── scripts/watch-queue.py   值守用长轮询脚本（可选，外部 AI 用）
├── Start-StellateMind.bat   启动器
├── StellateMind.exe         可直接运行的构建产物
└── 运行时数据（在 %APPDATA%\com.stellatemind.app）：
    ├── topics/<主题>.json   每个主题的图数据（唯一真相源）
    ├── current.txt          当前活跃主题名
    ├── pending.jsonl        生成请求队列（FIFO，每条带唯一 id）
    ├── interactions.jsonl   交互事件日志
    ├── llm.json             兜底模型配置（含密钥，明文）
    ├── agent.lock           写入锁
    └── agent.heartbeat      写入者心跳（状态灯来源）
```

导出由界面直接下载（PNG / MD / 大纲 / JSON / CSV / OPML），不落到数据目录。

数据是**多主题**的：一主题一文件，`current.txt` 记住当前在看哪个。首次启动会写入一个 9 节点的示例主题。

## 启动与关闭

- 双击 `StellateMind.exe`。单实例：重复启动只会把已有窗口提到前台。
- 点窗口关闭 = **隐藏到托盘**，HTTP 服务继续跑；托盘菜单「退出」才是真退出。
- 端口从 3210 起，被占用自动顺延。实际端口以 `GET /api/health` 的 `port` 为准，不要硬编码。

### 桌面版打不开 / 窗口一片白

窗口全白、界面一点都画不出来，是 **WebView2 的 GPU 子进程起不来**：浏览器进程会打一行
`FATAL:...gpu_data_manager_impl_private.cc:427] GPU process isn't usable. Goodbye.` 然后直接退出。
常见诱因是远程控制软件的虚拟显示驱动（例如向日葵的 `OrayIddDriver Device`）。

程序会自己认这个故障：启动时先立一个 `webview.compat` 标记，页面真的画出第一帧后就把标记删掉；
进程在初始化阶段就没了，标记会留下，**下一次启动自动改用 `--in-process-gpu`**，之后一直保持。

- 想手动清掉记录：删 `%APPDATA%\com.stellatemind.app\webview.compat` 后重启。
- 想根治：设备管理器 → 显示适配器 → 禁用虚拟显示设备，或更新显卡驱动。

### AI 显示在线，但点了按钮没反应

最常见的情况：把连接命令粘给某个 AI 后，它探了个活、看了一眼队列，回了句「我准备好了」就收工。
心跳因此新鲜几十秒，状态灯是绿的，可你再点按钮进的队列没人取——**看着在线，实际不会动**。

光靠提示词管不住，所以软件自己也判定：

- `/api/queue` 每次被拉取都会单独打点，写回动作另记一次。
- 心跳新鲜、队列里压着活、却十几秒没人来拉 → `stalled: true`。
- 状态灯从绿变**橙色「AI 没在取任务 · 待办 N」**，并每 60 秒提醒一次；点状态灯可以复制**催办指令**。
- 点按钮提交请求时，如果检测到外部 AI 已不在轮询，提示语会直接换成催办指引。

判定阈值：12 秒没拉队列算断了轮询；取走一条后 90 秒内的沉默算正常生成，不误报。

### 值守：为什么必须交给子智能体

对话式 AI 是**回合制**的：回完一句话，这一轮就结束了，循环跟着停。「查一次就回『队列是空的』」
多半不是它不听话，是宿主压根不给它常驻。所以看板不只提醒，还把值守做成可交付的东西：

- `scripts/watch-queue.py`：一次调用等 85 秒的长轮询，有活就打印 `JOB {json}`。
- `GET /api/watch-prompt`：返回一段现成的子智能体任务书（循环命令 + 四种 type 的写回格式 + 数据约束）。
- 界面右上角点状态灯 → **「复制值守子智能体指令」**，一键拿到上面那段。
- 脚本的 `--tag` 每轮换个数字：不少宿主有「重复调用」检测，参数完全一样会被判成空转而打断。

## 数据与写回协议

外部 AI 通过 HTTP 写回，`requestId` 是幂等的关键：

```http
POST /api/queue/consume
{"requestId":"q_xxx","type":"expand","nodeId":"b1","branches":[{"label":"新分支","detail":"说明"}]}
```

```http
POST /api/queue/consume
{"requestId":"q_xxx","type":"new-topic","topic":"新主题",
 "branches":[{"label":"一级","detail":"..","children":[{"label":"二级","detail":".."}]}]}
```

要点：

- `requestId` 取 `GET /api/queue` 返回的 `items[].id`。重复执行不会重复生成，已被别人处理过会返回 `skip:true`。
- `added:0` = 给的分支全部与已有子节点重名。不算失败，请求已出队。
- 报错里带「该请求已出队」= 目标节点/主题在生成期间被删了，服务端已移出队列，别重发。
- **覆盖保护**：`new-topic` 遇到已存在且非空的主题会 409；整块重做要显式 `"replace":true`。
- 校验：`label` 必填非空（超 40 字截断），`detail` 截断 120 字，写盘前必须恰好一个根节点。
- 写入使用「临时文件 + rename」原子替换，中断不会留下半截 JSON。
- 评估结果先 `POST /api/meta {evaluations}`，再 `POST /api/queue/done {requestId}`。
- 不认识的 type 也要 `POST /api/queue/done` 出队，别堵住队列。

### 队列停止与继续执行

换生成引擎 = 换人干活，所以 `POST /api/engine` 会把队列里**等待中**的任务全部标成
`state:"stopped"`，响应里带 `stopped:N`。

- 已停止的任务**不出现在 `GET /api/queue` 里**——外部 AI 取不到，避免切走之后又把旧任务写一遍。
- 它仍留在 `pending.jsonl`，`GET /api/queue/tasks` 里状态是「已停止」，可以继续执行或删除。
- 如果外部 AI 手里已有一份旧结果硬要写回，`POST /api/queue/consume` 返回
  `skip:true, stopped:true`，不写入图。
- 看板待办面板点「继续执行」：外部 AI 模式下发 `POST /api/queue/resume` 放回等待中；
  内置 / 自定义模式下队列没人消费，前端会按原参数用当前模型的配置重新提交一次，成功后删掉旧项。
- 待办面板可以对没开始的任务**上移 / 下移排序**（`POST /api/queue/move`）和删除。
- 正在执行的任务也显示在队列里，状态「处理中」：同步生成会在队列里登记一条
  `state:"running"` 的影子记录，跑完（无论成败）自动删除；影子对外部 AI 不可见，
  兜底线程也不会把它当任务消费。

## 自检

没有独立的自检脚本，两条接口就够：

```bash
curl -s http://127.0.0.1:3210/api/health
# ok / port / workDir / topicsDir / current / nodeCount / queueCount / model / generating
curl -s http://127.0.0.1:3210/api/agent-status
# status(offline|online|busy) / polling / stalled / queueLength / connectCommand
```

## 构建与测试

```powershell
cargo build --release --manifest-path src-tauri\Cargo.toml
# 产物：src-tauri\target\release\StellateMind.exe，复制到根目录即可分发
cargo test --manifest-path src-tauri\Cargo.toml
```

`build.rs` 每次构建都会把 `index.html`、`vendor/three.min.js`、`StellateMind.png` 刷进
`desktop-dist/`，所以改了前端必须重新构建，光改 `index.html` 不会影响已经在跑的 exe。

Rust 单元测试覆盖：写回出队（目标已删 / 重名 / 深链）、单根校验、评估结果规范化、
轮询判定（只探活不取任务 / 长生成不误报）、值守任务书自洽性。

## 操作说明

- 左键节点：聚焦该节点邻域（3D）/ 折叠展开（2D）
- 右键节点：菜单（收藏、AI 展开、编辑、删除、移动）
- 拖拽：旋转视角（3D）/ 平移或摆放节点（2D）
- 滚轮：缩放
- 顶部滑块：调整思维发散度（0-100），会写进队列请求供 AI 参考
- 右上角：神经球 / 导图切换、亮色模式、设置、导出
- 左上角标题：主题下拉（列出全部主题 + 节点数 + 时间），点一下即切换
- 状态灯：生成中 / AI 在线 / 内置模型就绪 / 未连接 / 没在取任务

## API

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| GET | `/api/graph` | 读当前主题的图 + mtime + 队列/事件计数 |
| POST | `/api/graph/patch` | 改节点。不存在的 nodeId 默认为 404，新建要显式 `patch.create=true` |
| POST | `/api/graph/delete` | 删除节点及子树（`root` 不可删，先存回收站） |
| POST | `/api/graph/move` | 移动节点到新父节点（防环） |
| GET | `/api/queue` | 读生成请求队列（AI 从这里取活） |
| POST | `/api/queue` | 追加生成请求 |
| POST | `/api/queue/consume` | 写回并幂等出队（expand / new-topic） |
| POST | `/api/queue/done` | 只出队不写内容（evaluate / 未知 type） |
| POST | `/api/queue/clear` | 清空队列 |
| GET | `/api/queue/tasks` | 看板「待办任务」列表（等待中 / 处理中 / 已停止，不刷新心跳） |
| POST | `/api/queue/remove` | 手动删除单条待办（看板面板用） |
| POST | `/api/queue/stop` | 停止单条待办：不再被执行，留在队列里 |
| POST | `/api/queue/resume` | 继续执行：放回等待中，并返回当前 engine |
| POST | `/api/queue/move` | 待办排序：`{id, dir:"up"\|"down"}`，只对未开始的任务有效 |
| POST | `/api/generate` | 整树生成 / 展开；选了外部 AI 时转为入队 |
| POST | `/api/evaluate` | 四维评估；选了外部 AI 时转为入队 |
| POST | `/api/chat` | 对话改图；选了外部 AI 时转为入队 |
| POST | `/api/chat/reply` | 外部 AI 写回对话回执 |
| POST | `/api/meta` | 写发散度、评估结果等元数据（不能覆盖 `nodes`） |
| POST | `/api/event` | 追加交互事件 |
| GET | `/api/topics` | 列出全部主题与当前主题 |
| POST | `/api/topic` | 切换当前主题 |
| POST | `/api/topic/new` | 新建空主题并切过去 |
| POST | `/api/topic/delete` | 删除主题（进回收站） |
| GET | `/api/trash` | 回收站列表 |
| POST | `/api/trash/restore` | 恢复主题或分支 |
| POST | `/api/trash/purge` | 清空回收站 |
| GET | `/api/agent-status` | 在线 / 忙 / 离线 / 是否在取任务 / 连接命令 |
| GET | `/api/health` | 端口、数据目录、当前主题、图与队列状态 |
| GET | `/api/progress` | 内置模型生成进度 |
| GET | `/api/watch-prompt` | 子智能体值守任务书 |
| POST | `/api/heartbeat` | 只影响状态灯的心跳写口 |
| GET | `/api/mcp/info` | MCP 启动命令、客户端配置、工具清单 |
| POST | `/api/mcp/test` | 冒烟测试 MCP 进程 |
| POST | `/api/llm/probe` | 探测模型供应商（无状态转发，不落盘） |
| GET/POST | `/api/llm/enabled` | 读 / 写内置兜底模型开关（与托盘菜单同一状态源） |
| GET/POST | `/api/engine` | 读 / 写生成引擎选择（builtin / custom / external），服务端所有分流的唯一判据 |
| POST | `/api/track` | 使用统计埋点：内存功能计数，退出时随 exit 事件一次性上报 htsj |
| GET | `/api/update/status` | 自动更新状态机 + 本机版本 |
| POST | `/api/update/check` | 手动检查更新（后台线程执行，结果轮询 status） |
| POST | `/api/update/apply` | 确认更新：下载安装包 → 静默安装 → 自动重启 |

## 已知限制

- 内置模型同一时刻只跑一个生成任务，第二个请求会收到 429；生成期间其他 API 不受影响，
  进度轮询正常刷新。
- 选了「外部 AI」但没接入时，生成请求会一直堆在待办里等（状态灯显示「等待外部 AI 接入」），
  不会自动回落到内置模型——这是刻意的：用户选了什么就用什么。想让它立刻干活，把生成模型
  切回内置 / 自定义；堆着的待办可在「待办任务」面板里删。
- 仅 Windows（依赖 WebView2）。
- API 没有鉴权，只靠绑定 `127.0.0.1` 隔离；不要把监听地址改成 `0.0.0.0`。
