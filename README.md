# StellateMind

本地运行的 3D 神经球 / 2D 思维导图双视图头脑风暴看板，**给 AI 智能体使用的技能**。

设计前提：**生成器不在服务里。** 界面只负责表达意图与呈现结果，智能体负责生成内容——服务端不包含任何模型调用，不需要 API Key，也不联网。前端把"要展开什么"写进队列文件，智能体生成后写回图数据，前端轮询刷新。因此它的核心接口是**文件协议 + JSON API**，而不是界面操作。

配套的技能说明见 [SKILL.md](SKILL.md)（智能体入口）；本文件面向人，偏操作与接口。

## 目录结构

```
StellateMind/
├── SKILL.md            技能说明（智能体入口：什么时候用、怎么操作）
├── index.html          3D 神经球主界面（WebGL + three.js）
├── index-2d.html       2D SVG 降级版（无 WebGL 时使用）
├── serve.js            本地 HTTP 服务（入队 / 读图 / 主题切换 / 静态资源，不调用模型）
├── process-queue.js    写回脚本 —— 写回协议的唯一实现
├── wait-job.js         值守探测：等队列有活，并把界面点亮成「生成中」
├── export-md.js        把当前主题导出成 Markdown
├── preflight.js        起飞前环境自检（只读，动手前先跑）
├── test.js             回归测试（自启动服务，临时目录副本，110 项检查）
├── scripts/            启动 / 停止 / 恢复 / 开机自启（PowerShell）
├── vendor/three.min.js three.js 运行库（r150）
└── 运行时数据：
    ├── topics/<主题>.json  每个主题的图数据（唯一真相源）
    ├── current.txt         当前活跃主题名
    ├── exports/<主题>.md   导出的 Markdown
    ├── pending.jsonl       生成请求队列（FIFO，每条带唯一 id）
    ├── interactions.jsonl  交互事件日志
    ├── agent.lock          写入锁（只有 process-queue.js 会创建）
    └── agent.heartbeat     写入者心跳（busy 状态来源）
```

数据是**多主题**的：一主题一文件，`current.txt` 记住当前在看哪个。没有 `current.txt` 时退回单主题 `graph.json`（兼容旧目录）。

## 启动

```bash
node serve.js
# 默认 http://127.0.0.1:3210
# 可选参数：--port 3210  --host 127.0.0.1  --dir <工作目录>  --topic <主题名>
```

浏览器打开 `http://127.0.0.1:3210` 即可。端口被占用时会自动 +1 递增（最多 20 次）。

Windows 上也可以用脚本（自动停掉旧进程再起新的，并等到健康检查通过）：

```powershell
powershell -ExecutionPolicy Bypass -File scripts\start.ps1 -Force
powershell -ExecutionPolicy Bypass -File scripts\stop.ps1
powershell -ExecutionPolicy Bypass -File scripts\resume.ps1          # 起服务 + 清理陈旧锁 + 报告状态
powershell -ExecutionPolicy Bypass -File scripts\install-autostart.ps1   # 注册开机自启（任务名 StellateMind）
```

脚本都用 `$PSScriptRoot` / `%~dp0` 定位目录，因此**整个文件夹改名或换成符号链接都不会失效**。

静态文件服务只放行 `index.html`、`index-2d.html` 与 `vendor/*`，其余路径一律 404——主题数据、队列文件、锁文件、`current.txt` 与源码都不能通过静态路径下载，只能走下面的 API。

## 环境自检

```bash
node preflight.js --dir <工作目录>          # --port 可指定要探测的服务端口，默认 3210
```

动手前先跑一次，**只读、不改任何文件**。退出码 `0` 就绪，`1` 有阻塞项。它检查：工作目录可写（整套协议的前提）、`current.txt` 指向的主题是否存在、主题数据健康（根节点唯一、无孤儿节点、无空 label）、队列内容、`pending` 标记与队列是否自洽（可查出"界面永远显示生成中"的卡死）、有无他人持锁、界面当前状态、`process-queue.js` 是否可用，以及**服务是否在跑并且指向的是不是本目录**。

最后一项尤其重要：端口上跑着的服务如果指向另一个目录，写回本目录用户在界面上看不到——自检会直接把它判为阻塞并给出修复命令。

## 测试

```bash
node test.js
```

测试会把所需文件复制到系统临时目录再跑，**源码目录全程只读**：结束时自动删除副本，并逐字节校验主题文件、`current.txt`、`pending.jsonl`、`interactions.jsonl` 未被改动。覆盖语法、服务与静态白名单、主题数据完整性、聚焦布局逐节点投影、交互 API 往返、写回脚本端到端闭环与协议校验、多主题与工具链（导出 / 值守 / patch 守卫 / 覆盖保护）、环境自检跨目录判定、数据隔离，共 9 组 110 项。无需手动起服。

## 写回协议（智能体的标准动作）

```bash
node process-queue.js <result.json> [--dir <工作目录>] [--topic <主题名>] [--no-lock]
node process-queue.js - --dir <工作目录>      # 从 stdin 读 JSON，省掉落盘临时文件
```

`result.json` 格式：

```json
{"requestId":"q_xxx","type":"expand","nodeId":"b1","branches":[{"label":"新分支","detail":"说明"}]}
{"requestId":"q_xxx","type":"new-topic","topic":"新主题","branches":[{"label":"一级","detail":"..","children":[{"label":"二级","detail":".."}]}]}
```

`requestId` 取 `POST /api/queue` 返回值里的 `item.id`（或直接读 `pending.jsonl`）。**带上它才能幂等**：重复执行不会重复生成，已被别人处理过的请求会直接跳过（打印 `SKIP`，退出码 0）。

固定流程（顺序不可省）：

```
解析参数 → 上锁 → 打 busy 心跳 → 定位主题 → 读图 → 校验 → 追加节点
        → 单根校验 → 原子写回 topics/<主题>.json → 按 requestId 幂等出队 → 写心跳/释放锁
```

要点：

- `--dir` 指定工作目录，默认脚本所在目录；与 `serve.js --dir` 对齐。
- `--topic` 指定目标主题，默认读 `current.txt`；`new-topic` 的目标由 result 里的 `topic` 决定，写完会把 `current.txt` 切过去。
- **覆盖保护**：`new-topic` 遇到已存在且非空的主题会拒绝执行（`replace` 关键字会出现在错误里）。整块重做需显式 `"replace":true`。
- 活跃写入者持锁时脚本会拒绝执行（退出码 3）。确认对方已死可删除 `agent.lock`，或用 `--no-lock`。
- 退出码：`0` 成功 / `1` 失败 / `2` 用法错误 / `3` 已有写入者持锁。
- 校验规则：`label` 必填非空（超过 40 字截断），缺 `label` 的分支被跳过；`detail` 截断 120 字；`expand` 的目标节点必须存在；写盘前必须恰好一个根节点，否则中止且不写盘。
- 写入使用「临时文件 + rename」原子替换，中断不会留下半截 JSON。
- 队列里没有匹配请求时不会误删别人的请求（历史无 id 的数据按 type + 目标退化为精确匹配一条）。

**锁只由这个脚本管理。** 服务端没有加锁接口，智能体也不该自己去加锁——旧版那套「HTTP 加锁 → 生成 → 写回 → 解锁」已删除，否则脚本会把上一轮遗留的锁当成"有别的写入者"而拒绝工作。

## 值守与导出

```bash
node wait-job.js --dir <工作目录> --max-wait 60   # 有活打印 JOB + 任务 JSON，没活打印 IDLE
node export-md.js --dir <工作目录>                # 导出当前主题到 exports/<主题>.md
node export-md.js --topic <主题名> --out <路径>   # 也可指定主题与输出路径
```

用户在界面上点「让 AI 展开」只会把请求写进队列，**不会叫醒智能体**。值守脚本负责盯队列：每 3 秒写一次心跳（界面显示「在线」），一旦发现任务就先把心跳置为 `busy`（界面转「生成中」）并交棒，然后由智能体生成内容、交给 `process-queue.js` 写回——脚本结束时会复位成非 busy。

`busy` 标记最长保鲜 120 秒后自动失效，因此智能体中途崩掉也不会让状态灯永久卡在「生成中」。

## 操作说明

- 左键节点：聚焦该节点邻域（3D）/ 折叠展开（2D）
- 右键节点：菜单（收藏、AI 展开、编辑、删除）
- 拖拽：旋转视角（3D）/ 平移（2D）
- 滚轮：缩放
- 顶部滑块：调整思维发散度（0-100），会被写进队列请求供智能体参考
- 右上角切换：神经球 / 导图 两种视图
- 状态灯：离线 / 在线 / 生成中（读 `agent.heartbeat` 与 `agent.lock`，前端只读）

## API

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| GET | `/api/graph` | 读当前主题的图 + mtime + 队列/事件计数（前端轮询此接口） |
| POST | `/api/graph/patch` | 改节点。**不存在的 nodeId 默认 404**，需新建要显式传 `patch.create=true`；新建时校验 parent 存在（400）、拒绝第二个根（409）、label 非空（400） |
| POST | `/api/graph/delete` | 删除节点及其子树（`root` 不可删） |
| GET | `/api/queue` | 读生成请求队列（智能体可从这里取活） |
| POST | `/api/queue` | 追加生成请求（自动补唯一 `id`，响应里返回该 `item`） |
| POST | `/api/queue/clear` | 清空队列 |
| POST | `/api/meta` | 写发散度等元数据（不能覆盖 `nodes`） |
| POST | `/api/event` | 追加交互事件 |
| GET | `/api/topics` | 列出全部主题（名称、节点数、修改时间）与当前主题 |
| POST | `/api/topic` | 切换当前主题（写 `current.txt`），主题不存在则 404 |
| POST | `/api/topic/new` | 新建空主题并切过去；同名已存在返回 409 |
| GET | `/api/agent-status` | 在线 / 忙 / 离线（依据 `agent.heartbeat` 与 `agent.lock` 的时间窗，只读） |
| GET | `/api/health` | 端口、工作目录、当前主题、图与队列状态 |

已删除的接口：`GET /api/llmconfig`、`POST /api/llmconfig`（内置模型轮询早已移除，配置里含明文密钥却能被静态下载）、`GET /api/version`（无调用方）、`POST /api/lock`（与写回脚本的锁冲突）。