# 安装 StellateMind（3 分钟）

## 需要什么

只有一个前提：**Node.js**（v18+，实测 v24）。零第三方依赖，不需要联网，不需要 API Key——生成内容的是对话里的大模型本身。

## 装到哪

把 `stellate-mind` 整个文件夹放进任意一个「技能目录」即可，文件夹名必须保持 `stellate-mind`（要和 `SKILL.md` 里 `name:` 一致，否则加载器认不出来）：

| 环境 | 放置位置 |
| --- | --- |
| DSH | `~/.dsh/skills/stellate-mind/` |
| 豆包 / 其它 agent | 该 agent 的 skills 目录（例如 `.user_skills/stellate-mind/`） |
| 只想本地跑看板 | 放桌面等任意位置都行，直接进目录起服务 |

> 放在桌面也可以：技能目录如果支持符号链接 / junction，就能让「技能目录里的 stellate-mind」直接指向桌面这份，两边共享同一份数据，改一次两边都生效。

## 第一次使用

```powershell
cd <stellate-mind 所在目录>
node preflight.js --dir .        # 环境自检：只读，退出码 0 = 可以开工
node serve.js                    # 启动看板，默认 http://127.0.0.1:3210
```

浏览器打开 <http://127.0.0.1:3210> 就能看到 3D 神经球。Windows 上也可以双击 `scripts\start.bat`，或用 `scripts\start.ps1 -Force`（自动停旧进程再起新的）。

## 数据在哪

`topics/<主题>.json` 是每个主题的数据，`current.txt` 记住当前主题——首次运行会自动创建。

这个包里预置了一个**示例主题**（`topics/demo.json`，9 个节点）方便你立刻看到效果，直接删掉换成自己的就行。想验证一切正常：

```powershell
node test.js                     # 回归测试，110 项；只在临时目录跑，不碰你的数据
```

## 让 AI 真正动起来

光起服务只是有了看板；让 AI 参与需要把 `SKILL.md` 装进技能目录（见上表）。装好之后，用户在看板上右键节点点「让 AI 展开」，请求就进了 `pending.jsonl`，AI 按 `SKILL.md` 里的流程读队列、生成、用 `process-queue.js` 写回，界面 2 秒后自动刷新。