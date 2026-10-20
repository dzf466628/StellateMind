# 安装 StellateMind（3 分钟）

## 需要什么

一台 Windows 10/11 电脑，以及 **WebView2 运行时**（Windows 11 自带；Windows 10 如果没装过，装一次
Microsoft Edge WebView2 Runtime 即可）。

不需要 Node.js，不需要 API Key，不需要联网。生成内容的是你接上的那个 AI。

## 怎么装

把整个 `StellateMind` 文件夹放到任意位置（桌面、D 盘都行），双击 `StellateMind.exe`。
文件夹可以改名、可以移动——数据存在 `%APPDATA%\com.stellatemind.app`，与程序位置无关。

- 第一次启动会自动写入一个 9 节点的示例主题，直接能看到效果。
- 点窗口右上角 × 只是**收进托盘**，服务继续跑；真退出用托盘菜单「退出」。
- 重复双击 exe 不会开第二个窗口，只会把已有窗口提到前台。

## 让 AI 接上

1. 点界面右上角的状态灯。
2. 复制弹窗里的「AI 连接命令」，粘给任意 AI 会话（WorkBuddy / DSH / 豆包…）。
3. 如果那个宿主支持子智能体 / 后台任务，再点「复制值守子智能体指令」，把整段派给它。

之后你在界面上右键节点「让 AI 展开」，请求就进队列，值守的 AI 处理完界面自动刷新。

MCP 客户端（Claude Desktop / Cursor 等）也可以直接接：设置 → MCP，复制配置里的
`mcpServers` 段，命令是 `StellateMind.exe --mcp`。

## 数据在哪

`%APPDATA%\com.stellatemind.app`：

- `topics\<主题>.json`：每个主题的图数据
- `current.txt`：当前主题
- `pending.jsonl`：生成请求队列
- `llm.json`：兜底模型配置

备份就是复制这个目录；换机器把它整个拷过去即可。

## 卸载

删掉程序文件夹，再删掉 `%APPDATA%\com.stellatemind.app`（不删则保留全部脑图数据）。

## 自己构建（可选）

```powershell
cargo build --release --manifest-path src-tauri\Cargo.toml
# 产物在 src-tauri\target\release\StellateMind.exe，复制到根目录即可
```
