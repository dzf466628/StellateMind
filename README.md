<!--
README · GitHub 介绍风格（按 dudu-craft templates/README.template 结构）
徽章版本与 src-tauri/tauri.conf.json 的 version 保持一致（版本号单一来源）
截图占位：docs/images/shot-*.png（真机截图后替换）
-->

<div align="center">

<img src="vendor/app-icon.png" width="96" alt="StellateMind">

# StellateMind · 星芒脑图

**把想法展开成一棵会呼吸的树 —— 3D 神经球 / 2D 思维导图头脑风暴看板**

[![version](https://img.shields.io/badge/version-v1.1.24-5CC8F0?style=flat-square)](https://github.com/dzf466628/StellateMind/releases)
[![license](https://img.shields.io/badge/license-GPL--3.0-73df9a?style=flat-square)](LICENSE)
[![tauri](https://img.shields.io/badge/Tauri-2-FFC131?style=flat-square)](https://v2.tauri.app/)
[![windows](https://img.shields.io/badge/Windows-10%2F11-0078D6?style=flat-square)]()
[![mcp](https://img.shields.io/badge/MCP-server-8A2BE2?style=flat-square)]()
[![website](https://img.shields.io/badge/website-duadu.cc-ff879c?style=flat-square)](https://duadu.cc)

<sub>一个编程小白用 AI 捣鼓出来的工具，代码可能稀烂但真心好用 · 觉得有用点个 ⭐ Star</sub>

</div>

StellateMind 是一款本地运行的头脑风暴看板：脑图数据全部存在本机，一个 HTTP 服务只监听
`127.0.0.1` 供 AI 读写，**生成器不在应用里——你接上的那个 AI 才是生成器**。桌面版另带一个可选的
内置兜底模型，外部 AI 一接上就自动让路。

还在对着聊天窗口复制粘贴脑暴结果？发散的内容越堆越乱找不到结构？
打开 StellateMind，**你负责发散，它负责把想法长成一棵看得见、能导出、可继续生长的树。**

---

## 核心能力

### 1. 外部 AI 驱动，兜底模型随时顶上

界面只负责表达意图与呈现结果：你点「展开」，请求进队列，AI 从队列取活、写回图数据，看板每 2 秒自动刷新。

- 任意支持 HTTP / MCP 的 AI 客户端都能接入（Claude Desktop、Cursor、WorkBuddy…）
- 内置 agnes-3.0-flash 兜底模型：没接外部 AI 也能一键生成，接上了自动让路
- 自定义供应商（OpenAI 兼容）随便换：自定义模型看不了图？内置模型先帮你把图转成文字描述再交给它

### 2. 拖入素材，反推成结构（图片 / 表格 / Word / 文本）

把一张人物照片拖进窗口，AI 按维度把它逆向拆解成一条递进链——**每一层都是照片里真实可见的特征，禁止编造**。

- 单张图片 → 一条主线（基调 → 服装 → 姿态 → 场景），多张图片 → 每张一条支线、共用维度
- 表格 / Word / 文本拖进来，分支只从材料里提炼，不凭空发散
- 全程真进度：解析第几张图、归纳大纲、流式输出字数，浮层上实时可见

### 3. 3D 神经球 / 2D 思维导图双视图

同一份数据两种呈现：3D 神经球适合纵观全貌，2D 导图适合精读与整理。

- 六种导出：PNG / Markdown / 大纲 / JSON / CSV / OPML
- 主题回收站、节点收藏、评估打分、交互事件全部落盘
- 亮色 / 暗色主题跟随系统

### 4. 队列与值守：让外部 AI 真正干起活来

对话式 AI 是回合制的，看板把「值守」做成可交付的东西：

- 队列幂等（`requestId`），重复写回不重复生成；断线检测让「假装在线」的 AI 无处遁形（状态灯变橙提醒）
- 一键复制「子智能体值守任务书」+ 85 秒长轮询脚本，派给任何支持后台任务的宿主
- 完整 MCP 服务器（18 个工具）：`StellateMind.exe --mcp`，stdio 直连

---

## 四步上手

| 步骤 | 动作 | 说明 |
|------|------|------|
| **1** | 下载安装包 | Windows 10/11 64 位，免运行时，安装即用 |
| **2** | 双击启动 | 首次启动自带示例主题；关窗口 = 收进托盘，真退出用托盘菜单 |
| **3** | 接上 AI（可选） | 点右上角状态灯复制连接命令，粘给任意 AI 会话；或设置里开启内置兜底模型 |
| **4** | 开始脑暴 | 新建主题 → 一键生成 / 右键节点展开 / 拖入素材反推 → 导出 |

---

## 快速开始

### 下载安装包

前往 [软件官网](https://duadu.cc) 获取最新 Windows 安装包，或到
[Releases](https://github.com/dzf466628/StellateMind/releases) 页面下载。

安装包面向 Windows 10 / 11 64 位。需要 **WebView2 运行时**（Windows 11 自带；Windows 10 如未装过装一次即可）。
不需要 Node.js，不需要 API Key，不需要联网——生成内容的是你接上的那个 AI。

### 从源码构建

```powershell
git clone https://github.com/dzf466628/StellateMind.git
cd StellateMind
cargo build --release --manifest-path src-tauri\Cargo.toml
# 产物：src-tauri\target\release\StellateMind.exe
cargo test --manifest-path src-tauri\Cargo.toml
```

需要 Rust 1.77+（Tauri 2 要求）。`build.rs` 构建时会把 `index.html` 与 `vendor/` 刷进 `desktop-dist/` 并打进 exe。

### 启用 MCP 服务器

```powershell
# stdio 模式，无窗口；在 Claude Desktop / Cursor 等 MCP 客户端里配置：
StellateMind.exe --mcp
```

设置 → MCP 里可以复制现成的 `mcpServers` 配置段与完整工具清单（18 个工具）。

---

## 常见问题

<details>
<summary><b>窗口一片白 / 打不开？</b></summary>

是 WebView2 的 GPU 子进程起不来，常见诱因是远程控制软件的虚拟显示驱动（如向日葵的
`OrayIddDriver`）。程序会自动识别并在下次启动改用 `--in-process-gpu` 兼容模式；
想根治就更新显卡驱动或在设备管理器里禁用虚拟显示设备。

</details>

<details>
<summary><b>状态灯橙色「AI 没在取任务」？</b></summary>

AI 探了个活就收工了（看着在线，实际不会动）。点状态灯复制**催办指令**或**值守子智能体任务书**，
把整段派给支持后台任务的宿主；判定阈值是 12 秒没拉队列。

</details>

<details>
<summary><b>数据存在哪？怎么备份？</b></summary>

`%APPDATA%\com.stellatemind.app`——每个主题一个 JSON 文件。备份就是复制这个目录，
换机器整个拷过去即可。卸载时删掉程序文件夹和这个目录。

</details>

<details>
<summary><b>API 有鉴权吗？</b></summary>

没有，只靠绑定 `127.0.0.1` 隔离——同机进程都能访问。**不要把监听地址改成 `0.0.0.0`**。

</details>

<details>
<summary><b>内置模型是什么？要付费吗？</b></summary>

内置兜底模型默认走 agnes-3.0-flash（图片解析与文本生成实测可用），也可在设置里配置任意
OpenAI 兼容供应商作为「自定义模型」。外部 AI 模式则完全由你自己的客户端出力。

</details>

---

## 技术文档

| 文档 | 内容 |
| --- | --- |
| [docs/API.md](docs/API.md) | HTTP API 全表、写回协议、队列机制、自检命令 |
| [SKILL.md](SKILL.md) | 给外部 AI 看的操作说明（技能入口，可直接作为系统提示词） |
| [INSTALL.md](INSTALL.md) | 安装 / 卸载 / 数据迁移细则 |

---

<div align="center">

**[duadu.cc](https://duadu.cc)** · [GitHub](https://github.com/dzf466628/StellateMind) · [Releases](https://github.com/dzf466628/StellateMind/releases)

如果这个工具对你有帮助，点个 ⭐ **Star** 支持一下吧！
邮箱 3140992714@qq.com · 微信 vime1230 · 欢迎聊天交流

本软件以 **GNU GPL v3** 开源，可自由使用、修改与再分发。改了啥好玩的欢迎告诉我一声。

</div>

---

## 遥测说明

> 做遥测就俩原因：看看有没有人用，顺便看看哪个功能该砍。有人用我就挺开心的。有 bug 或者想聊天，邮箱甩过来。

本软件包含匿名使用统计上报（启动 / 心跳 / 退出三个事件 + 功能使用计数）。

**上报内容（均已脱敏）：**
- 软件版本号
- 功能使用计数（仅功能名 + 次数，不含文件名、路径、素材内容）
- 脱敏机器标识（MAC + 硬盘序列号拼接后 SHA256 取前 16 位，不可逆）
- 计算机名前 5 位（其余以 `***` 替代）
- 本机 IP 前三段（如 `192.168.0.*`）

**不上报：** 任何用户文件、路径、脑图内容、个人身份信息。网络失败一律静默忽略，绝不影响软件运行。

**关闭方式：** 设置环境变量 `STELLATEMIND_NO_TELEMETRY=1` 后启动，即完全不启动上报线程。
