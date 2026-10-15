#!/usr/bin/env node
'use strict';

// 值守探测脚本 —— 由当前模型在「值守循环」里反复调用。
// 每 3 秒：写心跳 → 检查锁 → 读取队列首项。
//   有任务: 打上 busy 心跳（界面转「生成中」）后打印 "JOB" 行 + 任务 JSON 并退出
//   无任务到超时: 打印 "IDLE" 后退出（模型据此续命，再次启动本脚本）
// 用法: node wait-job.js [--max-wait 60] [--dir <skill目录>]
//
// 关于锁：写入锁由 process-queue.js 独占管理，模型不需要（也不该）自己去加锁。
// 这里只「观察」锁来避让，避免跟正在写回的一方抢。
//
// ★ 为什么交接时要打 busy：模型生成要几十秒，而界面只在 9 秒内的心跳算「在线」。
//   不标记的话，生成期间状态灯会显示「离线」，看起来像 AI 挂了。
//   busy 最长保鲜 120 秒，之后自动失效——模型崩了也不会把状态灯永久挂住。

const fs = require('fs');
const path = require('path');

const POLL_MS = 3000;
const LOCK_ACTIVE_MS = 120000;   // 与 serve.js / process-queue.js 保持一致

const args = process.argv.slice(2);
let dir = __dirname;
let maxWaitMs = 60000;
for (let i = 0; i < args.length; i += 1) {
  if (args[i] === '--dir') dir = args[i += 1];
  else if (args[i] === '--max-wait') maxWaitMs = (parseInt(args[i += 1], 10) || 60) * 1000;
}

const heartbeatPath = path.join(dir, 'agent.heartbeat');
const lockPath = path.join(dir, 'agent.lock');
const queuePath = path.join(dir, 'pending.jsonl');

function sleep(ms) { return new Promise(function (r) { setTimeout(r, ms); }); }

function writeHeartbeat(busy) {
  const rec = { ts: Date.now(), iso: new Date().toISOString(), busy: !!busy, source: 'wait-job' };
  try { fs.writeFileSync(heartbeatPath, JSON.stringify(rec), 'utf8'); } catch (e) {}
}
function lockActive() {
  try {
    const st = fs.statSync(lockPath);
    return Date.now() - st.mtimeMs < LOCK_ACTIVE_MS;
  } catch (e) { return false; }
}
function headJob() {
  try {
    const lines = fs.readFileSync(queuePath, 'utf8').split('\n').filter(Boolean);
    if (!lines.length) return null;
    return JSON.parse(lines[0]);
  } catch (e) { return null; }
}

async function main() {
  const start = Date.now();
  while (true) {
    writeHeartbeat(false);
    if (!lockActive()) {
      const job = headJob();
      if (job) {
        writeHeartbeat(true);   // 交接：界面立刻显示「生成中」
        process.stdout.write('JOB\n' + JSON.stringify(job) + '\n');
        return;
      }
    }
    if (Date.now() - start >= maxWaitMs) {
      process.stdout.write('IDLE\n');
      return;
    }
    await sleep(POLL_MS);
  }
}

main().catch(function (e) {
  process.stdout.write('ERROR ' + String((e && e.message) || e) + '\n');
  process.exit(1);
});
